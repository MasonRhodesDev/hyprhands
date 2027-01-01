use anyhow::{Context, Result, anyhow};
use serde_json::{Map, Value};
use std::collections::BTreeMap;
use std::path::PathBuf;
use xkbcommon::xkb::{self, Keycode, Keysym};

pub const OPTIONS: [&str; 6] = [
    "input:kb_file",
    "input:kb_rules",
    "input:kb_model",
    "input:kb_layout",
    "input:kb_variant",
    "input:kb_options",
];
const UNSET: &str = "[[EMPTY]]";
const LARGEST_X11_KEYCODE: u32 = 255;

#[derive(Clone, Debug, Default)]
pub struct Layout {
    keys: BTreeMap<u32, Key>,
}

#[derive(Clone, Debug)]
struct Key {
    unmodified: Option<Keysym>,
    all: Vec<Keysym>,
}

impl Layout {
    pub fn load(options: &Map<String, Value>) -> Result<Self> {
        let text = |name: &str| {
            let value = options.get(name).and_then(|v| v["str"].as_str()).ok_or_else(|| anyhow!("Hyprland did not say what {name} is"))?;
            anyhow::Ok(if value == UNSET { "" } else { value })
        };
        let [file, rules, model, layout, variant, toggles] = OPTIONS.map(text);
        let (file, rules, model, layout, variant, toggles) = (file?, rules?, model?, layout?, variant?, toggles?);
        let context = xkb::Context::new(xkb::CONTEXT_NO_FLAGS);
        let from_names = |rules, model, layout, variant, toggles: &str| {
            xkb::Keymap::new_from_names(&context, rules, model, layout, variant, Some(toggles.to_owned()), xkb::KEYMAP_COMPILE_NO_FLAGS)
        };
        let opened = (!file.is_empty()).then(|| std::fs::File::open(beside_the_config(file)).ok()).flatten();
        let keymap = match opened {
            Some(mut f) => xkb::Keymap::new_from_file(&context, &mut f, xkb::KEYMAP_FORMAT_TEXT_V1, xkb::KEYMAP_COMPILE_NO_FLAGS),
            None => from_names(rules, model, layout, variant, toggles),
        };
        let keymap = keymap.or_else(|| from_names("", "", "", "", "")).context("libxkbcommon finds no keyboard layouts")?;
        Ok(Self::of(&keymap))
    }

    fn of(keymap: &xkb::Keymap) -> Self {
        let codes = keymap.min_keycode().raw()..=keymap.max_keycode().raw().min(LARGEST_X11_KEYCODE);
        let state = xkb::State::new(keymap);
        let keys = codes
            .map(|code| {
                let key = Keycode::new(code);
                let all = (0..keymap.num_layouts_for_key(key))
                    .flat_map(|group| (0..keymap.num_levels_for_key(key, group)).map(move |level| (group, level)))
                    .flat_map(|(group, level)| keymap.key_get_syms_by_level(key, group, level).iter().copied())
                    .collect();
                (code, Key { unmodified: real(state.key_get_one_sym(key)), all })
            })
            .collect();
        Self { keys }
    }

    pub fn unmodified(&self, code: u32) -> Option<Keysym> {
        self.keys.get(&code)?.unmodified
    }

    pub fn position(&self, sym: Keysym) -> Option<u32> {
        let first = |matches: &dyn Fn(&Key) -> bool| self.keys.iter().find(|(_, k)| matches(k)).map(|(code, _)| *code);
        first(&|k| k.unmodified == Some(sym)).or_else(|| first(&|k| k.all.contains(&sym)))
    }

    pub fn unused(&self) -> impl Iterator<Item = u32> {
        self.keys.iter().rev().filter(|(_, k)| k.all.is_empty()).map(|(code, _)| *code)
    }
}

pub fn real(sym: Keysym) -> Option<Keysym> {
    (sym.raw() != xkb::keysyms::KEY_NoSymbol).then_some(sym)
}

fn beside_the_config(path: &str) -> PathBuf {
    let home = PathBuf::from(std::env::var_os("HOME").unwrap_or_default());
    if let Some(rest) = path.strip_prefix("~/") {
        return home.join(rest);
    }
    std::env::var_os("XDG_CONFIG_HOME").map_or_else(|| home.join(".config"), PathBuf::from).join("hypr").join(path)
}

#[cfg(test)]
pub fn named(layout: &str, toggles: &str) -> Layout {
    let value = |name| match name {
        "input:kb_file" => UNSET,
        "input:kb_layout" => layout,
        "input:kb_options" => toggles,
        _ => "",
    };
    Layout::load(&OPTIONS.iter().map(|name| ((*name).to_owned(), serde_json::json!({ "str": value(name) }))).collect()).unwrap()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn position(layout: &Layout, name: &str) -> Option<u32> {
        layout.position(xkb::keysym_from_name(name, xkb::KEYSYM_NO_FLAGS))
    }

    #[test]
    fn a_key_is_where_the_owners_layout_has_it() {
        let (us, de) = (named("us", ""), named("de", ""));
        assert_eq!((position(&us, "v"), position(&us, "z"), position(&us, "y")), (Some(55), Some(52), Some(29)));
        assert_eq!((position(&de, "v"), position(&de, "z"), position(&de, "y")), (Some(55), Some(29), Some(52)));
        assert_eq!(position(&named("us", "ctrl:swapcaps"), "Control_L"), Some(66));
    }

    #[test]
    fn a_symbol_behind_a_modifier_or_in_a_second_layout_is_found_too() {
        let us = named("us", "");
        assert_eq!(position(&us, "question"), position(&us, "slash"));
        assert_eq!(position(&named("ru,us", ""), "v"), Some(55));
        assert_eq!(position(&us, "eacute"), None);
    }

    #[test]
    fn an_unknown_layout_falls_back_like_hyprland_does() {
        assert_eq!(position(&named("no_such_layout", ""), "v"), Some(55));
    }

    #[test]
    fn unused_positions_carry_no_symbol() {
        let us = named("us", "");
        assert!(us.unused().count() > 5);
        assert!(us.unused().all(|code| us.unmodified(code).is_none()));
    }
}
