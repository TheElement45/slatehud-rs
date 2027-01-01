use std::fs;
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use jiff::Zoned;
use slate_core::{
    AppCategory, Config, GameCategory, GameSourceKind, NotesStore, SensorProvider, UsageTracker,
    default_cache_dir, default_config_path, default_notes_path, format_duration_ms,
    inspect_rainmeter_dir, load_notes_readonly, mask_ipv4, notes_day, render_ascii_bars,
};
use slate_win32::{
    AppScanOptions, AudioController, BatteryMonitor, GameScanOptions, MediaEngine, NetworkMonitor,
    TelemetryEngine, TelemetryPollOptions, VisualizerEngine, apply_dns_command, icmp_ping_ipv4,
    install_start_menu_shortcut, read_legacy_scan_settings, remove_start_menu_shortcut, scan_apps,
    scan_games, signal_existing_instance_quit, system_boot_unix_secs, telemetry::disk_raw_map,
    wait_for_single_instance_release,
};

#[derive(Debug, PartialEq, Eq)]
pub enum CliAction {
    RunGui { debug_desktop: bool },
    Quit,
    Help,
    DumpTelemetry {
        ticks: u32,
        provider_override: Option<SensorProvider>,
        debug_sensors: bool,
    },
    DumpMedia { ticks: u32 },
    DumpVisualizer { seconds: u32 },
    ScanApps { auto_import: bool },
    ScanGames { no_network: bool },
    DumpNotes,
    InstallShortcut,
    UninstallShortcut,
    ApplyDns {
        adapter: String,
        mode: String,
        primary: Option<String>,
        secondary: Option<String>,
    },
    DryRunMigrate { skin_dir: PathBuf },
    UsageError(String),
}

fn parse_provider(raw: &str) -> Option<SensorProvider> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "auto" => Some(SensorProvider::Auto),
        "hwinfo" => Some(SensorProvider::HwInfo),
        "afterburner" | "ab" | "mahm" | "msiafterburner" => Some(SensorProvider::Afterburner),
        "lhm" => Some(SensorProvider::Lhm),
        "nvml" => Some(SensorProvider::Nvml),
        _ => None,
    }
}

pub fn parse_cli(args: &[String]) -> CliAction {
    let mut i = 1usize;
    let mut dump_ticks: Option<u32> = None;
    let mut dump_media_ticks: Option<u32> = None;
    let mut dump_vis_secs: Option<u32> = None;
    let mut scan_apps_flag = false;
    let mut apps_auto_import = false;
    let mut scan_games_flag = false;
    let mut games_no_network = false;
    let mut dump_notes_flag = false;
    let mut provider_override: Option<SensorProvider> = None;
    let mut debug_sensors = false;
    let mut debug_desktop = false;

    while i < args.len() {
        match args[i].as_str() {
            "--debug-desktop" => {
                debug_desktop = true;
            }
            "--debug-sensors" => {
                debug_sensors = true;
            }
            "--scan-apps" => {
                scan_apps_flag = true;
            }
            "--no-import" => {
                apps_auto_import = false;
            }
            "--import" => {
                apps_auto_import = true;
            }
            "--scan-games" => {
                scan_games_flag = true;
            }
            "--no-network" => {
                games_no_network = true;
            }
            "--dump-notes" => {
                dump_notes_flag = true;
            }
            "--install-shortcut" => {
                return CliAction::InstallShortcut;
            }
            "--uninstall-shortcut" => {
                return CliAction::UninstallShortcut;
            }
            "--quit" => {
                return CliAction::Quit;
            }
            "--help" | "-h" => {
                return CliAction::Help;
            }
            "--provider" => {
                let Some(val) = args.get(i + 1) else {
                    return CliAction::UsageError(
                        "usage: --provider <auto|hwinfo|afterburner|lhm|nvml>".to_string(),
                    );
                };
                match parse_provider(val) {
                    Some(p) => {
                        provider_override = Some(p);
                        i += 1;
                    }
                    None => {
                        return CliAction::UsageError(format!(
                            "invalid --provider '{val}' (expected auto|hwinfo|afterburner|lhm|nvml)"
                        ));
                    }
                }
            }
            "--dump-telemetry" => {
                let mut ticks = 5u32;
                if let Some(next) = args.get(i + 1)
                    && let Ok(parsed) = next.parse::<u32>()
                    && parsed >= 1
                {
                    ticks = parsed;
                    i += 1;
                }
                dump_ticks = Some(ticks);
            }
            "--dump-media" => {
                let mut ticks = 5u32;
                if let Some(next) = args.get(i + 1)
                    && let Ok(parsed) = next.parse::<u32>()
                    && parsed >= 1
                {
                    ticks = parsed;
                    i += 1;
                }
                dump_media_ticks = Some(ticks);
            }
            "--dump-visualizer" => {
                let mut secs = 15u32;
                if let Some(next) = args.get(i + 1)
                    && let Ok(parsed) = next.parse::<u32>()
                    && parsed >= 1
                {
                    secs = parsed;
                    i += 1;
                }
                dump_vis_secs = Some(secs);
            }
            "--apply-dns" => {
                let Some(adapter) = args.get(i + 1) else {
                    return CliAction::UsageError(
                        "usage: slate-app --apply-dns <adapter> <mode> [primary] [secondary]"
                            .to_string(),
                    );
                };
                let Some(mode) = args.get(i + 2) else {
                    return CliAction::UsageError(
                        "usage: slate-app --apply-dns <adapter> <mode> [primary] [secondary]"
                            .to_string(),
                    );
                };
                return CliAction::ApplyDns {
                    adapter: adapter.clone(),
                    mode: mode.clone(),
                    primary: args.get(i + 3).cloned(),
                    secondary: args.get(i + 4).cloned(),
                };
            }
            "--dry-run-migrate" => {
                let Some(dir) = args.get(i + 1) else {
                    return CliAction::UsageError(
                        "usage: slate-app --dry-run-migrate <rainmeter_skin_dir>".to_string(),
                    );
                };
                return CliAction::DryRunMigrate {
                    skin_dir: PathBuf::from(dir),
                };
            }
            _ => {}
        }
        i += 1;
    }

    if scan_apps_flag {
        CliAction::ScanApps {
            auto_import: apps_auto_import,
        }
    } else if scan_games_flag {
        CliAction::ScanGames {
            no_network: games_no_network,
        }
    } else if dump_notes_flag {
        CliAction::DumpNotes
    } else if let Some(ticks) = dump_media_ticks {
        CliAction::DumpMedia { ticks }
    } else if let Some(seconds) = dump_vis_secs {
        CliAction::DumpVisualizer { seconds }
    } else if let Some(ticks) = dump_ticks {
        CliAction::DumpTelemetry {
            ticks,
            provider_override,
            debug_sensors,
        }
    } else {
        CliAction::RunGui { debug_desktop }
    }
}

