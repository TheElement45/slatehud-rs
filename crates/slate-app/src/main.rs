#![forbid(unsafe_code)]
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod cards;
mod cli;

use std::cell::RefCell;
use std::rc::Rc;
use std::thread;

use crossbeam_channel::select;
use gpui::{
    App, AsyncApp, Bounds, Entity, QuitMode, Window, WindowBackgroundAppearance, WindowBounds,
    WindowKind, WindowOptions, point, prelude::*, px, size,
};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use slate_core::DisplayEvent;
use slate_win32::{
    DesktopWidgetPin, DisplayProbe, SystemTray, TrayEvent, ensure_per_monitor_dpi_v2,
    repin_all_widgets,
};

use crate::cards::{CardAView, CardBView};

enum BridgeEvent {
    Display(DisplayEvent),
    Tray(TrayEvent),
}

fn extract_win32_hwnd(window: &Window) -> Option<isize> {
    let handle = HasWindowHandle::window_handle(window).ok()?;
    match handle.as_raw() {
        RawWindowHandle::Win32(win32) => Some(win32.hwnd.get()),
        _ => None,
    }
}

fn widget_window_options(x: f32, y: f32, width: f32, height: f32) -> WindowOptions {
    WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(Bounds::new(
            point(px(x), px(y)),
            size(px(width), px(height)),
        ))),
        titlebar: None,
        focus: false,
        show: true,
        kind: WindowKind::PopUp,
        is_movable: false,
        is_resizable: false,
        is_minimizable: false,
        window_background: WindowBackgroundAppearance::Transparent,
        ..Default::default()
    }
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let debug_desktop = match cli::parse_cli(&args) {
        cli::CliAction::RunGui { debug_desktop } => debug_desktop,
        cli::CliAction::DumpTelemetry {
            ticks,
            provider_override,
            debug_sensors,
        } => {
            std::process::exit(cli::run_dump_telemetry(
                ticks,
                provider_override,
                debug_sensors,
            ));
        }
        cli::CliAction::DumpMedia { ticks } => {
            std::process::exit(cli::run_dump_media(ticks));
        }
        cli::CliAction::DumpVisualizer { seconds } => {
            std::process::exit(cli::run_dump_visualizer(seconds));
        }
        cli::CliAction::ScanApps { auto_import } => {
            std::process::exit(cli::run_scan_apps(auto_import));
        }
        cli::CliAction::ScanGames { no_network } => {
            std::process::exit(cli::run_scan_games(no_network));
        }
        cli::CliAction::DumpNotes => {
            std::process::exit(cli::run_dump_notes());
        }
        cli::CliAction::ApplyDns {
            adapter,
            mode,
            primary,
            secondary,
        } => {
            std::process::exit(cli::run_apply_dns(
                &adapter,
                &mode,
                primary.as_deref(),
                secondary.as_deref(),
            ));
        }
        cli::CliAction::DryRunMigrate { skin_dir } => {
            std::process::exit(cli::run_dry_run_migrate(&skin_dir));
        }
        cli::CliAction::UsageError(msg) => {
            eprintln!("{msg}");
            std::process::exit(2);
        }
    };
    ensure_per_monitor_dpi_v2();

    if debug_desktop {
        eprintln!("[slate-app] Phase 0 desktop spike starting (--debug-desktop enabled)");
    }

    let probe = Rc::new(DisplayProbe::start(debug_desktop));
    let tray = Rc::new(SystemTray::start("SlateHUD (Phase 0 Test)"));
    let initial_snapshot = probe.snapshot();

    // Bridge crossbeam channels into an async channel so the gpui UI thread sleeps
    // completely idle until a DisplayProbe or SystemTray event arrives.
    let (bridge_tx, bridge_rx) = async_channel::bounded::<BridgeEvent>(64);
    let display_rx = probe.events().clone();
    let tray_rx = tray.events().clone();
    thread::Builder::new()
        .name("slate-event-bridge".to_string())
        .spawn(move || {
            loop {
                let ev = select! {
                    recv(display_rx) -> msg => match msg {
                        Ok(ev) => BridgeEvent::Display(ev),
                        Err(_) => break,
                    },
                    recv(tray_rx) -> msg => match msg {
                        Ok(ev) => BridgeEvent::Tray(ev),
                        Err(_) => break,
                    },
                };
                if bridge_tx.send_blocking(ev).is_err() {
                    break;
                }
            }
        })
        .expect("failed to spawn slate-event-bridge thread");

    gpui_platform::application()
        .with_quit_mode(QuitMode::Explicit)
        .run(move |cx: &mut App| {
            let pins: Rc<RefCell<Vec<DesktopWidgetPin>>> = Rc::new(RefCell::new(Vec::new()));
            let card_a_slot: Rc<RefCell<Option<Entity<CardAView>>>> = Rc::new(RefCell::new(None));
            let card_b_slot: Rc<RefCell<Option<Entity<CardBView>>>> = Rc::new(RefCell::new(None));

            // Keep cleanup strictly on the UI thread when quitting.
            let pins_for_quit = Rc::clone(&pins);
            cx.on_app_quit(move |_cx| {
                pins_for_quit.borrow_mut().clear();
                async {}
            })
            .detach();

            let (quit_tx, quit_rx) = async_channel::bounded::<()>(2);
            let (repin_tx, repin_rx) = async_channel::bounded::<()>(4);

            let on_repin = {
                let repin_tx = repin_tx.clone();
                Rc::new(move || {
                    let _ = repin_tx.try_send(());
                })
            };
            let on_quit = {
                let quit_tx = quit_tx.clone();
                Rc::new(move || {
                    let _ = quit_tx.try_send(());
                })
            };

            let pins_a = Rc::clone(&pins);
            let slot_a = Rc::clone(&card_a_slot);
            let open_a = cx.open_window(
                widget_window_options(36.0, 36.0, 360.0, 260.0),
                move |window, cx| {
                    if let Some(hwnd) = extract_win32_hwnd(window) {
                        match DesktopWidgetPin::attach(hwnd, "Card A", debug_desktop) {
                            Ok(pin) => pins_a.borrow_mut().push(pin),
                            Err(err) => eprintln!("[slate-app] Card A pin error: {err:#}"),
                        }
                    } else {
                        eprintln!("[slate-app] Card A missing Win32 HWND");
                    }
                    let view = cx.new(|_| CardAView::new(debug_desktop, on_repin, on_quit));
                    *slot_a.borrow_mut() = Some(view.clone());
                    view
                },
            );

            let pins_b = Rc::clone(&pins);
            let slot_b = Rc::clone(&card_b_slot);
            let open_b = cx.open_window(
                widget_window_options(416.0, 36.0, 480.0, 360.0),
                move |window, cx| {
                    if let Some(hwnd) = extract_win32_hwnd(window) {
                        match DesktopWidgetPin::attach(hwnd, "Card B", debug_desktop) {
                            Ok(pin) => pins_b.borrow_mut().push(pin),
                            Err(err) => eprintln!("[slate-app] Card B pin error: {err:#}"),
                        }
                    } else {
                        eprintln!("[slate-app] Card B missing Win32 HWND");
                    }
                    let view = cx.new(|_| CardBView::new(initial_snapshot));
                    *slot_b.borrow_mut() = Some(view.clone());
                    view
                },
            );

            cx.spawn(async move |cx: &mut AsyncApp| {
                if let Err(err) = open_a.await {
                    eprintln!("[slate-app] failed to open Card A: {err:#}");
                    cx.update(|cx| cx.quit());
                    return;
                }
                if let Err(err) = open_b.await {
                    eprintln!("[slate-app] failed to open Card B: {err:#}");
                    cx.update(|cx| cx.quit());
                    return;
                }
                if debug_desktop {
                    eprintln!("[slate-app] both dummy cards opened and pinned");
                }
            })
            .detach();

            // Event-driven UI loop: sleeps until DisplayProbe or SystemTray sends an event.
            let probe_for_events = Rc::clone(&probe);
            let card_a_for_events = Rc::clone(&card_a_slot);
            let card_b_for_events = Rc::clone(&card_b_slot);
            cx.spawn(async move |cx: &mut AsyncApp| {
                while let Ok(event) = bridge_rx.recv().await {
                    match event {
                        BridgeEvent::Display(display_event) => {
                            let slot_b = Rc::clone(&card_b_for_events);
                            cx.update(|cx| {
                                if let Some(view) = slot_b.borrow().as_ref() {
                                    view.update(cx, |card_b, cx| match display_event {
                                        DisplayEvent::MonitorsChanged(monitors) => {
                                            card_b.update_monitors(monitors, cx);
                                        }
                                        DisplayEvent::FullscreenRawChanged(state)
                                        | DisplayEvent::FullscreenStableChanged(state) => {
                                            card_b.update_fullscreen(state, cx);
                                        }
                                    });
                                }
                            });
                        }
                        BridgeEvent::Tray(TrayEvent::ReloadLayout) => {
                            if debug_desktop {
                                eprintln!("[tray] Reload Layout triggered");
                            }
                            let _ = repin_all_widgets("tray_reload");
                            probe_for_events.request_refresh();
                            let slot_a = Rc::clone(&card_a_for_events);
                            cx.update(|cx| {
                                if let Some(view) = slot_a.borrow().as_ref() {
                                    view.update(cx, |card_a, cx| card_a.notify_reloaded(cx));
                                }
                            });
                        }
                        BridgeEvent::Tray(TrayEvent::Quit) => {
                            if debug_desktop {
                                eprintln!("[tray] Quit triggered");
                            }
                            cx.update(|cx| cx.quit());
                            break;
                        }
                    }
                }
            })
            .detach();

            // Handle in-card right-click menu actions (re-pin and quit).
            let probe_for_menu = Rc::clone(&probe);
            let card_a_for_menu = Rc::clone(&card_a_slot);
            cx.spawn(async move |cx: &mut AsyncApp| {
                while repin_rx.recv().await.is_ok() {
                    let _ = repin_all_widgets("card_menu_repin");
                    probe_for_menu.request_refresh();
                    let slot_a = Rc::clone(&card_a_for_menu);
                    cx.update(|cx| {
                        if let Some(view) = slot_a.borrow().as_ref() {
                            view.update(cx, |card_a, cx| card_a.notify_reloaded(cx));
                        }
                    });
                }
            })
            .detach();

            cx.spawn(async move |_cx: &mut AsyncApp| {
                let _ = quit_rx.recv().await;
                _cx.update(|cx| cx.quit());
            })
            .detach();
        });
}
