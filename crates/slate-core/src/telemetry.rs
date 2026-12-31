//! Pure telemetry types, sensor parsers (LHM JSON, HWiNFO SM2, Afterburner MAHM),
//! loopback validation (including IPv6 `[::1]`), DNS/VPN classification, and battery helpers.

use std::collections::HashMap;

use serde_json::Value;

use crate::config::SensorProvider;

/// Origin of a sensor metric.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SensorSource {
    Nvml,
    HwInfo,
    Afterburner,
    Lhm,
}

impl SensorSource {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Nvml => "NVML",
            Self::HwInfo => "HWiNFO",
            Self::Afterburner => "Afterburner",
            Self::Lhm => "LHM",
        }
    }
}

/// CPU metrics snapshot.
#[derive(Debug, Clone, Default)]
pub struct CpuSnapshot {
    pub usage_pct: f64,
    pub temp_c: Option<f64>,
    pub temp_name: Option<String>,
    pub temp_source: Option<SensorSource>,
    pub power_w: Option<f64>,
    pub power_name: Option<String>,
    pub power_source: Option<SensorSource>,
}

/// GPU metrics snapshot.
#[derive(Debug, Clone, Default)]
pub struct GpuSnapshot {
    pub usage_pct: f64,
    pub vram_used_mib: Option<u64>,
    pub vram_total_mib: Option<u64>,
    pub temp_c: Option<f64>,
    pub power_w: Option<f64>,
    pub fan_value: Option<u32>,
    pub fan_unit: &'static str,
    pub source: Option<SensorSource>,
    pub paused_on_battery: bool,
}

/// Physical RAM snapshot.
#[derive(Debug, Clone, Default)]
pub struct RamSnapshot {
    pub used_bytes: u64,
    pub total_bytes: u64,
    pub pct: f64,
}

/// Windows pagefile snapshot.
#[derive(Debug, Clone, Default)]
pub struct PagefileSnapshot {
    pub used_bytes: u64,
    pub total_bytes: u64,
    pub pct: f64,
}

/// Per-drive storage + throughput snapshot.
#[derive(Debug, Clone, Default)]
pub struct DiskDriveSnapshot {
    pub letter: String,
    pub free_bytes: u64,
    pub total_bytes: u64,
    pub read_bytes_raw: u64,
    pub write_bytes_raw: u64,
    pub read_rate_bps: f64,
    pub write_rate_bps: f64,
}

/// Combined disk I/O snapshot.
#[derive(Debug, Clone, Default)]
pub struct DiskIoSnapshot {
    pub drives: Vec<DiskDriveSnapshot>,
    pub total_read_rate_bps: f64,
    pub total_write_rate_bps: f64,
}

/// Windows power overlay / scheme mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PowerMode {
    Efficiency,
    #[default]
    Balanced,
    Performance,
}

impl PowerMode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Efficiency => "Efficiency",
            Self::Balanced => "Balanced",
            Self::Performance => "Performance",
        }
    }
}

/// Battery health & charge status snapshot.
#[derive(Debug, Clone, Default)]
pub struct BatterySnapshot {
    pub has_battery: bool,
    pub percent: Option<u8>,
    pub on_ac: bool,
    pub charging: bool,
    pub remaining_secs: Option<u32>,
    pub design_mwh: Option<u32>,
    pub full_charge_mwh: Option<u32>,
    pub health_pct: Option<u8>,
    pub wear_pct: Option<u8>,
    pub rate_mw: Option<i32>,
    pub power_mode: PowerMode,
}

/// Interface DNS configuration mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DnsMode {
    #[default]
    Dhcp,
    Static,
}

impl DnsMode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Dhcp => "dhcp",
            Self::Static => "static",
        }
    }
}

/// DNS summary for the primary interface.
#[derive(Debug, Clone, Default)]
pub struct DnsInfo {
    pub friendly_label: String,
    pub mode: DnsMode,
    pub servers: Vec<String>,
}

/// Public WAN IP lookup state.
#[derive(Debug, Clone, Default)]
pub struct WanIpInfo {
    pub ipv4: Option<String>,
    pub ipv6: Option<String>,
}

/// Network telemetry snapshot.
#[derive(Debug, Clone, Default)]
pub struct NetworkSnapshot {
    pub adapter_alias: String,
    pub lan_ipv4: Option<String>,
    pub lan_ipv6: Option<String>,
    pub wan: WanIpInfo,
    pub vpn_label: Option<String>,
    pub dns: DnsInfo,
    pub ping_ms: Option<u32>,
    pub down_rate_bps: f64,
    pub up_rate_bps: f64,
    pub raw_rx_bytes: u64,
    pub raw_tx_bytes: u64,
}

/// Combined structured telemetry dump snapshot.
#[derive(Debug, Clone, Default)]
pub struct TelemetrySample {
    pub cpu: CpuSnapshot,
    pub gpu: Option<GpuSnapshot>,
    pub ram: RamSnapshot,
    pub pagefile: Option<PagefileSnapshot>,
    pub disks: DiskIoSnapshot,
    pub network: NetworkSnapshot,
    pub battery: BatterySnapshot,
}

/// Normalized sensor entry parsed from LHM HTTP JSON.
#[derive(Debug, Clone)]
pub struct ExternalSensorSample {
    pub hardware_type: String,
    pub sensor_type: String,
    pub name: String,
    pub value: f64,
    pub unit: String,
}

/// Parsed CPU/GPU readings from an external sensor backend.
#[derive(Debug, Clone, Default)]
pub struct ExternalTelemetry {
    pub reachable: bool,
    pub cpu_temp_c: Option<f64>,
    pub cpu_temp_name: Option<String>,
    pub cpu_temp_source: Option<SensorSource>,
    pub cpu_power_w: Option<f64>,
    pub cpu_power_name: Option<String>,
    pub cpu_power_source: Option<SensorSource>,
    pub gpu: Option<GpuSnapshot>,
}

/// Diagnostic details emitted by shared-memory buffer parsers (`HWiS` / `MAHM`).
#[derive(Debug, Clone, Default)]
pub struct ShmParseDiag {
    pub signature: u32,
    pub version: u32,
    pub entry_count: usize,
    pub entry_size: usize,
    pub timestamp: i64,
    pub age_secs: Option<i64>,
    pub rejection_reason: Option<String>,
    pub cpu_candidates: Vec<String>,
}

/// Validates a LibreHardwareMonitor HTTP endpoint strictly for loopback access.
/// Accepts `http://127.0.0.1:<port>/...`, `http://localhost:<port>/...`, and
/// `http://[::1]:<port>/...` (fixing the legacy IPv6 loopback rejection bug).
pub fn is_loopback_endpoint(url: &str) -> bool {
    let trimmed = url.trim();
    let Some(rest) = trimmed
        .strip_prefix("http://")
        .or_else(|| trimmed.strip_prefix("HTTP://"))
    else {
        return false;
    };
    // Reject embedded credentials (userinfo@host).
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    if authority.is_empty() || authority.contains('@') {
        return false;
    }

    let (host, port_str) = if let Some(after_bracket) = authority.strip_prefix('[') {
        let Some((ipv6, tail)) = after_bracket.split_once(']') else {
            return false;
        };
        if ipv6 != "::1" {
            return false;
        }
        let port_part = if tail.is_empty() {
            "80"
        } else if let Some(p) = tail.strip_prefix(':') {
            if p.is_empty() {
                return false;
            }
            p
        } else {
            return false;
        };
        (ipv6, port_part)
    } else if let Some((h, p)) = authority.rsplit_once(':') {
        (h, p)
    } else {
        (authority, "80")
    };

    let host_ok = host.eq_ignore_ascii_case("localhost") || host == "127.0.0.1" || host == "::1";
    if !host_ok {
        return false;
    }

    !port_str.is_empty()
        && port_str.bytes().all(|b| b.is_ascii_digit())
        && matches!(port_str.parse::<u16>(), Ok(p) if p >= 1)
}

/// Masks middle/trailing octets of an IPv4 address for privacy on the desktop.
pub fn mask_ipv4(ip: &str) -> String {
    let parts: Vec<&str> = ip.trim().split('.').collect();
    if parts.len() == 4
        && parts
            .iter()
            .all(|p| !p.is_empty() && p.parse::<u8>().is_ok())
    {
        format!("{}.{}.*.*", parts[0], parts[1])
    } else {
        ip.trim().to_string()
    }
}

/// Masks the first three octets of an IPv4 address matching legacy Rainmeter style:
/// `203.0.113.42` -> `•••.•••.•••.42`.
pub fn mask_ipv4_tail(ip: &str) -> String {
    let trimmed = ip.trim();
    let parts: Vec<&str> = trimmed.split('.').collect();
    if parts.len() == 4
        && parts
            .iter()
            .all(|p| !p.is_empty() && p.parse::<u8>().is_ok())
    {
        format!("\u{2022}\u{2022}\u{2022}.\u{2022}\u{2022}\u{2022}.\u{2022}\u{2022}\u{2022}.{}", parts[3])
    } else {
        trimmed.to_string()
    }
}

