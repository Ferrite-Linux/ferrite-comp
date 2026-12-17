//! The on-screen keyboard. We draw it ourselves, over everything, so it
//! works in every app and on the lock screen, the login screen and in the
//! installer. Its keys are the ones of a real keyboard and go the same way,
//! so they type what the user's keyboard layout says.
//!
//! It comes up when a text field is tapped with a finger or the pen, and
//! goes again when no field has focus or a real key is pressed. The panel's
//! keyboard button shows and hides it at any time.

use std::time::{Duration, Instant};

use smithay::{
    backend::input::{KeyState, Keycode},
    desktop::Window,
    input::keyboard::xkb,
    utils::{Logical, Point, Rectangle},
};

use ferrite_ui::theme::text;
use ferrite_ui::{Color, FontWeight, Glyph, Rect, TextEngine, Theme, Ui, radius};

use crate::anim::Glide;
use crate::shell::Region;
use crate::state::Ferrite;
use crate::wm;

const SLIDE: Duration = Duration::from_millis(260);
/// The mouse or pen, where fingers have their number.
pub const POINTER: i32 = -1;
/// Without a text field it stays this long: focus may be on its way from
/// one field to the next.
const LINGER: Duration = Duration::from_millis(300);
/// A held key repeats (in our own fields; apps do it themselves).
const REPEAT_AFTER: Duration = Duration::from_millis(420);
const REPEAT_EVERY: Duration = Duration::from_millis(45);
/// Units per row (a letter is one wide).
const ROW: f32 = 15.6;
const ROWS: usize = 5;
const PAD: f32 = 6.0;
const GAP: f32 = 6.0;

/// Keys by their number in linux/input-event-codes.h.
mod code {
    pub const ESC: u32 = 1;
    pub const BACKSPACE: u32 = 14;
    pub const TAB: u32 = 15;
    pub const ENTER: u32 = 28;
    pub const CTRL: u32 = 29;
    pub const SHIFT: u32 = 42;
    pub const RIGHT_SHIFT: u32 = 54;
    pub const ALT: u32 = 56;
    pub const SPACE: u32 = 57;
    pub const CAPS: u32 = 58;
    pub const ISO: u32 = 86;
    pub const ALTGR: u32 = 100;
    pub const UP: u32 = 103;
    pub const LEFT: u32 = 105;
    pub const RIGHT: u32 = 106;
    pub const DOWN: u32 = 108;
    pub const DELETE: u32 = 111;
    pub const SUPER: u32 = 125;
    /// Not a key: puts the keyboard away.
    pub const HIDE: u32 = u32::MAX;
}

/// A modifier on the keyboard: for the next key, or until tapped again.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
enum Latch {
    #[default]
    Off,
    Once,
    Locked,
}

impl Latch {
    fn next(self) -> Self {
        match self {
            Latch::Off => Latch::Once,
            Latch::Once => Latch::Locked,
            Latch::Locked => Latch::Off,
        }
    }
}

/// The modifiers that latch, in the order they're pressed.
const MODS: [u32; 4] = [code::SHIFT, code::CTRL, code::ALT, code::ALTGR];

