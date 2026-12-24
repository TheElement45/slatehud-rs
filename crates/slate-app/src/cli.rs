use std::io::{self, Write as _};
use std::path::PathBuf;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use jiff::Zoned;
use slate_core::{
    Config, SensorProvider, UsageTracker, default_cache_dir, default_config_path,
    format_duration_ms, inspect_rainmeter_dir, mask_ipv4, render_ascii_bars,
};
use slate_win32::{
    AudioController, BatteryMonitor, MediaEngine, NetworkMonitor, TelemetryEngine,
    VisualizerEngine, apply_dns_command, system_boot_unix_secs, telemetry::disk_raw_map,
};

pub enum CliAction {
    RunGui { debug_desktop: bool },
    DumpTelemetry {
        ticks: u32,
        provider_override: Option<SensorProvider>,
        debug_sensors: bool,
    },
    DumpMedia { ticks: u32 },
    DumpVisualizer { seconds: u32 },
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

    if let Some(ticks) = dump_media_ticks {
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
    let (unit_base, units): (f64, &[&str]) = if binary {
        (1024.0, &["B", "KiB", "MiB", "GiB", "TiB"])
    } else {
        (1000.0, &["B", "KB", "MB", "GB", "TB"])
    };
    let mut val = bytes as f64;
    let mut idx = 0usize;
    while val >= unit_base && idx + 1 < units.len() {
        val /= unit_base;
        idx += 1;
    }
    if idx == 0 {
        format!("{bytes} B")
    } else {
        format!("{val:.2} {}", units[idx])
    }
}

fn fmt_rate(bps: f64) -> String {
    if bps >= 1_048_576.0 {
        format!("{:.2} MiB/s", bps / 1_048_576.0)
    } else if bps >= 1024.0 {
        format!("{:.1} KiB/s", bps / 1024.0)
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
    let _ = engine.poll(&cfg, init_batt.has_battery && !init_batt.on_ac);
    let _ = net_mon.poll(&cfg, false);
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
        let reading = engine.poll(&cfg, on_battery);
        let (net, net_raw) = net_mon.poll(&cfg, tick == 1);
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
                    fmt_rate(d.read_rate_bps),
                    fmt_rate(d.write_rate_bps)
                )
            })
            .collect();
        println!(
            "Disks: {} | Total R {} W {} | S: {}/{} | D: {}/{}",
            drive_parts.join(" ; "),
            fmt_rate(reading.disks.total_read_rate_bps),
            fmt_rate(reading.disks.total_write_rate_bps),
            fmt_bytes(u.session_disk_read, true),
            fmt_bytes(u.session_disk_write, true),
            fmt_bytes(u.day_disk_read, true),
            fmt_bytes(u.day_disk_write, true)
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
            fmt_rate(net.down_rate_bps),
            fmt_rate(net.up_rate_bps),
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
            fmt_bytes(u.session_net_rx, true),
            fmt_bytes(u.session_net_tx, true),
            fmt_bytes(u.day_net_rx, true),
            fmt_bytes(u.day_net_tx, true)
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

pub fn run_dry_run_migrate(skin_dir: &PathBuf) -> i32 {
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
            "State: {} | Timeline: {} / {} ({}%) | Shuffle={} Repeat={} | Caps(prev={},pp={},next={},seek={},shuf={},rep={})",
            snap.state.as_str(),
            format_duration_ms(snap.position_ms),
            format_duration_ms(snap.duration_ms),
            snap.progress_pct,
            snap.shuffle,
            snap.repeat.as_str(),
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
