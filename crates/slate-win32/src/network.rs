//! Native Windows network monitor: `GetIfTable2`, `GetAdaptersAddresses`, HKLM DNS mode,
//! opt-in ICMP ping (`icmp_ping_ipv4` for CLI + async `IcmpSendEcho2` `PingWorker` for GUI),
//! and HTTPS WAN IPv4/IPv6 lookups with 900 s cadence and exponential backoff (`60 -> 900 s`).

use std::collections::BTreeMap;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, ToSocketAddrs};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use slate_core::{
    CardVisibilityMask, DnsInfo, DnsMode, NetworkSnapshot, WanIpInfo, classify_dns_server,
    detect_vpn_label, is_virtual_or_tunnel_nic,
};
use windows::Win32::Foundation::{
    CloseHandle, ERROR_BUFFER_OVERFLOW, ERROR_INVALID_HANDLE, ERROR_IO_PENDING, GetLastError,
    HANDLE, WAIT_OBJECT_0, WIN32_ERROR,
};
use windows::Win32::NetworkManagement::IpHelper::{
    FreeMibTable, GAA_FLAG_INCLUDE_GATEWAYS, GAA_FLAG_SKIP_ANYCAST, GAA_FLAG_SKIP_MULTICAST,
    GetAdaptersAddresses, GetIfTable2, ICMP_ECHO_REPLY, IP_ADAPTER_ADDRESSES_LH, IP_SUCCESS,
    IcmpCloseHandle, IcmpCreateFile, IcmpParseReplies, IcmpSendEcho, IcmpSendEcho2, MIB_IF_ROW2,
    MIB_IF_TABLE2,
};
use windows::Win32::NetworkManagement::Ndis::IfOperStatusUp;
use windows::Win32::Networking::WinSock::{AF_INET, AF_INET6, AF_UNSPEC, SOCKADDR_IN, SOCKADDR_IN6};
use windows::Win32::System::IO::{CancelIoEx, IO_STATUS_BLOCK};
use windows::Win32::System::Registry::{
    HKEY, HKEY_LOCAL_MACHINE, KEY_READ, REG_VALUE_TYPE, RegCloseKey, RegOpenKeyExW,
    RegQueryValueExW,
};
use windows::Win32::System::Threading::{
    CreateEventW, INFINITE, ResetEvent, SetEvent, WaitForMultipleObjects, WaitForSingleObject,
};
use windows::core::{GUID, HSTRING, PCWSTR, w};

use crate::http::http_get_bytes;
use crate::{pwstr_to_string, utf16_nul_to_string};

const IF_TYPE_PPP: u32 = 23;
const IF_TYPE_SOFTWARE_LOOPBACK: u32 = 24;
const IF_TYPE_TUNNEL: u32 = 131;
const IF_TYPE_UNKNOWN: u32 = 0;

/// `MIB_IF_ROW2.InterfaceAndOperStatusFlags` bit 0 (`HardwareInterface : 1` in `netioapi.h`).
const MIB_IF_FLAG_HARDWARE_INTERFACE: u8 = 0x01;
/// `MIB_IF_ROW2.InterfaceAndOperStatusFlags` bit 1 (`FilterInterface : 1` in `netioapi.h`).
const MIB_IF_FLAG_FILTER_INTERFACE: u8 = 0x02;

const WAN_SUCCESS_CADENCE: Duration = Duration::from_secs(900);
const WAN_BACKOFF_BASE_SECS: u64 = 60;
const WAN_BACKOFF_MAX_SECS: u64 = 900;
const WAN_TIMEOUT_MS: i32 = 4000;
const WAN_MAX_BYTES: usize = 4096;
const ICMP_TIMEOUT_MS: u32 = 2000;
const ICMP_WAIT_GRACE_MS: u32 = 500;
const ICMP_ECHO_PAYLOAD: &[u8] = b"slatehud";
const PING_MIN_INTERVAL_MS: u64 = 500;
const PING_DNS_TTL: Duration = Duration::from_secs(300);
const PING_DNS_FAIL_COOLDOWN: Duration = Duration::from_secs(30);
const PING_DNS_CONSECUTIVE_FAILURES: u32 = 2;

const WAN_V4_URLS: &[&str] = &["https://ipv4.icanhazip.com", "https://4.ident.me"];
const WAN_V6_URLS: &[&str] = &["https://ipv6.icanhazip.com", "https://6.ident.me"];

struct OwnedMibTable(*mut MIB_IF_TABLE2);

impl Drop for OwnedMibTable {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: `self.0` was allocated by `GetIfTable2`.
            unsafe { FreeMibTable(self.0.cast()) };
        }
    }
}

struct OwnedRegKey(HKEY);

impl Drop for OwnedRegKey {
    fn drop(&mut self) {
        if !self.0.is_invalid() && !self.0.0.is_null() {
            // SAFETY: `self.0` was opened by `RegOpenKeyExW`.
            let _ = unsafe { RegCloseKey(self.0) };
        }
    }
}

struct OwnedIcmpHandle(HANDLE);

impl OwnedIcmpHandle {
    fn open() -> Option<Self> {
        // SAFETY: handle immediately wrapped in RAII `OwnedIcmpHandle`.
        let raw = unsafe { IcmpCreateFile() }.ok()?;
        let handle = Self(raw);
        handle.is_valid().then_some(handle)
    }

    fn is_valid(&self) -> bool {
        !self.0.is_invalid() && !self.0.0.is_null()
    }
}

impl Drop for OwnedIcmpHandle {
    fn drop(&mut self) {
        if self.is_valid() {
            // SAFETY: `self.0` was returned by `IcmpCreateFile`.
            let _ = unsafe { IcmpCloseHandle(self.0) };
        }
    }
}

/// RAII wrapper for a Win32 Event `HANDLE` closed via `CloseHandle`.
struct OwnedEventHandle(HANDLE);

// SAFETY: Win32 Event handles are thread-safe kernel objects that may be waited on and
// signaled concurrently from multiple threads; `Arc<OwnedEventHandle>` ensures
// `CloseHandle` executes once after all waiters and signalers finish.
unsafe impl Send for OwnedEventHandle {}
unsafe impl Sync for OwnedEventHandle {}

impl OwnedEventHandle {
    fn new(manual_reset: bool) -> Option<Self> {
        // SAFETY: unnamed Win32 event immediately owned by `OwnedEventHandle`.
        let raw = unsafe { CreateEventW(None, manual_reset, false, PCWSTR::null()) }.ok()?;
        let guard = Self(raw);
        guard.is_valid().then_some(guard)
    }

    fn is_valid(&self) -> bool {
        !self.0.is_invalid() && !self.0.0.is_null()
    }

    fn raw(&self) -> HANDLE {
        self.0
    }

    fn set(&self) {
        if self.is_valid() {
            // SAFETY: `self.0` is an open owned Win32 event handle.
            let _ = unsafe { SetEvent(self.0) };
        }
    }

    fn reset(&self) {
        if self.is_valid() {
            // SAFETY: `self.0` is an open owned Win32 event handle.
            let _ = unsafe { ResetEvent(self.0) };
        }
    }
}