fn fmt_bytes(bytes: u64, binary: bool) -> String {
    let unit_base: f64 = if binary { 1024.0 } else { 1000.0 };
    const UNITS: &[&str] = &["B", "KB", "MB", "GB", "TB"];
    let mut val = bytes as f64;
    let mut idx = 0usize;
    while val >= unit_base && idx + 1 < UNITS.len() {
        val /= unit_base;
        idx += 1;
    }
    if idx == 0 {
        format!("{bytes} B")
    } else {
        format!("{val:.2} {}", UNITS[idx])
    }
}

fn fmt_rate(bps: f64, binary: bool) -> String {
    let k = if binary { 1024.0 } else { 1000.0 };
    let m = k * k;
    let g = m * k;
    if bps >= g {
        format!("{:.2} GB/s", bps / g)
    } else if bps >= m {
        format!("{:.2} MB/s", bps / m)
    } else if bps >= k {
        format!("{:.1} {}", bps / k, if binary { "KB/s" } else { "kB/s" })
    } else {
        format!("{:.0} B/s", bps)
    }
}

pub fn run_dump_telemetry(
    ticks: u32,
    provider_override: Option<SensorProvider>,
    debug_sensors: bool,
) -> i32 {
    let cfg_path = default_config_path();
    let mut cfg = Config::load_or_default(&cfg_path).unwrap_or_else(|err| {
        eprintln!("[config] failed to load {}: {err:#}; using defaults", cfg_path.display());
        Config::default()
    });
    if let Some(p) = provider_override {
        cfg.sys_sensor_provider = p;
    }

    println!(
        "SlateHUD telemetry dump ({ticks} ticks @ 1 Hz) | provider={} shm_enabled={} lhm_enabled={} ping_enabled={} reset_hour={:02}:00",
        cfg.sys_sensor_provider.as_str(),
        cfg.external_sensors_enabled(),
        cfg.lhm_http_enabled(),
        cfg.net_ping_enabled,
        cfg.daily_reset_hour
    );

    let mut engine = TelemetryEngine::new();
    let mut battery_mon = BatteryMonitor::new();
    let mut net_mon = NetworkMonitor::new();
    let mut usage = UsageTracker::new(default_cache_dir(), cfg.daily_reset_hour);

    // Prime CPU/disk/network baselines so tick 1 already prints realistic rates.
    let init_batt = battery_mon.poll();
    let _ = engine.poll_with_options(
        &cfg,
        init_batt.has_battery && !init_batt.on_ac,
        TelemetryPollOptions::all(false),
    );
    let _ = net_mon.poll(false, None);
    thread::sleep(Duration::from_secs(1));

    for tick in 1..=ticks {
        let now_unix = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        let boot_unix = system_boot_unix_secs();
        let local_now = Zoned::now();

        let batt = battery_mon.poll();
        let on_battery = batt.has_battery && !batt.on_ac;
        let reading = engine.poll_with_options(
            &cfg,
            on_battery,
            TelemetryPollOptions::all(debug_sensors),
        );
        let ping_ms = if cfg.net_ping_enabled {
            icmp_ping_ipv4(cfg.effective_ping_host())
        } else {
            None
        };
        let (net, net_raw) = net_mon.poll(tick == 1, ping_ms);
        let disk_raw = disk_raw_map(&reading.disks.drives);
        let u = usage.step(now_unix, boot_unix, &local_now, &disk_raw, &net_raw, 1.0);

        println!("\n--- Tick {tick}/{ticks} (usage day {}) ---", u.usage_date);
        if debug_sensors {
            println!("  [sensor] {}", reading.diagnostics.nvml);
            println!("  [sensor] {}", reading.diagnostics.hwinfo);
            println!("  [sensor] {}", reading.diagnostics.afterburner);
            println!("  [sensor] {}", reading.diagnostics.lhm);
        }

        let cpu_temp = reading
            .cpu
            .temp_c
            .map(|t| {
                format!(
                    "{t:.1} C [{}]",
                    reading.cpu.temp_source.map(|s| s.as_str()).unwrap_or("?")
                )
            })
            .unwrap_or_else(|| "n/a".to_string());
        let cpu_pwr = reading
            .cpu
            .power_w
            .map(|w| {
                format!(
                    "{w:.1} W [{}]",
                    reading.cpu.power_source.map(|s| s.as_str()).unwrap_or("?")
                )
            })
            .unwrap_or_else(|| "n/a".to_string());
        println!(
            "CPU: {:.1}% | Temp: {} | Power: {}",
            reading.cpu.usage_pct, cpu_temp, cpu_pwr
        );

        match &reading.gpu {
            Some(g) if g.paused_on_battery => {
                println!("GPU: paused on battery (sys_gpu_battery_saver=true)");
            }
            Some(g) => {
                let vram = match (g.vram_used_mib, g.vram_total_mib) {
                    (Some(used), Some(total)) => format!("{used} / {total} MiB"),
                    _ => "n/a".to_string(),
                };
                let temp = g
                    .temp_c
                    .map(|t| format!("{t:.0} C"))
                    .unwrap_or_else(|| "n/a".to_string());
                let pwr = g
                    .power_w
                    .map(|w| format!("{w:.0} W"))
                    .unwrap_or_else(|| "n/a".to_string());
                let fan = g
                    .fan_value
                    .map(|f| format!("{f} {}", g.fan_unit))
                    .unwrap_or_else(|| "n/a".to_string());
                println!(
                    "GPU [{}]: {:.0}% | Temp: {} | Power: {} | VRAM: {} | Fan: {}",
                    g.source.map(|s| s.as_str()).unwrap_or("?"),
                    g.usage_pct,
                    temp,
                    pwr,
                    vram,
                    fan
                );
            }
            None => println!("GPU: unavailable"),
        }

        let pf_text = reading
            .pagefile
            .as_ref()
            .map(|p| {
                format!(
                    "{:.1}% ({} / {})",
                    p.pct,
                    fmt_bytes(p.used_bytes, true),
                    fmt_bytes(p.total_bytes, true)
                )
            })
            .unwrap_or_else(|| "unavailable".to_string());
        println!(
            "RAM: {:.1}% ({} / {}) | Pagefile: {}",
            reading.ram.pct,
            fmt_bytes(reading.ram.used_bytes, true),
            fmt_bytes(reading.ram.total_bytes, true),
            pf_text
        );

        let drive_parts: Vec<String> = reading
            .disks
            .drives
            .iter()
            .map(|d| {
                format!(
                    "{} {} free / {} (R {} W {})",
                    d.letter,
                    fmt_bytes(d.free_bytes, cfg.disk_binary_units),
                    fmt_bytes(d.total_bytes, cfg.disk_binary_units),
                    fmt_rate(d.read_rate_bps, cfg.disk_binary_units),
                    fmt_rate(d.write_rate_bps, cfg.disk_binary_units)
                )
            })
            .collect();
        println!(
            "Disks: {} | Total R {} W {} | S: {}/{} | D: {}/{}",
            drive_parts.join(" ; "),
            fmt_rate(reading.disks.total_read_rate_bps, cfg.disk_binary_units),
            fmt_rate(reading.disks.total_write_rate_bps, cfg.disk_binary_units),
            fmt_bytes(u.session_disk_read, cfg.disk_binary_units),
            fmt_bytes(u.session_disk_write, cfg.disk_binary_units),
            fmt_bytes(u.day_disk_read, cfg.disk_binary_units),
            fmt_bytes(u.day_disk_write, cfg.disk_binary_units)
        );

        let wan_v4 = net
            .wan
            .ipv4
            .as_deref()
            .map(mask_ipv4)
            .unwrap_or_else(|| "n/a".to_string());
        let wan_v6 = net.wan.ipv6.as_deref().unwrap_or("n/a");
        let ping_text = if cfg.net_ping_enabled {
            net.ping_ms
                .map(|ms| format!("{ms} ms ({})", cfg.effective_ping_host()))
                .unwrap_or_else(|| "timeout".to_string())
        } else {
            "disabled".to_string()
        };
        println!(
            "Net [{}]: Down {} Up {} | LAN4: {} LAN6: {} | WAN4(masked): {} WAN6: {}",
            if net.adapter_alias.is_empty() {
                "none"
            } else {
                &net.adapter_alias
            },
            fmt_rate(net.down_rate_bps, cfg.disk_binary_units),
            fmt_rate(net.up_rate_bps, cfg.disk_binary_units),
            net.lan_ipv4.as_deref().unwrap_or("n/a"),
            net.lan_ipv6.as_deref().unwrap_or("n/a"),
            wan_v4,
            wan_v6
        );
        println!(
            "Net Meta: VPN: {} | DNS: {} ({}) | Ping: {} | S: {}/{} | D: {}/{}",
            net.vpn_label.as_deref().unwrap_or("none"),
            if net.dns.friendly_label.is_empty() {
                "n/a"
            } else {
                &net.dns.friendly_label
            },
            net.dns.mode.as_str(),
            ping_text,
            fmt_bytes(u.session_net_rx, cfg.disk_binary_units),
            fmt_bytes(u.session_net_tx, cfg.disk_binary_units),
            fmt_bytes(u.day_net_rx, cfg.disk_binary_units),
            fmt_bytes(u.day_net_tx, cfg.disk_binary_units)
        );

        if batt.has_battery {
            let pct = batt
                .percent
                .map(|p| format!("{p}%"))
                .unwrap_or_else(|| "n/a".to_string());
            let health = batt
                .health_pct
                .map(|h| format!("{h}%"))
                .unwrap_or_else(|| "n/a".to_string());
            let wear = batt
                .wear_pct
                .map(|w| format!("{w}%"))
                .unwrap_or_else(|| "n/a".to_string());
            let rate = batt
                .rate_mw
                .map(|mw| format!("{:.2} W", f64::from(mw) / 1000.0))
                .unwrap_or_else(|| "n/a".to_string());
            let status = if batt.charging {
                "Charging"
            } else if batt.on_ac {
                "AC"
            } else {
                "Discharging"
            };
            println!(
                "Battery: {pct} ({status}) | Health: {health} Wear: {wear} | Rate: {rate} | PowerMode: {}",
                batt.power_mode.as_str()
            );
        } else {
            println!(
                "Battery: none (desktop auto-hide) | PowerMode: {}",
                batt.power_mode.as_str()
            );
        }

        if tick < ticks {
            thread::sleep(Duration::from_secs(1));
        }
    }

    0
}