/// Classifies well-known public DNS server IPs into friendly labels.
pub fn classify_dns_server(ip: &str) -> String {
    let trimmed = ip.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let s = trimmed.split('%').next().unwrap_or(trimmed);
    let lower = s.to_ascii_lowercase();
    match lower.as_str() {
        "1.1.1.1"
        | "1.0.0.1"
        | "1.1.1.2"
        | "1.0.0.2"
        | "1.1.1.3"
        | "1.0.0.3"
        | "2606:4700:4700::1111"
        | "2606:4700:4700::1001" => "Cloudflare".to_string(),
        "8.8.8.8" | "8.8.4.4" | "2001:4860:4860::8888" | "2001:4860:4860::8844" => {
            "Google".to_string()
        }
        "9.9.9.9"
        | "149.112.112.112"
        | "9.9.9.11"
        | "2620:fe::fe"
        | "2620:fe::9" => "Quad9".to_string(),
        "94.140.14.14" | "94.140.15.15" | "94.140.14.15" | "94.140.15.16" => {
            "AdGuard".to_string()
        }
        "208.67.222.222" | "208.67.220.220" | "208.67.222.123" | "208.67.220.123" => {
            "OpenDNS".to_string()
        }
        "76.76.2.0" | "76.76.10.0" | "76.76.2.1" | "76.76.2.2" => "Control D".to_string(),
        "127.0.0.1" | "::1" => "Local DNS".to_string(),
        _ if lower.starts_with("45.90.28.") || lower.starts_with("45.90.30.") => {
            "NextDNS".to_string()
        }
        _ => s.to_string(),
    }
}

/// Detects VPN product label from interface name, description, and type.
pub fn detect_vpn_label(name: &str, description: &str, is_tunnel_or_ppp: bool) -> Option<&'static str> {
    let combined = format!("{} {}", name, description).to_ascii_lowercase();
    if combined.contains("tailscale") {
        Some("Tailscale")
    } else if combined.contains("wireguard") {
        Some("WireGuard")
    } else if combined.contains("warp") {
        Some("WARP")
    } else if combined.contains("mullvad") {
        Some("Mullvad")
    } else if combined.contains("nordlynx") || combined.contains("nordvpn") {
        Some("NordVPN")
    } else if combined.contains("proton") {
        Some("ProtonVPN")
    } else if combined.contains("openvpn") {
        Some("OpenVPN")
    } else if combined.contains("zerotier") {
        Some("ZeroTier")
    } else if combined.contains("expressvpn") {
        Some("ExpressVPN")
    } else if combined.contains("surfshark") {
        Some("Surfshark")
    } else if combined.contains("windscribe") {
        Some("Windscribe")
    } else if combined.contains("anyconnect") {
        Some("AnyConnect")
    } else if combined.contains("globalprotect") {
        Some("GlobalProtect")
    } else if combined.contains("fortinet") || combined.contains("forticlient") {
        Some("FortiVPN")
    } else if combined.contains("wintun")
        || combined.contains("tap-windows")
        || combined.contains("vpn")
        || is_tunnel_or_ppp
    {
        Some("VPN")
    } else {
        None
    }
}

const VIRTUAL_NIC_MARKERS: &[&str] = &[
    "hyper-v",
    "vethernet",
    "virtualbox",
    "vmware",
    "wi-fi direct",
    "npcap",
    "wintun",
    "wireguard",
    "tailscale",
    "zerotier",
    "hamachi",
    "teredo",
    "6to4",
    "isatap",
    "wan miniport",
    "qos packet scheduler",
    "loopback",
    "microsoft kernel debug",
    "tap-windows",
    "tap-win",
];

/// Returns true for virtual, loopback, or tunnel NICs excluded from physical byte totals.
pub fn is_virtual_or_tunnel_nic(
    name: &str,
    description: &str,
    is_loopback_tunnel_or_unknown: bool,
) -> bool {
    if is_loopback_tunnel_or_unknown {
        return true;
    }
    if detect_vpn_label(name, description, false).is_some() {
        return true;
    }
    let combined = format!("{} {}", name, description).to_ascii_lowercase();
    VIRTUAL_NIC_MARKERS.iter().any(|m| combined.contains(m))
}

/// Computes battery health % and wear % from design/full capacity in mWh.
pub fn compute_battery_health(
    design_mwh: u32,
    full_mwh: u32,
    capabilities: u32,
) -> (Option<u8>, Option<u8>) {
    const BATTERY_CAPACITY_RELATIVE: u32 = 0x4000_0000;
    if (capabilities & BATTERY_CAPACITY_RELATIVE) != 0 || design_mwh == 0 || full_mwh == 0 {
        return (None, None);
    }
    let health = ((f64::from(full_mwh) / f64::from(design_mwh)) * 100.0)
        .round()
        .clamp(0.0, 100.0) as u8;
    (Some(health), Some(100 - health))
}

/// Cycles power modes: `Efficiency -> Balanced -> Performance -> Efficiency`.
pub const fn next_power_mode(current: PowerMode) -> PowerMode {
    match current {
        PowerMode::Efficiency => PowerMode::Balanced,
        PowerMode::Balanced => PowerMode::Performance,
        PowerMode::Performance => PowerMode::Efficiency,
    }
}

/// Resolves external telemetry sources according to configured `SensorProvider`.
pub fn resolve_external_telemetry(
    provider: SensorProvider,
    hwinfo: ExternalTelemetry,
    afterburner: ExternalTelemetry,
    lhm: ExternalTelemetry,
    need_gpu: bool,
) -> ExternalTelemetry {
    match provider {
        SensorProvider::HwInfo => hwinfo,
        SensorProvider::Afterburner => afterburner,
        SensorProvider::Lhm => lhm,
        SensorProvider::Nvml => ExternalTelemetry::default(),
        SensorProvider::Auto => {
            let mut combined = ExternalTelemetry::default();
            merge_external(&mut combined, hwinfo, need_gpu);
            merge_external(&mut combined, afterburner, need_gpu);
            merge_external(&mut combined, lhm, need_gpu);
            combined
        }
    }
}

fn merge_external(dst: &mut ExternalTelemetry, src: ExternalTelemetry, need_gpu: bool) {
    if src.reachable {
        dst.reachable = true;
    }
    if dst.cpu_temp_c.is_none() && src.cpu_temp_c.is_some() {
        dst.cpu_temp_c = src.cpu_temp_c;
        dst.cpu_temp_name = src.cpu_temp_name;
        dst.cpu_temp_source = src.cpu_temp_source;
    }
    if dst.cpu_power_w.is_none() && src.cpu_power_w.is_some() {
        dst.cpu_power_w = src.cpu_power_w;
        dst.cpu_power_name = src.cpu_power_name;
        dst.cpu_power_source = src.cpu_power_source;
    }
    if need_gpu && dst.gpu.is_none() && src.gpu.is_some() {
        dst.gpu = src.gpu;
    }
}

// ------------------------------------------------------------------ Shared decoding & scoring helpers

fn read_cstr_latin(data: &[u8], offset: usize, max_len: usize) -> String {
    if offset >= data.len() || max_len == 0 {
        return String::new();
    }
    let slice = &data[offset..data.len().min(offset + max_len)];
    let end = slice.iter().position(|&b| b == 0).unwrap_or(slice.len());
    let raw = &slice[..end];
    if let Ok(utf8) = std::str::from_utf8(raw) {
        return utf8.trim().to_string();
    }
    // HWiNFO/Afterburner strings often carry single-byte degree sign 0xB0.
    let mut out = String::with_capacity(raw.len());
    for &b in raw {
        if b < 0x80 {
            out.push(b as char);
        } else if b == 0xB0 {
            out.push('°');
        } else {
            out.push(char::from(b));
        }
    }
    out.trim().to_string()
}

fn read_u32_le(data: &[u8], off: usize) -> Option<u32> {
    let bytes = data.get(off..off + 4)?;
    Some(u32::from_le_bytes(bytes.try_into().ok()?))
}

fn read_i32_le(data: &[u8], off: usize) -> Option<i32> {
    let bytes = data.get(off..off + 4)?;
    Some(i32::from_le_bytes(bytes.try_into().ok()?))
}

fn read_i64_le(data: &[u8], off: usize) -> Option<i64> {
    let bytes = data.get(off..off + 8)?;
    Some(i64::from_le_bytes(bytes.try_into().ok()?))
}

fn read_f32_le(data: &[u8], off: usize) -> Option<f32> {
    let bytes = data.get(off..off + 4)?;
    Some(f32::from_le_bytes(bytes.try_into().ok()?))
}

fn read_f64_le(data: &[u8], off: usize) -> Option<f64> {
    let bytes = data.get(off..off + 8)?;
    Some(f64::from_le_bytes(bytes.try_into().ok()?))
}

fn sanitize_sensor_name(name: &str) -> String {
    name.replace(['\r', '\n'], " ").replace('|', "/").trim().to_string()
}

fn is_temp_unit(unit: &str) -> bool {
    let u = unit.trim().to_ascii_lowercase();
    u == "c"
        || u == "°c"
        || u == "f"
        || u == "°f"
        || u.ends_with("°c")
        || u.ends_with("°f")
        || u.contains("cels")
        || u.contains("fahr")
}

fn is_memory_unit(unit: &str) -> bool {
    let u = unit.trim().to_ascii_lowercase();
    matches!(
        u.as_str(),
        "b" | "byte" | "bytes" | "kb" | "kib" | "kbyte" | "kbytes" | "mb" | "mib" | "mbyte" | "mbytes" | "gb" | "gib" | "gbyte" | "gbytes"
    )
}

fn is_power_unit(unit: &str) -> bool {
    let u = unit.trim().to_ascii_lowercase();
    matches!(u.as_str(), "w" | "mw" | "watt" | "watts")
}

fn normalize_temp_c(value: f64, unit: &str) -> f64 {
    let u = unit.trim().to_ascii_lowercase();
    if u == "f" || u.ends_with('f') || u.contains("fahr") {
        (value - 32.0) * 5.0 / 9.0
    } else {
        value
    }
}

fn normalize_memory_mib(value: f64, unit: &str, sensor_type: &str) -> f64 {
    let u = unit.trim().to_ascii_lowercase();
    if !u.is_empty() {
        if u.contains("gb") || u.contains("gib") || u.contains("gbyte") {
            return value * 1024.0;
        }
        if u.contains("mb") || u.contains("mib") || u.contains("mbyte") {
            return value;
        }
        if u.contains("kb") || u.contains("kib") || u.contains("kbyte") {
            return value / 1024.0;
        }
        if u == "b" || u.contains("byte") {
            return value / 1_048_576.0;
        }
    }
    if sensor_type.eq_ignore_ascii_case("Data") {
        value * 1024.0
    } else {
        value
    }
}

