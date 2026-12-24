#![forbid(unsafe_code)]

pub mod config;
pub mod display;
pub mod media;
pub mod migrate;
pub mod telemetry;
pub mod usage;
pub mod visualizer;

pub use config::{
    Config, ConfigLoader, DiskDisplayMode, DiskIoScale, LayoutPlacement, OpacityPreset, Rgba,
    SensorProvider, StatCardStyle, ThemeId, ThemePalette, TrafficScale, UiScale,
    default_cache_dir, default_config_path, write_bytes_atomic,
};
pub use display::{
    CaptureOverlayInfo, DisplayEvent, DisplaySnapshot, FullscreenDebouncer, FullscreenReason,
    FullscreenState, MonitorInfo, MonitorKind, PixelRect, frame_covers_monitor,
    is_ignored_capture_overlay, pick_monitor_for_rect,
};
pub use media::{
    ARTWORK_HTTP_TIMEOUT_MS, ARTWORK_MAX_REDIRECTS, AudioEndpointState, COVER_CACHE_KEEP_NEWEST,
    COVER_CACHE_MAX_AGE_SECS, CoverCacheEntry, CoverImageFormat, CoverSchedule,
    MAX_HTTP_ARTWORK_BYTES, MAX_SESSION_LIST_ENTRIES, MAX_SMTC_THUMBNAIL_BYTES, MediaCommand,
    MediaControlsCaps,
    MediaSessionInfo, MediaSnapshot, PLAYER_POSITION_LEAD_MS, PLAYER_TIMELINE_THROTTLE_MS,
    PlaybackState, PlayerPreference, RepeatMode, artwork_identity, build_itunes_queries,
    calculate_seek_ticks, candidate_process_names, choose_session_index, clamp_accent_luminance,
    clean_artist_for_artwork, clean_media_text, cover_filename, default_cover_cache_dir,
    extract_dominant_accent_rgb, extract_dominant_accent_rgba, format_duration_ms,
    friendly_player_name, gc_cover_cache, hsl_to_rgb, interpolate_position_ms, is_browser_player,
    is_high_res_square, is_music_app, is_safe_uwp_aumid, match_itunes_artwork_url,
    percent_encode_query, primary_artist_identity, rgb_to_hsl, score_focus_window,
    select_covers_to_delete, sniff_image_format, strip_artwork_decorations,
    upgrade_itunes_artwork_size,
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
pub use visualizer::{
    FrequencyBand, SpectrumAnalyzer, VIS_ACTIVE_FPS, VIS_BAND_COUNT, VIS_ECONOMY_FPS, VIS_FFT_SIZE,
    VIS_HOP_SIZE, VIS_MAX_FREQ_HZ, VIS_MIN_FREQ_HZ, VIS_PEAK_THRESHOLD, VIS_SILENCE_TIMEOUT_SECS,
    VisualizerMode, VisualizerStateMachine, compute_band_bin_ranges, fft_radix2_in_place,
    render_ascii_bars,
};
