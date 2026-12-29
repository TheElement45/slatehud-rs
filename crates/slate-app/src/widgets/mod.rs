mod apps;
mod battery;
mod disks;
mod games;
mod network;
mod notes;
mod now_playing;
mod system;
mod visualizer;

use gpui::{Pixels, Point};

pub use apps::AppsCardView;
pub(crate) use battery::compute_battery_render_sig;
pub use battery::BatteryCardView;
pub use disks::DisksCardView;
pub use games::GamesCardView;
pub use network::NetworkCardView;
pub use notes::NotesCardView;
pub use now_playing::NowPlayingCardView;
pub use system::SystemCardView;
pub use visualizer::VisualizerCardView;

/// Drag distance threshold (in logical pixels) before a tile press transitions from click to drag.
pub(crate) const TILE_DRAG_THRESHOLD_PX: f32 = 6.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TileDragZone {
    Pinned,
    Grid,
}

#[derive(Debug, Clone)]
pub(crate) struct TileDragState {
    pub zone: TileDragZone,
    pub source_key: String,
    pub press_pos: Point<Pixels>,
    pub active: bool,
    pub hover_target_key: Option<String>,
    pub last_tile_move_pos: Option<Point<Pixels>>,
}

impl TileDragState {
    pub fn new(zone: TileDragZone, source_key: String, press_pos: Point<Pixels>) -> Self {
        Self {
            zone,
            source_key,
            press_pos,
            active: false,
            hover_target_key: None,
            last_tile_move_pos: None,
        }
    }

    pub fn crossed_threshold(&self, pos: Point<Pixels>) -> bool {
        let dx = f32::from(pos.x) - f32::from(self.press_pos.x);
        let dy = f32::from(pos.y) - f32::from(self.press_pos.y);
        dx.hypot(dy) >= TILE_DRAG_THRESHOLD_PX
    }

    pub fn is_source(&self, zone: TileDragZone, key: &str, case_insensitive: bool) -> bool {
        self.active
            && self.zone == zone
            && drag_keys_match(&self.source_key, key, case_insensitive)
    }

    pub fn is_drop_target(&self, zone: TileDragZone, key: &str, case_insensitive: bool) -> bool {
        self.active
            && self.zone == zone
            && !drag_keys_match(&self.source_key, key, case_insensitive)
            && self
                .hover_target_key
                .as_deref()
                .is_some_and(|target| drag_keys_match(target, key, case_insensitive))
    }
}

pub(crate) fn drag_keys_match(a: &str, b: &str, case_insensitive: bool) -> bool {
    if case_insensitive {
        a.eq_ignore_ascii_case(b)
    } else {
        a == b
    }
}

#[cfg(test)]
mod tests {
    use gpui::{point, px};

    use super::*;

    #[test]
    fn tile_drag_state_enforces_threshold_and_zone_isolation() {
        let mut drag = TileDragState::new(
            TileDragZone::Grid,
            "steam:10".to_string(),
            point(px(100.0), px(100.0)),
        );
        // Sub-threshold movement stays inactive (click-to-launch).
        assert!(!drag.crossed_threshold(point(px(103.0), px(104.0)))); // dist = 5.0 < 6.0
        assert!(!drag.is_source(TileDragZone::Grid, "steam:10", true));

        // Crossing 6.0 px activates drag.
        assert!(drag.crossed_threshold(point(px(106.0), px(100.0))));
        drag.active = true;
        drag.hover_target_key = Some("steam:20".to_string());

        assert!(drag.is_source(TileDragZone::Grid, "STEAM:10", true));
        assert!(!drag.is_source(TileDragZone::Pinned, "steam:10", true));
        assert!(drag.is_drop_target(TileDragZone::Grid, "STEAM:20", true));
        assert!(!drag.is_drop_target(TileDragZone::Pinned, "steam:20", true));
        assert!(!drag.is_drop_target(TileDragZone::Grid, "steam:10", true));

        // Case-sensitive mode (Apps) rejects mismatched case.
        assert!(!drag.is_drop_target(TileDragZone::Grid, "STEAM:20", false));
        assert!(drag.is_drop_target(TileDragZone::Grid, "steam:20", false));
    }
}