impl Drop for OwnedEventHandle {
    fn drop(&mut self) {
        if self.is_valid() {
            // SAFETY: `self.0` was created by `CreateEventW`.
            let _ = unsafe { CloseHandle(self.0) };
        }
    }
}

fn guid_to_registry_str(g: GUID) -> String {
    format!(
        "{{{:08X}-{:04X}-{:04X}-{:02X}{:02X}-{:02X}{:02X}{:02X}{:02X}{:02X}{:02X}}}",
        g.data1,
        g.data2,
        g.data3,
        g.data4[0],
        g.data4[1],
        g.data4[2],
        g.data4[3],
        g.data4[4],
        g.data4[5],
        g.data4[6],
        g.data4[7]
    )
}

fn read_interface_dns_mode(guid_str: &str, is_ipv6: bool) -> DnsMode {
    if guid_str.trim().is_empty() {
        return DnsMode::Dhcp;
    }
    let subkey = if is_ipv6 {
        format!(r"SYSTEM\CurrentControlSet\Services\Tcpip6\Parameters\Interfaces\{guid_str}")
    } else {
        format!(r"SYSTEM\CurrentControlSet\Services\Tcpip\Parameters\Interfaces\{guid_str}")
    };
    let subkey_w = HSTRING::from(subkey);
    let mut raw_key = HKEY::default();
    // SAFETY: read-only HKLM lookup wrapped in RAII `OwnedRegKey`.
    if unsafe { RegOpenKeyExW(HKEY_LOCAL_MACHINE, &subkey_w, Some(0), KEY_READ, &mut raw_key) }
        != WIN32_ERROR(0)
    {
        return DnsMode::Dhcp;
    }
    let key = OwnedRegKey(raw_key);

    let mut data = [0u16; 256];
    let mut byte_len = std::mem::size_of_val(&data) as u32;
    let mut val_type = REG_VALUE_TYPE::default();
    // SAFETY: querying `NameServer` into fixed UTF-16 buffer.
    let err = unsafe {
        RegQueryValueExW(
            key.0,
            w!("NameServer"),
            None,
            Some(&mut val_type),
            Some(data.as_mut_ptr().cast()),
            Some(&mut byte_len),
        )
    };
    if err != WIN32_ERROR(0) {
        return DnsMode::Dhcp;
    }
    let units = (byte_len as usize / 2).min(data.len());
    let val = utf16_nul_to_string(&data[..units]);
    if val.trim().is_empty() {
        DnsMode::Dhcp
    } else {
        DnsMode::Static
    }
}

unsafe fn sockaddr_to_ip(ptr: *const windows::Win32::Networking::WinSock::SOCKADDR) -> Option<IpAddr> {
    if ptr.is_null() {
        return None;
    }
    let family = unsafe { (*ptr).sa_family };
    if family == AF_INET {
        let sin = unsafe { &*ptr.cast::<SOCKADDR_IN>() };
        // `S_un.S_addr` is stored in network byte order; `u32::from_be` gives host octets.
        let octets = unsafe { sin.sin_addr.S_un.S_addr }.to_ne_bytes();
        Some(IpAddr::V4(Ipv4Addr::from(octets)))
    } else if family == AF_INET6 {
        let sin6 = unsafe { &*ptr.cast::<SOCKADDR_IN6>() };
        let bytes = unsafe { sin6.sin6_addr.u.Byte };
        Some(IpAddr::V6(Ipv6Addr::from(bytes)))
    } else {
        None
    }
}

/// Returns `true` only when `MIB_IF_ROW2.InterfaceAndOperStatusFlags._bitfield` marks a
/// hardware miniport (`HardwareInterface == 1`) and not a stacked NDIS Lightweight Filter
/// (`FilterInterface == 0`).
#[inline]
pub(crate) const fn is_hardware_non_filter_flags(flags_bitfield: u8) -> bool {
    (flags_bitfield & MIB_IF_FLAG_HARDWARE_INTERFACE) != 0
        && (flags_bitfield & MIB_IF_FLAG_FILTER_INTERFACE) == 0
}

/// Reads cumulative physical NIC byte counters via `GetIfTable2`.
pub fn read_physical_nic_counters() -> BTreeMap<String, [u64; 2]> {
    let mut map = BTreeMap::new();
    let mut table_ptr: *mut MIB_IF_TABLE2 = std::ptr::null_mut();
    // SAFETY: `table_ptr` is freed via RAII `OwnedMibTable`.
    if unsafe { GetIfTable2(&mut table_ptr) } != WIN32_ERROR(0) || table_ptr.is_null() {
        return map;
    }
    let table = OwnedMibTable(table_ptr);

    unsafe {
        let count = (*table.0).NumEntries as usize;
        // Project raw flexible-array pointer without forming an intermediate `&[MIB_IF_ROW2; 1]`.
        let rows_ptr = std::ptr::addr_of!((*table.0).Table).cast::<MIB_IF_ROW2>();
        let rows = std::slice::from_raw_parts(rows_ptr, count);
        for row in rows {
            if !is_hardware_non_filter_flags(row.InterfaceAndOperStatusFlags._bitfield) {
                continue;
            }
            let alias = utf16_nul_to_string(&row.Alias);
            let desc = utf16_nul_to_string(&row.Description);
            let skip_type = matches!(
                row.Type,
                IF_TYPE_SOFTWARE_LOOPBACK | IF_TYPE_TUNNEL | IF_TYPE_UNKNOWN | IF_TYPE_PPP
            );
            if is_virtual_or_tunnel_nic(&alias, &desc, skip_type) {
                continue;
            }
            if row.OperStatus != IfOperStatusUp && row.InOctets == 0 && row.OutOctets == 0 {
                continue;
            }
            let key = guid_to_registry_str(row.InterfaceGuid);
            map.insert(key, [row.InOctets, row.OutOctets]);
        }
    }

    map
}

struct AdapterSummary {
    adapter_alias: String,
    lan_ipv4: Option<String>,
    lan_ipv6: Option<String>,
    vpn_label: Option<String>,
    dns: DnsInfo,
}