pub fn run_apply_dns(
    adapter: &str,
    mode: &str,
    primary: Option<&str>,
    secondary: Option<&str>,
) -> i32 {
    match apply_dns_command(adapter, mode, primary, secondary) {
        Ok(()) => {
            println!("DNS updated successfully for '{adapter}' ({mode}).");
            0
        }
        Err(err) => {
            eprintln!("DNS update failed: {err}");
            1
        }
    }
}

pub fn run_dry_run_migrate(skin_dir: &Path) -> i32 {
    let report = inspect_rainmeter_dir(skin_dir);
    println!("=== Dry-Run Migration Report (Read-Only) ===");
    println!("Skin dir: {}", report.skin_dir);
    println!(
        "Disk CSV: exists={} rows={} range={:?}..{:?} path={}",
        report.disk_history.exists,
        report.disk_history.rows,
        report.disk_history.first_date,
        report.disk_history.last_date,
        report.disk_history.path
    );
    println!(
        "Net  CSV: exists={} rows={} range={:?}..{:?} path={}",
        report.net_history.exists,
        report.net_history.rows,
        report.net_history.first_date,
        report.net_history.last_date,
        report.net_history.path
    );
    for p in &report.notes_pages {
        if p.exists {
            println!(
                "Notes Page{}: encoding={} title={:?} items={}",
                p.page, p.encoding, p.title, p.non_empty_items
            );
        } else {
            println!("Notes Page{}: missing", p.page);
        }
    }
    println!(
        "Apps/Preferences.txt: {} entries ({} favorites, {} hidden)",
        report.app_prefs.len(),
        report.app_prefs.iter().filter(|a| a.favorite).count(),
        report.app_prefs.iter().filter(|a| a.hidden).count()
    );
    println!(
        "Games/Favorites.txt: {} entries ({} legacy format)",
        report.game_favorites.len(),
        report.game_favorites.iter().filter(|g| g.legacy_format).count()
    );
    println!(
        "Games/Preferences.txt: {} entries ({} hidden)",
        report.game_prefs.len(),
        report.game_prefs.iter().filter(|g| g.hidden).count()
    );
    println!("Games/Recent.txt: {} entries", report.game_recents.len());
    println!("Games/Overrides.txt: {} rules", report.game_overrides.len());
    for (idx, rule) in report.game_overrides.iter().enumerate() {
        println!(
            "  [{idx}] match={:?} title={:?} cat={:?} exe={:?}",
            rule.matcher, rule.display_title, rule.category, rule.custom_exe_or_uri
        );
    }
    if !report.warnings.is_empty() {
        println!("Warnings ({}):", report.warnings.len());
        for w in &report.warnings {
            println!("  - {w}");
        }
    }
    println!("No files were modified.");
    0
}

