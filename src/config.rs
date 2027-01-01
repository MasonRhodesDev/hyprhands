//! The owner's LOADED Hyprland config, read over IPC and never written.
//!
//! hyprhands does not edit config files and does not add runtime binds or keywords: everything
//! here comes from queries (`binds`, `getoption`, `devices`). What it is for:
//!
//! - telling an agent what the owner's keys do (SUPER+Q opens a terminal, and so on), so it can
//!   drive the owner's own launchers instead of guessing;
//! - refusing to send a combo the compositor would catch as a bind, unless the caller says it
//!   means to trigger that bind: app-level keys must reach the app;
//! - knowing the input behaviour that changes what an action does (focus follows the mouse,
//!   the owner's layout and repeat settings).

use crate::hypr::Instance;
use crate::draw::Rgba;
use crate::keymap::{self, Combo, KEYCODE_BASE, Keymap};
use crate::layout::{self, Layout};
use anyhow::{Context, Result};
use serde::Serialize;
use serde_json::Value;
use std::collections::BTreeSet;
use xkbcommon::xkb::{self, Keysym, keysyms};

/// Hyprland's modifier mask bits, in its own names.
const MASK: [(u32, &str); 8] = [
    (1, "shift"),
    (2, "caps"),
    (4, "ctrl"),
    (8, "alt"),
    (16, "mod2"),
    (32, "mod3"),
    (64, "super"),
    (128, "mod5"),
];
/// Lock-style modifiers that do not change which bind a key hits.
const LOCKS: [&str; 2] = ["caps", "mod2"];

/// Options that change what an input does.
pub const OPTIONS: [&str; 10] = [
    "input:follow_mouse",
    "input:mouse_refocus",
    "input:repeat_rate",
    "input:repeat_delay",
    "cursor:no_warps",
    "cursor:persistent_warps",
    "cursor:warp_on_change_workspace",
    "cursor:warp_on_monitor_change",
    "cursor:warp_back_after_non_mouse_input",
    "general:col.active_border",
];

#[derive(Clone, Debug, Serialize, PartialEq)]
pub struct Bind {
    pub mods: Vec<&'static str>,
    pub key: String,
    pub keycode: u32,
    pub description: String,
    pub dispatcher: String,
    pub arg: String,
    pub submap: String,
    pub mouse: bool,
    pub release: bool,
    pub non_consuming: bool,
    pub locked: bool,
}

impl Bind {
    pub fn from_json(b: &Value) -> Self {
        let mask = b["modmask"].as_u64().unwrap_or(0) as u32;
        Self {
            mods: MASK.iter().filter(|(bit, _)| mask & bit != 0).map(|(_, n)| *n).collect(),
            key: b["key"].as_str().unwrap_or_default().to_owned(),
            keycode: b["keycode"].as_u64().unwrap_or(0) as u32,
            description: b["description"].as_str().unwrap_or_default().to_owned(),
            dispatcher: b["dispatcher"].as_str().unwrap_or_default().to_owned(),
            arg: b["arg"].as_str().unwrap_or_default().to_owned(),
            submap: b["submap"].as_str().unwrap_or_default().to_owned(),
            mouse: b["mouse"].as_bool().unwrap_or(false),
            release: b["release"].as_bool().unwrap_or(false),
            non_consuming: b["non_consuming"].as_bool().unwrap_or(false),
            locked: b["locked"].as_bool().unwrap_or(false),
        }
    }

    /// Whether pressing `combo` in the default submap would fire this bind (and, unless the bind
    /// is non-consuming, never reach the focused app).
    pub fn catches(&self, combo: &Combo, km: &Keymap, layout: &Layout) -> bool {
        if self.mouse || !self.submap.is_empty() {
            return false;
        }
        let mut held = BTreeSet::new();
        for name in &combo.mods {
            let on_press = !self.release && self.sits_on(km.codes[&format!("M_{name}")], keymap::modifier_keysym(name), &held, layout);
            if on_press {
                return true;
            }
            held.insert(if *name == "altgr" { "mod5" } else { name });
        }
        self.sits_on(km.codes["KEY"], Some(combo.keysym), &held, layout)
    }

    fn sits_on(&self, evdev_code: u32, sent: Option<Keysym>, held: &BTreeSet<&str>, layout: &Layout) -> bool {
        let code = evdev_code + KEYCODE_BASE;
        let wanted: BTreeSet<&str> = self.mods.iter().copied().filter(|m| !LOCKS.contains(m)).collect();
        let named = self.keysym();
        [sent, layout.unmodified(code)].into_iter().any(|sym| {
            let mut mods = held.clone();
            mods.extend(sym.and_then(own_modifier));
            mods == wanted && (self.keycode == code || (named.is_some() && named == sym))
        })
    }

    fn keysym(&self) -> Option<Keysym> {
        let name = match self.key.to_ascii_uppercase().as_str() {
            "CTRL_L" => "Control_L",
            "CTRL_R" => "Control_R",
            _ => &self.key,
        };
        layout::real(xkb::keysym_from_name(name, xkb::KEYSYM_CASE_INSENSITIVE))
    }