fn read_adapter_summary() -> AdapterSummary {
    let mut out = AdapterSummary {
        adapter_alias: String::new(),
        lan_ipv4: None,
        lan_ipv6: None,
        vpn_label: None,
        dns: DnsInfo::default(),
    };

    let flags = GAA_FLAG_INCLUDE_GATEWAYS | GAA_FLAG_SKIP_ANYCAST | GAA_FLAG_SKIP_MULTICAST;
    let mut size = 16_384u32;
    let mut buf = vec![0u64; size.div_ceil(8) as usize];

    let mut query_ok = false;
    for _ in 0..4 {
        let ret = unsafe {
            GetAdaptersAddresses(
                AF_UNSPEC.0 as u32,
                flags,
                None,
                Some(buf.as_mut_ptr().cast::<IP_ADAPTER_ADDRESSES_LH>()),
                &mut size,
            )
        };
        if ret == 0 {
            query_ok = true;
            break;
        }
        if ret == ERROR_BUFFER_OVERFLOW.0 {
            buf.resize(size.div_ceil(8) as usize, 0);
            continue;
        }
        return out;
    }
    if !query_ok {
        return out;
    }

    let mut best_score = -1i32;
    let mut primary_nic_guid = String::new();
    let mut primary_dns = String::new();
    let mut primary_is_v6 = false;
    let mut all_dns: Vec<String> = Vec::new();

    let mut cursor = buf.as_ptr().cast::<IP_ADAPTER_ADDRESSES_LH>();
    while !cursor.is_null() {
        let adapter = unsafe { &*cursor };
        cursor = adapter.Next;

        if adapter.OperStatus != IfOperStatusUp || adapter.IfType == IF_TYPE_SOFTWARE_LOOPBACK {
            continue;
        }

        let alias = unsafe { pwstr_to_string(adapter.FriendlyName.0) };
        let desc = unsafe { pwstr_to_string(adapter.Description.0) };
        let is_tunnel_or_ppp = matches!(adapter.IfType, IF_TYPE_TUNNEL | IF_TYPE_PPP);
        let vpn = detect_vpn_label(&alias, &desc, is_tunnel_or_ppp);
        if out.vpn_label.is_none()
            && let Some(label) = vpn
        {
            out.vpn_label = Some(label.to_string());
        }

        let mut lan_v4 = None;
        let mut lan_v6 = None;
        let mut u_ptr = adapter.FirstUnicastAddress;
        while !u_ptr.is_null() {
            let ua = unsafe { &*u_ptr };
            u_ptr = ua.Next;
            if let Some(ip) = unsafe { sockaddr_to_ip(ua.Address.lpSockaddr) } {
                match ip {
                    IpAddr::V4(v4) if !v4.is_loopback() && lan_v4.is_none() => {
                        lan_v4 = Some(v4.to_string());
                    }
                    IpAddr::V6(v6)
                        if !v6.is_loopback()
                            && !v6.is_unicast_link_local()
                            && lan_v6.is_none() =>
                    {
                        lan_v6 = Some(v6.to_string());
                    }
                    _ => {}
                }
            }
        }

        let mut cand_v4 = None;
        let mut cand_v6 = None;
        let mut d_ptr = adapter.FirstDnsServerAddress;
        while !d_ptr.is_null() {
            let da = unsafe { &*d_ptr };
            d_ptr = da.Next;
            if let Some(ip) = unsafe { sockaddr_to_ip(da.Address.lpSockaddr) } {
                let s = ip.to_string();
                if s.to_ascii_lowercase().starts_with("fec0:") {
                    continue;
                }
                if !all_dns.iter().any(|existing| existing.eq_ignore_ascii_case(&s)) {
                    all_dns.push(s.clone());
                }
                match ip {
                    IpAddr::V4(_) if cand_v4.is_none() => cand_v4 = Some(s),
                    IpAddr::V6(_) if cand_v6.is_none() => cand_v6 = Some(s),
                    _ => {}
                }
            }
        }

        let has_gateway = !adapter.FirstGatewayAddress.is_null();
        let score = (if has_gateway { 10 } else { 0 })
            + (if vpn.is_some() { 5 } else { 0 })
            + (if lan_v4.is_some() { 2 } else { 0 });

        if score > best_score && (lan_v4.is_some() || cand_v4.is_some() || cand_v6.is_some()) {
            best_score = score;
            out.adapter_alias = alias;
            out.lan_ipv4 = lan_v4;
            out.lan_ipv6 = lan_v6;
            if let Some(chosen) = cand_v4.clone().or_else(|| cand_v6.clone()) {
                primary_dns = chosen;
                primary_is_v6 = cand_v4.is_none() && cand_v6.is_some();
            }
            if !adapter.AdapterName.0.is_null() {
                let cstr = unsafe { std::ffi::CStr::from_ptr(adapter.AdapterName.0.cast()) };
                primary_nic_guid = cstr.to_string_lossy().into_owned();
            }
        }
    }

    out.dns = DnsInfo {
        friendly_label: classify_dns_server(&primary_dns),
        mode: read_interface_dns_mode(&primary_nic_guid, primary_is_v6),
        servers: all_dns,
    };
    out
}

/// Native ICMP IPv4 ping via `iphlpapi` (`IcmpCreateFile` / `IcmpSendEcho`, 2000 ms timeout).
/// Retained for synchronous CLI diagnostics (`--dump-telemetry`).
pub fn icmp_ping_ipv4(host: &str) -> Option<u32> {
    let target_v4 = resolve_ipv4(host)?;
    // `IcmpSendEcho` expects destination address in network byte order as `u32`.
    let dest_addr = u32::from_ne_bytes(target_v4.octets());

    let handle = OwnedIcmpHandle::open()?;

    let payload = ICMP_ECHO_PAYLOAD;
    let reply_size = std::mem::size_of::<ICMP_ECHO_REPLY>() + payload.len() + 16;
    let mut reply_buf = vec![0u8; reply_size];

    // SAFETY: `reply_buf` is sized for `ICMP_ECHO_REPLY` + payload + 8+ bytes per Win32 docs.
    let replies = unsafe {
        IcmpSendEcho(
            handle.0,
            dest_addr,
            payload.as_ptr().cast(),
            payload.len() as u16,
            None,
            reply_buf.as_mut_ptr().cast(),
            reply_buf.len() as u32,
            ICMP_TIMEOUT_MS,
        )
    };
    if replies == 0 {
        return None;
    }
    let reply = unsafe { std::ptr::read_unaligned(reply_buf.as_ptr().cast::<ICMP_ECHO_REPLY>()) };
    if reply.Status == IP_SUCCESS {
        Some(reply.RoundTripTime)
    } else {
        None
    }
}

fn resolve_hostname_ipv4(host: &str) -> Option<Ipv4Addr> {
    (host, 0u16)
        .to_socket_addrs()
        .ok()?
        .find_map(|addr| match addr.ip() {
            IpAddr::V4(v4) => Some(v4),
            IpAddr::V6(_) => None,
        })
}

fn resolve_ipv4(host: &str) -> Option<Ipv4Addr> {
    let trimmed = host.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(v4) = trimmed.parse::<Ipv4Addr>() {
        return Some(v4);
    }
    resolve_hostname_ipv4(trimmed)
}

/// Minimum reply buffer size in bytes required for async `IcmpSendEcho2`:
/// `sizeof(ICMP_ECHO_REPLY) + request_len + 8 (ICMP error header) + sizeof(IO_STATUS_BLOCK)`.
pub(crate) const fn icmp_echo2_reply_buf_len(request_len: usize) -> usize {
    std::mem::size_of::<ICMP_ECHO_REPLY>()
        + request_len
        + 8
        + std::mem::size_of::<IO_STATUS_BLOCK>()
}

#[derive(Debug, Clone)]
struct PingDnsCacheEntry {
    host_lower: String,
    addr: Ipv4Addr,
    resolved_at: Instant,
}

