//! Network widget card (Upload/Download, WAN IPv4 hover-unmask + copy flash, LAN, IPv6,
//! clickable DNS picker with single-UAC `--apply-dns`, optional Ping, Data `S/D`, sparkline).

use std::cell::RefCell;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::rc::Rc;
use std::time::{Duration, Instant};

use gpui::{AsyncApp, Context, Entity, FontWeight, MouseButton, Render, Window, div, prelude::*, px};
use slate_core::{
    CardId, HistoryRing, NetworkSnapshot, StatCardStyle, TrafficScale, UsageScope, UsageSnapshot,
    mask_ipv4_tail, parse_custom_dns_input,
};
use slate_win32::set_clipboard_text;

use crate::menu::MenuItem;
use crate::state::{
    AppState, dismiss_menu, mutate_config, notify_card, open_dns_picker, open_suite_menu,
    open_usage_menu, set_card_keyboard_focus,
};
use crate::text_input::{InlineTextInput, TextInputOptions};
use crate::theme::{
    SmoothBarState, TextTooltip, card_container, dual_sparkline, format_rate_bps,
    format_usage_bytes, pill_badge, progress_bar, quantize_rate_bps, quantize_usage_bytes,
    tabular_features,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CopyTarget {
    WanV4,
    LanV4,
    Ipv6,
}

/// Compact rendered-value signature for `NetworkCardView` (zero heap allocations).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct NetworkRenderSig {
    binary: bool,
    up_rate: (u8, u32),
    down_rate: (u8, u32),
    up_bar_pct: u16,
    down_bar_pct: u16,
    up_peak: (u8, u32),
    down_peak: (u8, u32),
    ping_ms: Option<u32>,
    sess_rx: (u8, u32),
    sess_tx: (u8, u32),
    sess_total: (u8, u32),
    day_rx: (u8, u32),
    day_tx: (u8, u32),
    day_total: (u8, u32),
    n7_total: (u8, u32),
    n30_total: (u8, u32),
    conn_hash: u64,
    history_hash: Option<u64>,
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn compute_network_render_sig(
    net: &NetworkSnapshot,
    usage: &UsageSnapshot,
    down_peak: f64,
    up_peak: f64,
    binary: bool,
    ping_enabled: bool,
    net_history: bool,
    down_history: &HistoryRing,
    up_history: &HistoryRing,
    last_v4_at: &str,
    last_v6_at: &str,
) -> NetworkRenderSig {
    let up_pct = ((net.up_rate_bps / up_peak.max(1.0)) * 100.0).clamp(0.0, 100.0);
    let down_pct = ((net.down_rate_bps / down_peak.max(1.0)) * 100.0).clamp(0.0, 100.0);
    let mut conn = DefaultHasher::new();
    net.adapter_alias.hash(&mut conn);
    net.lan_ipv4.hash(&mut conn);
    net.lan_ipv6.hash(&mut conn);
    net.wan.ipv4.hash(&mut conn);
    net.wan.ipv6.hash(&mut conn);
    net.vpn_label.hash(&mut conn);
    net.dns.mode.as_str().hash(&mut conn);
    net.dns.friendly_label.hash(&mut conn);
    net.dns.servers.hash(&mut conn);
    last_v4_at.hash(&mut conn);
    last_v6_at.hash(&mut conn);

    let history_hash = net_history.then(|| {
        let mut h = DefaultHasher::new();
        down_history.len().hash(&mut h);
        for v in down_history.iter() {
            quantize_rate_bps(f64::from(v), binary).hash(&mut h);
        }
        up_history.len().hash(&mut h);
        for v in up_history.iter() {
            quantize_rate_bps(f64::from(v), binary).hash(&mut h);
        }
        h.finish()
    });

    let sess_total = usage.session_net_rx.saturating_add(usage.session_net_tx);
    let day_total = usage.day_net_rx.saturating_add(usage.day_net_tx);
    NetworkRenderSig {
        binary,
        up_rate: quantize_rate_bps(net.up_rate_bps, binary),
        down_rate: quantize_rate_bps(net.down_rate_bps, binary),
        up_bar_pct: up_pct.round() as u16,
        down_bar_pct: down_pct.round() as u16,
        up_peak: quantize_rate_bps(up_peak, binary),
        down_peak: quantize_rate_bps(down_peak, binary),
        ping_ms: if ping_enabled { net.ping_ms } else { None },
        sess_rx: quantize_usage_bytes(usage.session_net_rx, binary),
        sess_tx: quantize_usage_bytes(usage.session_net_tx, binary),
        sess_total: quantize_usage_bytes(sess_total, binary),
        day_rx: quantize_usage_bytes(usage.day_net_rx, binary),
        day_tx: quantize_usage_bytes(usage.day_net_tx, binary),
        day_total: quantize_usage_bytes(day_total, binary),
        n7_total: quantize_usage_bytes(usage.net_7d_rx.saturating_add(usage.net_7d_tx), binary),
        n30_total: quantize_usage_bytes(usage.net_30d_rx.saturating_add(usage.net_30d_tx), binary),
        conn_hash: conn.finish(),
        history_hash,
    }
}

pub struct NetworkCardView {
    state: Rc<RefCell<AppState>>,
    wan_hovered: bool,
    flash_target: Option<CopyTarget>,
    flash_gen: u64,
    bars: SmoothBarState,
    anim_running: bool,
    last_sig: Option<NetworkRenderSig>,
    custom_dns_open: bool,
    dns_input: Entity<InlineTextInput>,
}

impl NetworkCardView {
    pub fn new(state: Rc<RefCell<AppState>>, cx: &mut Context<Self>) -> Self {
        let (colors, scale) = {
            let st = state.borrow();
            (st.colors(), st.ui_scale())
        };
        let dns_input = cx.new(|cx| {
            InlineTextInput::new(
                "net-custom-dns-input",
                "label=1.1.1.1,1.0.0.1",
                TextInputOptions {
                    show_clear_button: true,
                    clear_on_right_click: true,
                    height_px: 20.0,
                    font_px: 9.8,
                    leading_search_icon: false,
                },
                colors,
                scale,
                cx,
            )
        });

        let st_focus = Rc::clone(&state);
        let st_submit = Rc::clone(&state);
        let view_weak = cx.entity().downgrade();
        let view_weak_cancel = cx.entity().downgrade();
        dns_input.update(cx, |inp, _| {
            inp.set_callbacks(
                None,
                Some(Rc::new(move |raw, _window, cx| {
                    let entry = match parse_custom_dns_input(&raw) {
                        Ok(e) => e,
                        Err(msg) => {
                            st_submit.borrow_mut().dns_status_note = Some(msg);
                            notify_card(&st_submit, CardId::Network, cx);
                            return;
                        }
                    };
                    let entry_for_apply = entry.clone();
                    mutate_config(&st_submit, cx, |c| {
                        c.net_custom_dns
                            .retain(|x| !x.name.eq_ignore_ascii_case(&entry.name));
                        c.net_custom_dns.push(entry);
                    });
                    st_submit.borrow_mut().spawn_custom_dns_apply(
                        &entry_for_apply.name,
                        "static",
                        Some(entry_for_apply.primary.as_str()),
                        entry_for_apply.secondary.as_deref(),
                    );
                    let _ = view_weak.update(cx, |v, cx| {
                        v.custom_dns_open = false;
                        cx.notify();
                    });
                    notify_card(&st_submit, CardId::Network, cx);
                })),
                Some(Rc::new(move |_window, cx| {
                    let _ = view_weak_cancel.update(cx, |v, cx| {
                        v.custom_dns_open = false;
                        cx.notify();
                    });
                })),
                Some(Rc::new(move |focused, _cx| {
                    set_card_keyboard_focus(&st_focus, CardId::Network, focused);
                })),
            );
        });

        Self {
            state,
            wan_hovered: false,
            flash_target: None,
            flash_gen: 0,
            bars: SmoothBarState::default(),
            anim_running: false,
            last_sig: None,
            custom_dns_open: false,
            dns_input,
        }
    }

    pub fn open_custom_dns_input(&mut self, cx: &mut Context<Self>) {
        self.custom_dns_open = true;
        self.dns_input.update(cx, |inp, cx| {
            inp.set_text("", cx);
            inp.request_focus(cx);
        });
        cx.notify();
    }

    fn read_targets_and_sig(st: &AppState) -> (bool, f32, f32, NetworkRenderSig) {
        let animate = st.cfg.ui_animations && !st.visualizer_hidden && !st.hud_covered_by_fullscreen;
        let up = ((st.network.up_rate_bps / st.net_up_peak.max(1.0)) * 100.0)
            .clamp(0.0, 100.0) as f32;
        let down = ((st.network.down_rate_bps / st.net_down_peak.max(1.0)) * 100.0)
            .clamp(0.0, 100.0) as f32;
        let sig = compute_network_render_sig(
            &st.network,
            &st.usage,
            st.net_down_peak,
            st.net_up_peak,
            st.cfg.disk_binary_units,
            st.cfg.net_ping_enabled,
            st.cfg.net_history,
            &st.net_down_history,
            &st.net_up_history,
            &st.last_wan_v4_at,
            &st.last_wan_v6_at,
        );
        (animate, up, down, sig)
    }

    pub fn refresh_after_uncover(&mut self, cx: &mut Context<Self>) {
        let (_, up_pct, down_pct, sig) = {
            let st = self.state.borrow();
            if !st.is_card_visible(CardId::Network) {
                return;
            }
            Self::read_targets_and_sig(&st)
        };
        let now = Instant::now();
        self.bars.set_target("up", up_pct, false, now);
        self.bars.set_target("down", down_pct, false, now);
        self.bars.snap_all();
        self.last_sig = Some(sig);
        cx.notify();
    }

    pub fn on_telemetry_tick(&mut self, cx: &mut Context<Self>) {
        let (animate, up_pct, down_pct, next_sig) = {
            let st = self.state.borrow();
            if !st.is_card_visible(CardId::Network) || st.hud_covered_by_fullscreen {
                return;
            }
            Self::read_targets_and_sig(&st)
        };
        if self.last_sig.as_ref() == Some(&next_sig) && !self.anim_running {
            return;
        }
        self.last_sig = Some(next_sig);
        let now = Instant::now();
        let mut started = false;
        started |= self.bars.set_target("up", up_pct, animate, now);
        started |= self.bars.set_target("down", down_pct, animate, now);
        if !animate {
            self.bars.snap_all();
        }
        if started && !self.anim_running {
            self.anim_running = true;
            cx.spawn(async move |this, cx: &mut AsyncApp| {
                loop {
                    cx.background_executor()
                        .timer(Duration::from_millis(16))
                        .await;
                    let keep_going = this.update(cx, |view, cx| {
                        if view.state.borrow().hud_covered_by_fullscreen {
                            view.bars.snap_all();
                            view.anim_running = false;
                            return false;
                        }
                        let still = view.bars.tick(Instant::now());
                        if !still {
                            view.anim_running = false;
                        }
                        cx.notify();
                        still
                    });
                    match keep_going {
                        Ok(true) => {}
                        _ => break,
                    }
                }
            })
            .detach();
        }
        cx.notify();
    }

    fn copy_with_flash(&mut self, target: CopyTarget, value: String, cx: &mut Context<Self>) {
        if value.trim().is_empty() {
            return;
        }
        if set_clipboard_text(&value).is_err() {
            return;
        }
        self.flash_gen = self.flash_gen.wrapping_add(1);
        let generation = self.flash_gen;
        self.flash_target = Some(target);
        cx.notify();

        // One-shot async timer to clear the accent flash (zero idle polling).
        cx.spawn(async move |this, cx: &mut AsyncApp| {
            cx.background_executor()
                .timer(Duration::from_millis(650))
                .await;
            let _ = this.update(cx, |view, cx| {
                if view.flash_gen == generation {
                    view.flash_target = None;
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn cycle_ping_host(state: &Rc<RefCell<AppState>>, cx: &mut gpui::App) {
        mutate_config(state, cx, |c| {
            let custom = c.net_ping_custom_host.trim().to_string();
            let active = c.effective_ping_host().to_string();
            if active == "1.1.1.1" {
                c.net_ping_host = "8.8.8.8".to_string();
                c.net_ping_custom_host.clear();
            } else if active == "8.8.8.8" && !custom.is_empty() {
                c.net_ping_host = custom;
            } else {
                c.net_ping_host = "1.1.1.1".to_string();
            }
        });
    }

    fn open_menu(&self, cx: &mut gpui::App) {
        let (net_hist, ping_on, scale_mode, ping_host) = {
            let st = self.state.borrow();
            (
                st.cfg.net_history,
                st.cfg.net_ping_enabled,
                st.cfg.net_traffic_scale,
                st.cfg.effective_ping_host().to_string(),
            )
        };
        let on_off = |b: bool| if b { "On" } else { "Off" };

        let st_h = Rc::clone(&self.state);
        let st_p = Rc::clone(&self.state);
        let st_s = Rc::clone(&self.state);
        let st_t = Rc::clone(&self.state);
        let st_u = Rc::clone(&self.state);
        let st_d = Rc::clone(&self.state);

        let extras = vec![
            MenuItem::action(
                format!("Toggle traffic history ({})", on_off(net_hist)),
                net_hist,
                move |cx| mutate_config(&st_h, cx, |c| c.net_history = !c.net_history),
            ),
            MenuItem::action(
                format!("Toggle ping monitoring ({})", on_off(ping_on)),
                ping_on,
                move |cx| mutate_config(&st_p, cx, |c| c.net_ping_enabled = !c.net_ping_enabled),
            ),
            MenuItem::action(
                match scale_mode {
                    TrafficScale::Auto => "Switch traffic scale (Auto)",
                    TrafficScale::Fixed => "Switch traffic scale (Fixed)",
                },
                false,
                move |cx| {
                    mutate_config(&st_s, cx, |c| {
                        c.net_traffic_scale = match c.net_traffic_scale {
                            TrafficScale::Auto => TrafficScale::Fixed,
                            TrafficScale::Fixed => TrafficScale::Auto,
                        };
                    });
                },
            ),
            MenuItem::action(format!("Ping target: {ping_host}"), false, move |cx| {
                Self::cycle_ping_host(&st_t, cx);
            }),
            MenuItem::action("Data usage...", false, move |cx| {
                open_usage_menu(&st_u, UsageScope::Net, cx);
            }),
            MenuItem::action("DNS server...", false, move |cx| {
                open_dns_picker(&st_d, cx);
            }),
        ];

        open_suite_menu(&self.state, extras, cx);
    }
}

impl Render for NetworkCardView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let (
            colors,
            scale,
            text_scale,
            tabular,
            privacy,
            modern,
            binary,
            net_history,
            ping_enabled,
            ping_host,
            traffic_scale,
            net,
            usage,
            down_peak,
            up_peak,
            down_hist,
            up_hist,
            last_v4_at,
            last_v6_at,
            dns_note,
        ) = {
            let st = self.state.borrow();
            (
                st.colors(),
                st.ui_scale(),
                st.text_scale(),
                st.cfg.tabular_numbers,
                st.cfg.privacy_mode,
                st.cfg.stat_card_style == StatCardStyle::Modern,
                st.cfg.disk_binary_units,
                st.cfg.net_history,
                st.cfg.net_ping_enabled,
                st.cfg.effective_ping_host().to_string(),
                st.cfg.net_traffic_scale,
                st.network.clone(),
                st.usage.clone(),
                st.net_down_peak.max(1.0),
                st.net_up_peak.max(1.0),
                if st.cfg.net_history {
                    st.net_down_history.iter().collect::<Vec<_>>()
                } else {
                    Vec::new()
                },
                if st.cfg.net_history {
                    st.net_up_history.iter().collect::<Vec<_>>()
                } else {
                    Vec::new()
                },
                st.last_wan_v4_at.clone(),
                st.last_wan_v6_at.clone(),
                st.dns_status_note.clone(),
            )
        };
        let t_scale = scale * text_scale;
        let lh_scale = scale * text_scale.clamp(0.90, 1.15);

        let up_pct = ((net.up_rate_bps / up_peak) * 100.0).clamp(0.0, 100.0) as f32;
        let down_pct = ((net.down_rate_bps / down_peak) * 100.0).clamp(0.0, 100.0) as f32;
        let up_str = format_rate_bps(net.up_rate_bps, binary);
        let down_str = format_rate_bps(net.down_rate_bps, binary);
        let scale_label = match traffic_scale {
            TrafficScale::Auto => "Auto",
            TrafficScale::Fixed => "Fixed",
        };
        let scale_tip = format!(
            "Traffic bars: {scale_label}\nScale ceiling: Down {} / Up {}\nClick to switch Auto / Fixed",
            format_rate_bps(down_peak, binary),
            format_rate_bps(up_peak, binary)
        );

        // WAN IPv4 masked `•••.•••.•••.<last_octet>`; hover unmasks live (unless Privacy Mode is on).
        let wan_v4_full = if privacy {
            String::new()
        } else {
            net.wan.ipv4.clone().unwrap_or_default()
        };
        let wan_v4_display = if privacy {
            "\u{2022}\u{2022}\u{2022}.\u{2022}\u{2022}\u{2022}.\u{2022}\u{2022}\u{2022}.\u{2022}\u{2022}\u{2022}".to_string()
        } else if wan_v4_full.is_empty() {
            "Checking...".to_string()
        } else if self.wan_hovered {
            wan_v4_full.clone()
        } else {
            mask_ipv4_tail(&wan_v4_full)
        };
        let wan_v4_color = if self.flash_target == Some(CopyTarget::WanV4) {
            colors.accent
        } else if privacy || wan_v4_full.is_empty() {
            colors.muted
        } else {
            colors.text
        };

        let adapter_name = if net.adapter_alias.is_empty() {
            "None".to_string()
        } else {
            net.adapter_alias.clone()
        };
        let lan_v4_full = if privacy {
            String::new()
        } else {
            net.lan_ipv4.clone().unwrap_or_default()
        };
        let lan_v4_display = if privacy {
            "\u{2022}\u{2022}\u{2022}.\u{2022}\u{2022}\u{2022}.\u{2022}\u{2022}\u{2022}.\u{2022}\u{2022}\u{2022}".to_string()
        } else if lan_v4_full.is_empty() {
            "N/A".to_string()
        } else {
            lan_v4_full.clone()
        };
        let lan_v4_color = if self.flash_target == Some(CopyTarget::LanV4) {
            colors.accent
        } else if privacy || lan_v4_full.is_empty() {
            colors.muted
        } else {
            colors.text
        };

        let ipv6_copy_val = if privacy {
            String::new()
        } else {
            net.wan
                .ipv6
                .clone()
                .or_else(|| net.lan_ipv6.clone())
                .unwrap_or_default()
        };
        let ipv6_state = if privacy {
            "Hidden"
        } else if net.wan.ipv6.is_some() {
            "Available"
        } else if net.lan_ipv6.is_some() {
            "LAN only"
        } else {
            "No IPv6"
        };
        let ipv6_color = if self.flash_target == Some(CopyTarget::Ipv6) {
            colors.accent
        } else if privacy || ipv6_copy_val.is_empty() {
            colors.muted
        } else {
            colors.text
        };

        let dns_label = if privacy {
            "DNS".to_string()
        } else if let Some(ref vpn) = net.vpn_label {
            format!("DNS ({vpn})")
        } else {
            "DNS".to_string()
        };
        let dns_text = if privacy {
            "Hidden (Privacy Mode)".to_string()
        } else if let Some(ref note) = dns_note {
            note.clone()
        } else if !net.dns.friendly_label.is_empty() {
            if net.dns.mode == slate_core::DnsMode::Dhcp {
                format!("{} (DHCP)", net.dns.friendly_label)
            } else {
                net.dns.friendly_label.clone()
            }
        } else if net.dns.mode == slate_core::DnsMode::Dhcp {
            "Auto (DHCP)".to_string()
        } else {
            "Checking...".to_string()
        };
        let dns_tip = if privacy {
            "Hidden (Privacy Mode)".to_string()
        } else if net.dns.servers.is_empty() {
            format!(
                "Active DNS: none\nMode: {}\nClick to switch DNS server",
                net.dns.mode.as_str()
            )
        } else if net.dns.servers.len() > 1 || net.dns.servers.iter().any(|s| s.len() > 20) {
            let lines = net
                .dns
                .servers
                .iter()
                .map(|s| format!("  {s}"))
                .collect::<Vec<_>>()
                .join("\n");
            format!(
                "Active DNS:\n{lines}\nMode: {}\nClick to switch DNS server",
                net.dns.mode.as_str()
            )
        } else {
            format!(
                "Active DNS: {}\nMode: {}\nClick to switch DNS server",
                net.dns.servers.join(", "),
                net.dns.mode.as_str()
            )
        };
        let wan_tip = if privacy {
            "Hidden (Privacy Mode)".to_string()
        } else {
            format!(
                "Hover to reveal | Click: refresh | Middle-click: copy\nLast IPv4 lookup: {last_v4_at}"
            )
        };
        let lan_tip = if privacy {
            "Hidden (Privacy Mode)".to_string()
        } else {
            format!("Adapter: {adapter_name}\nLAN IP: {lan_v4_display}\nMiddle-click: copy")
        };
        let ipv6_tip = if privacy {
            "Hidden (Privacy Mode)".to_string()
        } else {
            format!(
                "{}\nClick: refresh | Middle-click: copy\nLast IPv6 lookup: {last_v6_at}",
                if ipv6_copy_val.is_empty() {
                    "No IPv6 address"
                } else {
                    &ipv6_copy_val
                }
            )
        };
        let lan_row_label = if privacy {
            "LAN IP".to_string()
        } else {
            format!("LAN ({adapter_name})")
        };

        let sess_total = usage.session_net_rx.saturating_add(usage.session_net_tx);
        let day_total = usage.day_net_rx.saturating_add(usage.day_net_tx);
        let sess_str = format_usage_bytes(sess_total, binary);
        let day_str = format_usage_bytes(day_total, binary);
        let data_tip = format!(
            "Session: {} down / {} up\nToday: {} down / {} up\n7 days: {}\n30 days: {}\nClick for options",
            format_usage_bytes(usage.session_net_rx, binary),
            format_usage_bytes(usage.session_net_tx, binary),
            format_usage_bytes(usage.day_net_rx, binary),
            format_usage_bytes(usage.day_net_tx, binary),
            format_usage_bytes(usage.net_7d_rx.saturating_add(usage.net_7d_tx), binary),
            format_usage_bytes(usage.net_30d_rx.saturating_add(usage.net_30d_tx), binary),
        );

        let st_dismiss = Rc::clone(&self.state);
        let st_refresh_title = Rc::clone(&self.state);
        let st_refresh_v4 = Rc::clone(&self.state);
        let st_refresh_v6 = Rc::clone(&self.state);
        let st_scale_pill = Rc::clone(&self.state);
        let st_scale_up = Rc::clone(&self.state);
        let st_scale_down = Rc::clone(&self.state);
        let st_dns = Rc::clone(&self.state);
        let st_ping = Rc::clone(&self.state);
        let st_data = Rc::clone(&self.state);

        let speed_section = div()
            .w_full()
            .min_w_0()
            .flex()
            .flex_col()
            .gap(px(3.5 * scale))
            .child(
                div()
                    .id("net-upload-row")
                    .w_full()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap(px(1.5 * scale))
                    .cursor_pointer()
                    .tooltip(TextTooltip::factory(scale_tip.clone(), colors))
                    .on_mouse_down(MouseButton::Left, move |_, _, cx| {
                        cx.stop_propagation();
                        mutate_config(&st_scale_up, cx, |c| {
                            c.net_traffic_scale = match c.net_traffic_scale {
                                TrafficScale::Auto => TrafficScale::Fixed,
                                TrafficScale::Fixed => TrafficScale::Auto,
                            };
                        });
                    })
                    .child(
                        div()
                            .w_full()
                            .min_w_0()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .text_size(px(10.6 * t_scale))
                            .line_height(px(13.0 * lh_scale))
                            .child(
                                div()
                                    .text_color(colors.secondary)
                                    .font_weight(FontWeight::MEDIUM)
                                    .child("\u{2191} Upload"),
                            )
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .text_size(px(11.5 * t_scale))
                                    .text_color(colors.text)
                                    .font_weight(FontWeight::BOLD)
                                    .when(tabular, |d| d.font_features(tabular_features()))
                                    .child(up_str),
                            ),
                    )
                    .child(progress_bar(
                        self.bars.value_pct("up", up_pct),
                        3.5,
                        colors,
                        colors.accent,
                        scale,
                    )),
            )
            .child(
                div()
                    .id("net-download-row")
                    .w_full()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap(px(1.5 * scale))
                    .cursor_pointer()
                    .tooltip(TextTooltip::factory(scale_tip.clone(), colors))
                    .on_mouse_down(MouseButton::Left, move |_, _, cx| {
                        cx.stop_propagation();
                        mutate_config(&st_scale_down, cx, |c| {
                            c.net_traffic_scale = match c.net_traffic_scale {
                                TrafficScale::Auto => TrafficScale::Fixed,
                                TrafficScale::Fixed => TrafficScale::Auto,
                            };
                        });
                    })
                    .child(
                        div()
                            .w_full()
                            .min_w_0()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .text_size(px(10.6 * t_scale))
                            .line_height(px(13.0 * lh_scale))
                            .child(
                                div()
                                    .text_color(colors.secondary)
                                    .font_weight(FontWeight::MEDIUM)
                                    .child("\u{2193} Download"),
                            )
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .text_size(px(11.5 * t_scale))
                                    .text_color(colors.text)
                                    .font_weight(FontWeight::BOLD)
                                    .when(tabular, |d| d.font_features(tabular_features()))
                                    .child(down_str),
                            ),
                    )
                    .child(progress_bar(
                        self.bars.value_pct("down", down_pct),
                        3.5,
                        colors,
                        colors.accent,
                        scale,
                    )),
            );

        let wan_copy_val = wan_v4_full.clone();
        let lan_copy_val = lan_v4_full.clone();
        let v6_copy_val = ipv6_copy_val.clone();

        let conn_section = div()
            .w_full()
            .min_w_0()
            .flex()
            .flex_col()
            .gap(px(2.0 * scale))
            .when(modern, |d| {
                d.child(
                    div()
                        .text_size(px(10.4 * t_scale))
                        .line_height(px(12.0 * lh_scale))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(colors.muted)
                        .child("Connection"),
                )
            })
            // WAN IPv4 (hover unmasks, L refreshes, M copies with flash)
            .child(
                div()
                    .id("net-wan-row")
                    .w_full()
                    .min_w_0()
                    .min_h(px(14.5 * scale))
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap(px(4.0 * scale))
                    .text_size(px(11.3 * t_scale))
                    .line_height(px(13.5 * lh_scale))
                    .cursor_pointer()
                    .tooltip(TextTooltip::factory(wan_tip, colors))
                    .on_hover(cx.listener(|this, hovered, _, cx| {
                        if this.wan_hovered != *hovered {
                            this.wan_hovered = *hovered;
                            cx.notify();
                        }
                    }))
                    .on_mouse_down(MouseButton::Left, move |_, _, cx| {
                        cx.stop_propagation();
                        let _ = st_refresh_v4.borrow_mut().request_manual_wan_refresh();
                    })
                    .on_mouse_down(
                        MouseButton::Middle,
                        cx.listener(move |this, _, _, cx| {
                            cx.stop_propagation();
                            this.copy_with_flash(CopyTarget::WanV4, wan_copy_val.clone(), cx);
                        }),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .text_color(colors.secondary)
                            .font_weight(FontWeight::MEDIUM)
                            .child("WAN IPv4"),
                    )
                    .child(
                        div()
                            .min_w_0()
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_ellipsis()
                            .text_color(wan_v4_color)
                            .font_weight(FontWeight::BOLD)
                            .when(tabular, |d| d.font_features(tabular_features()))
                            .child(wan_v4_display),
                    ),
            )
            // LAN row (M copies)
            .child(
                div()
                    .id("net-lan-row")
                    .w_full()
                    .min_w_0()
                    .min_h(px(14.5 * scale))
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap(px(4.0 * scale))
                    .text_size(px(11.3 * t_scale))
                    .line_height(px(13.5 * lh_scale))
                    .cursor_pointer()
                    .tooltip(TextTooltip::factory(lan_tip, colors))
                    .on_mouse_down(
                        MouseButton::Middle,
                        cx.listener(move |this, _, _, cx| {
                            cx.stop_propagation();
                            this.copy_with_flash(CopyTarget::LanV4, lan_copy_val.clone(), cx);
                        }),
                    )
                    .child(
                        div()
                            .min_w_0()
                            .flex_shrink(1.0)
                            .text_color(colors.secondary)
                            .font_weight(FontWeight::MEDIUM)
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_ellipsis()
                            .child(lan_row_label),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .text_color(lan_v4_color)
                            .font_weight(FontWeight::BOLD)
                            .when(tabular, |d| d.font_features(tabular_features()))
                            .child(lan_v4_display),
                    ),
            )
            // IPv6 row (L refreshes, M copies full IPv6)
            .child(
                div()
                    .id("net-ipv6-row")
                    .w_full()
                    .min_w_0()
                    .min_h(px(14.5 * scale))
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap(px(4.0 * scale))
                    .text_size(px(11.3 * t_scale))
                    .line_height(px(13.5 * lh_scale))
                    .cursor_pointer()
                    .tooltip(TextTooltip::factory(ipv6_tip, colors))
                    .on_mouse_down(MouseButton::Left, move |_, _, cx| {
                        cx.stop_propagation();
                        let _ = st_refresh_v6.borrow_mut().request_manual_wan_refresh();
                    })
                    .on_mouse_down(
                        MouseButton::Middle,
                        cx.listener(move |this, _, _, cx| {
                            cx.stop_propagation();
                            this.copy_with_flash(CopyTarget::Ipv6, v6_copy_val.clone(), cx);
                        }),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .text_color(colors.secondary)
                            .font_weight(FontWeight::MEDIUM)
                            .child("IPv6"),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .text_color(ipv6_color)
                            .font_weight(FontWeight::BOLD)
                            .child(ipv6_state),
                    ),
            )
            // DNS row (clickable DNS picker -> single-UAC --apply-dns)
            .child(
                div()
                    .id("net-dns-row")
                    .w_full()
                    .min_w_0()
                    .min_h(px(14.5 * scale))
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap(px(4.0 * scale))
                    .text_size(px(11.3 * t_scale))
                    .line_height(px(13.5 * lh_scale))
                    .cursor_pointer()
                    .tooltip(TextTooltip::factory(dns_tip, colors))
                    .on_mouse_down(MouseButton::Left, move |_, _, cx| {
                        cx.stop_propagation();
                        open_dns_picker(&st_dns, cx);
                    })
                    .child(
                        div()
                            .flex_shrink_0()
                            .text_color(colors.secondary)
                            .font_weight(FontWeight::MEDIUM)
                            .child(dns_label),
                    )
                    .child(
                        div()
                            .min_w_0()
                            .text_color(if privacy { colors.muted } else { colors.text })
                            .font_weight(FontWeight::BOLD)
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_ellipsis()
                            .hover(move |s| s.text_color(colors.accent))
                            .child(dns_text),
                    ),
            )
            // Optional Ping row (hidden when net_ping_enabled == false)
            .when(ping_enabled, |d| {
                let (ping_text, ping_color) = match net.ping_ms {
                    Some(ms) => (format!("{ms} ms"), colors.severity_ping(ms)),
                    None => ("Timeout".to_string(), colors.muted),
                };
                d.child(
                    div()
                        .id("net-ping-row")
                        .w_full()
                        .min_w_0()
                        .min_h(px(15.0 * scale))
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap(px(4.0 * scale))
                        .text_size(px(11.3 * t_scale))
                        .line_height(px(13.5 * lh_scale))
                        .cursor_pointer()
                        .tooltip(TextTooltip::factory(
                            format!("Latency to {ping_host}\nClick to cycle target"),
                            colors,
                        ))
                        .on_mouse_down(MouseButton::Left, move |_, _, cx| {
                            cx.stop_propagation();
                            Self::cycle_ping_host(&st_ping, cx);
                        })
                        .child(
                            div()
                                .min_w_0()
                                .text_color(colors.secondary)
                                .font_weight(FontWeight::MEDIUM)
                                .overflow_hidden()
                                .whitespace_nowrap()
                                .text_ellipsis()
                                .child(format!("Ping ({ping_host})")),
                        )
                        .child(
                            div()
                                .text_color(ping_color)
                                .font_weight(FontWeight::BOLD)
                                .when(tabular, |d| d.font_features(tabular_features()))
                                .child(ping_text),
                        ),
                )
            });

        let mut upper = div()
            .w_full()
            .min_w_0()
            .flex()
            .flex_col()
            .gap(px(4.0 * scale))
            .child(
                // Header: NETWORK + Auto/Fixed pill
                div()
                    .w_full()
                    .min_w_0()
                    .h(px(16.0 * scale))
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .id("net-title")
                            .text_size(px(11.4 * t_scale))
                            .font_weight(FontWeight::BOLD)
                            .text_color(colors.primary)
                            .cursor_pointer()
                            .tooltip(TextTooltip::factory(
                                format!(
                                    "Click to refresh network info (2 s debounce)\nIPv4 last: {last_v4_at}\nIPv6 last: {last_v6_at}"
                                ),
                                colors,
                            ))
                            .on_mouse_down(MouseButton::Left, move |_, _, cx| {
                                cx.stop_propagation();
                                let _ = st_refresh_title
                                    .borrow_mut()
                                    .request_manual_wan_refresh();
                            })
                            .child("NETWORK"),
                    )
                    .child(
                        pill_badge(scale_label, colors, scale, 40.0, 16.0, 9.8)
                            .id("net-scale-pill")
                            .tooltip(TextTooltip::factory(scale_tip, colors))
                            .on_mouse_down(MouseButton::Left, move |_, _, cx| {
                                cx.stop_propagation();
                                mutate_config(&st_scale_pill, cx, |c| {
                                    c.net_traffic_scale = match c.net_traffic_scale {
                                        TrafficScale::Auto => TrafficScale::Fixed,
                                        TrafficScale::Fixed => TrafficScale::Auto,
                                    };
                                });
                            }),
                    ),
            );
        if modern {
            upper = upper
                .child(speed_section)
                .child(div().w_full().my(px(1.0 * scale)).h(px(1.0)).bg(colors.divider))
                .child(conn_section);
        } else {
            upper = upper
                .child(conn_section)
                .child(div().w_full().my(px(1.0 * scale)).h(px(1.0)).bg(colors.divider))
                .child(speed_section);
        }

        card_container(colors, scale)
            .px(px(16.0 * scale))
            .pt(px(9.0 * scale))
            .pb(px(8.0 * scale))
            .justify_between()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |_, _, _, cx| dismiss_menu(&st_dismiss, cx)),
            )
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(|this, _, _, cx| this.open_menu(cx)),
            )
            .child(upper)
            .when(self.custom_dns_open, |d| {
                self.dns_input.update(cx, |inp, _| {
                    inp.set_theme(colors, scale);
                    inp.set_text_scale(text_scale);
                });
                let view_weak = cx.entity().downgrade();
                d.child(
                    div()
                        .w_full()
                        .my(px(2.0 * scale))
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(4.0 * scale))
                        .child(div().flex_1().min_w_0().child(self.dns_input.clone()))
                        .child(
                            div()
                                .id("net-dns-cancel")
                                .flex_shrink_0()
                                .px(px(5.0 * scale))
                                .h(px(20.0 * scale))
                                .rounded(px(colors.inner_radius(4.0, 6.0) * scale))
                                .bg(colors.pill)
                                .border_1()
                                .border_color(colors.divider)
                                .flex()
                                .items_center()
                                .justify_center()
                                .text_size(px(9.0 * scale))
                                .text_color(colors.muted)
                                .cursor_pointer()
                                .hover(move |s| s.text_color(colors.primary))
                                .on_mouse_down(MouseButton::Left, move |_, _, cx| {
                                    cx.stop_propagation();
                                    let _ = view_weak.update(cx, |v, cx| {
                                        v.custom_dns_open = false;
                                        cx.notify();
                                    });
                                })
                                .child("Esc"),
                        ),
                )
            })
            .child(
                div()
                    .w_full()
                    .flex()
                    .flex_col()
                    .gap(px(3.5 * scale))
                    .child(
                        div()
                            .id("net-data-sd")
                            .w_full()
                            .min_w_0()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .gap(px(4.0 * scale))
                            .text_size(px(10.6 * t_scale))
                            .line_height(px(13.5 * lh_scale))
                            .cursor_pointer()
                            .tooltip(TextTooltip::factory(data_tip, colors))
                            .on_mouse_down(MouseButton::Left, move |_, _, cx| {
                                cx.stop_propagation();
                                open_usage_menu(&st_data, UsageScope::Net, cx);
                            })
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(3.5 * scale))
                                    .child(
                                        div()
                                            .text_color(colors.secondary)
                                            .font_weight(FontWeight::MEDIUM)
                                            .child("Data"),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(10.0 * t_scale))
                                            .text_color(colors.muted)
                                            .child("S/D"),
                                    ),
                            )
                            .child(
                                div()
                                    .min_w_0()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(3.0 * scale))
                                    .overflow_hidden()
                                    .child(
                                        div()
                                            .flex_shrink_0()
                                            .text_size(px(if modern { 11.0 } else { 10.5 } * t_scale))
                                            .text_color(colors.text)
                                            .font_weight(FontWeight::BOLD)
                                            .whitespace_nowrap()
                                            .when(tabular, |d| d.font_features(tabular_features()))
                                            .child(if modern {
                                                sess_str
                                            } else {
                                                format!("{sess_str} / {day_str}")
                                            }),
                                    )
                                    .when(modern, |d| {
                                        d.child(
                                            div()
                                                .min_w_0()
                                                .overflow_hidden()
                                                .whitespace_nowrap()
                                                .text_ellipsis()
                                                .text_size(px(10.5 * t_scale))
                                                .text_color(colors.muted)
                                                .when(tabular, |d2| {
                                                    d2.font_features(tabular_features())
                                                })
                                                .child(format!("/ {day_str}")),
                                        )
                                    }),
                            ),
                    )
                    .when(net_history, |d| {
                        d.child(
                            div()
                                .w_full()
                                .flex()
                                .flex_col()
                                .gap(px(2.0 * scale))
                                .child(
                                    div()
                                        .text_size(px(10.0 * t_scale))
                                        .line_height(px(12.5 * lh_scale))
                                        .text_color(colors.secondary)
                                        .child("Recent traffic (down / up)"),
                                )
                                .child(dual_sparkline(
                                    down_hist,
                                    Some(up_hist),
                                    None,
                                    colors.accent,
                                    colors.history2,
                                    colors.divider,
                                    18.0,
                                    scale,
                                )),
                        )
                    }),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn network_render_sig_ignores_sub_display_jitter_and_detects_real_changes() {
        let hist = HistoryRing::default();
        let mut net = NetworkSnapshot {
            adapter_alias: "Ethernet".to_string(),
            lan_ipv4: Some("192.168.1.10".to_string()),
            down_rate_bps: 10.0,
            up_rate_bps: 5.0,
            ..Default::default()
        };
        let usage = UsageSnapshot::default();
        let s1 = compute_network_render_sig(
            &net, &usage, 10_240.0, 10_240.0, true, false, false, &hist, &hist, "12:00:00",
            "Never",
        );

        // Negligible byte jitter still displaying "0.0 KB/s" and 0% bar produces identical signature.
        net.down_rate_bps = 12.0;
        net.up_rate_bps = 8.0;
        let s2 = compute_network_render_sig(
            &net, &usage, 10_240.0, 10_240.0, true, false, false, &hist, &hist, "12:00:00",
            "Never",
        );
        assert_eq!(s1, s2);

        // Real traffic spike changes signature.
        net.down_rate_bps = 512_000.0;
        let s3 = compute_network_render_sig(
            &net, &usage, 512_000.0, 10_240.0, true, false, false, &hist, &hist, "12:00:00",
            "Never",
        );
        assert_ne!(s1, s3);

        // Ping changes are ignored when ping_enabled == false, and detected when ping_enabled == true.
        net.down_rate_bps = 10.0;
        net.up_rate_bps = 5.0;
        net.ping_ms = Some(14);
        let s_ping_off = compute_network_render_sig(
            &net, &usage, 10_240.0, 10_240.0, true, false, false, &hist, &hist, "12:00:00",
            "Never",
        );
        assert_eq!(s1, s_ping_off);
        let s_ping_on = compute_network_render_sig(
            &net, &usage, 10_240.0, 10_240.0, true, true, false, &hist, &hist, "12:00:00",
            "Never",
        );
        assert_ne!(s1, s_ping_on);
    }
}
