#![forbid(unsafe_code)]
#![cfg_attr(all(not(debug_assertions), target_os = "windows"), windows_subsystem = "windows")]

mod app;
mod cli;
mod menu;
mod quick_note;
mod settings;
mod state;
mod text_input;
mod theme;
mod updater;
mod widgets;

fn main() {
    let args: Vec<String> = std::env::args().collect();
    match cli::parse_cli(&args) {
        cli::CliAction::RunGui { debug_desktop } => {
            let instance_guard = match slate_win32::SingleInstanceGuard::acquire(
                slate_win32::SINGLE_INSTANCE_MUTEX_NAME,
            ) {
                Ok(Some(guard)) => Some(guard),
                Ok(None) => {
                    let _ = slate_win32::notify_running_instance_open_settings();
                    return;
                }
                Err(err) => {
                    slate_win32::attach_parent_console();
                    eprintln!("[slate-app] single-instance mutex check failed: {err:#}");
                    None
                }
            };
            if let Ok(current_exe) = std::env::current_exe() {
                slate_win32::cleanup_stale_portable_old(&current_exe);
            }
            app::run_shell(debug_desktop, instance_guard);
        }
        cli::CliAction::Quit => {
            std::process::exit(cli::run_quit());
        }
        cli::CliAction::Help => {
            slate_win32::attach_parent_console();
            std::process::exit(cli::run_help());
        }
        cli::CliAction::DumpTelemetry {
            ticks,
            provider_override,
            debug_sensors,
        } => {
            slate_win32::attach_parent_console();
            std::process::exit(cli::run_dump_telemetry(
                ticks,
                provider_override,
                debug_sensors,
            ));
        }
        cli::CliAction::DumpMedia { ticks } => {
            slate_win32::attach_parent_console();
            std::process::exit(cli::run_dump_media(ticks));
        }
        cli::CliAction::DumpVisualizer { seconds } => {
            slate_win32::attach_parent_console();
            std::process::exit(cli::run_dump_visualizer(seconds));
        }
        cli::CliAction::ScanApps { auto_import } => {
            slate_win32::attach_parent_console();
            std::process::exit(cli::run_scan_apps(auto_import));
        }
        cli::CliAction::ScanGames { no_network } => {
            slate_win32::attach_parent_console();
            std::process::exit(cli::run_scan_games(no_network));
        }
        cli::CliAction::DumpNotes => {
            slate_win32::attach_parent_console();
            std::process::exit(cli::run_dump_notes());
        }
        cli::CliAction::InstallShortcut => {
            slate_win32::attach_parent_console();
            std::process::exit(cli::run_install_shortcut());
        }
        cli::CliAction::UninstallShortcut => {
            slate_win32::attach_parent_console();
            std::process::exit(cli::run_uninstall_shortcut());
        }
        cli::CliAction::ApplyDns {
            adapter,
            mode,
            primary,
            secondary,
        } => {
            slate_win32::attach_parent_console();
            std::process::exit(cli::run_apply_dns(
                &adapter,
                &mode,
                primary.as_deref(),
                secondary.as_deref(),
            ));
        }
        cli::CliAction::DryRunMigrate { skin_dir } => {
            slate_win32::attach_parent_console();
            std::process::exit(cli::run_dry_run_migrate(&skin_dir));
        }
        cli::CliAction::UsageError(msg) => {
            slate_win32::attach_parent_console();
            eprintln!("{msg}");
            std::process::exit(2);
        }
    }
}