/// Worker-local DNS cache avoiding repeated `ToSocketAddrs` lookups:
/// - IPv4 literals bypass DNS completely.
/// - Hostnames are cached for 5 minutes (`PING_DNS_TTL`), re-resolving on host change,
///   cache miss, or consecutive ICMP failures after a 30 s cooldown (`PING_DNS_FAIL_COOLDOWN`).
#[derive(Debug, Default)]
struct PingDnsCache {
    entry: Option<PingDnsCacheEntry>,
    failed_host_lower: Option<String>,
    consecutive_failures: u32,
    last_resolve_attempt: Option<Instant>,
}

impl PingDnsCache {
    fn resolve_with(
        &mut self,
        host: &str,
        now: Instant,
        resolver: impl FnOnce(&str) -> Option<Ipv4Addr>,
    ) -> Option<Ipv4Addr> {
        let trimmed = host.trim();
        if trimmed.is_empty() {
            return None;
        }
        if let Ok(v4) = trimmed.parse::<Ipv4Addr>() {
            return Some(v4);
        }

        let host_lower = trimmed.to_ascii_lowercase();

        if let Some(ref cached) = self.entry {
            if cached.host_lower != host_lower {
                self.entry = None;
                self.failed_host_lower = None;
                self.consecutive_failures = 0;
                self.last_resolve_attempt = None;
            } else {
                let ttl_expired = now.saturating_duration_since(cached.resolved_at) >= PING_DNS_TTL;
                let cooldown_elapsed = self.last_resolve_attempt.is_none_or(|t| {
                    now.saturating_duration_since(t) >= PING_DNS_FAIL_COOLDOWN
                });
                let fail_refresh =
                    self.consecutive_failures >= PING_DNS_CONSECUTIVE_FAILURES && cooldown_elapsed;
                if !ttl_expired && !fail_refresh {
                    return Some(cached.addr);
                }
            }
        } else if let Some(ref failed) = self.failed_host_lower {
            if failed != &host_lower {
                self.failed_host_lower = None;
                self.consecutive_failures = 0;
                self.last_resolve_attempt = None;
            } else if self
                .last_resolve_attempt
                .is_some_and(|t| now.saturating_duration_since(t) < PING_DNS_FAIL_COOLDOWN)
            {
                return None;
            }
        }

        self.last_resolve_attempt = Some(now);
        match resolver(trimmed) {
            Some(addr) => {
                self.entry = Some(PingDnsCacheEntry {
                    host_lower,
                    addr,
                    resolved_at: now,
                });
                self.failed_host_lower = None;
                self.consecutive_failures = 0;
                Some(addr)
            }
            None => {
                self.entry = None;
                self.failed_host_lower = Some(host_lower);
                None
            }
        }
    }

    fn record_success(&mut self) {
        self.consecutive_failures = 0;
    }

    fn record_failure(&mut self) {
        self.consecutive_failures = self.consecutive_failures.saturating_add(1);
    }
}

#[derive(Debug, Clone)]
struct PingConfig {
    enabled: bool,
    host: String,
    interval_ms: u64,
    generation: u64,
}

#[derive(Debug, Clone)]
struct PingResult {
    host: String,
    rtt_ms: Option<u32>,
    generation: u64,
}

/// Atomically publishes an ICMP reply only when `generation`, `enabled`, and `host`
/// still match the current `PingConfig` (strict lock order: `config` -> `result`).
fn publish_ping_result(
    config: &Mutex<PingConfig>,
    result: &Mutex<PingResult>,
    host: &str,
    expected_gen: u64,
    rtt_ms: Option<u32>,
) {
    let cfg = config.lock().unwrap_or_else(|e| e.into_inner());
    if !cfg.enabled || cfg.generation != expected_gen || !cfg.host.eq_ignore_ascii_case(host) {
        return;
    }
    let mut res = result.lock().unwrap_or_else(|e| e.into_inner());
    res.host = cfg.host.clone();
    res.rtt_ms = rtt_ms;
    res.generation = expected_gen;
}

/// Dedicated asynchronous ICMP ping worker (`IcmpSendEcho2` + `CancelIoEx`) with
/// zero-wakeup parking when disabled or when the Network card is hidden.
pub struct PingWorker {
    config: Arc<Mutex<PingConfig>>,
    result: Arc<Mutex<PingResult>>,
    stop_flag: Arc<AtomicBool>,
    stop_event: Option<Arc<OwnedEventHandle>>,
    wake_event: Option<Arc<OwnedEventHandle>>,
    thread: Mutex<Option<JoinHandle<()>>>,
}

impl PingWorker {
    pub fn start(
        initial_enabled: bool,
        initial_host: String,
        initial_interval_ms: u64,
        visibility_mask: Arc<AtomicU32>,
    ) -> Self {
        let host = initial_host.trim().to_string();
        let interval_ms = initial_interval_ms.max(PING_MIN_INTERVAL_MS);

        let config = Arc::new(Mutex::new(PingConfig {
            enabled: initial_enabled,
            host: host.clone(),
            interval_ms,
            generation: 0,
        }));
        let result = Arc::new(Mutex::new(PingResult {
            host,
            rtt_ms: None,
            generation: 0,
        }));
        let stop_flag = Arc::new(AtomicBool::new(false));

        let Some(stop_ev) = OwnedEventHandle::new(true).map(Arc::new) else {
            return Self {
                config,
                result,
                stop_flag,
                stop_event: None,
                wake_event: None,
                thread: Mutex::new(None),
            };
        };
        let Some(wake_ev) = OwnedEventHandle::new(false).map(Arc::new) else {
            return Self {
                config,
                result,
                stop_flag,
                stop_event: Some(stop_ev),
                wake_event: None,
                thread: Mutex::new(None),
            };
        };

        let cfg_worker = Arc::clone(&config);
        let res_worker = Arc::clone(&result);
        let stop_flag_worker = Arc::clone(&stop_flag);
        let stop_ev_worker = Arc::clone(&stop_ev);
        let wake_ev_worker = Arc::clone(&wake_ev);

        let handle = thread::Builder::new()
            .name("slate-ping-worker".to_string())
            .spawn(move || {
                ping_worker_loop(
                    cfg_worker,
                    res_worker,
                    visibility_mask,
                    stop_flag_worker,
                    stop_ev_worker,
                    wake_ev_worker,
                );
            })
            .ok();

        Self {
            config,
            result,
            stop_flag,
            stop_event: Some(stop_ev),
            wake_event: Some(wake_ev),
            thread: Mutex::new(handle),
        }
    }