fn is_integrated_gpu_name(text: &str) -> bool {
    let lower = text.trim().to_ascii_lowercase();
    if lower.contains("arc")
        || lower.contains("rx ")
        || lower.contains("rtx")
        || lower.contains("gtx")
        || lower.contains("geforce")
        || lower.contains("quadro")
    {
        return false;
    }
    lower.contains("uhd graphics")
        || lower.contains("iris")
        || lower.contains("hd graphics")
        || lower.contains("radeon(tm) graphics")
        || lower.contains("radeon graphics")
        || lower.contains("vega graphics")
        || lower.contains("amd radeon graphics")
}

fn is_individual_core_label(lower: &str) -> bool {
    let mut rest = lower;
    while let Some(idx) = rest.find("core") {
        let after = rest[idx + 4..].trim_start();
        let after = after.strip_prefix('#').unwrap_or(after);
        if after.starts_with(|c: char| c.is_ascii_digit()) {
            return true;
        }
        rest = &rest[idx + 4..];
    }
    false
}

fn score_lhm_cpu_temp(name: &str) -> i32 {
    let lower = name.trim().to_ascii_lowercase();
    if lower.contains("distance to tjmax") {
        return -1;
    }
    if lower == "cpu package" {
        4
    } else if lower.contains("tctl/tdie") || lower.contains("tdie") {
        3
    } else if lower == "core max" || lower == "package" || lower.contains("core max") {
        2
    } else if lower == "core average" {
        1
    } else {
        0
    }
}

fn score_lhm_cpu_power(name: &str) -> i32 {
    let lower = name.trim().to_ascii_lowercase();
    if lower.contains("limit")
        || lower.contains("dram")
        || lower.contains("memory")
        || lower.contains("graphics")
        || lower.contains("igpu")
        || lower.contains("soc")
        || lower.contains("platform")
        || lower.contains("psys")
        || lower.contains("uncore")
        || lower.contains("system agent")
        || is_individual_core_label(&lower)
    {
        return -1;
    }
    if lower == "cpu package" || lower == "cpu package power" {
        5
    } else if lower == "package" || lower == "package power" || lower == "cpu ppt" || lower == "cpu power" {
        4
    } else if lower.contains("package") || lower.contains("ppt") {
        3
    } else if lower == "cpu cores" || lower == "cores (smu)" || lower == "cpu core" {
        2
    } else if lower.contains("cpu") {
        1
    } else {
        -1
    }
}

#[derive(Default)]
struct GpuCandidate {
    hw_type: String,
    is_integrated: bool,
    has_usage: bool,
    usage_score: i32,
    usage: f64,
    temp_score: i32,
    temp_c: Option<f64>,
    vram_used_score: i32,
    vram_used_mib: Option<u64>,
    vram_total_score: i32,
    vram_total_mib: Option<u64>,
    vram_free_mib: Option<u64>,
    power_score: i32,
    power_w: Option<f64>,
    fan_pct_score: i32,
    fan_pct: Option<u32>,
    fan_rpm_score: i32,
    fan_rpm: Option<u32>,
}

impl GpuCandidate {
    fn new(hw_type: String, is_integrated: bool) -> Self {
        Self {
            hw_type,
            is_integrated,
            usage_score: -1,
            temp_score: -1,
            vram_used_score: -1,
            vram_total_score: -1,
            power_score: -1,
            fan_pct_score: -1,
            fan_rpm_score: -1,
            ..Self::default()
        }
    }

    fn into_snapshot(mut self, source: SensorSource) -> GpuSnapshot {
        if self.vram_total_mib.is_none()
            && let (Some(u), Some(f)) = (self.vram_used_mib, self.vram_free_mib)
            && u + f > 0
        {
            self.vram_total_mib = Some(u + f);
        }
        let (fan_value, fan_unit) = if let Some(p) = self.fan_pct {
            (Some(p), "%")
        } else if let Some(r) = self.fan_rpm {
            (Some(r), "RPM")
        } else {
            (None, "%")
        };
        GpuSnapshot {
            usage_pct: self.usage,
            vram_used_mib: self.vram_used_mib,
            vram_total_mib: self.vram_total_mib,
            temp_c: self.temp_c,
            power_w: self.power_w,
            fan_value,
            fan_unit,
            source: Some(source),
            paused_on_battery: false,
        }
    }
}

fn pick_best_gpu(candidates: Vec<GpuCandidate>, source: SensorSource) -> Option<GpuSnapshot> {
    candidates
        .into_iter()
        .filter(|c| c.has_usage)
        .max_by_key(|c| {
            if c.is_integrated || c.hw_type.eq_ignore_ascii_case("GpuIntel") {
                1
            } else {
                2
            }
        })
        .map(|c| c.into_snapshot(source))
}

// ------------------------------------------------------------------ LHM HTTP JSON parser

fn infer_hw_from_id(id: &str) -> &'static str {
    let lower = id.to_ascii_lowercase();
    if lower.contains("/amdcpu") || lower.contains("/intelcpu") || lower.starts_with("/cpu") {
        "Cpu"
    } else if lower.contains("/gpu-amd") {
        "GpuAmd"
    } else if lower.contains("/gpu-intel") {
        "GpuIntel"
    } else if lower.contains("/gpu-nvidia") {
        "GpuNvidia"
    } else {
        ""
    }
}

fn infer_hw_from_node(hw_id: &str, sensor_id: &str, image_url: &str, text: &str, inherited: &str) -> String {
    let by_id = infer_hw_from_id(hw_id);
    if !by_id.is_empty() {
        return by_id.to_string();
    }
    let by_sid = infer_hw_from_id(sensor_id);
    if !by_sid.is_empty() {
        return by_sid.to_string();
    }
    if !image_url.is_empty() {
        let img = image_url.to_ascii_lowercase();
        if img.contains("cpu.png") {
            return "Cpu".to_string();
        }
        if img.contains("ati.png") || img.contains("amd.png") {
            return "GpuAmd".to_string();
        }
        if img.contains("nvidia.png") {
            return "GpuNvidia".to_string();
        }
        if img.contains("intel.png") {
            let t = text.to_ascii_lowercase();
            return if t.contains("graphics") || t.contains("arc") || t.contains("uhd") || t.contains("iris") || t.contains("gpu") {
                "GpuIntel".to_string()
            } else {
                "Cpu".to_string()
            };
        }
    }
    if inherited.is_empty() && !text.is_empty() {
        let t = text.to_ascii_lowercase();
        if t.contains("radeon") {
            return "GpuAmd".to_string();
        }
        if t.contains("geforce") || t.contains("rtx") || t.contains("gtx") || t.contains("quadro") {
            return "GpuNvidia".to_string();
        }
        if t.contains("intel arc") || t.contains("uhd graphics") || t.contains("iris") {
            return "GpuIntel".to_string();
        }
        if t.contains("ryzen") || t.contains("epyc") || t.contains("threadripper") || t.contains("core i") || t.contains("core ultra") || t.contains("xeon") {
            return "Cpu".to_string();
        }
    }
    inherited.to_string()
}

fn infer_sensor_category(node_type: &str, text: &str, sensor_id: &str, inherited: &str) -> String {
    let sid = sensor_id.to_ascii_lowercase();
    if sid.contains("/temperature/") {
        return "Temperature".to_string();
    }
    if sid.contains("/load/") {
        return "Load".to_string();
    }
    if sid.contains("/smalldata/") {
        return "SmallData".to_string();
    }
    if sid.contains("/data/") {
        return "Data".to_string();
    }
    if sid.contains("/power/") {
        return "Power".to_string();
    }
    if sid.contains("/control/") {
        return "Control".to_string();
    }
    if sid.contains("/fan/") {
        return "Fan".to_string();
    }
    let cand = if !node_type.trim().is_empty() {
        node_type.trim()
    } else {
        text.trim()
    };
    match cand.to_ascii_lowercase().as_str() {
        "temperatures" | "temperature" => "Temperature".to_string(),
        "loads" | "load" => "Load".to_string(),
        "smalldata" => "SmallData".to_string(),
        "data" => "Data".to_string(),
        "powers" | "power" => "Power".to_string(),
        "controls" | "control" => "Control".to_string(),
        "fans" | "fan" => "Fan".to_string(),
        "clocks" | "clock" | "voltages" | "voltage" | "factors" | "factor" | "levels" | "level"
        | "throughputs" | "throughput" => "Other".to_string(),
        _ => inherited.to_string(),
    }
}

fn parse_lhm_value_text(raw: &str) -> Option<(f64, String)> {
    let s = raw.trim();
    if s.is_empty() {
        return None;
    }
    let mut end = 0usize;
    for (i, ch) in s.char_indices() {
        if (i == 0 && (ch == '+' || ch == '-'))
            || ch.is_ascii_digit()
            || ch == '.'
            || ch == ','
        {
            end = i + ch.len_utf8();
        } else {
            break;
        }
    }
    if end == 0 {
        return None;
    }
    let num_str = s[..end].replace(',', ".");
    let val: f64 = num_str.parse().ok()?;
    if !val.is_finite() {
        return None;
    }
    Some((val, s[end..].trim().to_string()))
}

fn json_str(obj: &serde_json::Map<String, Value>, key: &str) -> String {
    obj.get(key)
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string()
}

