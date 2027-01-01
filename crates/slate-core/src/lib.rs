#![forbid(unsafe_code)]

pub mod apps;
pub mod config;
pub mod display;
pub mod games;
pub mod hotkey;
pub mod layout;
pub mod media;
pub mod migrate;
pub mod notes;
pub mod telemetry;
pub mod updater;
pub mod usage;
pub mod visualizer;

pub use apps::{
    APP_CATALOG_VERSION, APP_ICON_CACHE_VERSION, APP_MAX_FAVORITES, AppCatalog, AppCategory,
    AppEntry, AppShortcutRow, DOTNET_TICKS_UNIX_OFFSET, ImportLedger, MANUAL_APPS_SCHEMA_VERSION,
    ManualAppEntry, ManualAppsFile, UrlShortcutInfo, app_icon_cache_hash, app_shortcut_key,
    apply_custom_app_order, appsfolder_entry_key, build_app_entries, categorize_app,
    dedup_manual_apps, default_manual_apps_path, enforce_app_favorite_cap, expand_env_vars,
    format_apps_preferences, format_shortcuts_csv, has_unsafe_shortcut_chars,
    is_allowed_app_target_ext, is_app_game_launcher_name, is_app_noise_name,
    is_apps_folder_target, is_eligible_app_url_target, is_excluded_app_target_exe,
    is_excluded_start_menu_subdir, is_excluded_start_menu_target_exe, is_noisy_store_app,
    is_packaged_store_aumid, is_start_menu_noise_name, is_uwp_appsfolder_target, load_app_catalog,
    load_manual_apps, manual_app_key, merge_extra_app_entries, normalize_app_target_key,
    normalize_dir_key, ordered_app_favorites, parse_icon_location, parse_order_file,
    parse_shortcuts_csv, parse_url_shortcut_ini, remove_manual_app, reorder_app_favorites,
    reorder_order_list, save_app_catalog, save_apps_preferences, save_manual_apps,
    serialize_app_catalog_json, serialize_order_file, sha256_hex, upsert_manual_app,
};
pub use config::{
    AppsSourceMode, Config, ConfigLoader, CustomDnsEntry, DEFAULT_CARD_CORNER_RADIUS,
    DEFAULT_TELEMETRY_POLL_MS, DiskDisplayMode, DiskIoScale, GradientStop, HistoryRing,
    LayoutPlacement, MAX_CARD_CORNER_RADIUS, MAX_CARD_OPACITY_PCT, MAX_CONFIG_IMPORT_BYTES,
    MAX_PROFILE_NAME_LEN, MAX_PROFILES, MAX_TELEMETRY_POLL_MS, MIN_BATTERY_SLOW_POLL_MS,
    MIN_CARD_OPACITY_PCT, MIN_TELEMETRY_POLL_MS, OpacityPreset, ProfilePreset, QuickPreset, Rgba,
    SETTINGS_DEFAULT_HEIGHT, SETTINGS_DEFAULT_WIDTH, SETTINGS_MAX_HEIGHT, SETTINGS_MAX_WIDTH,
    SETTINGS_MIN_HEIGHT, SETTINGS_MIN_WIDTH, SETTINGS_WORK_AREA_MARGIN_H,
    SETTINGS_WORK_AREA_MARGIN_W, SecondaryContrast, SensorProvider, StatCardStyle, ThemeId,
    ThemePalette, TrafficScale, UiScale, UpdateChannel, VisualizerDecay, VisualizerStyle,
    default_cache_dir, default_config_path, default_starter_profiles, normalize_accent_hex,
    parse_accent_hex, parse_custom_dns_input, resolve_settings_window_size, write_bytes_atomic,
};
pub use layout::{
    BATTERY_CARD_H, CARD_GAP, CardId, CardVisibility, CardVisibilityMask, DEFAULT_LAPTOP_SCALE,
    DISK_EXTRA_H, HISTORY_STRIP_H, ICON_RAIL_W, LayoutInput, LayoutPlan, LogicalRect, MEDIA_CARD_H,
    MEDIA_COMPACT_IDLE_H, NET_BASE_EXTRA_H, NET_PING_EXTRA_H, NOTES_GAP, RESERVED_APPS_CARD_H,
    RESERVED_GAMES_CARD_H, RESERVED_NOTES_CARD_H, STAT_CARD_H, STAT_CARD_W, VISUALIZER_CARD_H,
    WIDE_CARD_W, WRAP_TWO_ROW_W, card_base_height, classify_monitor_roles, find_monitor_by_id,
    fit_scale, is_target_monitor_fullscreen_covered, monitor_dpi_scale, plan_layout,
    resolve_monitor_layout, select_target_monitor, should_relocate_for_fullscreen, suite_row_width,
};
pub use display::{
    CaptureOverlayInfo, DisplayEvent, DisplaySnapshot, FULLSCREEN_COVERAGE_THRESHOLD,
    FullscreenDebouncer, FullscreenReason, FullscreenState, MonitorInfo, MonitorKind, PixelRect,
    frame_coverage_ratio, is_ignored_capture_overlay, pick_monitor_for_rect, window_covers_monitor,
};
pub use games::{
    CandidateExe, EPIC_CATALOG_CACHE_MAX_BYTES, EXCLUDED_INSTALL_DIRS,
    EXCLUDED_TOP_LEVEL_GAME_FOLDERS, EpicManifest, GAME_CATALOG_VERSION,
    GAME_DEFAULT_FAVORITE_LIMIT, GAME_ICON_CACHE_VERSION, GAME_LAUNCH_ARGS_MAX_LEN,
    GAME_MAX_RECENT, GENRE_CACHE_VERSION, GENRE_TTL_CATEGORIZED_SECS, GENRE_TTL_NEGATIVE_SECS,
    GameCatalog, GameCategory, GameLaunchSpec, GameLaunchTargetKind, GameOverrideRule, GameRecord,
    GameSourceKind, GameTargetChoice, GenreCache, GenreCacheEntry, HoyoGameInfo,
    MANUAL_GAMES_SCHEMA_VERSION, ManualGameEntry, ManualGamesFile, PageTurnDirection,
    PinnedGameItem, PlatformEntry, ResolvedOverride, RiotClientInstalls, RiotProductInfo,
    SourceScanResult, SteamManifest, XboxGameConfig, apply_custom_game_order, apply_game_override,
    battlenet_slug, categorize_game_by_title, choose_game_target, clamp_favorite_limit,
    classify_game_launch_target, clean_game_title, clean_steam_title, dedup_manual_games,
    default_game_args_path, default_manual_games_path, extract_battlenet_uid,
    filter_available_platforms, format_game_favorites, format_game_override_rule,
    format_game_preferences, format_riot_launch_args, game_icon_cache_hash, game_id,
    is_apps_folder_game_target, is_battlenet_client_entry, is_battlenet_uninstall_string,
    is_excluded_game_exe, is_excluded_game_source, is_excluded_icon_exe, is_excluded_steam_title,
    is_game_uri, is_platform_shortcut, is_play_script, is_shell_apps_folder, load_game_args,
    load_game_catalog, load_manual_games, load_recent_games, lookup_game_launch_args,
    manual_game_id, map_battlenet_product_code, match_hoyo_exe, match_hoyo_folder,
    match_xbox_package_family_name, merge_game_sources, merge_manual_game_entries,
    normalize_game_launch_args, normalize_game_target_key, pagination_drop_target,
    parse_epic_catalog_cache_json, parse_epic_launch_url_identity, parse_epic_v1_item_json,
    parse_epic_v2_installations_jsonl, parse_excluded_drives, parse_game_overrides_rules,
    parse_launcher_ini_target, parse_microsoft_game_config, parse_riot_client_installs_json,
    parse_riot_uninstall_product, parse_steam_appmanifest_acf, parse_steam_library_folders_vdf,
    parse_steam_store_category_json, parse_steamspy_category_json, push_recent_game,
    remove_manual_game, reorder_game_favorites, reorder_games_within_visible_subset,
    resolve_game_launch_spec, resolve_metadata_category, resolve_pinned_favorites,
    sanitize_override_field, save_game_args, save_game_catalog, save_game_favorites,
    save_game_preferences, save_manual_games, save_recent_games, score_game_exe,
    serialize_game_args_json, serialize_game_catalog_json, set_game_launch_args,
    should_default_parent_working_dir, source_id, upsert_manual_game, xbox_game_display_title,
    xbox_game_id,
};
pub use hotkey::{
    HOTKEY_ACTION_COUNT, HotkeyAction, HotkeyRegState, HotkeySpec, MOD_ALT, MOD_CONTROL,
    MOD_NOREPEAT, MOD_SHIFT, MOD_WIN, default_hotkey_states, format_hotkey, is_f13_to_f24,
    normalize_hotkey_string, parse_hotkey, parse_key_token,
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
pub use notes::{
    NOTES_DEFAULT_RESET_HOUR, NOTES_PAGE_COUNT, NOTES_ROWS_PER_PAGE, NOTES_SCHEMA_VERSION,
    NoteItem, NotePage, NotesAppendError, NotesDocument, NotesRolloverReport, NotesSource,
    NotesStore, default_data_dir, default_notes_path, import_legacy_notes_dir, load_notes_readonly,
    notes_day, notes_undo_path, parse_legacy_notes_page_bytes,
};
pub use telemetry::{
    BatterySnapshot, CpuSnapshot, DiskDriveSnapshot, DiskIoSnapshot, DnsInfo, DnsMode,
    ExternalSensorSample, ExternalTelemetry, GpuSnapshot, NetworkSnapshot, PagefileSnapshot,
    PowerMode, RamSnapshot, SensorSource, ShmParseDiag, TelemetrySample, WanIpInfo,
    classify_dns_server, compute_battery_health, detect_vpn_label, is_loopback_endpoint,
    is_shm_timestamp_fresh, is_virtual_or_tunnel_nic, mask_ipv4, mask_ipv4_tail, next_power_mode,
    parse_afterburner_buffer, parse_afterburner_buffer_diag, parse_hwinfo_buffer,
    parse_hwinfo_buffer_diag, parse_lhm_json, peek_afterburner_timestamp, peek_hwinfo_timestamp,
    resolve_external_telemetry, select_lhm_telemetry,
};
pub use updater::{
    GITHUB_RELEASES_LATEST_URL, GITHUB_RELEASES_LIST_URL, GITHUB_RELEASES_PAGE_URL,
    GITHUB_REPO_NAME, GITHUB_REPO_OWNER, InstallKind, PreReleaseIdent, ReleaseCandidate, SemVer,
    UPDATE_ALLOWED_DOWNLOAD_HOSTS, UPDATE_CHECK_INTERVAL_SECS, UPDATE_CHECKSUMS_ASSET,
    UPDATE_MAX_API_JSON_BYTES, UPDATE_MAX_CHECKSUMS_BYTES, UPDATE_MAX_DOWNLOAD_BYTES,
    UPDATE_PORTABLE_ASSET, UpdateCacheState, clean_release_notes, default_update_state_path,
    default_updates_dir, is_allowed_download_url, is_newer, load_update_cache,
    parse_sha256_for_asset, save_update_cache, select_prerelease_candidate, select_stable_release,
    serialize_update_cache_json, should_auto_check,
};
pub use usage::{
    HISTORY_DISK_HEADER, HISTORY_NET_HEADER, UsageResetKind, UsageScope, UsageSnapshot, UsageState,
    UsageTracker, civil_day_index, compute_usage_day,
};
pub use visualizer::{
    FrequencyBand, SpectrumAnalyzer, VIS_ACTIVE_FPS, VIS_BAND_COUNT, VIS_ECONOMY_FPS, VIS_FFT_SIZE,
    VIS_HOP_SIZE, VIS_MAX_BAR_COUNT, VIS_MAX_FREQ_HZ, VIS_MIN_FREQ_HZ, VIS_PEAK_THRESHOLD,
    VIS_SILENCE_TIMEOUT_SECS, VIS_VALID_BAR_COUNTS, VisualizerMode, VisualizerPeakState,
    VisualizerStateMachine, compute_band_bin_ranges, fft_radix2_in_place, render_ascii_bars,
    resample_spectrum,
};