    /// Updates desired ping settings. If `host` changed (case-insensitively) or `enabled`
    /// turned `false`, immediately clears stale `rtt_ms` and bumps `generation` so previous
    /// host RTTs never leak under a new host name, then signals `wake_event`.
    pub fn update_config(&self, enabled: bool, host: String, interval_ms: u64) {
        let host = host.trim().to_string();
        let interval_ms = interval_ms.max(PING_MIN_INTERVAL_MS);

        let changed = {
            let mut cfg = self.config.lock().unwrap_or_else(|e| e.into_inner());
            let host_changed = !cfg.host.eq_ignore_ascii_case(&host);
            let enabled_changed = cfg.enabled != enabled;
            let interval_changed = cfg.interval_ms != interval_ms;
            if !host_changed && !enabled_changed && !interval_changed {
                false
            } else {
                cfg.enabled = enabled;
                cfg.host = host;
                cfg.interval_ms = interval_ms;
                if host_changed || !enabled || enabled_changed {
                    cfg.generation = cfg.generation.wrapping_add(1);
                    let mut res = self.result.lock().unwrap_or_else(|e| e.into_inner());
                    res.host = cfg.host.clone();
                    res.rtt_ms = None;
                    res.generation = cfg.generation;
                }
                true
            }
        };

        if changed {
            self.wake();
        }
    }

    /// Wakes the ping worker immediately (e.g., when `CardVisibilityMask::show_network` flips).
    pub fn wake(&self) {
        if let Some(ref ev) = self.wake_event {
            ev.set();
        }
    }

    /// Non-blocking lookup returning the latest RTT only if it belongs to `host`.
    pub fn latest_rtt_for(&self, host: &str) -> Option<u32> {
        let trimmed = host.trim();
        if trimmed.is_empty() {
            return None;
        }
        let res = self.result.lock().unwrap_or_else(|e| e.into_inner());
        if res.host.eq_ignore_ascii_case(trimmed) {
            res.rtt_ms
        } else {
            None
        }
    }

    fn stop_inner(&self) {
        self.stop_flag.store(true, Ordering::SeqCst);
        if let Some(ref ev) = self.stop_event {
            ev.set();
        }
        let handle = self
            .thread
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        if let Some(h) = handle {
            let _ = h.join();
        }
    }

    /// Signals shutdown, cancels any pending async ICMP echo, and joins the worker thread.
    pub fn stop(&mut self) {
        self.stop_inner();
    }

    /// Shared-reference shutdown helper for `Arc<PingWorker>` app-quit cleanup (idempotent).
    pub fn shutdown(&self) {
        self.stop_inner();
    }
}

impl Drop for PingWorker {
    fn drop(&mut self) {
        self.stop();
    }
}

fn ping_worker_loop(
    config: Arc<Mutex<PingConfig>>,
    result: Arc<Mutex<PingResult>>,
    visibility_mask: Arc<AtomicU32>,
    stop_flag: Arc<AtomicBool>,
    stop_event: Arc<OwnedEventHandle>,
    wake_event: Arc<OwnedEventHandle>,
) {
    let Some(ping_event) = OwnedEventHandle::new(false) else {
        return;
    };

    // Heap-stable buffers declared before `icmp_handle` so they outlive the handle on drop.
    // Never read, mutated, or dropped while async `IcmpSendEcho2` I/O is pending.
    let req_buf: Box<[u8]> = ICMP_ECHO_PAYLOAD.to_vec().into_boxed_slice();
    let reply_byte_len = icmp_echo2_reply_buf_len(req_buf.len());
    let mut reply_buf: Vec<u64> = vec![0u64; reply_byte_len.div_ceil(8)];
    let reply_size = (reply_buf.len() * std::mem::size_of::<u64>()) as u32;

    let mut icmp_handle: Option<OwnedIcmpHandle> = None;
    let mut dns_cache = PingDnsCache::default();

    let park_handles = [stop_event.raw(), wake_event.raw()];
    let io_handles = [stop_event.raw(), wake_event.raw(), ping_event.raw()];

    loop {
        if stop_flag.load(Ordering::SeqCst) {
            break;
        }

        // Clear any stale wake signal BEFORE reading `config` and `visibility_mask` so
        // concurrent `update_config()`/`wake()` calls never lose a wakeup AND never spuriously
        // cancel a newly issued echo.
        wake_event.reset();

        let (enabled, host, interval_ms, generation) = {
            let cfg = config.lock().unwrap_or_else(|e| e.into_inner());
            (cfg.enabled, cfg.host.clone(), cfg.interval_ms, cfg.generation)
        };
        let mask = CardVisibilityMask::from_bits(visibility_mask.load(Ordering::Acquire));
        let active = enabled && mask.show_network() && !host.trim().is_empty();

        if !active {
            // SAFETY: both handles in `park_handles` are owned `Arc<OwnedEventHandle>`s
            // alive for the full duration of the wait.
            let wait = unsafe { WaitForMultipleObjects(&park_handles, false, INFINITE) };
            if wait == WAIT_OBJECT_0 || stop_flag.load(Ordering::SeqCst) {
                break;
            }
            if wait.0 == WAIT_OBJECT_0.0 + 1 {
                continue;
            }
            break;
        }

        let ping_started = Instant::now();
        let target_v4 = dns_cache.resolve_with(&host, ping_started, resolve_hostname_ipv4);
        if stop_flag.load(Ordering::SeqCst) {
            break;
        }

        let gen_still_valid = {
            let cfg = config.lock().unwrap_or_else(|e| e.into_inner());
            cfg.enabled && cfg.generation == generation
        };
        if !gen_still_valid {
            continue;
        }

        let mut interrupted_by_stop = false;
        let mut interrupted_by_wake = false;

        if let Some(v4) = target_v4 {
            if icmp_handle.as_ref().is_none_or(|h| !h.is_valid()) {
                icmp_handle = OwnedIcmpHandle::open();
            }

            if let Some(ref handle) = icmp_handle {
                let dest_addr = u32::from_ne_bytes(v4.octets());
                reply_buf.fill(0);
                ping_event.reset();

                // SAFETY: `handle.0` is an open `IcmpCreateFile` handle, `ping_event.raw()` is
                // an owned auto-reset event, and `req_buf`/`reply_buf` are heap-stable buffers
                // sized per 64-bit `IcmpSendEcho2` requirements (`icmp_echo2_reply_buf_len`).
                let ret = unsafe {
                    IcmpSendEcho2(
                        handle.0,
                        Some(ping_event.raw()),
                        None,
                        None,
                        dest_addr,
                        req_buf.as_ptr().cast(),
                        req_buf.len() as u16,
                        None,
                        reply_buf.as_mut_ptr().cast(),
                        reply_size,
                        ICMP_TIMEOUT_MS,
                    )
                };

                let mut ping_outcome: Option<Option<u32>> = None;
                let mut invalidate_handle = false;

                if ret > 0 {
                    // Synchronous completion: `reply_buf` already holds parsed `ICMP_ECHO_REPLY`.
                    // SAFETY: `reply_buf` is >= `size_of::<ICMP_ECHO_REPLY>()` bytes and populated.
                    let reply = unsafe {
                        std::ptr::read_unaligned(reply_buf.as_ptr().cast::<ICMP_ECHO_REPLY>())
                    };
                    let rtt = (reply.Status == IP_SUCCESS).then_some(reply.RoundTripTime);
                    ping_outcome = Some(rtt);
                } else {
                    // SAFETY: reads thread-local Win32 error immediately after `IcmpSendEcho2`.
                    let err = unsafe { GetLastError() };
                    if err == ERROR_IO_PENDING {
                        // SAFETY: all 3 handles in `io_handles` are valid owned event handles.
                        let wait = unsafe {
                            WaitForMultipleObjects(
                                &io_handles,
                                false,
                                ICMP_TIMEOUT_MS + ICMP_WAIT_GRACE_MS,
                            )
                        };
                        if wait.0 == WAIT_OBJECT_0.0 + 2 {
                            // `ping_event` signaled: kernel I/O completed and released buffers.
                            // SAFETY: `reply_buf` is sized for `IcmpSendEcho2` + `IO_STATUS_BLOCK`.
                            let replies = unsafe {
                                IcmpParseReplies(reply_buf.as_mut_ptr().cast(), reply_size)
                            };
                            let rtt = if replies > 0 {
                                // SAFETY: `replies > 0` guarantees a valid `ICMP_ECHO_REPLY` header.
                                let reply = unsafe {
                                    std::ptr::read_unaligned(
                                        reply_buf.as_ptr().cast::<ICMP_ECHO_REPLY>(),
                                    )
                                };
                                (reply.Status == IP_SUCCESS).then_some(reply.RoundTripTime)
                            } else {
                                None
                            };
                            ping_outcome = Some(rtt);
                        } else {
                            // CRITICAL SAFETY INVARIANT:
                            // Cancel pending async I/O and wait unconditionally for `ping_event`
                            // before ever touching, reusing, or dropping `req_buf`/`reply_buf`
                            // or closing `handle.0`.
                            // SAFETY: `handle.0` and `ping_event.raw()` are valid owned handles;
                            // `ping_event` was not consumed by `WaitForMultipleObjects` and is
                            // guaranteed to signal when the canceled/completed IRP finishes.
                            unsafe {
                                let _ = CancelIoEx(handle.0, None);
                                let _ = WaitForSingleObject(ping_event.raw(), INFINITE);
                            }
                            if wait == WAIT_OBJECT_0 || stop_flag.load(Ordering::SeqCst) {
                                interrupted_by_stop = true;
                            } else if wait.0 == WAIT_OBJECT_0.0 + 1 {
                                interrupted_by_wake = true;
                            } else {
                                ping_outcome = Some(None);
                            }
                        }
                    } else {
                        if err == ERROR_INVALID_HANDLE {
                            invalidate_handle = true;
                        }
                        ping_outcome = Some(None);
                    }
                }

                if invalidate_handle {
                    icmp_handle = None;
                }
                if interrupted_by_stop {
                    break;
                }
                if interrupted_by_wake {
                    continue;
                }
                if let Some(rtt) = ping_outcome {
                    if rtt.is_some() {
                        dns_cache.record_success();
                    } else {
                        dns_cache.record_failure();
                    }
                    publish_ping_result(&config, &result, &host, generation, rtt);
                }
            } else {
                publish_ping_result(&config, &result, &host, generation, None);
            }
        } else {
            dns_cache.record_failure();
            publish_ping_result(&config, &result, &host, generation, None);
        }

        let elapsed_ms = ping_started.elapsed().as_millis() as u64;
        let remaining_ms = interval_ms.saturating_sub(elapsed_ms);
        if remaining_ms > 0 {
            let wait_ms = remaining_ms.min(u64::from(u32::MAX - 1)) as u32;
            // SAFETY: both handles in `park_handles` are owned event handles alive for the call.
            let wait = unsafe { WaitForMultipleObjects(&park_handles, false, wait_ms) };
            if wait == WAIT_OBJECT_0 || stop_flag.load(Ordering::SeqCst) {
                break;
            }
        }
    }
}