fn walk_lhm_json(
    node: &Value,
    hw_type: &str,
    sensor_cat: &str,
    out: &mut Vec<ExternalSensorSample>,
) {
    let Some(obj) = node.as_object() else {
        return;
    };
    let text = json_str(obj, "Text");
    let hw_id = json_str(obj, "HardwareId");
    let sensor_id = json_str(obj, "SensorId");
    let image_url = json_str(obj, "ImageURL");
    let node_type = json_str(obj, "Type");
    let raw_val = json_str(obj, "Value");

    let next_hw = infer_hw_from_node(&hw_id, &sensor_id, &image_url, &text, hw_type);
    let next_cat = infer_sensor_category(&node_type, &text, &sensor_id, sensor_cat);

    if let Some(children) = obj.get("Children").and_then(|v| v.as_array())
        && !children.is_empty()
    {
        for child in children {
            walk_lhm_json(child, &next_hw, &next_cat, out);
        }
        return;
    }

    if next_hw.is_empty() || next_cat.is_empty() || next_cat == "Other" {
        return;
    }
    if text.trim().is_empty() || raw_val.trim().is_empty() {
        return;
    }
    let Some((mut val, raw_unit)) = parse_lhm_value_text(&raw_val) else {
        return;
    };
    let norm_unit = match next_cat.as_str() {
        "Temperature" => {
            val = normalize_temp_c(val, &raw_unit);
            "C"
        }
        "SmallData" | "Data" => {
            val = normalize_memory_mib(val, &raw_unit, &next_cat);
            "MiB"
        }
        "Power" => {
            if raw_unit.eq_ignore_ascii_case("mW") {
                val /= 1000.0;
            }
            "W"
        }
        "Load" | "Control" => "%",
        "Fan" => "RPM",
        _ => return,
    };

    out.push(ExternalSensorSample {
        hardware_type: next_hw,
        sensor_type: next_cat,
        name: text.trim().to_string(),
        value: val,
        unit: norm_unit.to_string(),
    });
}

/// Parses LibreHardwareMonitor `/data.json` into normalized sensor samples.
pub fn parse_lhm_json(json_bytes: &[u8]) -> Vec<ExternalSensorSample> {
    let mut samples = Vec::new();
    let Ok(root) = serde_json::from_slice::<Value>(json_bytes) else {
        return samples;
    };
    walk_lhm_json(&root, "", "", &mut samples);
    samples
}

/// Selects best CPU/GPU metrics from parsed LHM samples.
pub fn select_lhm_telemetry(samples: &[ExternalSensorSample]) -> ExternalTelemetry {
    let mut result = ExternalTelemetry::default();
    if samples.is_empty() {
        return result;
    }
    result.reachable = true;

    let mut best_cpu_temp = -1i32;
    let mut best_cpu_power = -1i32;
    let mut gpus: HashMap<String, GpuCandidate> = HashMap::new();

    for s in samples {
        if !s.value.is_finite() {
            continue;
        }
        if s.hardware_type.eq_ignore_ascii_case("Cpu") {
            if s.sensor_type.eq_ignore_ascii_case("Temperature") {
                let temp_c = normalize_temp_c(s.value, &s.unit);
                if (-40.0..=150.0).contains(&temp_c) {
                    let score = score_lhm_cpu_temp(&s.name);
                    if score > best_cpu_temp {
                        best_cpu_temp = score;
                        result.cpu_temp_c = Some(temp_c);
                        result.cpu_temp_name = Some(sanitize_sensor_name(&s.name));
                        result.cpu_temp_source = Some(SensorSource::Lhm);
                    }
                }
            } else if s.sensor_type.eq_ignore_ascii_case("Power") {
                let watts = if s.unit.eq_ignore_ascii_case("mW") {
                    s.value / 1000.0
                } else {
                    s.value
                };
                if (0.0..=2000.0).contains(&watts) {
                    let score = score_lhm_cpu_power(&s.name);
                    if score > best_cpu_power {
                        best_cpu_power = score;
                        result.cpu_power_w = Some(watts);
                        result.cpu_power_name = Some(sanitize_sensor_name(&s.name));
                        result.cpu_power_source = Some(SensorSource::Lhm);
                    }
                }
            }
            continue;
        }

        if !matches!(
            s.hardware_type.as_str(),
            "GpuAmd" | "GpuIntel" | "GpuNvidia"
        ) {
            continue;
        }
        let cand = gpus
            .entry(s.hardware_type.clone())
            .or_insert_with(|| GpuCandidate::new(s.hardware_type.clone(), false));
        let lower = s.name.trim().to_ascii_lowercase();

        if s.sensor_type.eq_ignore_ascii_case("Load") && (0.0..=100.0).contains(&s.value) {
            let score = if lower == "gpu core" {
                3
            } else if lower == "d3d 3d" {
                2
            } else if lower.contains("memory") || lower.contains("copy") || lower.contains("video") || lower.contains("bus") {
                0
            } else {
                1
            };
            if score > cand.usage_score {
                cand.usage_score = score;
                cand.has_usage = true;
                cand.usage = s.value.round();
            }
        } else if s.sensor_type.eq_ignore_ascii_case("Temperature") {
            let temp_c = normalize_temp_c(s.value, &s.unit);
            if (-40.0..=150.0).contains(&temp_c) {
                let score = if lower == "gpu core" {
                    4
                } else if lower == "gpu package" || lower == "gpu vr soc" {
                    3
                } else if lower == "gpu hot spot" || lower == "gpu hotspot" {
                    2
                } else {
                    1
                };
                if score > cand.temp_score {
                    cand.temp_score = score;
                    cand.temp_c = Some(temp_c.round());
                }
            }
        } else if s.sensor_type.eq_ignore_ascii_case("SmallData")
            || s.sensor_type.eq_ignore_ascii_case("Data")
        {
            let mib = normalize_memory_mib(s.value, &s.unit, &s.sensor_type);
            let used_score = if lower == "gpu memory used" {
                3
            } else if lower == "d3d dedicated memory used" {
                2
            } else if lower.contains("memory used") && !lower.contains("shared") {
                1
            } else {
                -1
            };
            if used_score >= 0 && mib >= 0.0 && used_score > cand.vram_used_score {
                cand.vram_used_score = used_score;
                cand.vram_used_mib = Some(mib.round() as u64);
            }
            let total_score = if lower == "gpu memory total" {
                3
            } else if lower == "d3d dedicated memory total" {
                2
            } else if lower.contains("memory total") && !lower.contains("shared") {
                1
            } else {
                -1
            };
            if total_score >= 0 && mib > 0.0 && total_score > cand.vram_total_score {
                cand.vram_total_score = total_score;
                cand.vram_total_mib = Some(mib.round() as u64);
            }
        } else if s.sensor_type.eq_ignore_ascii_case("Power") {
            let watts = if s.unit.eq_ignore_ascii_case("mW") {
                s.value / 1000.0
            } else {
                s.value
            };
            if (0.0..=2000.0).contains(&watts) {
                let score = if lower == "gpu package" {
                    3
                } else if lower == "gpu power" {
                    2
                } else if lower == "gpu core" {
                    1
                } else {
                    0
                };
                if score > cand.power_score {
                    cand.power_score = score;
                    cand.power_w = Some(watts.round());
                }
            }
        } else if s.sensor_type.eq_ignore_ascii_case("Control") && (0.0..=100.0).contains(&s.value) {
            let score = if lower == "gpu fan" {
                2
            } else if lower.contains("fan") {
                1
            } else {
                -1
            };
            if score > cand.fan_pct_score {
                cand.fan_pct_score = score;
                cand.fan_pct = Some(s.value.round() as u32);
            }
        } else if s.sensor_type.eq_ignore_ascii_case("Fan") && s.value >= 0.0 {
            let score = if lower == "gpu fan" { 2 } else { 1 };
            if score > cand.fan_rpm_score {
                cand.fan_rpm_score = score;
                cand.fan_rpm = Some(s.value.round() as u32);
            }
        }
    }

    result.gpu = pick_best_gpu(gpus.into_values().collect(), SensorSource::Lhm);
    result
}

// ------------------------------------------------------------------ HWiNFO SM2 parser

const HWINFO_SIG: u32 = 0x5369_5748; // "HWiS"
const MAHM_SIG: u32 = 0x4D41_484D; // "MAHM"
const MAHM_INVALID_THRESHOLD: f32 = 1e30;

fn classify_hwinfo_sensor(name: &str) -> (&'static str, bool, bool) {
    let lower = name.trim().to_ascii_lowercase();
    if lower.contains("gpu ")
        || lower.contains("gpu[")
        || lower.starts_with("gpu")
        || lower.contains("geforce")
        || lower.contains("rtx")
        || lower.contains("gtx")
        || lower.contains("quadro")
        || lower.contains("nvidia")
        || lower.contains("radeon")
        || lower.contains("intel arc")
        || lower.contains("uhd graphics")
        || lower.contains("iris")
        || lower.contains("hd graphics")
    {
        let integrated = is_integrated_gpu_name(&lower);
        let hw = if lower.contains("nvidia")
            || lower.contains("geforce")
            || lower.contains("rtx")
            || lower.contains("gtx")
            || lower.contains("quadro")
        {
            "GpuNvidia"
        } else if lower.contains("amd") || lower.contains("ati") || lower.contains("radeon") {
            "GpuAmd"
        } else if lower.contains("intel")
            || lower.contains("arc")
            || lower.contains("uhd")
            || lower.contains("iris")
            || lower.contains("hd graphics")
        {
            "GpuIntel"
        } else {
            "GpuOther"
        };
        return (hw, true, integrated);
    }
    if lower.contains("cpu ")
        || lower.contains("cpu[")
        || lower.starts_with("cpu")
        || lower.contains("intel core")
        || lower.contains("amd ryzen")
        || lower.contains("ryzen")
        || lower.contains("epyc")
        || lower.contains("threadripper")
        || lower.contains("core ultra")
        || lower.contains("xeon")
    {
        return ("Cpu", false, false);
    }
    ("", false, false)
}