pub fn run_dump_media(ticks: u32) -> i32 {
    let cache_dir = default_cache_dir();
    println!(
        "SlateHUD media dump ({ticks} ticks @ 1 Hz) | cache={}",
        cache_dir.display()
    );

    let media = MediaEngine::start(cache_dir);
    let audio = match AudioController::start() {
        Ok(ctrl) => Some(ctrl),
        Err(err) => {
            eprintln!("[audio] Core Audio unavailable: {err:#}");
            None
        }
    };

    // Give the WinRT SMTC worker a moment to fetch initial sessions & thumbnail.
    thread::sleep(Duration::from_millis(450));

    for tick in 1..=ticks {
        let snap = media.snapshot();
        println!("\n--- Tick {tick}/{ticks} ---");
        println!(
            "Player: {} ({}) | locked={} | sessions={}",
            if snap.player_name.is_empty() {
                "none"
            } else {
                &snap.player_name
            },
            if snap.player_id.is_empty() {
                "-"
            } else {
                &snap.player_id
            },
            snap.locked,
            snap.session_count
        );
        if !snap.sessions.is_empty() {
            for (idx, s) in snap.sessions.iter().enumerate() {
                println!(
                    "  [{idx}] {} ({}) | playing={} music={} current={}",
                    s.friendly_name, s.id, s.playing, s.is_music, s.is_current
                );
            }
        }
        println!(
            "Track: {} - {} | Album: {}",
            snap.artist,
            snap.title,
            if snap.album.is_empty() {
                "-"
            } else {
                &snap.album
            }
        );
        println!(
            "State: {} | Timeline: {} / {} ({}%) | Shuffle={} (can_shuffle={}) Repeat={} (can_repeat={}) | Caps(prev={},pp={},next={},seek={},shuf={},rep={})",
            snap.state.as_str(),
            format_duration_ms(snap.position_ms),
            format_duration_ms(snap.duration_ms),
            snap.progress_pct,
            snap.shuffle,
            snap.can_shuffle,
            snap.repeat.as_str(),
            snap.can_repeat,
            snap.caps.previous,
            snap.caps.play_pause,
            snap.caps.next,
            snap.caps.seek,
            snap.caps.shuffle,
            snap.caps.repeat
        );
        let cover_str = snap
            .cover_path
            .as_ref()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| "none".to_string());
        let accent_str = snap
            .cover_accent
            .map(|[r, g, b]| format!("rgb({r},{g},{b})"))
            .unwrap_or_else(|| "none".to_string());
        println!("Cover: {cover_str} | Accent: {accent_str}");

        if let Some(ref ctrl) = audio {
            let ep = ctrl.state();
            println!(
                "Audio: {} | Volume: {}% | Muted: {}",
                ep.device_name,
                ep.volume_percent(),
                ep.muted
            );
        } else {
            println!("Audio: unavailable");
        }

        if tick < ticks {
            thread::sleep(Duration::from_secs(1));
        }
    }

    0
}