struct WanLookupState {
    cached: Option<String>,
    next_attempt: Option<Instant>,
    backoff_secs: u64,
}

impl WanLookupState {
    fn new() -> Self {
        Self {
            cached: None,
            next_attempt: None,
            backoff_secs: WAN_BACKOFF_BASE_SECS,
        }
    }

    fn poll(&mut self, urls: &[&str], expect_v6: bool, now: Instant) -> Option<String> {
        if self.next_attempt.is_some_and(|t| now < t) {
            return self.cached.clone();
        }
        for &url in urls {
            if let Ok(bytes) = http_get_bytes(url, WAN_TIMEOUT_MS, WAN_MAX_BYTES)
                && let Ok(text) = std::str::from_utf8(&bytes)
            {
                let trimmed = text.trim();
                let valid = if expect_v6 {
                    trimmed.parse::<Ipv6Addr>().is_ok()
                } else {
                    trimmed.parse::<Ipv4Addr>().is_ok()
                };
                if valid {
                    self.cached = Some(trimmed.to_string());
                    self.backoff_secs = WAN_BACKOFF_BASE_SECS;
                    self.next_attempt = Some(now + WAN_SUCCESS_CADENCE);
                    return self.cached.clone();
                }
            }
        }
        // Exponential backoff 60 -> 120 -> 240 -> 480 -> 900 s.
        self.next_attempt = Some(now + Duration::from_secs(self.backoff_secs));
        self.backoff_secs = (self.backoff_secs * 2).min(WAN_BACKOFF_MAX_SECS);
        self.cached.clone()
    }
}

/// Stateful network telemetry monitor (counters, adapter/DNS/VPN, opt-in ping, WAN IP cache).
pub struct NetworkMonitor {
    last_counters: BTreeMap<String, [u64; 2]>,
    last_tick: Option<Instant>,
    wan_v4: WanLookupState,
    wan_v6: WanLookupState,
}

impl NetworkMonitor {
    pub fn new() -> Self {
        Self {
            last_counters: BTreeMap::new(),
            last_tick: None,
            wan_v4: WanLookupState::new(),
            wan_v6: WanLookupState::new(),
        }
    }

    pub fn poll(
        &mut self,
        fetch_wan: bool,
        cached_ping_ms: Option<u32>,
    ) -> (NetworkSnapshot, BTreeMap<String, [u64; 2]>) {
        let now = Instant::now();
        let dt = self
            .last_tick
            .map(|prev| now.saturating_duration_since(prev).as_secs_f64().max(0.25))
            .unwrap_or(1.0);
        self.last_tick = Some(now);

        let counters = read_physical_nic_counters();
        let mut down_bps = 0.0;
        let mut up_bps = 0.0;
        let mut total_rx = 0u64;
        let mut total_tx = 0u64;

        for (id, &[rx, tx]) in &counters {
            total_rx = total_rx.saturating_add(rx);
            total_tx = total_tx.saturating_add(tx);
            if let Some(&[prx, ptx]) = self.last_counters.get(id) {
                down_bps += rx.saturating_sub(prx) as f64 / dt;
                up_bps += tx.saturating_sub(ptx) as f64 / dt;
            }
        }
        self.last_counters = counters.clone();

        let adapter = read_adapter_summary();

        let wan = if fetch_wan {
            WanIpInfo {
                ipv4: self.wan_v4.poll(WAN_V4_URLS, false, now),
                ipv6: self.wan_v6.poll(WAN_V6_URLS, true, now),
            }
        } else {
            WanIpInfo {
                ipv4: self.wan_v4.cached.clone(),
                ipv6: self.wan_v6.cached.clone(),
            }
        };

        let snap = NetworkSnapshot {
            adapter_alias: adapter.adapter_alias,
            lan_ipv4: adapter.lan_ipv4,
            lan_ipv6: adapter.lan_ipv6,
            wan,
            vpn_label: adapter.vpn_label,
            dns: adapter.dns,
            ping_ms: cached_ping_ms,
            down_rate_bps: down_bps,
            up_rate_bps: up_bps,
            raw_rx_bytes: total_rx,
            raw_tx_bytes: total_tx,
        };
        (snap, counters)
    }
}