fn score_hwinfo_cpu_temp(label: &str) -> i32 {
    let lower = label.trim().to_ascii_lowercase();
    if lower.contains("distance to tjmax")
        || lower.contains("thermal throttling")
        || lower.contains("limit")
        || lower.contains("vrm")
        || lower.contains("soc")
        || lower.contains("ambient")
    {
        return -1;
    }
    if lower.contains("cpu (tctl/tdie)") || lower == "cpu package" {
        5
    } else if lower.contains("tctl/tdie") || lower.contains("cpu die (average)") || lower.contains("package") {
        4
    } else if lower.contains("core max") || lower == "cpu tdie" || lower == "cpu tctl" {
        3
    } else if lower.contains("core average") || lower == "cpu" || lower.contains("ccd1") {
        2
    } else {
        1
    }
}

fn score_hwinfo_cpu_power(label: &str) -> i32 {
    let lower = label.trim().to_ascii_lowercase();
    if lower.contains("limit")
        || lower.contains("pl1")
        || lower.contains("pl2")
        || lower.contains("maximum")
        || lower.contains("max")
        || lower.contains("minimum")
        || lower.contains("min")
        || lower.contains("average")
        || lower.contains("avg")
        || lower.contains("dram")
        || lower.contains("memory")
        || lower.contains("soc")
        || lower.contains("gt ")
        || lower.contains("igpu")
        || lower.contains("uncore")
        || lower.contains("sa ")
        || lower.contains("system agent")
        || lower.contains("vdd")
        || lower.contains("rail")
        || lower.contains("vrm")
        || lower.contains("platform")
        || lower.contains("psys")
        || lower.contains("rest")
        || lower.contains("leakage")
        || lower.contains("throttle")
        || is_individual_core_label(&lower)
    {
        return -1;
    }
    if lower == "cpu package power" || lower == "cpu package power (smu)" || lower == "cpu package" {
        5
    } else if lower == "cpu ppt" || lower == "package power" || lower == "cpu power" || lower == "cpu total power" {
        4
    } else if lower.contains("cpu package") || lower.contains("package power") || lower.contains("cpu ppt") {
        3
    } else if lower == "ia cores power" || lower == "cpu core power" || lower.contains("cpu core power") {
        2
    } else if lower.contains("cpu") && lower.contains("power") {
        1
    } else {
        -1
    }
}

/// Checks whether an SHM header Unix timestamp is within the acceptable freshness window
/// (`<= 15 s` old and `<= 30 s` ahead of `now_unix_secs`).
pub const fn is_shm_timestamp_fresh(timestamp: i64, now_unix_secs: i64) -> bool {
    !(now_unix_secs > 0
        && timestamp > 0
        && (now_unix_secs - timestamp > 15 || timestamp - now_unix_secs > 30))
}

/// Peeks the `poll_time` header field from the first 20 bytes of an HWiNFO `HWiNFO_SENS_SM2`
/// mapping without copying or parsing the full buffer.
pub fn peek_hwinfo_timestamp(header: &[u8]) -> Option<i64> {
    if header.len() < 20 {
        return None;
    }
    let sig = read_u32_le(header, 0)?;
    let version = read_u32_le(header, 4)?;
    if sig != HWINFO_SIG || version < 1 {
        return None;
    }
    read_i64_le(header, 12)
}

/// Peeks the `time` header field from the first 24 bytes of an MSI Afterburner `MAHMSharedMemory`
/// mapping without copying or parsing the full buffer.
pub fn peek_afterburner_timestamp(header: &[u8]) -> Option<i64> {
    if header.len() < 24 {
        return None;
    }
    let sig = read_u32_le(header, 0)?;
    if sig != MAHM_SIG {
        return None;
    }
    Some(i64::from(read_u32_le(header, 20)?))
}

/// Parses an HWiNFO `HWiNFO_SENS_SM2` shared-memory buffer (bounds-checked, stale > 15 s rejected).
pub fn parse_hwinfo_buffer(data: &[u8], now_unix_secs: i64) -> ExternalTelemetry {
    parse_hwinfo_buffer_diag(data, now_unix_secs, false).0
}

