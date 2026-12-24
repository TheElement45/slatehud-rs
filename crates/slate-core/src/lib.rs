#![forbid(unsafe_code)]

pub mod display;

pub use display::{
    CaptureOverlayInfo, DisplayEvent, DisplaySnapshot, FullscreenDebouncer, FullscreenReason,
    FullscreenState, MonitorInfo, MonitorKind, PixelRect, frame_covers_monitor,
    is_ignored_capture_overlay, pick_monitor_for_rect,
};