impl Default for NetworkMonitor {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ping_worker_parked_startup_and_instant_shutdown() {
        // 1. Disabled while Network card is visible -> parks at 0 wakeups/sec and stops cleanly.
        let vis_all = Arc::new(AtomicU32::new(CardVisibilityMask::ALL_ACTIVE));
        let mut disabled_worker = PingWorker::start(false, "1.1.1.1".to_string(), 1000, vis_all);
        thread::sleep(Duration::from_millis(25));
        assert_eq!(disabled_worker.latest_rtt_for("1.1.1.1"), None);
        let t0 = Instant::now();
        disabled_worker.stop();
        assert!(
            t0.elapsed() < Duration::from_millis(500),
            "disabled PingWorker::stop() took {:?}",
            t0.elapsed()
        );
        // Repeated stop / shutdown is an instant no-op.
        disabled_worker.stop();
        disabled_worker.shutdown();

        // 2. Enabled while Network card is hidden (`show_network() == false`) -> parks cleanly.
        let vis_hidden = Arc::new(AtomicU32::new(0));
        let mut hidden_worker = PingWorker::start(true, "1.1.1.1".to_string(), 1000, vis_hidden);
        thread::sleep(Duration::from_millis(25));
        assert_eq!(hidden_worker.latest_rtt_for("1.1.1.1"), None);
        let t1 = Instant::now();
        hidden_worker.stop();
        assert!(
            t1.elapsed() < Duration::from_millis(500),
            "hidden PingWorker::stop() took {:?}",
            t1.elapsed()
        );

        // 3. Enabled with blank host -> parks cleanly and shuts down immediately.
        let vis_empty = Arc::new(AtomicU32::new(CardVisibilityMask::ALL_ACTIVE));
        let mut blank_worker = PingWorker::start(true, "   ".to_string(), 1000, vis_empty);
        thread::sleep(Duration::from_millis(25));
        let t2 = Instant::now();
        blank_worker.stop();
        assert!(
            t2.elapsed() < Duration::from_millis(500),
            "blank-host PingWorker::stop() took {:?}",
            t2.elapsed()
        );
    }

    #[test]
    fn ping_worker_host_change_and_disable_invalidate_stale_rtt() {
        // Keep `show_network == false` so the background thread remains parked and deterministic.
        let vis_hidden = Arc::new(AtomicU32::new(0));
        let mut worker = PingWorker::start(true, "One.One.One.One".to_string(), 1000, vis_hidden);

        let initial_gen = worker.config.lock().unwrap().generation;
        publish_ping_result(
            &worker.config,
            &worker.result,
            "one.one.one.one",
            initial_gen,
            Some(14),
        );
        assert_eq!(worker.latest_rtt_for("one.one.one.one"), Some(14));
        assert_eq!(worker.latest_rtt_for("ONE.ONE.ONE.ONE"), Some(14));
        assert_eq!(worker.latest_rtt_for("8.8.8.8"), None);

        // Case-only update preserves cached RTT without invalidating generation.
        worker.update_config(true, "one.one.one.one".to_string(), 1000);
        assert_eq!(worker.latest_rtt_for("one.one.one.one"), Some(14));
        assert_eq!(worker.config.lock().unwrap().generation, initial_gen);

        // Switching host immediately invalidates stale RTT and bumps generation.
        worker.update_config(true, "8.8.8.8".to_string(), 1000);
        let next_gen = worker.config.lock().unwrap().generation;
        assert!(next_gen > initial_gen);
        assert_eq!(worker.latest_rtt_for("8.8.8.8"), None);
        assert_eq!(worker.latest_rtt_for("one.one.one.one"), None);

        // Stale in-flight reply from the old generation / host is rejected.
        publish_ping_result(
            &worker.config,
            &worker.result,
            "one.one.one.one",
            initial_gen,
            Some(12),
        );
        assert_eq!(worker.latest_rtt_for("8.8.8.8"), None);
        assert_eq!(worker.latest_rtt_for("one.one.one.one"), None);

        // Publishing for the active generation + host succeeds.
        publish_ping_result(&worker.config, &worker.result, "8.8.8.8", next_gen, Some(22));
        assert_eq!(worker.latest_rtt_for("8.8.8.8"), Some(22));

        // Disabling ping immediately clears RTT and bumps generation.
        worker.update_config(false, "8.8.8.8".to_string(), 1000);
        let disabled_gen = worker.config.lock().unwrap().generation;
        assert!(disabled_gen > next_gen);
        assert_eq!(worker.latest_rtt_for("8.8.8.8"), None);

        // Replies arriving while disabled are discarded.
        publish_ping_result(&worker.config, &worker.result, "8.8.8.8", next_gen, Some(21));
        publish_ping_result(
            &worker.config,
            &worker.result,
            "8.8.8.8",
            disabled_gen,
            Some(21),
        );
        assert_eq!(worker.latest_rtt_for("8.8.8.8"), None);

        worker.stop();
    }