/// Parses an HWiNFO `HWiNFO_SENS_SM2` buffer and optionally populates detailed diagnostic strings
/// when `collect_diag` is `true` (normal polling passes `false` for zero discarded allocations).
pub fn parse_hwinfo_buffer_diag(
    data: &[u8],
    now_unix_secs: i64,
    collect_diag: bool,
) -> (ExternalTelemetry, ShmParseDiag) {
    let mut result = ExternalTelemetry::default();
    let mut diag = ShmParseDiag::default();
    if data.len() < 44 {
        if collect_diag {
            diag.rejection_reason = Some(format!("buffer too small ({} < 44 bytes)", data.len()));
        }
        return (result, diag);
    }
    let Some(sig) = read_u32_le(data, 0) else {
        if collect_diag {
            diag.rejection_reason = Some("failed to read signature".to_string());
        }
        return (result, diag);
    };
    let Some(version) = read_u32_le(data, 4) else {
        if collect_diag {
            diag.rejection_reason = Some("failed to read version".to_string());
        }
        return (result, diag);
    };
    let Some(poll_time) = read_i64_le(data, 12) else {
        if collect_diag {
            diag.rejection_reason = Some("failed to read poll_time".to_string());
        }
        return (result, diag);
    };
    diag.signature = sig;
    diag.version = version;
    diag.timestamp = poll_time;
    if now_unix_secs > 0 && poll_time > 0 {
        diag.age_secs = Some(now_unix_secs - poll_time);
    }
    if sig != HWINFO_SIG || version < 1 {
        if collect_diag {
            diag.rejection_reason = Some(format!(
                "unexpected header sig={sig:#010x} (expected {HWINFO_SIG:#010x}) version={version}"
            ));
        }
        return (result, diag);
    }
    if !is_shm_timestamp_fresh(poll_time, now_unix_secs) {
        if collect_diag {
            diag.rejection_reason = Some(format!(
                "stale sample age={}s (poll_time={poll_time}, now={now_unix_secs})",
                now_unix_secs - poll_time
            ));
        }
        return (result, diag);
    }

    let sensor_off = read_u32_le(data, 20).unwrap_or(0) as usize;
    let sensor_size = read_u32_le(data, 24).unwrap_or(0) as usize;
    let sensor_count = read_u32_le(data, 28).unwrap_or(0) as usize;
    let reading_off = read_u32_le(data, 32).unwrap_or(0) as usize;
    let reading_size = read_u32_le(data, 36).unwrap_or(0) as usize;
    let reading_count = read_u32_le(data, 40).unwrap_or(0) as usize;
    diag.entry_count = reading_count;
    diag.entry_size = reading_size;

    let Some(sensor_end) = sensor_count.checked_mul(sensor_size).and_then(|n| sensor_off.checked_add(n)) else {
        if collect_diag {
            diag.rejection_reason = Some("sensor table size overflow".to_string());
        }
        return (result, diag);
    };
    let Some(reading_end) = reading_count.checked_mul(reading_size).and_then(|n| reading_off.checked_add(n)) else {
        if collect_diag {
            diag.rejection_reason = Some("reading table size overflow".to_string());
        }
        return (result, diag);
    };
    if sensor_off < 44 || sensor_size < 264 || sensor_count > 4096 || sensor_end > data.len() {
        if collect_diag {
            diag.rejection_reason = Some(format!(
                "invalid sensor bounds off={sensor_off} size={sensor_size} count={sensor_count} len={}",
                data.len()
            ));
        }
        return (result, diag);
    }
    if reading_off < 44 || reading_size < 316 || reading_count > 32768 || reading_end > data.len() {
        if collect_diag {
            diag.rejection_reason = Some(format!(
                "invalid reading bounds off={reading_off} size={reading_size} count={reading_count} len={}",
                data.len()
            ));
        }
        return (result, diag);
    }

    result.reachable = true;
    let mut sensors = Vec::with_capacity(sensor_count);
    for s in 0..sensor_count {
        let base = sensor_off + s * sensor_size;
        let mut name = read_cstr_latin(data, base + 8, 128);
        if name.is_empty() {
            name = read_cstr_latin(data, base + 136, 128);
        }
        sensors.push(classify_hwinfo_sensor(&name));
    }

    let mut best_cpu_temp = -1i32;
    let mut best_cpu_power = -1i32;
    let mut gpus: HashMap<usize, GpuCandidate> = HashMap::new();

    for r in 0..reading_count {
        let base = reading_off + r * reading_size;
        let Some(t_reading) = read_i32_le(data, base) else { continue; };
        if !matches!(t_reading, 1 | 3 | 5 | 7 | 8) {
            continue;
        }
        let Some(sensor_idx) = read_u32_le(data, base + 4).map(|v| v as usize) else { continue; };
        let Some(&(hw_type, is_gpu, is_integrated)) = sensors.get(sensor_idx) else { continue; };
        if hw_type.is_empty() {
            continue;
        }
        let Some(val) = read_f64_le(data, base + 284) else { continue; };
        if !val.is_finite() {
            continue;
        }
        let mut label = read_cstr_latin(data, base + 12, 128);
        if label.is_empty() {
            label = read_cstr_latin(data, base + 140, 128);
        }
        if label.is_empty() {
            continue;
        }
        let unit = read_cstr_latin(data, base + 268, 16);
        let unit_trim = unit.trim();

        if hw_type == "Cpu" {
            if t_reading == 1 && is_temp_unit(&unit) {
                let temp_c = normalize_temp_c(val, &unit);
                if (-40.0..=150.0).contains(&temp_c) {
                    let score = score_hwinfo_cpu_temp(&label);
                    if score > best_cpu_temp {
                        best_cpu_temp = score;
                        result.cpu_temp_c = Some(temp_c);
                        result.cpu_temp_name = Some(sanitize_sensor_name(&label));
                        result.cpu_temp_source = Some(SensorSource::HwInfo);
                    }
                }
            } else if t_reading == 5 && is_power_unit(&unit) {
                let watts = if unit_trim.eq_ignore_ascii_case("mw") {
                    val / 1000.0
                } else {
                    val
                };
                if (0.0..=2000.0).contains(&watts) {
                    let score = score_hwinfo_cpu_power(&label);
                    if score > best_cpu_power {
                        best_cpu_power = score;
                        result.cpu_power_w = Some(watts);
                        result.cpu_power_name = Some(sanitize_sensor_name(&label));
                        result.cpu_power_source = Some(SensorSource::HwInfo);
                    }
                }
            }
            continue;
        }

        if !is_gpu {
            continue;
        }
        let cand = gpus
            .entry(sensor_idx)
            .or_insert_with(|| GpuCandidate::new(hw_type.to_string(), is_integrated));
        let lower = label.trim().to_ascii_lowercase();

        if t_reading == 7
            && unit_trim == "%"
            && (0.0..=100.0).contains(&val)
            && !lower.contains("memory")
            && !lower.contains("video")
            && !lower.contains("bus")
            && !lower.contains("copy")
            && !lower.contains("encode")
            && !lower.contains("decode")
            && !lower.contains("power")
            && !lower.contains("fan")
            && !lower.contains("shared")
            && !lower.contains("limit")
        {
            let score = if matches!(lower.as_str(), "gpu core load" | "gpu core" | "gpu utilization") {
                4
            } else if matches!(lower.as_str(), "gpu d3d usage" | "d3d 3d") {
                3
            } else if matches!(lower.as_str(), "gpu usage" | "gpu load") {
                2
            } else {
                1
            };
            if score > cand.usage_score {
                cand.usage_score = score;
                cand.has_usage = true;
                cand.usage = val.round();
            }
        } else if t_reading == 1 && is_temp_unit(&unit) {
            let temp_c = normalize_temp_c(val, &unit);
            if (-40.0..=150.0).contains(&temp_c)
                && !lower.contains("memory")
                && !lower.contains("vrm")
                && !lower.contains("limit")
                && !lower.contains("ambient")
            {
                let score = if matches!(lower.as_str(), "gpu temperature" | "gpu core" | "gpu edge") {
                    4
                } else if matches!(lower.as_str(), "gpu package" | "gpu vr soc") {
                    3
                } else if lower.contains("hot spot") || lower.contains("hotspot") || lower.contains("junction") {
                    2
                } else {
                    1
                };
                if score > cand.temp_score {
                    cand.temp_score = score;
                    cand.temp_c = Some(temp_c.round());
                }
            }
        } else if matches!(t_reading, 7 | 8) && is_memory_unit(&unit) {
            let mib = normalize_memory_mib(val, &unit, "SmallData");
            if mib >= 0.0 && !lower.contains("shared") && !lower.contains("system") {
                if lower.contains("free") && lower.contains("memory") {
                    if cand.vram_free_mib.is_none() {
                        cand.vram_free_mib = Some(mib.round() as u64);
                    }
                } else {
                    let used_score = if lower.contains("d3d memory dedicated")
                        || lower.contains("dedicated memory used")
                        || lower.contains("memory dedicated")
                    {
                        3
                    } else if lower.contains("gpu memory allocated") || lower.contains("memory allocated") {
                        2
                    } else if lower.contains("gpu memory used") || lower.contains("memory used") {
                        1
                    } else {
                        -1
                    };
                    if used_score >= 0 && used_score > cand.vram_used_score {
                        cand.vram_used_score = used_score;
                        cand.vram_used_mib = Some(mib.round() as u64);
                    }
                    let total_score = if lower.contains("gpu memory total")
                        || lower.contains("d3d dedicated memory total")
                        || lower.contains("dedicated memory total")
                    {
                        3
                    } else if lower.contains("memory total") {
                        1
                    } else {
                        -1
                    };
                    if total_score >= 0 && mib > 0.0 && total_score > cand.vram_total_score {
                        cand.vram_total_score = total_score;
                        cand.vram_total_mib = Some(mib.round() as u64);
                    }
                }
            }
        } else if t_reading == 5 && is_power_unit(&unit) {
            let watts = if unit_trim.eq_ignore_ascii_case("mw") {
                val / 1000.0
            } else {
                val
            };
            if (0.0..=2000.0).contains(&watts)
                && !lower.contains("pcie")
                && !lower.contains("8-pin")
                && !lower.contains("16-pin")
                && !lower.contains("12vhpwr")
                && !lower.contains("limit")
                && !lower.contains("maximum")
                && !lower.contains("average")
                && !lower.contains("input")
                && !lower.contains("nvvdd")
                && !lower.contains("fbvdd")
                && !lower.contains("memory")
                && !lower.contains("rail")
                && !lower.contains("connector")
            {
                let score = if matches!(
                    lower.as_str(),
                    "gpu power" | "gpu power (total)" | "gpu total power" | "gpu package power" | "gpu board power"
                ) {
                    4
                } else if matches!(
                    lower.as_str(),
                    "gpu chip power" | "gpu core power" | "gpu asic power" | "gpu ppt"
                ) {
                    3
                } else if lower.contains("gpu") {
                    1
                } else {
                    -1
                };
                if score > cand.power_score {
                    cand.power_score = score;
                    cand.power_w = Some(watts.round());
                }
            }
        } else if t_reading == 3 || lower.contains("fan") {
            if unit_trim == "%" && (0.0..=100.0).contains(&val) {
                let score = if matches!(lower.as_str(), "gpu fan" | "gpu fan1") { 2 } else { 1 };
                if score > cand.fan_pct_score {
                    cand.fan_pct_score = score;
                    cand.fan_pct = Some(val.round() as u32);
                }
            } else if (t_reading == 3 || unit_trim.eq_ignore_ascii_case("rpm")) && val >= 0.0 {
                let score = if matches!(lower.as_str(), "gpu fan" | "gpu fan1") { 2 } else { 1 };
                if score > cand.fan_rpm_score {
                    cand.fan_rpm_score = score;
                    cand.fan_rpm = Some(val.round() as u32);
                }
            }
        }
    }

    result.gpu = pick_best_gpu(gpus.into_values().collect(), SensorSource::HwInfo);
    (result, diag)
}

// ------------------------------------------------------------------ MSI Afterburner MAHM parser

fn classify_ab_vendor(device_and_family: &str, gpu_id: &str) -> &'static str {
    let combined = format!("{} {}", device_and_family, gpu_id).to_ascii_lowercase();
    if combined.contains("ven_10de")
        || combined.contains("nvidia")
        || combined.contains("geforce")
        || combined.contains("rtx")
        || combined.contains("gtx")
        || combined.contains("quadro")
    {
        "GpuNvidia"
    } else if combined.contains("ven_1002")
        || combined.contains("amd")
        || combined.contains("radeon")
        || combined.contains("ati")
    {
        "GpuAmd"
    } else if combined.contains("ven_8086")
        || combined.contains("intel")
        || combined.contains("arc")
        || combined.contains("uhd")
        || combined.contains("iris")
    {
        "GpuIntel"
    } else {
        "GpuOther"
    }
}

fn strip_gpu_prefix(lower: &str) -> &str {
    if let Some(rest) = lower.strip_prefix("gpu") {
        let digits_len = rest.bytes().take_while(|b| b.is_ascii_digit()).count();
        if digits_len > 0 && digits_len < rest.len() {
            let after = &rest[digits_len..];
            if after.starts_with(char::is_whitespace) {
                return after.trim_start();
            }
        }
    }
    lower
}

/// Parses an MSI Afterburner `MAHMSharedMemory` buffer (bounds-checked, stale > 15 s rejected).
pub fn parse_afterburner_buffer(data: &[u8], now_unix_secs: i64) -> ExternalTelemetry {
    parse_afterburner_buffer_diag(data, now_unix_secs, false).0
}

