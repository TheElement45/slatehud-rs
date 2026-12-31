//! Pure global hotkey model, parser, canonical formatter, and registration state.
//!
//! Zero Win32 or `gpui` dependencies; uses standard Win32 `MOD_*` bit flags and
//! `VK_*` virtual-key codes so `slate-win32` can pass `HotkeySpec` straight to
//! `RegisterHotKey`.

use serde::{Deserialize, Serialize};

/// Win32 `MOD_ALT` modifier flag (`0x0001`).
pub const MOD_ALT: u32 = 0x0001;
/// Win32 `MOD_CONTROL` modifier flag (`0x0002`).
pub const MOD_CONTROL: u32 = 0x0002;
/// Win32 `MOD_SHIFT` modifier flag (`0x0004`).
pub const MOD_SHIFT: u32 = 0x0004;
/// Win32 `MOD_WIN` modifier flag (`0x0008`).
pub const MOD_WIN: u32 = 0x0008;
/// Win32 `MOD_NOREPEAT` modifier flag (`0x4000`), applied at `RegisterHotKey` time.
pub const MOD_NOREPEAT: u32 = 0x4000;

const VK_PAUSE: u32 = 0x13;
const VK_SPACE: u32 = 0x20;
const VK_PRIOR: u32 = 0x21;
const VK_NEXT: u32 = 0x22;
const VK_END: u32 = 0x23;
const VK_HOME: u32 = 0x24;
const VK_LEFT: u32 = 0x25;
const VK_UP: u32 = 0x26;
const VK_RIGHT: u32 = 0x27;
const VK_DOWN: u32 = 0x28;
const VK_INSERT: u32 = 0x2D;
const VK_DELETE: u32 = 0x2E;
const VK_F1: u32 = 0x70;
const VK_F13: u32 = 0x7C;
const VK_F24: u32 = 0x87;
const VK_SCROLL: u32 = 0x91;
const VK_OEM_1: u32 = 0xBA;
const VK_OEM_PLUS: u32 = 0xBB;
const VK_OEM_COMMA: u32 = 0xBC;
const VK_OEM_MINUS: u32 = 0xBD;
const VK_OEM_PERIOD: u32 = 0xBE;
const VK_OEM_2: u32 = 0xBF;
const VK_OEM_3: u32 = 0xC0;
const VK_OEM_4: u32 = 0xDB;
const VK_OEM_5: u32 = 0xDC;
const VK_OEM_6: u32 = 0xDD;
const VK_OEM_7: u32 = 0xDE;

/// Total number of global hotkey actions supported by SlateHUD.
pub const HOTKEY_ACTION_COUNT: usize = 6;

/// Actions that can be bound to global Windows hotkeys.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HotkeyAction {
    ToggleHud,
    TogglePrivacy,
    ReloadLayout,
    OpenSettings,
    QuickNote,
    CycleProfile,
}

impl HotkeyAction {
    pub const ALL: [Self; HOTKEY_ACTION_COUNT] = [
        Self::ToggleHud,
        Self::TogglePrivacy,
        Self::ReloadLayout,
        Self::OpenSettings,
        Self::QuickNote,
        Self::CycleProfile,
    ];

    /// Stable Win32 `RegisterHotKey` integer ID (`1..=6`).
    pub const fn id(self) -> i32 {
        match self {
            Self::ToggleHud => 1,
            Self::TogglePrivacy => 2,
            Self::ReloadLayout => 3,
            Self::OpenSettings => 4,
            Self::QuickNote => 5,
            Self::CycleProfile => 6,
        }
    }

    /// Maps a Win32 `WM_HOTKEY` `wParam` ID back to a `HotkeyAction`.
    pub const fn from_id(id: i32) -> Option<Self> {
        match id {
            1 => Some(Self::ToggleHud),
            2 => Some(Self::TogglePrivacy),
            3 => Some(Self::ReloadLayout),
            4 => Some(Self::OpenSettings),
            5 => Some(Self::QuickNote),
            6 => Some(Self::CycleProfile),
            _ => None,
        }
    }

    /// Zero-based index into fixed `HOTKEY_ACTION_COUNT`-slot hotkey state arrays.
    pub const fn index(self) -> usize {
        match self {
            Self::ToggleHud => 0,
            Self::TogglePrivacy => 1,
            Self::ReloadLayout => 2,
            Self::OpenSettings => 3,
            Self::QuickNote => 4,
            Self::CycleProfile => 5,
        }
    }

