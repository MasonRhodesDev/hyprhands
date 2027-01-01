//! XKB keymaps generated for exactly the keys an input needs, so typing is layout-independent
//! and unicode-correct: the Nth key of a text's keymap produces the Nth character.
//!
//! Approach from hypruse's `wire.py` (MIT, Ilyas Khallouki), itself after wtype: characters as
//! `U<hex>` keysyms, and a combo's modifiers as real keys with a `modifier_map`, pressed and
//! released like a physical keyboard's, so no modifier-mask numbering has to be agreed on.

use crate::layout::{self, Layout};
use anyhow::{Context, Result, anyhow, bail};
use std::collections::HashMap;
use std::fmt::Write;
use xkbcommon::xkb::{self, Keysym};

/// xkb keycode = evdev code + 8.
pub const KEYCODE_BASE: u32 = 8;

/// A keymap and the evdev code of each entry, by label.
pub struct Keymap {
    pub text: String,
    pub codes: HashMap<String, u32>,
}

struct Entry {
    label: String,
    keysym: String,
    code: u32,
}

fn build(entries: &[Entry], modmap: &[(String, String)]) -> Keymap {
    let mut kc = String::new();
    let mut sy = String::new();
    let mut codes = HashMap::new();
    for Entry { label, keysym, code } in entries {
        let _ = writeln!(kc, "    <{label}> = {code};");
        let _ = writeln!(sy, "    key <{label}> {{ [ {keysym} ] }};");
        codes.insert(label.clone(), code - KEYCODE_BASE);
    }
    for (xkb_mod, label) in modmap {
        let _ = writeln!(sy, "    modifier_map {xkb_mod} {{ <{label}> }};");
    }
    let text = format!(
        "xkb_keymap {{\n  xkb_keycodes {{\n    minimum = {min};\n    maximum = {max};\n{kc}  }};\n  \
         xkb_types {{ include \"complete\" }};\n  xkb_compat {{ include \"complete\" }};\n  \
         xkb_symbols \"(unnamed)\" {{\n{sy}  }};\n}};\n",
        min = KEYCODE_BASE,
        max = entries.iter().map(|e| e.code).max().unwrap_or(KEYCODE_BASE) + 1,
    );
    Keymap { text, codes }
}

pub fn unicode_keysym(ch: char) -> String {
    format!("U{:04X}", ch as u32)
}

/// One key per distinct character, labelled `C<index>`; returns the keymap and the characters in
/// key order.
pub fn for_text(text: &str) -> (Keymap, Vec<char>) {
    let mut chars: Vec<char> = Vec::new();
    for ch in text.chars() {
        if !chars.contains(&ch) {
            chars.push(ch);
        }
    }
    let entries: Vec<Entry> = (0..)
        .zip(&chars)
        .map(|(i, c)| Entry { label: format!("C{i}"), keysym: unicode_keysym(*c), code: KEYCODE_BASE + 1 + i })
        .collect();
    (build(&entries, &[]), chars)
}

/// A parsed combo like `ctrl+shift+t`, `esc`, `F5`, `alt+Left`.
#[derive(Debug, PartialEq)]
pub struct Combo {
    pub mods: Vec<&'static str>,
    pub keysym: Keysym,
}

const MODS: [(&str, &str, &str); 5] = [
    // name, keysym, xkb real modifier
    ("shift", "Shift_L", "Shift"),
    ("ctrl", "Control_L", "Control"),
    ("alt", "Alt_L", "Mod1"),
    ("super", "Super_L", "Mod4"),
    ("altgr", "ISO_Level3_Shift", "Mod5"),
];