/// Parses an MSI Afterburner `MAHMSharedMemory` buffer and optionally populates detailed
/// diagnostic strings when `collect_diag` is `true`.
pub fn parse_afterburner_buffer_diag(
    data: &[u8],
    now_unix_secs: i64,
    collect_diag: bool,
) -> (ExternalTelemetry, ShmParseDiag) {
    let mut result = ExternalTelemetry::default();
    let mut diag = ShmParseDiag::default();
    if data.len() < 24 {
        if collect_diag {
            diag.rejection_reason = Some(format!("buffer too small ({} < 24 bytes)", data.len()));
        }
        return (result, diag);
    }
    let sig = read_u32_le(data, 0).unwrap_or(0);
    let version = read_u32_le(data, 4).unwrap_or(0);
    let header_size = read_u32_le(data, 8).unwrap_or(0) as usize;
    let num_entries = read_u32_le(data, 12).unwrap_or(0) as usize;
    let entry_size = read_u32_le(data, 16).unwrap_or(0) as usize;
    let time = i64::from(read_u32_le(data, 20).unwrap_or(0));

    diag.signature = sig;
    diag.version = version;
    diag.entry_count = num_entries;
    diag.entry_size = entry_size;
    diag.timestamp = time;
    if now_unix_secs > 0 && time > 0 {
        diag.age_secs = Some(now_unix_secs - time);
    }

    if sig != MAHM_SIG {
        if collect_diag {
            diag.rejection_reason = Some(format!(
                "unexpected signature {sig:#010x} (expected {MAHM_SIG:#010x} / 'MHAM' LE)"
            ));
        }
        return (result, diag);
    }
    if header_size < 24 || entry_size < 1316 || num_entries > 4096 {
        if collect_diag {
            diag.rejection_reason = Some(format!(
                "invalid header header_size={header_size} entry_size={entry_size} num_entries={num_entries}"
            ));
        }
        return (result, diag);
    }
    if !is_shm_timestamp_fresh(time, now_unix_secs) {
        if collect_diag {
            diag.rejection_reason = Some(format!(
                "stale sample age={}s (time={time}, now={now_unix_secs})",
                now_unix_secs - time
            ));
        }
        return (result, diag);
    }
    let Some(entries_end) = num_entries.checked_mul(entry_size).and_then(|n| header_size.checked_add(n)) else {
        if collect_diag {
            diag.rejection_reason = Some("entry table size overflow".to_string());
        }
        return (result, diag);
    };
    if entries_end > data.len() {
        if collect_diag {
            diag.rejection_reason = Some(format!(
                "truncated buffer entries_end={entries_end} > len={}",
                data.len()
            ));
        }
        return (result, diag);
    }

    result.reachable = true;
    let mut gpus: HashMap<u32, GpuCandidate> = HashMap::new();

    if version >= 0x0002_0000 && header_size >= 32 {
        let num_gpu_entries = read_u32_le(data, 24).unwrap_or(0) as usize;
        let gpu_entry_size = read_u32_le(data, 28).unwrap_or(0) as usize;
        if num_gpu_entries > 0
            && num_gpu_entries <= 64
            && gpu_entry_size >= 1304
            && num_gpu_entries
                .checked_mul(gpu_entry_size)
                .and_then(|n| entries_end.checked_add(n))
                .is_some_and(|end| end <= data.len())
        {
            for g in 0..num_gpu_entries {
                let base = entries_end + g * gpu_entry_size;
                let gpu_id = read_cstr_latin(data, base, 260);
                let family = read_cstr_latin(data, base + 260, 260);
                let device = read_cstr_latin(data, base + 520, 260);
                let mem_kb = read_u32_le(data, base + 1300).unwrap_or(0);
                let combined = format!("{device} {family}");
                let mut cand = GpuCandidate::new(
                    classify_ab_vendor(&combined, &gpu_id).to_string(),
                    is_integrated_gpu_name(&combined),
                );
                if mem_kb >= 65_536 {
                    cand.vram_total_mib = Some((f64::from(mem_kb) / 1024.0).round() as u64);
                    cand.vram_total_score = 2;
                }
                gpus.insert(g as u32, cand);
            }
        }
    }

    let mut best_cpu_temp = -1i32;
    let mut best_cpu_power = -1i32;

    for i in 0..num_entries {
        let base = header_size + i * entry_size;
        let src_name = read_cstr_latin(data, base, 260);
        if src_name.is_empty() {
            continue;
        }
        let src_units = read_cstr_latin(data, base + 260, 260);
        let Some(f_data) = read_f32_le(data, base + 1300) else { continue; };
        if !f_data.is_finite() || f_data.abs() >= MAHM_INVALID_THRESHOLD {
            continue;
        }

        let lower = src_name.trim().to_ascii_lowercase();
        let unit_trim = src_units.trim();

        let dw_gpu = if version >= 0x0002_0000 && entry_size >= 1324 {
            read_u32_le(data, base + 1316).unwrap_or(u32::MAX)
        } else if lower.starts_with("cpu")
            || lower.starts_with("ram")
            || lower.starts_with("pagefile")
            || lower.starts_with("commit")
            || lower.contains("framerate")
            || lower.contains("frametime")
        {
            u32::MAX
        } else if let Some(rest) = lower.strip_prefix("gpu") {
            let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
            digits
                .parse::<u32>()
                .ok()
                .and_then(|n| n.checked_sub(1))
                .unwrap_or(0)
        } else {
            0
        };

        if dw_gpu == u32::MAX {
            if collect_diag
                && diag.cpu_candidates.len() < 8
                && (lower.contains("cpu") || lower.contains("package") || lower.contains("tctl"))
            {
                diag.cpu_candidates
                    .push(format!("{src_name}={f_data:.1}{unit_trim}"));
            }
            if is_temp_unit(&src_units) {
                let temp_c = normalize_temp_c(f64::from(f_data), &src_units);
                if (-40.0..=150.0).contains(&temp_c)
                    && !lower.contains("distance to tjmax")
                    && !lower.contains("limit")
                {
                    let score = if matches!(lower.as_str(), "cpu temperature" | "cpu package") {
                        4
                    } else if lower.contains("tctl") || lower.contains("tdie") {
                        3
                    } else if lower.starts_with("cpu") && lower.ends_with("temperature") {
                        1
                    } else {
                        -1
                    };
                    if score > best_cpu_temp {
                        best_cpu_temp = score;
                        result.cpu_temp_c = Some(temp_c);
                        result.cpu_temp_name = Some(sanitize_sensor_name(&src_name));
                        result.cpu_temp_source = Some(SensorSource::Afterburner);
                    }
                }
            } else if is_power_unit(&src_units) {
                let watts = if unit_trim.eq_ignore_ascii_case("mw") {
                    f64::from(f_data) / 1000.0
                } else {
                    f64::from(f_data)
                };
                if (0.0..=2000.0).contains(&watts)
                    && !lower.contains("limit")
                    && !lower.contains("gpu")
                    && !lower.contains("ram")
                    && !lower.contains("dram")
                    && !lower.contains("soc")
                    && !lower.contains("max")
                    && !lower.contains("avg")
                {
                    let score = if matches!(lower.as_str(), "cpu power" | "cpu package power" | "cpu package") {
                        4
                    } else if lower == "cpu ppt" || lower.contains("cpu package") {
                        3
                    } else if lower.contains("cpu") && lower.contains("power") {
                        2
                    } else {
                        -1
                    };
                    if score > best_cpu_power {
                        best_cpu_power = score;
                        result.cpu_power_w = Some(watts);
                        result.cpu_power_name = Some(sanitize_sensor_name(&src_name));
                        result.cpu_power_source = Some(SensorSource::Afterburner);
                    }
                }
            }
            continue;
        }

        if dw_gpu >= 64 {
            continue;
        }
        let cand = gpus
            .entry(dw_gpu)
            .or_insert_with(|| GpuCandidate::new("GpuOther".to_string(), false));
        let norm = strip_gpu_prefix(&lower);

        if unit_trim == "%"
            && (0.0..=100.0).contains(&f_data)
            && !norm.contains("fb")
            && !norm.contains("vid")
            && !norm.contains("bus")
            && !norm.contains("memory")
            && !norm.contains("cpu")
            && !norm.contains("ram")
            && !norm.contains("pagefile")
            && !norm.contains("power")
            && !norm.contains("fan")
        {
            if matches!(norm, "gpu usage" | "usage") && 3 > cand.usage_score {
                cand.usage_score = 3;
                cand.has_usage = true;
                cand.usage = f64::from(f_data).round();
            }
        } else if is_temp_unit(&src_units) {
            let temp_c = normalize_temp_c(f64::from(f_data), &src_units);
            if (-40.0..=150.0).contains(&temp_c)
                && !norm.contains("pcb")
                && !norm.contains("memory")
                && !norm.contains("vrm")
                && !norm.contains("limit")
            {
                let score = if matches!(norm, "gpu temperature" | "temperature") {
                    4
                } else if norm == "gpu temperature 2" || norm.contains("hot spot") || norm.contains("hotspot") {
                    2
                } else {
                    -1
                };
                if score > cand.temp_score {
                    cand.temp_score = score;
                    cand.temp_c = Some(temp_c.round());
                }
            }
        } else if is_memory_unit(&src_units) {
            let mib = normalize_memory_mib(f64::from(f_data), &src_units, "SmallData");
            if mib >= 0.0
                && !norm.contains("process")
                && !norm.contains("ram")
                && !norm.contains("pagefile")
                && !norm.contains("shared")
                && !norm.contains("clock")
            {
                let score = if norm.contains("dedicated") && norm.contains("memory") {
                    3
                } else if matches!(norm, "memory usage" | "gpu memory usage") {
                    2
                } else {
                    -1
                };
                if score > cand.vram_used_score {
                    cand.vram_used_score = score;
                    cand.vram_used_mib = Some(mib.round() as u64);
                }
            }
        } else if is_power_unit(&src_units) {
            let watts = if unit_trim.eq_ignore_ascii_case("mw") {
                f64::from(f_data) / 1000.0
            } else {
                f64::from(f_data)
            };
            if (0.0..=2000.0).contains(&watts)
                && !norm.contains("cpu")
                && !norm.contains("limit")
                && matches!(norm, "power" | "gpu power" | "gpu package power")
                && 3 > cand.power_score
            {
                cand.power_score = 3;
                cand.power_w = Some(watts.round());
            }
        } else if norm.contains("fan") {
            if unit_trim == "%" && !norm.contains("tachometer") && (0.0..=100.0).contains(&f_data) {
                let score = if matches!(norm, "fan speed" | "gpu fan speed") {
                    3
                } else if norm == "fan speed 1" {
                    2
                } else {
                    1
                };
                if score > cand.fan_pct_score {
                    cand.fan_pct_score = score;
                    cand.fan_pct = Some(f_data.round() as u32);
                }
            } else if unit_trim.eq_ignore_ascii_case("rpm") && f_data >= 0.0 {
                let score = if matches!(norm, "fan tachometer" | "gpu fan tachometer") {
                    2
                } else {
                    1
                };
                if score > cand.fan_rpm_score {
                    cand.fan_rpm_score = score;
                    cand.fan_rpm = Some(f_data.round() as u32);
                }
            }
        }
    }

    result.gpu = pick_best_gpu(gpus.into_values().collect(), SensorSource::Afterburner);
    (result, diag)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loopback_endpoint_accepts_ipv4_localhost_and_ipv6() {
        assert!(is_loopback_endpoint("http://127.0.0.1:8085/data.json"));
        assert!(is_loopback_endpoint("http://localhost:8085/data.json"));
        assert!(is_loopback_endpoint("http://[::1]:8085/data.json"));
        assert!(is_loopback_endpoint("http://[::1]/data.json"));
        assert!(!is_loopback_endpoint("https://127.0.0.1:8085/data.json"));
        assert!(!is_loopback_endpoint("http://192.168.1.1:8085/data.json"));
        assert!(!is_loopback_endpoint("http://user:pass@127.0.0.1:8085/data.json"));
        assert!(!is_loopback_endpoint("http://[::2]:8085/data.json"));
        assert!(!is_loopback_endpoint("http://[::1].evil.com/data.json"));
        assert!(!is_loopback_endpoint("http://[::1].evil.com:8085/data.json"));
        assert!(!is_loopback_endpoint("http://[::1]:/data.json"));
        assert!(!is_loopback_endpoint("http://[::1]:0/data.json"));
        assert!(!is_loopback_endpoint("http://[::1]:+8085/data.json"));
        assert!(!is_loopback_endpoint("http://127.0.0.1:/data.json"));
    }

    #[test]
    fn dns_vpn_mask_and_battery_helpers() {
        assert_eq!(classify_dns_server("1.1.1.1"), "Cloudflare");
        assert_eq!(classify_dns_server("2606:4700:4700::1111"), "Cloudflare");
        assert_eq!(classify_dns_server("8.8.8.8"), "Google");
        assert_eq!(classify_dns_server("45.90.28.123"), "NextDNS");
        assert_eq!(classify_dns_server("10.0.0.1"), "10.0.0.1");

        assert_eq!(detect_vpn_label("CloudflareWARP", "WARP Tunnel", true), Some("WARP"));
        assert_eq!(detect_vpn_label("Ethernet", "Realtek PCIe", false), None);

        assert_eq!(mask_ipv4("203.0.113.45"), "203.0.*.*");
        assert_eq!(compute_battery_health(50_000, 45_000, 0), (Some(90), Some(10)));
        assert_eq!(compute_battery_health(50_000, 45_000, 0x4000_0000), (None, None));
        assert_eq!(next_power_mode(PowerMode::Efficiency), PowerMode::Balanced);
        assert_eq!(next_power_mode(PowerMode::Balanced), PowerMode::Performance);
        assert_eq!(next_power_mode(PowerMode::Performance), PowerMode::Efficiency);
    }

    #[test]
    fn parse_lhm_json_extracts_cpu_and_discrete_gpu() {
        let json = br#"{
          "Text": "PC",
          "Children": [
            {
              "Text": "AMD Ryzen 7",
              "HardwareId": "/amdcpu/0",
              "Children": [
                { "Text": "Temperatures", "Children": [
                  { "Text": "Core (Tctl/Tdie)", "SensorId": "/amdcpu/0/temperature/2", "Value": "62.5 C" }
                ]},
                { "Text": "Powers", "Children": [
                  { "Text": "Package", "SensorId": "/amdcpu/0/power/0", "Value": "48.2 W" }
                ]}
              ]
            },
            {
              "Text": "NVIDIA GeForce RTX 4070",
              "HardwareId": "/gpu-nvidia/0",
              "Children": [
                { "Text": "Load", "Children": [
                  { "Text": "GPU Core", "SensorId": "/gpu-nvidia/0/load/0", "Value": "37 %" }
                ]}
              ]
            }
          ]
        }"#;
        let samples = parse_lhm_json(json);
        let tel = select_lhm_telemetry(&samples);
        assert!(tel.reachable);
        assert_eq!(tel.cpu_temp_c, Some(62.5));
        assert_eq!(tel.cpu_power_w, Some(48.2));
        assert_eq!(tel.gpu.as_ref().map(|g| g.usage_pct), Some(37.0));
    }

    #[test]
    fn parse_afterburner_mahm_buffer_extracts_cpu_temp_and_power() {
        const HEADER_SIZE: usize = 32;
        const ENTRY_SIZE: usize = 1324;
        const NUM_ENTRIES: usize = 3;
        const NOW_UNIX: i64 = 1_766_600_000;

        let mut buf = vec![0u8; HEADER_SIZE + NUM_ENTRIES * ENTRY_SIZE];
        // MAHM_SHARED_MEMORY_HEADER: signature 0x4D41484D (LE bytes "MHAM"), v2.0.
        buf[0..4].copy_from_slice(&0x4D41_484Du32.to_le_bytes());
        assert_eq!(&buf[0..4], b"MHAM");
        buf[4..8].copy_from_slice(&0x0002_0000u32.to_le_bytes());
        buf[8..12].copy_from_slice(&(HEADER_SIZE as u32).to_le_bytes());
        buf[12..16].copy_from_slice(&(NUM_ENTRIES as u32).to_le_bytes());
        buf[16..20].copy_from_slice(&(ENTRY_SIZE as u32).to_le_bytes());
        buf[20..24].copy_from_slice(&((NOW_UNIX - 2) as u32).to_le_bytes());

        let write_entry = |buf: &mut [u8], idx: usize, name: &[u8], unit: &[u8], val: f32, gpu: u32| {
            let base = HEADER_SIZE + idx * ENTRY_SIZE;
            buf[base..base + name.len()].copy_from_slice(name);
            buf[base + 260..base + 260 + unit.len()].copy_from_slice(unit);
            buf[base + 1300..base + 1304].copy_from_slice(&val.to_le_bytes());
            buf[base + 1316..base + 1320].copy_from_slice(&gpu.to_le_bytes());
        };

        // Windows-1252 "°C" is [0xB0, 0x43].
        write_entry(&mut buf, 0, b"CPU temperature", &[0xB0, 0x43], 46.5, u32::MAX);
        write_entry(&mut buf, 1, b"CPU power", b"W", 14.2, u32::MAX);
        // Should be ignored for CPU power because it contains "limit".
        write_entry(&mut buf, 2, b"CPU power limit", b"W", 125.0, u32::MAX);

        let (tel, diag) = parse_afterburner_buffer_diag(&buf, NOW_UNIX, true);
        assert!(tel.reachable);
        assert_eq!(diag.signature, 0x4D41_484D);
        assert_eq!(diag.entry_count, 3);
        assert_eq!(diag.age_secs, Some(2));
        assert!(diag.rejection_reason.is_none());
        assert!(!diag.cpu_candidates.is_empty());
        assert_eq!(tel.cpu_temp_c, Some(46.5));
        assert_eq!(tel.cpu_temp_source, Some(SensorSource::Afterburner));
        assert!(tel.cpu_power_w.is_some_and(|w| (w - 14.2).abs() < 1e-4));
        assert_eq!(tel.cpu_power_source, Some(SensorSource::Afterburner));

        // Verify collect_diag = false produces identical readings with zero diagnostic strings.
        let (tel_quiet, diag_quiet) = parse_afterburner_buffer_diag(&buf, NOW_UNIX, false);
        assert!(tel_quiet.reachable);
        assert_eq!(tel_quiet.cpu_temp_c, Some(46.5));
        assert!(diag_quiet.cpu_candidates.is_empty());
        assert!(diag_quiet.rejection_reason.is_none());

        // Verify stale sample (>15 s) is rejected with diagnostic reason only when collect_diag = true.
        let (stale, stale_diag) = parse_afterburner_buffer_diag(&buf, NOW_UNIX + 30, true);
        assert!(!stale.reachable);
        assert!(stale_diag.rejection_reason.is_some());
        let (stale_q, stale_diag_q) = parse_afterburner_buffer_diag(&buf, NOW_UNIX + 30, false);
        assert!(!stale_q.reachable);
        assert!(stale_diag_q.rejection_reason.is_none());
    }

    #[test]
    fn hwinfo_peek_timestamp_and_collect_diag_gating() {
        const NOW_UNIX: i64 = 1_766_600_100;
        let mut hdr = [0u8; 44];
        hdr[0..4].copy_from_slice(&HWINFO_SIG.to_le_bytes());
        hdr[4..8].copy_from_slice(&1u32.to_le_bytes());
        hdr[12..20].copy_from_slice(&(NOW_UNIX - 3).to_le_bytes());

        assert_eq!(peek_hwinfo_timestamp(&hdr), Some(NOW_UNIX - 3));
        assert!(is_shm_timestamp_fresh(NOW_UNIX - 3, NOW_UNIX));
        assert!(!is_shm_timestamp_fresh(NOW_UNIX - 20, NOW_UNIX));
        assert_eq!(peek_hwinfo_timestamp(&[0u8; 10]), None);
        assert_eq!(peek_afterburner_timestamp(&hdr), None);

        // Stale HWiNFO header: collect_diag=false suppresses diagnostic string allocation,
        // while collect_diag=true populates a human-readable rejection_reason.
        let (stale_quiet, diag_quiet) = parse_hwinfo_buffer_diag(&hdr, NOW_UNIX + 40, false);
        assert!(!stale_quiet.reachable);
        assert!(diag_quiet.rejection_reason.is_none());
        assert_eq!(diag_quiet.timestamp, NOW_UNIX - 3);

        let (stale_verbose, diag_verbose) = parse_hwinfo_buffer_diag(&hdr, NOW_UNIX + 40, true);
        assert!(!stale_verbose.reachable);
        assert!(
            diag_verbose
                .rejection_reason
                .as_deref()
                .is_some_and(|r| r.contains("stale"))
        );
    }

    #[test]
    fn mask_ipv4_tail_preserves_last_octet() {
        assert_eq!(mask_ipv4_tail("203.0.113.42"), "•••.•••.•••.42");
        assert_eq!(mask_ipv4_tail("  1.2.3.255  "), "•••.•••.•••.255");
        assert_eq!(mask_ipv4_tail("Checking..."), "Checking...");
        assert_eq!(mask_ipv4_tail("999.0.0.1"), "999.0.0.1");
        assert_eq!(mask_ipv4_tail("2001:db8::1"), "2001:db8::1");
    }
}