    /// Human-readable label shown in Settings.
    pub const fn label(self) -> &'static str {
        match self {
            Self::ToggleHud => "Show / Hide HUD",
            Self::TogglePrivacy => "Toggle Privacy Mode",
            Self::ReloadLayout => "Reload Layout",
            Self::OpenSettings => "Open Settings",
            Self::QuickNote => "Quick-capture note",
            Self::CycleProfile => "Cycle profile",
        }
    }
}

/// Parsed Win32 hotkey chord (modifier bit flags + virtual-key code).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct HotkeySpec {
    pub modifiers: u32,
    pub vk: u32,
}

/// Live registration status reported back from the tray HWND thread.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HotkeyRegState {
    Unset,
    Active,
    Conflict,
    Invalid(String),
}

/// Returns the default `HOTKEY_ACTION_COUNT`-slot `Unset` hotkey registration state array.
pub fn default_hotkey_states() -> [(HotkeyAction, HotkeyRegState); HOTKEY_ACTION_COUNT] {
    [
        (HotkeyAction::ToggleHud, HotkeyRegState::Unset),
        (HotkeyAction::TogglePrivacy, HotkeyRegState::Unset),
        (HotkeyAction::ReloadLayout, HotkeyRegState::Unset),
        (HotkeyAction::OpenSettings, HotkeyRegState::Unset),
        (HotkeyAction::QuickNote, HotkeyRegState::Unset),
        (HotkeyAction::CycleProfile, HotkeyRegState::Unset),
    ]
}

/// Returns `true` for extended function keys `F13..=F24`, which may be bound without modifiers.
pub const fn is_f13_to_f24(vk: u32) -> bool {
    vk >= VK_F13 && vk <= VK_F24
}

/// Parses a single main key token (case-insensitive) into a Win32 `VK_*` code.
pub fn parse_key_token(token: &str) -> Option<u32> {
    let trimmed = token.trim();
    if trimmed.is_empty() {
        return None;
    }

    if trimmed.len() == 1 {
        let b = trimmed.as_bytes()[0];
        if b.is_ascii_alphabetic() {
            return Some(u32::from(b.to_ascii_uppercase()));
        }
        if b.is_ascii_digit() {
            return Some(u32::from(b));
        }
        return match b {
            b'`' => Some(VK_OEM_3),
            b'-' => Some(VK_OEM_MINUS),
            b'=' => Some(VK_OEM_PLUS),
            b'[' => Some(VK_OEM_4),
            b']' => Some(VK_OEM_6),
            b'\\' => Some(VK_OEM_5),
            b';' => Some(VK_OEM_1),
            b'\'' => Some(VK_OEM_7),
            b',' => Some(VK_OEM_COMMA),
            b'.' => Some(VK_OEM_PERIOD),
            b'/' => Some(VK_OEM_2),
            _ => None,
        };
    }

    let lower = trimmed.to_ascii_lowercase();
    if let Some(rest) = lower.strip_prefix('f')
        && !rest.is_empty()
        && !rest.starts_with('0')
        && rest.bytes().all(|b| b.is_ascii_digit())
        && let Ok(n) = rest.parse::<u32>()
        && (1..=24).contains(&n)
    {
        return Some(VK_F1 + (n - 1));
    }

    match lower.as_str() {
        "space" => Some(VK_SPACE),
        "insert" | "ins" => Some(VK_INSERT),
        "delete" | "del" => Some(VK_DELETE),
        "home" => Some(VK_HOME),
        "end" => Some(VK_END),
        "pageup" | "pgup" | "page_up" => Some(VK_PRIOR),
        "pagedown" | "pgdn" | "pgdown" | "page_down" => Some(VK_NEXT),
        "up" | "arrowup" => Some(VK_UP),
        "down" | "arrowdown" => Some(VK_DOWN),
        "left" | "arrowleft" => Some(VK_LEFT),
        "right" | "arrowright" => Some(VK_RIGHT),
        "pause" | "break" => Some(VK_PAUSE),
        "scrolllock" | "scroll_lock" | "scroll" => Some(VK_SCROLL),
        "backquote" | "grave" | "tilde" => Some(VK_OEM_3),
        "minus" => Some(VK_OEM_MINUS),
        "equal" | "equals" | "plus" => Some(VK_OEM_PLUS),
        "bracketleft" | "lbracket" => Some(VK_OEM_4),
        "bracketright" | "rbracket" => Some(VK_OEM_6),
        "backslash" => Some(VK_OEM_5),
        "semicolon" => Some(VK_OEM_1),
        "quote" | "apostrophe" => Some(VK_OEM_7),
        "comma" => Some(VK_OEM_COMMA),
        "period" | "dot" => Some(VK_OEM_PERIOD),
        "slash" => Some(VK_OEM_2),
        _ => None,
    }
}

