//! Keyboard shortcuts as the user set them in Settings ("Super+Return"),
//! and sticky keys.

use smithay::input::keyboard::{ModifiersState, keysyms, xkb};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Mods {
    pub logo: bool,
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
}

impl Mods {
    pub fn of(m: &ModifiersState) -> Self {
        Self {
            logo: m.logo,
            ctrl: m.ctrl,
            alt: m.alt,
            shift: m.shift,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Binding {
    pub mods: Mods,
    /// None: the modifier alone (only "Super", for the launcher).
    pub sym: Option<u32>,
}

/// "Super+Shift+Page_Down" → a binding. Names are xkb keysym names, case
/// does not matter for letters.
pub fn parse(s: &str) -> Option<Binding> {
    let mut mods = Mods::default();
    let mut sym = None;
    let parts: Vec<&str> = s
        .split('+')
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .collect();
    for (i, p) in parts.iter().enumerate() {
        let last = i + 1 == parts.len();
        match p.to_lowercase().as_str() {
            "super" | "logo" | "meta" | "win" if !last || parts.len() > 1 => mods.logo = true,
            "ctrl" | "control" => mods.ctrl = true,
            "alt" => mods.alt = true,
            "shift" => mods.shift = true,
            "super" | "logo" | "meta" | "win" => mods.logo = true,
            _ => {
                let k = xkb::keysym_from_name(p, xkb::KEYSYM_CASE_INSENSITIVE);
                if k.raw() == keysyms::KEY_NoSymbol {
                    return None;
                }
                sym = Some(lower(k.raw()));
            }
        }
    }
    if sym.is_none()
        && mods
            != (Mods {
                logo: true,
                ..Default::default()
            })
    {
        return None;
    }
    Some(Binding { mods, sym })
}

/// Letters compare without case.
pub fn lower(sym: u32) -> u32 {
    if (keysyms::KEY_A..=keysyms::KEY_Z).contains(&sym) {
        sym + (keysyms::KEY_a - keysyms::KEY_A)
    } else {
        sym
    }
}

pub fn is_modifier(sym: u32) -> bool {
    matches!(
        sym,
        keysyms::KEY_Shift_L
            | keysyms::KEY_Shift_R
            | keysyms::KEY_Control_L
            | keysyms::KEY_Control_R
            | keysyms::KEY_Alt_L
            | keysyms::KEY_Alt_R
            | keysyms::KEY_Super_L
            | keysyms::KEY_Super_R
            | keysyms::KEY_Meta_L
            | keysyms::KEY_Meta_R
            | keysyms::KEY_ISO_Level3_Shift
    )
}

/// All bindings from the config: (action, binding).
pub fn bindings(cfg: &ferrite_config::Config) -> Vec<(String, Binding)> {
    ferrite_config::SHORTCUTS
        .iter()
        .filter_map(|(a, _, _)| parse(&cfg.shortcut(a)).map(|b| (a.to_string(), b)))
        .collect()
}

pub fn find(binds: &[(String, Binding)], mods: Mods, sym: u32) -> Option<&str> {
    let sym = lower(sym);
    binds
        .iter()
        .find(|(_, b)| b.sym == Some(sym) && b.mods == mods)
        .map(|(a, _)| a.as_str())
}

/// Sticky keys: a modifier pressed and released alone stays on for the
/// next key.
#[derive(Default)]
pub struct Sticky {
    /// The modifier now held down, if pressed alone so far.
    pending: Option<u32>,
    pub latched: Mods,
}

impl Sticky {
    /// Feed a key; returns the modifiers to apply now, if they changed.
    pub fn key(&mut self, sym: u32, pressed: bool) -> Option<Mods> {
        if is_modifier(sym) {
            if pressed {
                self.pending = Some(sym);
            } else if self.pending.take() == Some(sym) {
                let mut m = self.latched;
                match sym {
                    keysyms::KEY_Shift_L | keysyms::KEY_Shift_R => m.shift = !m.shift,
                    keysyms::KEY_Control_L | keysyms::KEY_Control_R => m.ctrl = !m.ctrl,
                    keysyms::KEY_Alt_L
                    | keysyms::KEY_Alt_R
                    | keysyms::KEY_Meta_L
                    | keysyms::KEY_Meta_R => m.alt = !m.alt,
                    keysyms::KEY_Super_L | keysyms::KEY_Super_R => m.logo = !m.logo,
                    _ => return None,
                }
                self.latched = m;
                return Some(m);
            }
            return None;
        }
        self.pending = None;
        if !pressed && self.latched != Mods::default() {
            self.latched = Mods::default();
            return Some(Mods::default());
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses() {
        let b = parse("Super+Shift+Page_Down").unwrap();
        assert!(b.mods.logo && b.mods.shift && !b.mods.ctrl);
        assert_eq!(b.sym, Some(keysyms::KEY_Page_Down));
        assert_eq!(parse("Super+e").unwrap().sym, Some(keysyms::KEY_e));
        assert_eq!(parse("Super+E").unwrap().sym, Some(keysyms::KEY_e));
        assert_eq!(
            parse("Super").unwrap(),
            Binding {
                mods: Mods {
                    logo: true,
                    ..Default::default()
                },
                sym: None
            }
        );
        assert!(parse("Super+Nonsense").is_none());
        assert!(parse("Ctrl").is_none());
        assert_eq!(parse("Print").unwrap().sym, Some(keysyms::KEY_Print));
    }

    #[test]
    fn sticky() {
        let mut s = Sticky::default();
        assert_eq!(s.key(keysyms::KEY_Control_L, true), None);
        let m = s.key(keysyms::KEY_Control_L, false).unwrap();
        assert!(m.ctrl);
        assert_eq!(s.key(keysyms::KEY_c, true), None);
        assert_eq!(s.key(keysyms::KEY_c, false), Some(Mods::default()));
    }
}