    pub fn label(&self) -> String {
        let mut parts: Vec<String> = self.mods.iter().map(|m| m.to_uppercase()).collect();
        parts.push(if self.key.is_empty() { format!("code:{}", self.keycode) } else { self.key.clone() });
        parts.join("+")
    }
}

fn own_modifier(sym: Keysym) -> Option<&'static str> {
    match sym.raw() {
        keysyms::KEY_Shift_L | keysyms::KEY_Shift_R => Some("shift"),
        keysyms::KEY_Control_L | keysyms::KEY_Control_R => Some("ctrl"),
        keysyms::KEY_Alt_L | keysyms::KEY_Alt_R => Some("alt"),
        keysyms::KEY_Super_L | keysyms::KEY_Super_R => Some("super"),
        _ => None,
    }
}

#[derive(Clone, Debug, Serialize, Default)]
pub struct Config {
    pub binds: Vec<Bind>,
    pub options: serde_json::Map<String, Value>,
    pub keyboards: Vec<Value>,
    #[serde(skip)]
    pub layout: Layout,
}

impl Config {
    pub fn load(instance: &Instance) -> Result<Self> {
        Self::read(|command| instance.query(command))
    }

    fn read(query: impl Fn(&str) -> Result<Value>) -> Result<Self> {
        let binds = query("binds")?.as_array().context("Hyprland did not list its binds")?.iter().map(Bind::from_json).collect();
        let mut options = serde_json::Map::new();
        for name in OPTIONS {
            if let Ok(v) = query(&format!("getoption {name}")) {
                options.insert(name.to_owned(), v);
            }
        }
        for name in layout::OPTIONS {
            options.insert(name.to_owned(), query(&format!("getoption {name}"))?);
        }
        let keyboards = query("devices").ok().and_then(|d| d["keyboards"].as_array().cloned()).unwrap_or_default();
        let layout = Layout::load(&options)?;
        Ok(Self { binds, options, keyboards, layout })
    }

    /// Whether focusing a window from a dispatcher warps the cursor to its centre: Hyprland's
    /// default, off only with `cursor:no_warps`.
    pub fn warps_on_focus(&self) -> bool {
        let v = self.options.get("cursor:no_warps");
        !v.is_some_and(|v| v["bool"].as_bool().unwrap_or(false) || v["int"].as_i64().unwrap_or(0) != 0)
    }

    /// The owner's accent: the first colour of the active window border (`AARRGGBB`, possibly a
    /// gradient such as `ffa4c9fe ff8d9199 45deg`), which the overlay turns around.
    pub fn theme_accent(&self) -> Option<Rgba> {
        let v = self.options.get("general:col.active_border")?;
        let text = v["gradient"].as_str().or(v["str"].as_str())?;
        let hex = text.split_whitespace().next()?.trim_start_matches("0x");
        let n = u32::from_str_radix(hex, 16).ok()?;
        Some(Rgba((n >> 16) as u8, (n >> 8) as u8, n as u8, 0xff))
    }