/// Parses a hotkey string such as `"Ctrl+Shift+H"` into `Option<HotkeySpec>`.
///
/// - Empty/whitespace returns `Ok(None)`.
/// - Modifiers (`Ctrl`, `Alt`, `Shift`, `Win`) are matched case-insensitively in any order.
/// - Bare non-modifier keys are rejected unless `F13..=F24`.
pub fn parse_hotkey(input: &str) -> Result<Option<HotkeySpec>, String> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }

    let mut modifiers = 0u32;
    let mut main_vk: Option<u32> = None;

    for raw_part in trimmed.split('+') {
        let tok = raw_part.trim();
        if tok.is_empty() {
            return Err("Empty token in hotkey binding".to_string());
        }
        match tok.to_ascii_lowercase().as_str() {
            "ctrl" | "control" => modifiers |= MOD_CONTROL,
            "alt" => modifiers |= MOD_ALT,
            "shift" => modifiers |= MOD_SHIFT,
            "win" | "windows" | "super" | "meta" => modifiers |= MOD_WIN,
            _ => {
                if main_vk.is_some() {
                    return Err(format!("Multiple keys specified in hotkey: '{tok}'"));
                }
                let vk = parse_key_token(tok).ok_or_else(|| format!("Unsupported key: '{tok}'"))?;
                main_vk = Some(vk);
            }
        }
    }

    let Some(vk) = main_vk else {
        return Err("Missing key after modifier(s)".to_string());
    };

    if modifiers == 0 && !is_f13_to_f24(vk) {
        return Err("At least one modifier (Ctrl, Alt, Shift, or Win) is required".to_string());
    }

    Ok(Some(HotkeySpec { modifiers, vk }))
}

/// Formats a `HotkeySpec` into canonical `"Ctrl+Alt+Shift+Win+<Key>"` order.
pub fn format_hotkey(spec: &HotkeySpec) -> String {
    let mut parts: Vec<String> = Vec::with_capacity(5);
    if (spec.modifiers & MOD_CONTROL) != 0 {
        parts.push("Ctrl".to_string());
    }
    if (spec.modifiers & MOD_ALT) != 0 {
        parts.push("Alt".to_string());
    }
    if (spec.modifiers & MOD_SHIFT) != 0 {
        parts.push("Shift".to_string());
    }
    if (spec.modifiers & MOD_WIN) != 0 {
        parts.push("Win".to_string());
    }
    parts.push(format_vk_name(spec.vk));
    parts.join("+")
}

fn format_vk_name(vk: u32) -> String {
    if (0x41..=0x5A).contains(&vk) || (0x30..=0x39).contains(&vk) {
        return char::from_u32(vk).unwrap_or('?').to_string();
    }
    if (VK_F1..=VK_F24).contains(&vk) {
        return format!("F{}", vk - VK_F1 + 1);
    }
    match vk {
        VK_SPACE => "Space".to_string(),
        VK_INSERT => "Insert".to_string(),
        VK_DELETE => "Delete".to_string(),
        VK_HOME => "Home".to_string(),
        VK_END => "End".to_string(),
        VK_PRIOR => "PageUp".to_string(),
        VK_NEXT => "PageDown".to_string(),
        VK_UP => "Up".to_string(),
        VK_DOWN => "Down".to_string(),
        VK_LEFT => "Left".to_string(),
        VK_RIGHT => "Right".to_string(),
        VK_PAUSE => "Pause".to_string(),
        VK_SCROLL => "ScrollLock".to_string(),
        VK_OEM_3 => "`".to_string(),
        VK_OEM_MINUS => "-".to_string(),
        VK_OEM_PLUS => "=".to_string(),
        VK_OEM_4 => "[".to_string(),
        VK_OEM_6 => "]".to_string(),
        VK_OEM_5 => "\\".to_string(),
        VK_OEM_1 => ";".to_string(),
        VK_OEM_7 => "'".to_string(),
        VK_OEM_COMMA => ",".to_string(),
        VK_OEM_PERIOD => ".".to_string(),
        VK_OEM_2 => "/".to_string(),
        _ => format!("VK_0x{vk:02X}"),
    }
}