pub fn run_dump_visualizer(seconds: u32) -> i32 {
    let mut battery_mon = BatteryMonitor::new();
    let batt = battery_mon.poll();
    let on_battery = batt.has_battery && !batt.on_ac;

    println!(
        "SlateHUD visualizer dump ({seconds} s) | on_battery={on_battery} | Test: play -> pause (Idle after 2s, drops loopback) -> resume"
    );

    let engine = VisualizerEngine::start(on_battery, true);
    thread::sleep(Duration::from_millis(120));
    let start = Instant::now();
    let duration = Duration::from_secs(u64::from(seconds));
    let mut last_mode = None;
    let mut last_loopback = None;
    let mut last_device = String::new();
    let mut last_battery_check = Instant::now();

    while start.elapsed() < duration {
        if last_battery_check.elapsed() >= Duration::from_secs(2) {
            last_battery_check = Instant::now();
            let b = battery_mon.poll();
            engine.set_power_state(b.has_battery && !b.on_ac, true);
        }

        let snap = engine.snapshot();
        if last_mode != Some(snap.mode)
            || last_loopback != Some(snap.loopback_active)
            || last_device != snap.device_name
        {
            if last_mode.is_some() {
                println!();
            }
            println!(
                "[{:5.2}s] MODE={} LOOPBACK={} FPS={:?} SR={}Hz DEV={}",
                start.elapsed().as_secs_f64(),
                snap.mode.as_str(),
                if snap.loopback_active { "CAP" } else { "OFF" },
                snap.target_fps,
                snap.sample_rate,
                snap.device_name
            );
            last_mode = Some(snap.mode);
            last_loopback = Some(snap.loopback_active);
            last_device = snap.device_name.clone();
        }

        let bars = render_ascii_bars(&snap.bands);
        print!(
            "\r[{:5.1}s] {:9} {} peak={:.4} [{}]",
            start.elapsed().as_secs_f64(),
            snap.mode.as_str(),
            if snap.loopback_active { "CAP" } else { "OFF" },
            snap.peak,
            bars
        );
        let _ = io::stdout().flush();

        thread::sleep(Duration::from_millis(60));
    }
    println!();
    0
}

