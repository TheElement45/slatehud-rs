//! Native Windows network monitor: `GetIfTable2`, `GetAdaptersAddresses`, HKLM DNS mode,
//! opt-in ICMP ping (`IcmpCreateFile`/`IcmpSendEcho`), and HTTPS WAN IPv4/IPv6 lookups
//! with 900 s cadence and exponential backoff (`60 -> 900 s`).

use std::collections::BTreeMap;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, ToSocketAddrs};
use std::time::{Duration, Instant};

use slate_core::{
    Config, DnsInfo, DnsMode, NetworkSnapshot, WanIpInfo, classify_dns_server, detect_vpn_label,
    is_virtual_or_tunnel_nic,
};
use windows::Win32::Foundation::{ERROR_BUFFER_OVERFLOW, HANDLE, WIN32_ERROR};
use windows::Win32::NetworkManagement::IpHelper::{
    FreeMibTable, GAA_FLAG_INCLUDE_GATEWAYS, GAA_FLAG_SKIP_ANYCAST, GAA_FLAG_SKIP_MULTICAST,
    GetAdaptersAddresses, GetIfTable2, ICMP_ECHO_REPLY, IP_ADAPTER_ADDRESSES_LH, IcmpCloseHandle,
    IcmpCreateFile, IcmpSendEcho, MIB_IF_ROW2, MIB_IF_TABLE2,
};
use windows::Win32::NetworkManagement::Ndis::IfOperStatusUp;
use windows::Win32::Networking::WinSock::{AF_INET, AF_INET6, AF_UNSPEC, SOCKADDR_IN, SOCKADDR_IN6};
use windows::Win32::System::Registry::{
    HKEY, HKEY_LOCAL_MACHINE, KEY_READ, REG_VALUE_TYPE, RegCloseKey, RegOpenKeyExW,
    RegQueryValueExW,
};
use windows::core::{GUID, HSTRING, w};

use crate::http::http_get_bytes;
use crate::{pwstr_to_string, utf16_nul_to_string};

const IF_TYPE_PPP: u32 = 23;
const IF_TYPE_SOFTWARE_LOOPBACK: u32 = 24;
const IF_TYPE_TUNNEL: u32 = 131;
const IF_TYPE_UNKNOWN: u32 = 0;

const WAN_SUCCESS_CADENCE: Duration = Duration::from_secs(900);
const WAN_BACKOFF_BASE_SECS: u64 = 60;
const WAN_BACKOFF_MAX_SECS: u64 = 900;
const WAN_TIMEOUT_MS: i32 = 4000;
const WAN_MAX_BYTES: usize = 4096;
const ICMP_TIMEOUT_MS: u32 = 2000;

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

impl Drop for OwnedIcmpHandle {
    fn drop(&mut self) {
        if !self.0.is_invalid() && !self.0.0.is_null() {
            // SAFETY: `self.0` was returned by `IcmpCreateFile`.
            let _ = unsafe { IcmpCloseHandle(self.0) };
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
pub fn icmp_ping_ipv4(host: &str) -> Option<u32> {
    let target_v4 = resolve_ipv4(host)?;
    // `IcmpSendEcho` expects destination address in network byte order as `u32`.
    let dest_addr = u32::from_ne_bytes(target_v4.octets());

    // SAFETY: handle immediately owned by `OwnedIcmpHandle`.
    let raw = unsafe { IcmpCreateFile() }.ok()?;
    let handle = OwnedIcmpHandle(raw);

    let payload = b"slatehud";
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
    if reply.Status == 0 {
        Some(reply.RoundTripTime)
    } else {
        None
    }
}

fn resolve_ipv4(host: &str) -> Option<Ipv4Addr> {
    let trimmed = host.trim();
    if let Ok(v4) = trimmed.parse::<Ipv4Addr>() {
        return Some(v4);
    }
    (trimmed, 0u16)
        .to_socket_addrs()
        .ok()?
        .find_map(|addr| match addr.ip() {
            IpAddr::V4(v4) => Some(v4),
            IpAddr::V6(_) => None,
        })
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

    pub fn poll(&mut self, cfg: &Config, fetch_wan: bool) -> (NetworkSnapshot, BTreeMap<String, [u64; 2]>) {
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
        let ping_ms = if cfg.net_ping_enabled {
            icmp_ping_ipv4(cfg.effective_ping_host())
        } else {
            None
        };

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
            ping_ms,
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