    #[test]
    fn ping_dns_cache_ipv4_fast_path_and_ttl_invalidation() {
        let mut cache = PingDnsCache::default();
        let base = Instant::now();
        let mut calls = 0u32;

        // IPv4 literals bypass DNS resolver completely.
        let v4 = cache.resolve_with(" 1.1.1.1 ", base, |_| {
            calls += 1;
            None
        });
        assert_eq!(v4, Some(Ipv4Addr::new(1, 1, 1, 1)));
        assert_eq!(calls, 0);

        let v4_b = cache.resolve_with("8.8.8.8", base, |_| {
            calls += 1;
            None
        });
        assert_eq!(v4_b, Some(Ipv4Addr::new(8, 8, 8, 8)));
        assert_eq!(calls, 0);

        // Empty / whitespace hosts return None without invoking DNS.
        assert_eq!(
            cache.resolve_with("   ", base, |_| {
                calls += 1;
                Some(Ipv4Addr::LOCALHOST)
            }),
            None
        );
        assert_eq!(calls, 0);

        // First hostname lookup populates cache.
        let ip1 = cache.resolve_with("One.One.One.One", base, |_| {
            calls += 1;
            Some(Ipv4Addr::new(1, 1, 1, 1))
        });
        assert_eq!(ip1, Some(Ipv4Addr::new(1, 1, 1, 1)));
        assert_eq!(calls, 1);

        // Within 5-minute TTL (and different casing), hits cache with zero DNS calls.
        let ip2 = cache.resolve_with("one.one.one.one", base + Duration::from_secs(120), |_| {
            calls += 1;
            Some(Ipv4Addr::new(1, 0, 0, 1))
        });
        assert_eq!(ip2, Some(Ipv4Addr::new(1, 1, 1, 1)));
        assert_eq!(calls, 1);

        // After 5-minute TTL expires, re-resolves hostname.
        let t_ttl = base + PING_DNS_TTL;
        let ip3 = cache.resolve_with("one.one.one.one", t_ttl, |_| {
            calls += 1;
            Some(Ipv4Addr::new(1, 0, 0, 1))
        });
        assert_eq!(ip3, Some(Ipv4Addr::new(1, 0, 0, 1)));
        assert_eq!(calls, 2);

        // Consecutive ICMP failures within 30 s cooldown stay on cached IP (no per-second DNS).
        cache.record_failure();
        cache.record_failure();
        let ip_cool = cache.resolve_with(
            "one.one.one.one",
            t_ttl + Duration::from_secs(10),
            |_| {
                calls += 1;
                Some(Ipv4Addr::new(1, 1, 1, 1))
            },
        );
        assert_eq!(ip_cool, Some(Ipv4Addr::new(1, 0, 0, 1)));
        assert_eq!(calls, 2);

        // Once 30 s cooldown passes after consecutive failures, re-resolves hostname.
        let t_fail_re = t_ttl + PING_DNS_FAIL_COOLDOWN;
        let ip_re = cache.resolve_with("one.one.one.one", t_fail_re, |_| {
            calls += 1;
            Some(Ipv4Addr::new(1, 1, 1, 1))
        });
        assert_eq!(ip_re, Some(Ipv4Addr::new(1, 1, 1, 1)));
        assert_eq!(calls, 3);

        // Success clears consecutive failure streak so 30 s later does not trigger premature DNS.
        cache.record_failure();
        cache.record_success();
        let ip_ok = cache.resolve_with(
            "one.one.one.one",
            t_fail_re + PING_DNS_FAIL_COOLDOWN + Duration::from_secs(5),
            |_| {
                calls += 1;
                Some(Ipv4Addr::new(9, 9, 9, 9))
            },
        );
        assert_eq!(ip_ok, Some(Ipv4Addr::new(1, 1, 1, 1)));
        assert_eq!(calls, 3);

        // Host change invalidates cache immediately even 1 s later.
        let t_switch = t_fail_re + Duration::from_secs(36);
        let ip_new = cache.resolve_with("dns.google", t_switch, |_| {
            calls += 1;
            Some(Ipv4Addr::new(8, 8, 8, 8))
        });
        assert_eq!(ip_new, Some(Ipv4Addr::new(8, 8, 8, 8)));
        assert_eq!(calls, 4);

        // Failed DNS lookup enforces 30 s cooldown on same host, but retries immediately on switch.
        let t_bad = t_switch + Duration::from_secs(1);
        assert_eq!(
            cache.resolve_with("bad.invalid", t_bad, |_| {
                calls += 1;
                None
            }),
            None
        );
        assert_eq!(calls, 5);
        assert_eq!(
            cache.resolve_with("bad.invalid", t_bad + Duration::from_secs(5), |_| {
                calls += 1;
                Some(Ipv4Addr::new(9, 9, 9, 9))
            }),
            None
        );
        assert_eq!(calls, 5);
        assert_eq!(
            cache.resolve_with("bad.invalid", t_bad + PING_DNS_FAIL_COOLDOWN, |_| {
                calls += 1;
                Some(Ipv4Addr::new(9, 9, 9, 9))
            }),
            Some(Ipv4Addr::new(9, 9, 9, 9))
        );
        assert_eq!(calls, 6);
    }

    #[test]
    fn icmp_echo2_reply_buffer_sizing_accounts_for_64bit_overhead() {
        let req_len = ICMP_ECHO_PAYLOAD.len();
        let min_bytes = icmp_echo2_reply_buf_len(req_len);
        let expected_min = std::mem::size_of::<ICMP_ECHO_REPLY>()
            + req_len
            + 8
            + std::mem::size_of::<IO_STATUS_BLOCK>();
        assert_eq!(min_bytes, expected_min);

        let aligned_words = min_bytes.div_ceil(std::mem::size_of::<u64>());
        let aligned_bytes = aligned_words * std::mem::size_of::<u64>();
        assert!(aligned_bytes >= expected_min);
        assert_eq!(aligned_bytes % std::mem::size_of::<u64>(), 0);

        #[cfg(target_pointer_width = "64")]
        {
            assert_eq!(std::mem::size_of::<IO_STATUS_BLOCK>(), 16);
            assert!(std::mem::size_of::<ICMP_ECHO_REPLY>() >= 40);
            assert!(aligned_bytes >= 40 + req_len + 8 + 16);
        }

        assert!(icmp_echo2_reply_buf_len(32) > icmp_echo2_reply_buf_len(8));
        assert!(icmp_echo2_reply_buf_len(8) > icmp_echo2_reply_buf_len(0));
    }

    #[test]
    fn mib_if_flags_accept_hardware_non_filter_nic() {
        // HardwareInterface = 1, FilterInterface = 0 (with or without upper status bits like ConnectorPresent).
        let mut row = MIB_IF_ROW2::default();
        row.InterfaceAndOperStatusFlags._bitfield = MIB_IF_FLAG_HARDWARE_INTERFACE;
        assert!(is_hardware_non_filter_flags(
            row.InterfaceAndOperStatusFlags._bitfield
        ));

        // ConnectorPresent (bit 2) and EndPointInterface (bit 7) set alongside HardwareInterface.
        assert!(is_hardware_non_filter_flags(0x01 | 0x04));
        assert!(is_hardware_non_filter_flags(0x01 | 0x04 | 0x80));
        assert!(is_hardware_non_filter_flags(0xFD));
    }

    #[test]
    fn mib_if_flags_reject_ndis_lwf_filter_interface() {
        // NDIS LWF: HardwareInterface = 0, FilterInterface = 1 (with or without upper bits).
        let mut row = MIB_IF_ROW2::default();
        row.InterfaceAndOperStatusFlags._bitfield = MIB_IF_FLAG_FILTER_INTERFACE;
        assert!(!is_hardware_non_filter_flags(
            row.InterfaceAndOperStatusFlags._bitfield
        ));

        assert!(!is_hardware_non_filter_flags(0x02 | 0x04));
        assert!(!is_hardware_non_filter_flags(0xFE));
    }

    #[test]
    fn mib_if_flags_reject_zero_and_dual_bit_anomalies() {
        // Zero-bit / software-only interfaces (HardwareInterface = 0, FilterInterface = 0).
        assert!(!is_hardware_non_filter_flags(0x00));
        assert!(!is_hardware_non_filter_flags(0x04));
        assert!(!is_hardware_non_filter_flags(0xFC));

        // Dual-bit anomaly (both HardwareInterface = 1 and FilterInterface = 1).
        assert!(!is_hardware_non_filter_flags(0x03));
        assert!(!is_hardware_non_filter_flags(0x07));
        assert!(!is_hardware_non_filter_flags(0xFF));
    }
}