    /// The bind that would swallow `combo`, if any. Non-consuming binds still pass the key on, so
    /// they do not count.
    pub fn swallowed_by(&self, combo: &Combo, km: &Keymap) -> Option<&Bind> {
        self.binds.iter().find(|b| !b.non_consuming && b.catches(combo, km, &self.layout))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::keymap::{for_combo, parse_combo};
    use serde_json::json;

    fn cfg() -> Config {
        Config {
            binds: [
                json!({"modmask": 64, "key": "Q", "description": "Apps: Terminal", "dispatcher": "exec_cmd", "submap": ""}),
                json!({"modmask": 65, "key": "BackSpace", "dispatcher": "exec_cmd", "submap": ""}),
                json!({"modmask": 0, "key": "Escape", "dispatcher": "submap", "submap": "resize"}),
                json!({"modmask": 4, "key": "F13", "non_consuming": true, "submap": ""}),
                json!({"modmask": 13, "key": "", "keycode": 55, "submap": ""}),
                json!({"modmask": 64, "key": "slash", "keycode": 0, "submap": ""}),
                json!({"modmask": 128, "key": "E", "keycode": 0, "submap": ""}),
            ]
            .iter()
            .map(Bind::from_json)
            .collect(),
            layout: layout::named("us", ""),
            ..Default::default()
        }
    }

    fn swallowed<'a>(c: &'a Config, combo: &str) -> Option<&'a Bind> {
        let combo = parse_combo(combo).unwrap();
        c.swallowed_by(&combo, &for_combo(&combo, &c.layout).unwrap())
    }

    #[test]
    fn a_bind_by_position_or_by_the_name_of_a_sign_is_found_too() {
        let c = cfg();
        assert_eq!(swallowed(&c, "ctrl+alt+shift+v").unwrap().label(), "SHIFT+CTRL+ALT+code:55");
        assert!(swallowed(&c, "ctrl+alt+shift+b").is_none());
        assert_eq!(swallowed(&c, "super+/").unwrap().label(), "SUPER+slash");
        assert!(swallowed(&c, "altgr+e").is_some());
        let german = Config { layout: layout::named("de", ""), ..cfg() };
        assert_eq!(swallowed(&german, "ctrl+alt+shift+v").unwrap().keycode, 55);
    }

    fn with_bind(bind: Value) -> Config {
        Config { binds: vec![Bind::from_json(&bind)], ..cfg() }
    }

    #[test]
    fn a_press_bind_on_a_modifier_key_of_the_combo_is_found() {
        for (bind, caught, free) in [
            (json!({"modmask": 64, "key": "SUPER_L"}), "super+e", "ctrl+e"),
            (json!({"modmask": 64, "keycode": 133}), "super+e", "ctrl+e"),
            (json!({"modmask": 68, "key": "Control_L"}), "super+ctrl+x", "ctrl+super+x"),
            (json!({"modmask": 68, "key": "CTRL_L"}), "super+ctrl+x", "ctrl+x"),
            (json!({"modmask": 0, "key": "ISO_Level3_Shift"}), "altgr+x", "x"),
        ] {
            let c = with_bind(bind);
            assert!(swallowed(&c, caught).is_some(), "{caught} presses {}", c.binds[0].label());
            assert!(swallowed(&c, free).is_none(), "{free} does not press {}", c.binds[0].label());
        }
    }

    #[test]
    fn a_bind_on_releasing_a_modifier_does_not_hold_back_its_combos() {
        assert!(swallowed(&with_bind(json!({"modmask": 64, "key": "SUPER_L", "release": true})), "super+e").is_none());
    }

    #[test]
    fn a_modifier_named_twice_does_not_hide_a_bind() {
        let c = with_bind(json!({"modmask": 4, "key": "Q"}));
        assert!(swallowed(&c, "ctrl+ctrl+q").is_some());
        assert!(swallowed(&c, "control+ctrl+q").is_some());
    }

    fn answer(command: &str) -> Value {
        match command {
            "binds" => json!([{"modmask": 4, "key": "Q"}]),
            "getoption input:kb_layout" => json!({"str": "de"}),
            _ => json!({"str": ""}),
        }
    }

    #[test]
    fn a_config_without_its_binds_or_its_layout_is_an_error() {
        let complete = Config::read(|command| Ok(answer(command))).unwrap();
        assert_eq!((complete.binds.len(), for_combo(&parse_combo("ctrl+z").unwrap(), &complete.layout).unwrap().codes["KEY"]), (1, 21));
        for option in layout::OPTIONS {
            let asked = format!("getoption {option}");
            assert!(Config::read(|command| if command == asked { anyhow::bail!("timed out") } else { Ok(answer(command)) }).is_err(), "{option} times out");
            assert!(Config::read(|command| Ok(if command == asked { json!({"int": 1}) } else { answer(command) })).is_err(), "{option} has no str");
        }
        assert!(Config::read(|command| Ok(if command == "binds" { json!({}) } else { answer(command) })).is_err());
    }

    #[test]
    fn the_theme_accent_is_the_borders_first_colour() {
        let mut c = cfg();
        c.options.insert("general:col.active_border".into(), json!({"gradient": "ffa4c9fe ff8d9199 45deg"}));
        assert_eq!(c.theme_accent(), Some(Rgba(0xa4, 0xc9, 0xfe, 0xff)));
        c.options.insert("general:col.active_border".into(), json!({"gradient": "nonsense"}));
        assert_eq!(c.theme_accent(), None);
    }

    #[test]
    fn modmask_decodes_to_names_and_labels() {
        let c = cfg();
        assert_eq!(c.binds[1].mods, vec!["shift", "super"]);
        assert_eq!(c.binds[1].label(), "SHIFT+SUPER+BackSpace");
    }

    #[test]
    fn a_combo_a_bind_would_swallow_is_found_case_insensitively() {
        let c = cfg();
        assert_eq!(swallowed(&c, "super+q").unwrap().description, "Apps: Terminal");
        assert!(swallowed(&c, "super+shift+backspace").is_some());
        assert!(swallowed(&c, "ctrl+q").is_none());
    }

    #[test]
    fn submap_mouse_and_non_consuming_binds_let_the_key_through() {
        let c = cfg();
        assert!(swallowed(&c, "esc").is_none(), "only active inside its submap");
        assert!(swallowed(&c, "ctrl+F13").is_none(), "non-consuming");
    }

    #[test]
    fn a_numlock_bit_does_not_hide_a_bind() {
        let locked = Bind::from_json(&json!({"modmask": 64 | 16, "key": "Return", "submap": ""}));
        let c = Config { binds: vec![locked], ..cfg() };
        assert!(swallowed(&c, "super+Return").is_some());
    }
}