/// Trims a raw hotkey config string and canonicalizes valid chords, leaving invalid
/// strings trimmed so Settings can display `Invalid` rather than silently wiping typos.
pub fn normalize_hotkey_string(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    match parse_hotkey(trimmed) {
        Ok(Some(spec)) => format_hotkey(&spec),
        Ok(None) => String::new(),
        Err(_) => trimmed.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn action_ids_are_stable_one_through_six() {
        assert_eq!(HOTKEY_ACTION_COUNT, 6);
        assert_eq!(HotkeyAction::ALL.len(), HOTKEY_ACTION_COUNT);
        assert_eq!(HotkeyAction::ToggleHud.id(), 1);
        assert_eq!(HotkeyAction::TogglePrivacy.id(), 2);
        assert_eq!(HotkeyAction::ReloadLayout.id(), 3);
        assert_eq!(HotkeyAction::OpenSettings.id(), 4);
        assert_eq!(HotkeyAction::QuickNote.id(), 5);
        assert_eq!(HotkeyAction::QuickNote.index(), 4);
        assert_eq!(HotkeyAction::QuickNote.label(), "Quick-capture note");
        assert_eq!(HotkeyAction::CycleProfile.id(), 6);
        assert_eq!(HotkeyAction::CycleProfile.index(), 5);
        assert_eq!(HotkeyAction::CycleProfile.label(), "Cycle profile");
        for (idx, action) in HotkeyAction::ALL.iter().copied().enumerate() {
            assert_eq!(action.index(), idx);
            assert_eq!(HotkeyAction::from_id(action.id()), Some(action));
        }
        let defaults = default_hotkey_states();
        assert_eq!(defaults.len(), HOTKEY_ACTION_COUNT);
        for (idx, (action, state)) in defaults.iter().enumerate() {
            assert_eq!(*action, HotkeyAction::ALL[idx]);
            assert_eq!(*state, HotkeyRegState::Unset);
        }
        assert_eq!(HotkeyAction::from_id(0), None);
        assert_eq!(HotkeyAction::from_id(7), None);
    }

    #[test]
    fn parse_empty_and_whitespace_returns_none() {
        assert_eq!(parse_hotkey(""), Ok(None));
        assert_eq!(parse_hotkey("   \t\n  "), Ok(None));
    }

    #[test]
    fn parse_and_format_canonical_modifier_order_and_keys() {
        let spec = parse_hotkey("win + shift + alt + control + h")
            .unwrap()
            .unwrap();
        assert_eq!(
            spec,
            HotkeySpec {
                modifiers: MOD_CONTROL | MOD_ALT | MOD_SHIFT | MOD_WIN,
                vk: b'H' as u32,
            }
        );
        assert_eq!(format_hotkey(&spec), "Ctrl+Alt+Shift+Win+H");

        let cases = [
            ("ctrl+shift+h", "Ctrl+Shift+H", MOD_CONTROL | MOD_SHIFT, b'H' as u32),
            ("alt+0", "Alt+0", MOD_ALT, b'0' as u32),
            ("ctrl+9", "Ctrl+9", MOD_CONTROL, b'9' as u32),
            ("ctrl+f1", "Ctrl+F1", MOD_CONTROL, 0x70),
            ("alt+f12", "Alt+F12", MOD_ALT, 0x7B),
            ("ctrl+space", "Ctrl+Space", MOD_CONTROL, VK_SPACE),
            ("ctrl+ins", "Ctrl+Insert", MOD_CONTROL, VK_INSERT),
            ("ctrl+del", "Ctrl+Delete", MOD_CONTROL, VK_DELETE),
            ("ctrl+home", "Ctrl+Home", MOD_CONTROL, VK_HOME),
            ("ctrl+end", "Ctrl+End", MOD_CONTROL, VK_END),
            ("alt+pgup", "Alt+PageUp", MOD_ALT, VK_PRIOR),
            ("alt+pgdn", "Alt+PageDown", MOD_ALT, VK_NEXT),
            ("ctrl+arrowup", "Ctrl+Up", MOD_CONTROL, VK_UP),
            ("ctrl+down", "Ctrl+Down", MOD_CONTROL, VK_DOWN),
            ("ctrl+left", "Ctrl+Left", MOD_CONTROL, VK_LEFT),
            ("ctrl+right", "Ctrl+Right", MOD_CONTROL, VK_RIGHT),
            ("ctrl+break", "Ctrl+Pause", MOD_CONTROL, VK_PAUSE),
            ("ctrl+scroll", "Ctrl+ScrollLock", MOD_CONTROL, VK_SCROLL),
            ("ctrl+`", "Ctrl+`", MOD_CONTROL, VK_OEM_3),
            ("ctrl+-", "Ctrl+-", MOD_CONTROL, VK_OEM_MINUS),
            ("ctrl+plus", "Ctrl+=", MOD_CONTROL, VK_OEM_PLUS),
            ("ctrl+=", "Ctrl+=", MOD_CONTROL, VK_OEM_PLUS),
            ("ctrl+[", "Ctrl+[", MOD_CONTROL, VK_OEM_4),
            ("ctrl+]", "Ctrl+]", MOD_CONTROL, VK_OEM_6),
            ("ctrl+\\", "Ctrl+\\", MOD_CONTROL, VK_OEM_5),
            ("ctrl+semicolon", "Ctrl+;", MOD_CONTROL, VK_OEM_1),
            ("ctrl+'", "Ctrl+'", MOD_CONTROL, VK_OEM_7),
            ("ctrl+,", "Ctrl+,", MOD_CONTROL, VK_OEM_COMMA),
            ("ctrl+.", "Ctrl+.", MOD_CONTROL, VK_OEM_PERIOD),
            ("ctrl+/", "Ctrl+/", MOD_CONTROL, VK_OEM_2),
        ];

        for (raw, expected_fmt, expected_mods, expected_vk) in cases {
            let parsed = parse_hotkey(raw)
                .unwrap_or_else(|e| panic!("failed to parse '{raw}': {e}"))
                .unwrap();
            assert_eq!(parsed.modifiers, expected_mods, "mods for '{raw}'");
            assert_eq!(parsed.vk, expected_vk, "vk for '{raw}'");
            let formatted = format_hotkey(&parsed);
            assert_eq!(formatted, expected_fmt, "format for '{raw}'");
            assert_eq!(
                parse_hotkey(&formatted).unwrap().unwrap(),
                parsed,
                "round-trip for '{formatted}'"
            );
        }
    }

    #[test]
    fn bare_keys_rejected_except_f13_to_f24() {
        for bare in ["A", "z", "0", "Space", "F1", "F12", "Home", "Pause", "ScrollLock", ";", "/"] {
            assert!(
                parse_hotkey(bare).is_err(),
                "bare key '{bare}' should require a modifier"
            );
        }

        for n in 13..=24u32 {
            let raw = format!("f{n}");
            let spec = parse_hotkey(&raw).unwrap().unwrap();
            assert_eq!(spec.modifiers, 0);
            assert_eq!(spec.vk, VK_F1 + (n - 1));
            assert_eq!(format_hotkey(&spec), format!("F{n}"));
        }
    }

    #[test]
    fn invalid_inputs_return_errors_and_normalize_preserves_trimmed_typos() {
        for bad in [
            "Ctrl",
            "Ctrl+Shift",
            "Ctrl+",
            "+H",
            "Ctrl++H",
            "Ctrl+A+B",
            "Ctrl+F0",
            "Ctrl+F01",
            "Ctrl+F25",
            "Ctrl+NotAKey",
        ] {
            assert!(parse_hotkey(bad).is_err(), "expected error for '{bad}'");
        }

        assert_eq!(normalize_hotkey_string("  shift + ctrl + h  "), "Ctrl+Shift+H");
        assert_eq!(normalize_hotkey_string("   "), "");
        assert_eq!(normalize_hotkey_string("  Ctrl+BadKey  "), "Ctrl+BadKey");
    }
}