fn named_key(name: &str) -> Option<&'static str> {
    Some(match name.to_ascii_lowercase().as_str() {
        "enter" | "return" => "Return",
        "esc" | "escape" => "Escape",
        "backspace" => "BackSpace",
        "delete" | "del" => "Delete",
        "tab" => "Tab",
        "space" => "space",
        "left" => "Left",
        "right" => "Right",
        "up" => "Up",
        "down" => "Down",
        "home" => "Home",
        "end" => "End",
        "pageup" | "page_up" | "prior" => "Prior",
        "pagedown" | "page_down" | "next" => "Next",
        "insert" => "Insert",
        _ => return None,
    })
}

pub fn parse_combo(combo: &str) -> Result<Combo> {
    let parts: Vec<&str> = combo.split('+').map(str::trim).filter(|p| !p.is_empty()).collect();
    let Some((key, mod_names)) = parts.split_last() else { bail!("empty key combo") };
    let mut mods = Vec::new();
    for m in mod_names {
        let lower = m.to_ascii_lowercase();
        let lower = match lower.as_str() {
            "control" => "ctrl",
            "logo" | "win" | "meta" => "super",
            other => other,
        };
        match MODS.iter().find(|(name, _, _)| *name == lower) {
            Some((name, _, _)) if mods.contains(name) => {}
            Some((name, _, _)) => mods.push(*name),
            None => bail!("unknown modifier {m:?} in {combo:?}"),
        }
    }
    let function_key = key.strip_prefix(['F', 'f']).filter(|n| !n.is_empty() && n.chars().all(|c| c.is_ascii_digit()));
    let keysym = if let Some(k) = named_key(key) {
        keysym(k)
    } else if let Some(n) = function_key {
        keysym(&format!("F{n}"))
    } else if let Ok(c) = key.parse::<char>() {
        // a letter combined with ctrl/alt means the lowercase key, as a physical keyboard sends
        xkb::utf32_to_keysym(u32::from(if mods.is_empty() { c } else { c.to_ascii_lowercase() }))
    } else {
        bail!("unknown key {key:?} in {combo:?}");
    };
    let keysym = layout::real(keysym).ok_or_else(|| anyhow!("unknown key {key:?} in {combo:?}"))?;
    Ok(Combo { mods, keysym })
}

fn keysym(name: &str) -> Keysym {
    xkb::keysym_from_name(name, xkb::KEYSYM_NO_FLAGS)
}

pub fn modifier_keysym(name: &str) -> Option<Keysym> {
    MODS.iter().find(|(n, _, _)| *n == name).map(|(_, sym, _)| keysym(sym))
}

/// The real-modifier bit for a combo modifier name, in xkb's fixed order (Shift, Lock, Control,
/// Mod1..Mod5): what `zwp_virtual_keyboard_v1.modifiers` takes as its depressed mask.
pub fn mod_mask(name: &str) -> u32 {
    let real = MODS.iter().find(|(n, _, _)| *n == name).map_or("", |m| m.2);
    ["Shift", "Lock", "Control", "Mod1", "Mod2", "Mod3", "Mod4", "Mod5"].iter().position(|r| *r == real).map_or(0, |i| 1 << i)
}