fn mod_index(key: u32) -> Option<usize> {
    let key = if key == code::RIGHT_SHIFT {
        code::SHIFT
    } else {
        key
    };
    MODS.iter().position(|m| *m == key)
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct Cap {
    code: u32,
    rect: Rect,
}

/// Where the keys are, on a keyboard `w` wide with rows `row` high.
fn caps(w: f32, row: f32, iso: bool, altgr: bool) -> Vec<Cap> {
    use code::*;
    let letters = |from: u32, n: u32| (from..from + n).map(|c| (c, 1.0));
    let mut rows: Vec<Vec<(u32, f32)>> = vec![vec![(ESC, 1.0), (41, 1.0)]];
    rows[0].extend(letters(2, 12));
    rows[0].push((BACKSPACE, 1.6));
    rows.push(vec![(TAB, 1.6)]);
    rows[1].extend(letters(16, 12));
    rows[1].push((43, 2.0));
    rows.push(vec![(CAPS, 1.9)]);
    rows[2].extend(letters(30, 11));
    rows[2].push((ENTER, 2.7));
    rows.push(if iso {
        vec![(SHIFT, 1.4), (ISO, 1.0)]
    } else {
        vec![(SHIFT, 2.4)]
    });
    rows[3].extend(letters(44, 10));
    rows[3].extend([(UP, 1.0), (RIGHT_SHIFT, 2.2)]);
    rows.push(vec![
        (CTRL, 1.4),
        (SUPER, 1.2),
        (ALT, 1.2),
        (SPACE, 6.4),
        (if altgr { ALTGR } else { DELETE }, 1.2),
        (LEFT, 1.0),
        (DOWN, 1.0),
        (RIGHT, 1.0),
        (HIDE, 1.2),
    ]);
    // On a wide screen the keys stay within reach.
    let full = (w - 2.0 * PAD).min(1500.0);
    let x0 = (w - full) / 2.0;
    let unit = full / ROW;
    let mut out = Vec::new();
    for (i, keys) in rows.iter().enumerate() {
        let mut x = x0;
        for (code, units) in keys {
            let rect = Rect::new(
                x + GAP / 2.0,
                PAD + i as f32 * row + GAP / 2.0,
                units * unit - GAP,
                row - GAP,
            );
            out.push(Cap { code: *code, rect });
            x += units * unit;
        }
    }
    out
}

/// What the keys say, for a keyboard layout.
struct Labels {
    layout: (String, String),
    keymap: Option<xkb::Keymap>,
    /// Has a third level, reached with AltGr.
    altgr: bool,
}

impl Labels {
    fn new(layout: &str, variant: &str) -> Self {
        let context = xkb::Context::new(xkb::CONTEXT_NO_FLAGS);
        let load = |l: &str, v: &str| {
            xkb::Keymap::new_from_names(&context, "", "", l, v, None, xkb::KEYMAP_COMPILE_NO_FLAGS)
        };
        let mut labels = Self {
            layout: (layout.into(), variant.into()),
            keymap: load(layout, variant).or_else(|| load("us", "")),
            altgr: false,
        };
        labels.altgr = (2..=53).any(|c| {
            let plain = labels.of(c, 0, false, false, false);
            let third = labels.of(c, 0, false, true, false);
            !third.is_empty() && third != plain
        });
        labels
    }

    fn of(&self, code: u32, group: u32, shift: bool, altgr: bool, caps: bool) -> String {
        let Some(keymap) = &self.keymap else {
            return String::new();
        };
        let mut state = xkb::State::new(keymap);
        state.update_mask(0, 0, 0, 0, 0, group);
        let mut hold = |code: u32, up: bool| {
            let code = xkb::Keycode::new(code + 8);
            state.update_key(code, xkb::KeyDirection::Down);
            if up {
                state.update_key(code, xkb::KeyDirection::Up);
            }
        };
        if caps {
            hold(code::CAPS, true);
        }
        if altgr {
            hold(code::ALTGR, false);
        }
        if shift {
            hold(code::SHIFT, false);
        }
        label(state.key_get_one_sym(xkb::Keycode::new(code + 8)))
    }
}

/// What a key that types `sym` shows.
fn label(sym: xkb::Keysym) -> String {
    let name = xkb::keysym_get_name(sym);
    if let Some(dead) = name.strip_prefix("dead_") {
        return match dead {
            "grave" => "`",
            "acute" => "´",
            "circumflex" => "^",
            "tilde" | "perispomeni" => "~",
            "macron" => "¯",
            "breve" => "˘",
            "abovedot" => "˙",
            "diaeresis" => "¨",
            "abovering" => "˚",
            "doubleacute" => "˝",
            "caron" => "ˇ",
            "cedilla" => "¸",
            "ogonek" => "˛",
            "stroke" => "/",
            _ => "◌",
        }
        .into();
    }
    xkb::keysym_to_utf8(sym)
        .chars()
        .filter(|c| !c.is_control() && !c.is_whitespace())
        .collect()
}

struct Held {
    finger: i32,
    code: u32,
    repeat: Instant,
}

pub struct Osk {
    pub region: Region,
    text: TextEngine,
    caps: Vec<Cap>,
    labels: Labels,
    /// 0 out of sight, 1 up.
    slide: Glide,
    /// Came up by itself, so it goes by itself.
    auto: bool,
    /// Since when no text field has wanted it.
    idle: Option<Instant>,
    mods: [Latch; 4],
    held: Vec<Held>,
    /// What the real keyboard's state was when last drawn (caps lock, layout).
    drawn: (bool, u32),
    /// The window moved up to keep its text field in view, and how far.
    moved: Option<(Window, i32)>,
}

impl Osk {
    fn new(cfg: &ferrite_config::Config) -> Self {
        Self {
            region: Region::new(Rectangle::default()),
            text: TextEngine::new(),
            caps: Vec::new(),
            labels: Labels::new(&cfg.input.keyboard_layout, &cfg.input.keyboard_variant),
            slide: Glide::at(0.0),
            auto: true,
            idle: None,
            mods: Default::default(),
            held: Vec::new(),
            drawn: (false, 0),
            moved: None,
        }
    }

    pub fn shown(&self) -> bool {
        self.slide.goal() == 1.0
    }

    /// Where it is while sliding, or None when it's away.
    pub fn place(&self) -> Option<Point<i32, Logical>> {
        let v = self.slide.value();
        (v > 0.0).then(|| {
            let r = self.region.rect;
            (
                r.loc.x,
                r.loc.y + (r.size.h as f64 * (1.0 - v)).round() as i32,
            )
                .into()
        })
    }

    fn lay_out(&mut self, out: Rectangle<i32, Logical>, large: bool) {
        let share = if large { 0.42 } else { 0.36 };
        let row = (out.size.h as f32 * share / ROWS as f32)
            .clamp(40.0, 66.0)
            .round();
        let h = (row * ROWS as f32 + 2.0 * PAD) as i32;
        let rect = Rectangle::new(
            (out.loc.x, out.loc.y + out.size.h - h).into(),
            (out.size.w, h).into(),
        );
        if self.region.rect != rect || self.caps.is_empty() {
            self.region = Region::new(rect);
        }
        let iso = !self.labels.layout.0.starts_with("us");
        self.caps = caps(out.size.w as f32, row, iso, self.labels.altgr);
        self.region.dirty = true;
    }

    fn key_at(&self, p: Point<f64, Logical>) -> Option<u32> {
        let (x, y) = self.region.local(p);
        // The gaps belong to the keys beside them.
        self.caps
            .iter()
            .find(|c| {
                Rect::new(
                    c.rect.x - GAP / 2.0,
                    c.rect.y - GAP / 2.0,
                    c.rect.w + GAP,
                    c.rect.h + GAP,
                )
                .contains((x, y))
            })
            .map(|c| c.code)
    }

    fn latched(&self, key: u32) -> Latch {
        mod_index(key).map(|i| self.mods[i]).unwrap_or_default()
    }

    fn draw(&mut self, theme: &Theme, caps_lock: bool, group: u32) {
        let on = |k| self.latched(k) != Latch::Off;
        let (shift, altgr) = (on(code::SHIFT), on(code::ALTGR));
        let keys: Vec<KeyFace> = self
            .caps
            .iter()
            .map(|c| {
                let held = self.held.iter().any(|h| h.code == c.code);
                let latch = if c.code == code::CAPS && caps_lock {
                    Latch::Locked
                } else {
                    self.latched(c.code)
                };
                let (main, hint) = if types(c.code) {
                    let l = &self.labels;
                    let main = l.of(c.code, group, shift, altgr, caps_lock);
                    let other = l.of(c.code, group, !shift, altgr, caps_lock);
                    // A letter's capital goes without saying.
                    let hint = if other.to_lowercase() == main.to_lowercase() {
                        String::new()
                    } else {
                        other
                    };
                    (main, hint)
                } else {
                    (String::new(), String::new())
                };
                KeyFace {
                    cap: *c,
                    held,
                    latch,
                    main,
                    hint,
                }
            })
            .collect();
        self.region
            .draw(&mut self.text, theme, theme.chrome, |ui, _| {
                let t = ui.theme.clone();
                ui.fill(Rect::new(0.0, 0.0, ui.width(), 1.0), 0.0, t.border);
                for k in &keys {
                    draw_key(ui, k);
                }
            });
        self.drawn = (caps_lock, group);
    }
}

/// Keys that type a character.
fn types(code: u32) -> bool {
    use code::*;
    matches!(code, 2..=53 | ISO)
        && !matches!(code, BACKSPACE | TAB | ENTER | CTRL | SHIFT | RIGHT_SHIFT)
}

struct KeyFace {
    cap: Cap,
    held: bool,
    latch: Latch,
    main: String,
    hint: String,
}

fn draw_key(ui: &mut Ui, k: &KeyFace) {
    let t = ui.theme.clone();
    let r = k.cap.rect;
    let special = !types(k.cap.code) && k.cap.code != code::SPACE;
    let (fill, ink) = if k.held || k.latch == Latch::Locked {
        (t.accent, t.on_accent)
    } else if k.latch == Latch::Once {
        (t.accent_subtle, t.accent)
    } else if special {
        (t.surface.mix(t.chrome, 0.55), t.text)
    } else {
        (t.surface_hover, t.text)
    };
    // A hard edge below gives the key some height.
    ui.fill(
        Rect::new(r.x, r.y + 1.5, r.w, r.h),
        radius::M,
        Color::hex(0).with_alpha(if t.dark { 70 } else { 30 }),
    );
    ui.fill(r, radius::M, fill);
    if k.latch == Latch::Once {
        ui.stroke(r, radius::M, 1.5, t.accent);
    }
    let glyph = |ui: &mut Ui, g: Glyph, s: f32| ui.glyph(g, r.center(s, s), ink);
    let word = |ui: &mut Ui, w: &str| {
        ui.text_center(w, r.shrink(2.0), text::SMALL, FontWeight::Medium, ink)
    };
    match k.cap.code {
        code::ESC => word(ui, "Esc"),
        code::TAB => word(ui, "Tab"),
        code::CAPS => word(ui, "Caps"),
        code::CTRL => word(ui, "Ctrl"),
        code::ALT => word(ui, "Alt"),
        code::ALTGR => word(ui, "AltGr"),
        code::DELETE => word(ui, "Del"),
        code::ENTER => word(ui, "Enter"),
        code::SPACE => {}
        code::SHIFT | code::RIGHT_SHIFT => glyph(ui, Glyph::ArrowUp, 20.0),
        code::BACKSPACE => glyph(ui, Glyph::ArrowLeft, 20.0),
        code::UP => glyph(ui, Glyph::ChevronUp, 18.0),
        code::DOWN => glyph(ui, Glyph::ChevronDown, 18.0),
        code::LEFT => glyph(ui, Glyph::ChevronLeft, 18.0),
        code::RIGHT => glyph(ui, Glyph::ChevronRight, 18.0),
        code::SUPER => ui.logo(r.x + r.w / 2.0, r.y + r.h / 2.0, 20.0),
        code::HIDE => {
            let c = r.center(20.0, 30.0);
            ui.glyph(Glyph::Keyboard, Rect::new(c.x, c.y, 20.0, 20.0), ink);
            ui.glyph(
                Glyph::ChevronDown,
                Rect::new(c.x + 4.0, c.y + 18.0, 12.0, 12.0),
                ink,
            );
        }
        _ => {
            ui.text_center(&k.main, r, text::TITLE3, FontWeight::Regular, ink);
            if !k.hint.is_empty() && r.w > 34.0 {
                let faint = ink.mix(fill, 0.45);
                ui.draw_text(
                    &k.hint,
                    r.x + 7.0,
                    r.y + 3.0,
                    text::CAPTION,
                    FontWeight::Regular,
                    faint,
                );
            }
        }
    }
}

impl Ferrite {
    pub fn osk_shown(&self) -> bool {
        self.osk.as_ref().is_some_and(Osk::shown)
    }

    pub fn osk_contains(&self, p: Point<f64, Logical>) -> bool {
        self.osk
            .as_ref()
            .is_some_and(|k| k.shown() && k.region.contains(p))
    }

    /// Where the keyboard is, or will be once it's up.
    pub fn osk_rect(&self) -> Option<Rectangle<i32, Logical>> {
        self.osk
            .as_ref()
            .filter(|k| k.shown())
            .map(|k| k.region.rect)
    }

    pub fn toggle_osk(&mut self) {
        if self.osk_shown() {
            self.hide_osk();
        } else {
            self.show_osk(false);
        }
    }

    pub fn show_osk(&mut self, auto: bool) {
        if self.osk_shown() {
            return;
        }
        let Some(out) = self
            .touch_output()
            .and_then(|o| self.space.output_geometry(&o))
        else {
            return;
        };
        let slide = self.motion(SLIDE);
        let large = self.config.accessibility.large_text;
        let osk = self.osk.get_or_insert_with(|| Osk::new(&self.config));
        osk.lay_out(out, large);
        osk.auto = auto;
        osk.idle = None;
        osk.slide.set(1.0, slide);
        self.osk_moved();
    }

    pub fn hide_osk(&mut self) {
        if !self.osk_shown() {
            return;
        }
        let slide = self.motion(SLIDE);
        let Some(osk) = self.osk.as_mut() else {
            return;
        };
        osk.slide.set(0.0, slide);
        osk.mods = Default::default();
        let held = std::mem::take(&mut osk.held);
        for h in held {
            self.osk_release(h.code);
        }
        self.osk_moved();
    }

    /// The keyboard came or went: everything else makes room, or takes it back.
    fn osk_moved(&mut self) {
        let rect = self.osk_rect();
        if let Some(shell) = self.shell.as_mut() {
            shell.set_keyboard(rect);
        }
        self.refit_tiled();
        self.osk_follow_caret();
        self.needs_redraw = true;
    }

    /// The displays changed.
    pub fn osk_outputs_changed(&mut self) {
        let Some(out) = self
            .touch_output()
            .and_then(|o| self.space.output_geometry(&o))
        else {
            return;
        };
        let large = self.config.accessibility.large_text;
        if let Some(osk) = self.osk.as_mut().filter(|k| k.shown()) {
            osk.lay_out(out, large);
            osk.moved = None;
            self.osk_moved();
        }
    }

    /// The settings changed.
    pub fn osk_config_changed(&mut self) {
        if let Some(osk) = self.osk.as_mut() {
            let i = &self.config.input;
            if osk.labels.layout.0 != i.keyboard_layout || osk.labels.layout.1 != i.keyboard_variant
            {
                osk.labels = Labels::new(&i.keyboard_layout, &i.keyboard_variant);
            }
            osk.region.dirty = true;
        }
        self.osk_outputs_changed();
    }

    /// Move the window being typed in up as far as its caret needs (and back
    /// down when it doesn't). Tiled windows got smaller instead.
    fn osk_follow_caret(&mut self) {
        let rect = self.osk_rect();
        let Some(osk) = self.osk.as_mut() else {
            return;
        };
        let moved = osk.moved.take();
        let field = self.text_inputs.field().and_then(|(s, caret)| {
            let w = self
                .space
                .elements()
                .find(|w| w.toplevel().is_some_and(|t| t.wl_surface() == s))?;
            Some((w.clone(), caret?))
        });
        // Back to where it was first, unless it's the same one again.
        if let Some((w, by)) = &moved
            && field.as_ref().is_none_or(|(f, _)| f != w)
            && let Some(loc) = self.space.element_location(w)
        {
            self.place_quietly(w, (loc.x, loc.y + by).into());
        }
        let Some((w, caret)) = field else {
            return;
        };
        let Some(loc) = self.space.element_location(&w) else {
            return;
        };
        let was = moved.filter(|(m, _)| *m == w).map_or(0, |(_, by)| by);
        let mut by = 0;
        let tiled = self.desktop()
            && (wm::is_maximized(&w) || wm::win_state(&w).borrow().snapped.is_some());
        if let Some(rect) = rect
            && !tiled
        {
            let top = loc.y + was - w.geometry().loc.y + caret.loc.y;
            let bottom = top + caret.size.h;
            let above = self
                .output_at(loc.to_f64())
                .and_then(|o| self.space.output_geometry(&o))
                .map_or(0, |g| g.loc.y);
            by = (bottom + 28 - rect.loc.y).min(top - above - 60).max(0);
        }
        if by != was {
            self.place_quietly(&w, (loc.x, loc.y + was - by).into());
        }
        if by != 0
            && let Some(osk) = self.osk.as_mut()
        {
            osk.moved = Some((w, by));
        }
    }

    /// Move a window without raising or focusing it.
    fn place_quietly(&mut self, w: &Window, to: Point<i32, Logical>) {
        let top = self.space.elements().last().cloned();
        self.glide_window(w);
        self.map_window(w, to, false);
        if let Some(t) = top
            && t != *w
        {
            self.space.raise_element(&t, false);
        }
        self.needs_redraw = true;
    }

    /// The user takes a window somewhere else: it stays there.
    pub fn osk_forget_window(&mut self, w: &Window) {
        if let Some(osk) = self.osk.as_mut()
            && osk.moved.as_ref().is_some_and(|(m, _)| m == w)
        {
            osk.moved = None;
        }
    }

    // ---------- when it comes and goes ----------

    /// A finger or the pen tapped an app at `at`.
    pub fn tapped(&mut self, at: Point<f64, Logical>) {
        self.last_tap = Some((Instant::now(), at));
    }

    /// A tap on our own parts: on a field of theirs?
    pub fn tapped_shell(&mut self, at: Point<f64, Logical>) {
        if self.config.input.touch_keyboard && self.shell.as_ref().is_some_and(|s| s.field_at(at)) {
            self.show_osk(true);
        }
    }

    /// The text field in the focused app came, went or moved its caret.
    pub fn text_field_changed(&mut self, opened: bool) {
        if opened
            && self.config.input.touch_keyboard
            && self
                .last_tap
                .is_some_and(|(t, _)| t.elapsed() < Duration::from_secs(1))
        {
            self.last_tap = None;
            self.show_osk(true);
        }
        self.osk_follow_caret();
    }

    /// A tap in a field that had focus already shows the keyboard again.
    fn tapped_field(&mut self) -> bool {
        let Some((t, at)) = self.last_tap else {
            return false;
        };
        if t.elapsed() > Duration::from_millis(400) {
            self.last_tap = None;
            return false;
        }
        let Some((surface, caret)) = self.text_inputs.field() else {
            return false;
        };
        let Some(w) = self
            .space
            .elements()
            .find(|w| w.toplevel().is_some_and(|t| t.wl_surface() == surface))
        else {
            return false;
        };
        let Some(geo) = self.space.element_geometry(w) else {
            return false;
        };
        if !geo.to_f64().contains(at) {
            return false;
        }
        caret.is_none_or(|c| {
            let y = geo.loc.y - w.geometry().loc.y + c.loc.y;
            at.y >= y as f64 - 14.0 && at.y <= (y + c.size.h) as f64 + 14.0
        })
    }

    /// A key on a real keyboard was used.
    pub fn real_key(&mut self) {
        self.last_tap = None;
        if self.osk.as_ref().is_some_and(|k| k.shown() && k.auto) {
            self.hide_osk();
        }
    }

    /// Called every loop iteration.
    pub fn tick_osk(&mut self) {
        if self.config.input.touch_keyboard && self.tapped_field() {
            self.last_tap = None;
            self.show_osk(true);
        }
        let Some(osk) = self.osk.as_mut() else {
            return;
        };
        if osk.slide.tick() {
            self.needs_redraw = true;
        }
        if osk.slide.value() == 0.0 {
            return;
        }
        let wanted = self.text_inputs.field().is_some()
            || self.shell.as_ref().is_some_and(|s| s.has_text_field());
        let shown = osk.shown();
        if wanted || !osk.auto || !shown {
            osk.idle = None;
        } else if osk.idle.get_or_insert_with(Instant::now).elapsed() > LINGER {
            self.hide_osk();
            return;
        }
        // Our own fields get their repeated keys from here.
        let ours = self.shell.as_ref().is_some_and(|s| s.wants_keys());
        let now = Instant::now();
        let again: Vec<u32> = osk
            .held
            .iter_mut()
            .filter(|h| ours && now >= h.repeat)
            .map(|h| {
                h.repeat = now + REPEAT_EVERY;
                h.code
            })
            .collect();
        for c in again {
            self.osk_key(c, KeyState::Pressed);
        }
        let Some(kb) = self.seat.get_keyboard() else {
            return;
        };
        let caps = kb.modifier_state().caps_lock;
        let group = kb.with_xkb_state(self, |c| c.xkb().lock().unwrap().active_layout().0);
        let locked = self.locked();
        let theme = match self.shell.as_ref() {
            Some(s) if locked => s.lock_theme.clone(),
            _ => crate::desktop::theme_for(&self.config),
        };
        if let Some(osk) = self.osk.as_mut()
            && (osk.region.dirty || osk.drawn != (caps, group))
        {
            osk.draw(&theme, caps, group);
            self.needs_redraw = true;
        }
    }

    // ---------- typing ----------

    fn osk_key(&mut self, key: u32, state: KeyState) {
        let time = self.start_time.elapsed().as_millis() as u32;
        self.key_event(Keycode::new(key + 8), state, time);
    }

    fn osk_release(&mut self, key: u32) {
        if mod_index(key).is_none() && key != code::HIDE {
            self.osk_key(key, KeyState::Released);
        }
    }

    /// `finger` (or [`POINTER`]) went down on the keyboard.
    pub fn osk_down(&mut self, finger: i32, at: Point<f64, Logical>) {
        self.last_activity = Instant::now();
        self.needs_redraw = true;
        let Some(osk) = self.osk.as_mut() else {
            return;
        };
        let Some(key) = osk.key_at(at) else {
            return;
        };
        osk.region.dirty = true;
        osk.held.push(Held {
            finger,
            code: key,
            repeat: Instant::now() + REPEAT_AFTER,
        });
        if let Some(i) = mod_index(key) {
            osk.mods[i] = osk.mods[i].next();
            return;
        }
        if key == code::HIDE {
            return;
        }
        // The modifiers go down around the key only, so two quick taps
        // after Shift make one capital.
        let mods: Vec<u32> = MODS
            .iter()
            .zip(osk.mods)
            .filter(|(_, l)| *l != Latch::Off)
            .map(|(m, _)| *m)
            .collect();
        for l in &mut osk.mods {
            if *l == Latch::Once {
                *l = Latch::Off;
            }
        }
        for m in &mods {
            self.osk_key(*m, KeyState::Pressed);
        }
        self.osk_key(key, KeyState::Pressed);
        for m in mods.iter().rev() {
            self.osk_key(*m, KeyState::Released);
        }
    }

    pub fn osk_up(&mut self, finger: i32) {
        self.needs_redraw = true;
        let Some(osk) = self.osk.as_mut() else {
            return;
        };
        let Some(i) = osk.held.iter().position(|h| h.finger == finger) else {
            return;
        };
        osk.region.dirty = true;
        let h = osk.held.remove(i);
        if h.code == code::HIDE {
            self.hide_osk();
        } else {
            self.osk_release(h.code);
        }
    }

    /// Is the mouse button or pen holding one of its keys?
    pub fn osk_pointer_held(&self) -> bool {
        self.osk
            .as_ref()
            .is_some_and(|k| k.held.iter().any(|h| h.finger == POINTER))
    }
}

/// The keyboard by itself, for `--screenshot`.
pub fn picture(layout: &str, shift: bool, w: i32, h: i32, theme: &Theme) -> (Vec<u8>, i32, i32) {
    let mut cfg = ferrite_config::Config::default();
    cfg.input.keyboard_layout = layout.into();
    let mut osk = Osk::new(&cfg);
    osk.lay_out(Rectangle::from_size((w, h).into()), false);
    if shift {
        osk.mods[0] = Latch::Once;
    }
    osk.draw(theme, false, 0);
    (
        osk.region.pixels().to_vec(),
        osk.region.rect.size.w,
        osk.region.rect.size.h,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_row_is_full() {
        for iso in [true, false] {
            let keys = caps(1280.0, 56.0, iso, true);
            for row in 0..ROWS {
                let y = PAD + row as f32 * 56.0 + GAP / 2.0;
                let last = keys
                    .iter()
                    .filter(|c| c.rect.y == y)
                    .map(|c| c.rect.right())
                    .fold(0.0, f32::max);
                assert!((last - (1280.0 - PAD - GAP / 2.0)).abs() < 0.5, "row {row}");
            }
        }
    }

    #[test]
    fn labels_follow_the_layout() {
        let us = Labels::new("us", "");
        assert!(!us.altgr);
        assert_eq!(us.of(21, 0, false, false, false), "y");
        assert_eq!(us.of(3, 0, true, false, false), "@");
        assert_eq!(us.of(30, 0, false, false, true), "A");
        let de = Labels::new("de", "");
        assert!(de.altgr);
        assert_eq!(de.of(21, 0, false, false, false), "z");
        assert_eq!(de.of(16, 0, false, true, false), "@");
        assert_eq!(de.of(13, 0, false, false, false), "´");
    }

    #[test]
    fn modifiers_latch_then_lock() {
        let l = Latch::Off.next();
        assert_eq!(
            (l, l.next(), l.next().next()),
            (Latch::Once, Latch::Locked, Latch::Off)
        );
        assert_eq!(mod_index(code::RIGHT_SHIFT), mod_index(code::SHIFT));
        assert!(types(16) && types(code::ISO) && !types(code::ENTER) && !types(code::CAPS));
    }
}
