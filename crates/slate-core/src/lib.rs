#![forbid(unsafe_code)]

pub mod config;
pub mod display;
pub mod migrate;
pub mod telemetry;
pub mod usage;

pub use config::{
    Config, ConfigLoader, DiskDisplayMode, DiskIoScale, LayoutPlacement, OpacityPreset, Rgba,
    SensorProvider, StatCardStyle, ThemeId, ThemePalette, TrafficScale, UiScale,
    default_cache_dir, default_config_path,
};
pub use display::{
    CaptureOverlayInfo, DisplayEvent, DisplaySnapshot, FullscreenDebouncer, FullscreenReason,
    FullscreenState, MonitorInfo, MonitorKind, PixelRect, frame_covers_monitor,
    is_ignored_capture_overlay, pick_monitor_for_rect,
};
pub use migrate::{
    AppPrefEntry, GameFavoriteEntry, GameOverrideEntry, GamePrefEntry, HistoryCsvSummary,
    MigrationReport, NotesPageSummary, inspect_rainmeter_dir, merge_history_csv_max,
    parse_apps_preferences, parse_game_favorites, parse_game_overrides, parse_game_preferences,
    parse_history_csv, parse_notes_page_bytes,
};
pub use telemetry::{
    BatterySnapshot, CpuSnapshot, DiskDriveSnapshot, DiskIoSnapshot, DnsInfo, DnsMode,
    ExternalSensorSample, ExternalTelemetry, GpuSnapshot, NetworkSnapshot, PagefileSnapshot,
    PowerMode, RamSnapshot, SensorSource, ShmParseDiag, TelemetrySample, WanIpInfo,
    classify_dns_server, compute_battery_health, detect_vpn_label, is_loopback_endpoint,
    is_virtual_or_tunnel_nic, mask_ipv4, next_power_mode, parse_afterburner_buffer,
    parse_afterburner_buffer_diag, parse_hwinfo_buffer, parse_hwinfo_buffer_diag, parse_lhm_json,
    resolve_external_telemetry, select_lhm_telemetry,
};
pub use usage::{
    HISTORY_DISK_HEADER, HISTORY_NET_HEADER, UsageResetKind, UsageScope, UsageSnapshot, UsageState,
    UsageTracker, civil_day_index, compute_usage_day,
};