/// The keymap for one combo: its modifier keys (`M_<name>`) plus the key (`KEY`).
pub fn for_combo(combo: &Combo, layout: &Layout) -> Result<Keymap> {
    let mut unused = layout.unused();
    let mut entry = |label: String, sym: Keysym| {
        let code = layout.position(sym).or_else(|| unused.next()).context("the keyboard layout has no free key")?;
        anyhow::Ok(Entry { label, keysym: xkb::keysym_get_name(sym), code })
    };
    let mut entries = vec![entry("KEY".to_owned(), combo.keysym)?];
    let mut modmap = Vec::new();
    for m in &combo.mods {
        let (_, name, xkb_mod) = MODS.iter().find(|(n, _, _)| n == m).unwrap();
        entries.push(entry(format!("M_{m}"), keysym(name))?);
        modmap.push(((*xkb_mod).to_owned(), format!("M_{m}")));
    }
    Ok(build(&entries, &modmap))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_gets_one_key_per_distinct_character_in_order() {
        let (km, chars) = for_text("héllo €");
        assert_eq!(chars, vec!['h', 'é', 'l', 'o', ' ', '€']);
        assert!(km.text.contains("key <C1> { [ U00E9 ] };"));
        assert!(km.text.contains("key <C5> { [ U20AC ] };"));
        assert_eq!(km.codes["C0"], 1);
        assert!(km.text.contains("maximum = 15;"));
    }

    #[test]
    fn combos_parse_to_modifier_keys_and_a_keysym() {
        let parsed = |combo| parse_combo(combo).map(|c| (c.mods, xkb::keysym_get_name(c.keysym))).unwrap();
        assert_eq!(parsed("ctrl+shift+T"), (vec!["ctrl", "shift"], "t".into()));
        assert_eq!(parsed("alt+Left"), (vec!["alt"], "Left".into()));
        assert_eq!(parsed("super+enter"), (vec!["super"], "Return".into()));
        assert_eq!(parsed("esc").1, "Escape");
        assert_eq!(parsed("control+ctrl+q"), (vec!["ctrl"], "q".into()), "a modifier named twice is held once");
        assert_eq!(parsed("F5").1, "F5");
        assert_eq!(parsed("f").1, "f");
        assert_eq!(parsed("A").1, "A", "a bare capital types a capital");
        assert_eq!(parsed("€").1, "EuroSign");
        for unknown in ["hyper+x", "", "F99", "nokey"] {
            assert!(parse_combo(unknown).is_err(), "{unknown}");
        }
    }

    fn pressed(combo: &str, layout: &Layout) -> Keymap {
        for_combo(&parse_combo(combo).unwrap(), layout).unwrap()
    }

    #[test]
    fn a_combo_presses_the_keys_where_the_owners_layout_has_them() {
        let km = pressed("ctrl+alt+shift+v", &layout::named("us", ""));
        assert_eq!([km.codes["M_ctrl"], km.codes["M_alt"], km.codes["M_shift"], km.codes["KEY"]], [29, 56, 42, 47]);
        assert!(km.text.contains("key <M_ctrl> { [ Control_L ] };"));
        assert!(km.text.contains("key <KEY> { [ v ] };"));
        assert!(km.text.contains("modifier_map Control { <M_ctrl> };"));
        assert_eq!(pressed("ctrl+z", &layout::named("us", "")).codes["KEY"], 44);
        assert_eq!(pressed("ctrl+z", &layout::named("de", "")).codes["KEY"], 21);
        assert_eq!([mod_mask("shift"), mod_mask("ctrl"), mod_mask("alt"), mod_mask("super"), mod_mask("altgr")], [1, 4, 8, 64, 128]);
    }

    #[test]
    fn a_key_the_layout_lacks_gets_a_position_without_a_symbol() {
        let us = layout::named("us", "");
        let km = pressed("ctrl+é", &us);
        assert_eq!(us.unmodified(km.codes["KEY"] + KEYCODE_BASE), None);
        assert!(km.text.contains("key <KEY> { [ eacute ] };"));
    }

    #[test]
    fn every_combo_keymap_compiles_to_the_keysym_it_is_for() {
        let us = layout::named("us", "");
        for combo in ["3", "ctrl+3", "€", "漢", "?", "super+enter", "altgr+e", "ctrl+alt+shift+super+F12"] {
            let km = pressed(combo, &us);
            let context = xkb::Context::new(xkb::CONTEXT_NO_FLAGS);
            let compiled = xkb::Keymap::new_from_string(&context, km.text, xkb::KEYMAP_FORMAT_TEXT_V1, xkb::KEYMAP_COMPILE_NO_FLAGS).unwrap();
            let sym = xkb::State::new(&compiled).key_get_one_sym((km.codes["KEY"] + KEYCODE_BASE).into());
            assert_eq!(sym, parse_combo(combo).unwrap().keysym, "{combo}");
        }
    }
}