fn default_legacy_rainmeter_skin_dir() -> Option<PathBuf> {
    let profile = std::env::var_os("USERPROFILE")?;
    let p = PathBuf::from(profile).join(r"Documents\Rainmeter\Skins\SlateHUD");
    p.is_dir().then_some(p)
}

pub fn run_scan_apps(auto_import: bool) -> i32 {
    let cfg = Config::load_or_default(&default_config_path()).unwrap_or_default();
    let mut opts = AppScanOptions {
        source_mode: cfg.apps_source_mode,
        include_store: cfg.apps_include_store,
        auto_import,
        ..Default::default()
    };

    if let Some(skin_dir) = default_legacy_rainmeter_skin_dir() {
        let settings = read_legacy_scan_settings(&skin_dir.join("@Resources"));
        if let Some(gf) = settings.games_folder {
            opts.games_folder = gf;
        }
        opts.extra_game_folders = settings.extra_games_folders;
        opts.excluded_drives = settings.excluded_drives;
        opts.xxmi_launcher = settings.xxmi_launcher;
        opts.desktop_tidy = settings.desktop_tidy;

        let csv = skin_dir.join(r"Apps\Shortcuts.csv");
        if csv.is_file() {
            opts.shortcuts_csv_path = Some(csv);
        }
        let prefs = skin_dir.join(r"Apps\Preferences.txt");
        if prefs.is_file() {
            opts.preferences_path = Some(prefs);
        }
    }

    match scan_apps(&opts) {
        Ok(report) => {
            let total_icons = report.icon_hits + report.icon_fallbacks;
            let hit_pct = if total_icons > 0 {
                (report.icon_hits as f64 / total_icons as f64) * 100.0
            } else {
                0.0
            };
            println!(
                "=== Apps Hub Scan ({} ms) | auto_import={} ===",
                report.elapsed_ms, auto_import
            );
            println!(
                "Total apps: {} | Hidden: {} | Imported: {} | Rolled back: {}",
                report.apps.len(),
                report.apps.iter().filter(|a| a.hidden).count(),
                report.imported_count,
                report.rolled_back
            );
            print!("By category:");
            for &cat in AppCategory::ALL {
                let count = report.counts_by_category.get(&cat).copied().unwrap_or(0);
                print!(" {}={count}", cat.as_str());
            }
            println!();
            println!(
                "Favorites ({}/8): {}",
                report.favorite_keys.len(),
                report
                    .favorite_keys
                    .iter()
                    .filter_map(|k| report.apps.iter().find(|a| &a.key == k))
                    .map(|a| a.label.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            );
            println!(
                "Icons: {}/{} hit ({:.1}%) | fallbacks={} | cache={}",
                report.icon_hits,
                total_icons,
                hit_pct,
                report.icon_fallbacks,
                report.icon_cache_dir.display()
            );
            if !report.warnings.is_empty() {
                println!("Warnings ({}):", report.warnings.len());
                for w in &report.warnings {
                    println!("  - {w}");
                }
            }
            0
        }
        Err(err) => {
            eprintln!("Apps scan failed: {err:#}");
            1
        }
    }
}

pub fn run_scan_games(no_network: bool) -> i32 {
    let mut opts = GameScanOptions {
        no_network,
        ..Default::default()
    };

    if let Some(skin_dir) = default_legacy_rainmeter_skin_dir() {
        let settings = read_legacy_scan_settings(&skin_dir.join("@Resources"));
        if let Some(gf) = settings.games_folder {
            opts.games_root = gf;
        }
        opts.extra_game_roots = settings.extra_games_folders;
        opts.excluded_drives = settings.excluded_drives;
        opts.xxmi_launcher = settings.xxmi_launcher;
        opts.favorite_limit = settings.game_favorite_limit;

        let ov = skin_dir.join(r"Games\Overrides.txt");
        if ov.is_file() {
            opts.overrides_path = Some(ov);
        }
        let favs = skin_dir.join(r"Games\Favorites.txt");
        if favs.is_file() {
            opts.favorites_path = Some(favs);
        }
        let prefs = skin_dir.join(r"Games\Preferences.txt");
        if prefs.is_file() {
            opts.preferences_path = Some(prefs);
        }
        let recent = skin_dir.join(r"Games\Recent.txt");
        if recent.is_file() {
            opts.recent_path = Some(recent);
        }
    }

    match scan_games(&opts) {
        Ok(report) => {
            let total_icons = report.icon_hits + report.icon_fallbacks;
            let hit_pct = if total_icons > 0 {
                (report.icon_hits as f64 / total_icons as f64) * 100.0
            } else {
                0.0
            };
            println!(
                "=== Game Hub Scan ({} ms) | no_network={} ===",
                report.elapsed_ms, no_network
            );
            println!(
                "Total games: {} | Available: {} | Hidden: {} | Overrides applied: {}",
                report.games.len(),
                report.games.iter().filter(|g| g.available).count(),
                report.games.iter().filter(|g| g.hidden).count(),
                report.overrides_applied
            );
            print!("By source:");
            for kind in [
                GameSourceKind::Steam,
                GameSourceKind::Epic,
                GameSourceKind::Riot,
                GameSourceKind::Gog,
                GameSourceKind::Ubisoft,
                GameSourceKind::BattleNet,
                GameSourceKind::Xbox,
                GameSourceKind::HoYo,
                GameSourceKind::Standalone,
                GameSourceKind::Desktop,
                GameSourceKind::Manual,
            ] {
                let count = report.counts_by_source.get(&kind).copied().unwrap_or(0);
                print!(" {}={count}", kind.as_str());
            }
            println!();
            print!("By category:");
            for cat in [
                GameCategory::Rpg,
                GameCategory::Action,
                GameCategory::Strategy,
                GameCategory::Other,
            ] {
                let count = report.counts_by_category.get(&cat).copied().unwrap_or(0);
                print!(" {}={count}", cat.as_str());
            }
            println!();
            println!("Platforms / Rail ({}):", report.platforms.len());
            for p in &report.platforms {
                let icon_status = if p.icon_is_fallback {
                    "fallback"
                } else {
                    "cached"
                };
                println!(
                    "  - {:18} available={:<5} icon={}",
                    p.title, p.available, icon_status
                );
            }
            let fav_titles: Vec<String> = report
                .favorites
                .iter()
                .map(|id| {
                    report
                        .games
                        .iter()
                        .find(|g| g.id.eq_ignore_ascii_case(id))
                        .map(|g| g.title.clone())
                        .or_else(|| {
                            report
                                .platforms
                                .iter()
                                .find(|p| p.id.eq_ignore_ascii_case(id))
                                .map(|p| p.title.clone())
                        })
                        .unwrap_or_else(|| id.clone())
                })
                .collect();
            println!(
                "Favorites ({}/{}): {}",
                report.favorites.len(),
                opts.favorite_limit,
                fav_titles.join(", ")
            );
            println!(
                "Icons: {}/{} hit ({:.1}%) | fallbacks={} | cache={}",
                report.icon_hits,
                total_icons,
                hit_pct,
                report.icon_fallbacks,
                report.icon_cache_dir.display()
            );
            if !report.warnings.is_empty() {
                println!("Warnings ({}):", report.warnings.len());
                for w in &report.warnings {
                    println!("  - {w}");
                }
            }
            0
        }
        Err(err) => {
            eprintln!("Game scan failed: {err:#}");
            1
        }
    }
}

pub fn run_dump_notes() -> i32 {
    let cfg = Config::load_or_default(&default_config_path()).unwrap_or_default();
    let local_now = Zoned::now();
    let today = notes_day(cfg.daily_reset_hour, &local_now);
    let notes_path = default_notes_path();
    let legacy_dir = default_legacy_rainmeter_skin_dir().map(|d| d.join(r"Notes\Data"));

    let (doc, source) = match load_notes_readonly(&notes_path, legacy_dir.as_deref()) {
        Ok(res) => res,
        Err(err) => {
            eprintln!("Failed to inspect notes: {err:#}");
            return 1;
        }
    };

    let rollover = doc.preview_rollover(&today);
    println!(
        "=== Notes Dump (read-only) | source={} | active_page={} | reset_hour={:02}:00 | day={} ===",
        source.as_str(),
        doc.active_page,
        cfg.daily_reset_hour,
        today
    );
    println!(
        "Rollover preview: initialized_days={} reset_completed={}",
        rollover.initialized_days, rollover.reset_completed
    );

    for page in &doc.pages {
        println!(
            "\n[Page {}] {} (items={}, done={}, daily={})",
            page.page,
            page.title,
            page.non_empty_count(),
            page.completed_count(),
            page.daily_count()
        );
        for (i, item) in page.items.iter().enumerate() {
            let mark = if item.completed { "x" } else { " " };
            let daily = if item.daily {
                format!(" [DAILY day={}]", if item.daily_day.is_empty() { "-" } else { &item.daily_day })
            } else {
                String::new()
            };
            let text = if item.text.is_empty() {
                "<empty>"
            } else {
                &item.text
            };
            println!("  {}. [{mark}] {text}{daily}", i + 1);
        }
    }

    // Isolated round-trip test in temp dir (never touches Rainmeter or live notes.json).
    let tmp_dir = std::env::temp_dir().join(format!("slatehud_notes_cli_{}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp_dir);
    let tmp_json = tmp_dir.join("notes.json");
    let test_res = (|| -> anyhow::Result<()> {
        let mut store = NotesStore::load_or_import(tmp_json.clone(), None, cfg.daily_reset_hour, &local_now)?;
        store.edit(1, 1, "Daily check-in", &local_now)?;
        store.toggle_daily(1, 1, &local_now)?;
        store.toggle(1, 1)?;
        store.edit(1, 2, "One-time done", &local_now)?;
        store.toggle(1, 2)?;
        let cleared = store.clear_completed(1)?;
        anyhow::ensure!(cleared == 1, "expected 1 cleared one-time item, got {cleared}");
        anyhow::ensure!(
            store.document().pages[0].items[0].text == "Daily check-in",
            "daily task must survive clear_completed"
        );
        anyhow::ensure!(store.undo()?, "undo swap should succeed");
        anyhow::ensure!(
            store.document().pages[0].items[1].text == "One-time done",
            "undo should restore cleared one-time task"
        );
        anyhow::ensure!(store.undo()?, "redo swap should succeed");
        anyhow::ensure!(
            store.document().pages[0].items[1].is_empty(),
            "second undo should swap back"
        );
        let reloaded = NotesStore::load_or_import(tmp_json, None, cfg.daily_reset_hour, &local_now)?;
        anyhow::ensure!(
            reloaded.document() == store.document(),
            "persisted JSON round-trip mismatch"
        );
        Ok(())
    })();
    let _ = fs::remove_dir_all(&tmp_dir);

    match test_res {
        Ok(()) => {
            println!("\nRound-trip self-test: PASS (edit, daily, clear_completed, undo swap, JSON reload)");
            0
        }
        Err(err) => {
            eprintln!("\nRound-trip self-test: FAIL: {err:#}");
            1
        }
    }
}

pub fn run_install_shortcut() -> i32 {
    match install_start_menu_shortcut() {
        Ok(path) => {
            println!("Start Menu shortcut installed: {}", path.display());
            0
        }
        Err(err) => {
            eprintln!("Failed to install Start Menu shortcut: {err:#}");
            1
        }
    }
}

pub fn run_uninstall_shortcut() -> i32 {
    match remove_start_menu_shortcut() {
        Ok(true) => {
            println!("Start Menu shortcut removed.");
            0
        }
        Ok(false) => {
            println!("Start Menu shortcut was not installed.");
            0
        }
        Err(err) => {
            eprintln!("Failed to remove Start Menu shortcut: {err:#}");
            1
        }
    }
}

pub fn help_text() -> &'static str {
    concat!(
        "SlateHUD Native Desktop Suite\n\n",
        "USAGE:\n",
        "  SlateHUD.exe [FLAG]\n\n",
        "FLAGS:\n",
        "  (none)                                              Launch the desktop HUD (focuses Settings if already running)\n",
        "  --debug-desktop                                     Launch GUI with desktop z-order, Win+D, and fullscreen logs\n",
        "  --quit                                              Gracefully shut down a running SlateHUD instance and wait for exit\n",
        "  --dump-telemetry [ticks] [--provider <p>] [--debug-sensors]\n",
        "                                                      Poll CPU/GPU/RAM/Pagefile/Disks/Net/Battery at 1 Hz\n",
        "                                                      (<p> = auto|hwinfo|afterburner|lhm|nvml)\n",
        "  --dump-media [ticks]                                Dump WinRT SMTC sessions, cover art, and Core Audio volume\n",
        "  --dump-visualizer [seconds]                         Live ASCII WASAPI loopback visualizer probe\n",
        "  --scan-apps [--import | --no-import]                Run Apps Hub scanner\n",
        "  --scan-games [--no-network]                         Run Game Hub scanner\n",
        "  --dump-notes                                        Read-only Notes dump + isolated temp round-trip self-test\n",
        "  --dry-run-migrate <rainmeter_skin_dir>              Read-only inspection of legacy Rainmeter SlateHUD data\n",
        "  --install-shortcut                                  Install Start Menu shortcut (SlateHUD.lnk)\n",
        "  --uninstall-shortcut                                Remove Start Menu shortcut (SlateHUD.lnk)\n",
        "  --apply-dns <adapter> <mode> [primary] [secondary]  Internal elevated DNS update helper\n",
        "  -h, --help                                          Show this help message"
    )
}

pub fn run_help() -> i32 {
    println!("{}", help_text());
    0
}

pub fn run_quit() -> i32 {
    if signal_existing_instance_quit() {
        let _ = wait_for_single_instance_release(3000);
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| (*s).to_string()).collect()
    }

    #[test]
    fn parse_cli_recognizes_quit_and_help() {
        assert_eq!(parse_cli(&args(&["SlateHUD.exe", "--quit"])), CliAction::Quit);
        assert_eq!(parse_cli(&args(&["SlateHUD.exe", "--help"])), CliAction::Help);
        assert_eq!(parse_cli(&args(&["SlateHUD.exe", "-h"])), CliAction::Help);
        assert_eq!(
            parse_cli(&args(&["SlateHUD.exe"])),
            CliAction::RunGui {
                debug_desktop: false
            }
        );
    }

    #[test]
    fn help_text_documents_quit_and_core_flags() {
        let help = help_text();
        assert!(help.contains("--quit"));
        assert!(help.contains("--help"));
        assert!(help.contains("--debug-desktop"));
        assert!(help.contains("--install-shortcut"));
        assert!(help.contains("--uninstall-shortcut"));
    }
}
