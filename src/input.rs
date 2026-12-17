//! Keyboard and pointer input.
//!
//! Desktop shortcuts: Super opens the launcher, Super+Enter a terminal,
//! Super+Q / Alt+F4 close, Super+Up maximize, Super+Down minimize,
//! Super+L lock, Alt+Tab switch windows, Super+drag move. Always:
//! Ctrl+Alt+Backspace quits (logs out; not while locked), Ctrl+Alt+F1..F12
//! switch VT.

use std::time::{Duration, Instant};

use smithay::{
    backend::input::{
        AbsolutePositionEvent, Axis, AxisSource, ButtonState, Event, InputBackend, InputEvent,
        KeyState, KeyboardKeyEvent, Keycode, PointerAxisEvent, PointerButtonEvent,
        PointerMotionEvent,
    },
    input::{
        keyboard::{FilterResult, keysyms, xkb},
        pointer::{AxisFrame, ButtonEvent, MotionEvent, RelativeMotionEvent},
    },
    reexports::wayland_server::protocol::wl_surface::WlSurface,
    utils::{Logical, Point, SERIAL_COUNTER},
};

use smithay::desktop::Window;
use smithay::wayland::keyboard_shortcuts_inhibit::KeyboardShortcutsInhibitorSeat;

use crate::shell::{Action as ShellAction, Menu};
use crate::state::Ferrite;
use crate::wm::Part;

pub const BTN_LEFT: u32 = 0x110;
pub const BTN_RIGHT: u32 = 0x111;
pub const BTN_MIDDLE: u32 = 0x112;

/// Apply pointer settings to a libinput device.
pub fn configure_device(
    dev: &mut smithay::reexports::input::Device,
    c: &ferrite_config::InputConfig,
) {
    if dev.config_accel_is_available() {
        let _ = dev.config_accel_set_speed(c.pointer_speed.clamp(-1.0, 1.0));
    }
    if dev.config_scroll_has_natural_scroll() {
        let _ = dev.config_scroll_set_natural_scroll_enabled(c.natural_scrolling);
    }
    if dev.config_tap_finger_count() > 0 {
        let _ = dev.config_tap_set_enabled(c.tap_to_click);
    }
}

/// Compositor shortcuts, handled before clients see the key.
enum Action {
    Quit,
    SwitchVt(i32),
    /// A configurable shortcut by action name (see `ferrite_config::SHORTCUTS`).
    Shortcut(String),
    /// Super+1..9.
    Workspace(usize),
    /// Volume, brightness and media keys.
    Media(u32),
    /// Swallowed (went to the shell).
    None,
}

/// Keys that work everywhere, even on the lock screen.
fn is_media(sym: u32) -> bool {
    matches!(
        sym,
        keysyms::KEY_XF86AudioRaiseVolume
            | keysyms::KEY_XF86AudioLowerVolume
            | keysyms::KEY_XF86AudioMute
            | keysyms::KEY_XF86AudioMicMute
            | keysyms::KEY_XF86MonBrightnessUp
            | keysyms::KEY_XF86MonBrightnessDown
            | keysyms::KEY_XF86AudioPlay
            | keysyms::KEY_XF86AudioPause
            | keysyms::KEY_XF86AudioNext
            | keysyms::KEY_XF86AudioPrev
            | keysyms::KEY_XF86Sleep
            | keysyms::KEY_XF86Calculator
            | keysyms::KEY_XF86Explorer
            | keysyms::KEY_XF86Tools
    )
}

impl Ferrite {
    pub fn process_input_event<I: InputBackend>(&mut self, event: InputEvent<I>) {
        tracing::trace!(event = input_name(&event), "input");
        if !matches!(
            event,
            InputEvent::DeviceAdded { .. } | InputEvent::DeviceRemoved { .. }
        ) {
            self.last_activity = Instant::now();
        }
        match event {
            InputEvent::Keyboard { event } => self.on_key::<I>(event),
            InputEvent::PointerMotion { event } => {
                self.pointer_hidden = false;
                let pointer = self.seat.get_pointer().unwrap();
                let pos = self.clamp(pointer.current_location() + event.delta());
                self.pointer_moved(pos, event.time_msec());
                let under = self.pointer_focus(pos);
                pointer.relative_motion(
                    self,
                    under,
                    &RelativeMotionEvent {
                        delta: event.delta(),
                        delta_unaccel: event.delta_unaccel(),
                        utime: event.time(),
                    },
                );
                pointer.frame(self);
            }
            InputEvent::PointerMotionAbsolute { event } => {
                self.pointer_hidden = false;
                let Some(geo) = self.outputs_bounds() else {
                    return;
                };
                let pos = event.position_transformed(geo.size) + geo.loc.to_f64();
                self.pointer_moved(pos, event.time_msec());
                self.seat.get_pointer().unwrap().frame(self);
            }
            InputEvent::PointerButton { event } => {
                let pressed = event.state() == ButtonState::Pressed;
                let forward = self.on_button(event.button_code(), pressed);
                let pointer = self.seat.get_pointer().unwrap();
                if forward {
                    pointer.button(
                        self,
                        &ButtonEvent {
                            button: event.button_code(),
                            state: event.state(),
                            serial: SERIAL_COUNTER.next_serial(),
                            time: event.time_msec(),
                        },
                    );
                    pointer.frame(self);
                }
                self.needs_redraw = true;
            }
            InputEvent::PointerAxis { event } => {
                let source = event.source();
                let amount = |axis| {
                    event
                        .amount(axis)
                        .unwrap_or_else(|| event.amount_v120(axis).unwrap_or(0.0) * 15.0 / 120.0)
                };
                let pos = self.seat.get_pointer().unwrap().current_location();
                if self.osk_contains(pos) {
                    return;
                }
                if let Some(shell) = self.shell.as_mut()
                    && shell.contains(pos)
                {
                    if shell.lock.is_some() {
                        return;
                    }
                    if let Some((_, r)) = shell.menu.as_mut() {
                        let by = amount(Axis::Vertical) as f32;
                        if source == AxisSource::Wheel {
                            r.wheel.turn(by);
                        } else {
                            r.input.scroll += by;
                        }
                        r.dirty = true;
                        self.needs_redraw = true;
                    }
                    return;
                }
                let mut frame = AxisFrame::new(event.time_msec()).source(source);
                for axis in [Axis::Horizontal, Axis::Vertical] {
                    let v = amount(axis);
                    if v != 0.0 {
                        frame = frame.value(axis, v);
                        if let Some(d) = event.amount_v120(axis) {
                            frame = frame.v120(axis, d as i32);
                        }
                    }
                    if source == AxisSource::Finger && event.amount(axis) == Some(0.0) {
                        frame = frame.stop(axis);
                    }
                }
                let pointer = self.seat.get_pointer().unwrap();
                pointer.axis(self, frame);
                pointer.frame(self);
            }
            InputEvent::TouchDown { event } => self.on_touch_down::<I>(event),
            InputEvent::TouchMotion { event } => self.on_touch_motion::<I>(event),
            InputEvent::TouchUp { event } => self.on_touch_up::<I>(event),
            InputEvent::TouchFrame { .. } => self.on_touch_frame(),
            InputEvent::TouchCancel { .. } => self.touch_cancel(),
            InputEvent::TabletToolProximity { event } => self.on_pen_proximity::<I>(event),
            InputEvent::TabletToolAxis { event } => self.pen_moved::<I, _>(&event),
            InputEvent::TabletToolTip { event } => self.on_pen_tip::<I>(event),
            InputEvent::TabletToolButton { event } => self.on_pen_button::<I>(event),
            InputEvent::GestureSwipeBegin { event } => self.on_swipe_begin::<I>(event),
            InputEvent::GestureSwipeUpdate { event } => self.on_swipe_update::<I>(event),
            InputEvent::GestureSwipeEnd { event } => self.on_swipe_end::<I>(event),
            InputEvent::GesturePinchBegin { event } => self.on_pinch_begin::<I>(event),
            InputEvent::GesturePinchUpdate { event } => self.on_pinch_update::<I>(event),
            InputEvent::GesturePinchEnd { event } => self.on_pinch_end::<I>(event),
            InputEvent::GestureHoldBegin { event } => self.on_hold_begin::<I>(event),
            InputEvent::GestureHoldEnd { event } => self.on_hold_end::<I>(event),
            _ => {}
        }
    }

    fn on_key<I: InputBackend>(&mut self, event: I::KeyboardKeyEvent) {
        if event.state() == KeyState::Pressed {
            self.real_key();
        }
        self.key_event(event.key_code(), event.state(), Event::time_msec(&event));
    }

    /// A key went down or up, on a keyboard or the one on the screen.
    pub fn key_event(&mut self, code: Keycode, key_state: KeyState, time: u32) {
        let serial = SERIAL_COUNTER.next_serial();
        let pressed = key_state == KeyState::Pressed;
        let action = self.seat.get_keyboard().unwrap().input::<Action, _>(
            self,
            code,
            key_state,
            serial,
            time,
            |state, mods, handle| {
                let sym = handle.modified_sym().raw();
                // The key as on a plain US layout, so shortcuts work in any.
                let base = handle
                    .raw_latin_sym_or_raw_current_sym()
                    .map(|k| k.raw())
                    .unwrap_or(sym);
                let is_logo = matches!(sym, keysyms::KEY_Super_L | keysyms::KEY_Super_R);
                if state.config.accessibility.sticky_keys
                    && let Some(m) = state.sticky.key(sym, pressed)
                {
                    state.sticky_apply = Some(m);
                }
                let km = crate::keys::Mods::of(mods);
                let km = crate::keys::Mods {
                    logo: km.logo || state.sticky.latched.logo,
                    ctrl: km.ctrl || state.sticky.latched.ctrl,
                    alt: km.alt || state.sticky.latched.alt,
                    shift: km.shift || state.sticky.latched.shift,
                };
                if pressed {
                    let locked = state.locked();
                    if km.ctrl && km.alt {
                        if sym == keysyms::KEY_BackSpace && !locked {
                            return FilterResult::Intercept(Action::Quit);
                        }
                        if (keysyms::KEY_XF86Switch_VT_1..=keysyms::KEY_XF86Switch_VT_12)
                            .contains(&sym)
                        {
                            return FilterResult::Intercept(Action::SwitchVt(
                                (sym - keysyms::KEY_XF86Switch_VT_1 + 1) as i32,
                            ));
                        }
                    }
                    if is_media(sym) {
                        return FilterResult::Intercept(Action::Media(sym));
                    }
                    state.logo_alone = is_logo;
                } else if is_media(sym) {
                    return FilterResult::Intercept(Action::None);
                }
                // Picking a screenshot area: Esc cancels, Enter takes it all.
                if state.selecting_screenshot() {
                    if pressed {
                        match sym {
                            keysyms::KEY_Escape => state.finish_screenshot(false),
                            keysyms::KEY_Return | keysyms::KEY_KP_Enter => {
                                state.finish_screenshot(true)
                            }
                            _ => {}
                        }
                    }
                    return FilterResult::Intercept(Action::None);
                }
                // The window overview takes arrows, Enter and Escape.
                if state.overview.is_some() {
                    if pressed {
                        state.overview_key(sym);
                    }
                    if !is_logo {
                        return FilterResult::Intercept(Action::None);
                    }
                }
                // The shortcut editor in Settings is listening.
                let Some(shell) = state.shell.as_mut() else {
                    return FilterResult::Forward;
                };
                let locked = shell.lock.is_some();
                // A full-screen game or remote desktop may ask for every key.
                let inhibited = state
                    .seat
                    .get_keyboard()
                    .and_then(|k| k.current_focus())
                    .and_then(|f| {
                        smithay::wayland::seat::WaylandFocus::wl_surface(&f).map(|s| s.into_owned())
                    })
                    .and_then(|f| state.seat.keyboard_shortcuts_inhibitor_for_surface(&f))
                    .is_some_and(|i| i.is_active());
                if !pressed {
                    if is_logo && std::mem::take(&mut state.logo_alone) && !locked && !inhibited {
                        let launcher = state.config.shortcut("launcher");
                        if crate::keys::parse(&launcher).is_some_and(|b| b.sym.is_none()) {
                            return FilterResult::Intercept(Action::Shortcut("launcher".into()));
                        }
                    }
                    return if shell.wants_keys() {
                        FilterResult::Intercept(Action::None)
                    } else {
                        FilterResult::Forward
                    };
                }
                if !locked && !inhibited && !crate::keys::is_modifier(sym) {
                    if let Some(a) = crate::keys::find(&state.bindings, km, base)
                        .or_else(|| crate::keys::find(&state.bindings, km, sym))
                    {
                        return FilterResult::Intercept(Action::Shortcut(a.to_string()));
                    }
                    if km.logo
                        && !km.ctrl
                        && !km.alt
                        && (keysyms::KEY_1..=keysyms::KEY_9).contains(&base)
                    {
                        return FilterResult::Intercept(Action::Workspace(
                            (base - keysyms::KEY_1) as usize,
                        ));
                    }
                }
                if shell.wants_keys() && !is_logo {
                    use ferrite_ui::Key;
                    let key = match sym {
                        keysyms::KEY_BackSpace => Some(Key::Backspace),
                        keysyms::KEY_Delete => Some(Key::Delete),
                        keysyms::KEY_Return | keysyms::KEY_KP_Enter => Some(Key::Enter),
                        keysyms::KEY_Tab => Some(Key::Tab),
                        keysyms::KEY_ISO_Left_Tab => Some(Key::ShiftTab),
                        keysyms::KEY_Escape => Some(Key::Escape),
                        keysyms::KEY_Up => Some(Key::Up),
                        keysyms::KEY_Down => Some(Key::Down),
                        keysyms::KEY_Left => Some(Key::Left),
                        keysyms::KEY_Right => Some(Key::Right),
                        keysyms::KEY_Home => Some(Key::Home),
                        keysyms::KEY_End => Some(Key::End),
                        // Ctrl+A/C/X/V in the launcher search and lock screen.
                        _ if mods.ctrl && !mods.alt && !mods.logo => {
                            xkb::keysym_to_utf8(xkb::Keysym::new(base))
                                .chars()
                                .next()
                                .filter(|c| c.is_ascii_alphabetic())
                                .map(|c| Key::Ctrl(c.to_ascii_lowercase()))
                        }
                        _ => None,
                    };
                    let text: String = if key.is_none() && !mods.ctrl && !mods.alt && !mods.logo {
                        xkb::keysym_to_utf8(handle.modified_sym())
                            .chars()
                            .filter(|c| !c.is_control())
                            .collect()
                    } else {
                        String::new()
                    };
                    shell.key(key, &text);
                    return FilterResult::Intercept(Action::None);
                }
                FilterResult::Forward
            },
        );
        if let Some(m) = self.sticky_apply.take()
            && let Some(kb) = self.seat.get_keyboard()
        {
            let mut st = kb.modifier_state();
            st.ctrl = m.ctrl;
            st.alt = m.alt;
            st.shift = m.shift;
            st.logo = m.logo;
            kb.set_modifier_state(st);
        }
        let focused = self.focused_window();
        let handled = action.is_some();
        match action {
            Some(Action::Quit) => self.loop_signal.stop(),
            Some(Action::SwitchVt(vt)) => {
                if let Some(udev) = self.udev.as_mut() {
                    udev.change_vt(vt);
                }
            }
            Some(Action::Shortcut(a)) => self.run_shortcut(&a, focused),
            Some(Action::Workspace(i)) => self.switch_workspace(i),
            Some(Action::Media(sym)) => self.media_key(sym),
            Some(Action::None) | None => {}
        }
        if handled {
            self.needs_redraw = true;
        }
    }

    fn run_shortcut(&mut self, action: &str, focused: Option<Window>) {
        let locked = self.locked();
        match action {
            "launcher" => {
                if let Some(shell) = self.shell.as_mut()
                    && !locked
                {
                    shell.toggle_menu(Menu::Launcher);
                }
            }
            "terminal" => self.launch(crate::TERMINAL),
            "files" => self.launch("ferrite-files"),
            "settings" => self.launch("ferrite-settings"),
            "overview" => self.toggle_overview(),
            "close" => {
                if let Some(w) = focused {
                    self.close(&w);
                }
            }
            "maximize" | "tile-down" => {
                if let Some(w) = focused {
                    let up = action == "maximize";
                    let snapped = crate::wm::win_state(&w).borrow().snapped;
                    match snapped.and_then(|s| s.vertical(up)) {
                        // A half becomes a quarter and back.
                        Some(to) => self.snap(&w, to),
                        None if up => self.toggle_maximize(&w),
                        None => {
                            if crate::wm::is_maximized(&w) {
                                self.toggle_maximize(&w);
                            }
                        }
                    }
                }
            }
            "minimize" => {
                if let Some(w) = focused {
                    self.minimize(&w);
                }
            }
            "snap-left" | "snap-right" => {
                if let Some(w) = focused {
                    self.snap(
                        &w,
                        if action == "snap-left" {
                            crate::workspaces::Snap::Left
                        } else {
                            crate::workspaces::Snap::Right
                        },
                    );
                }
            }
            "cycle" => self.cycle_focus(),
            "lock" => self.lock(),
            "screenshot" => self.request_screenshot(false),
            "screenshot-area" => self.request_screenshot(true),
            "record" => self.toggle_recording(),
            "workspace-next" => self.switch_workspace(self.workspace + 1),
            "workspace-prev" => {
                if self.workspace > 0 {
                    self.switch_workspace(self.workspace - 1);
                }
            }
            "move-next" | "move-prev" => {
                if let Some(w) = focused {
                    let to = if action == "move-next" {
                        self.workspace + 1
                    } else {
                        self.workspace.saturating_sub(1)
                    };
                    self.move_to_workspace(&w, to);
                    self.switch_workspace(to);
                }
            }
            "zoom-in" => self.change_zoom(1.25),
            "zoom-out" => self.change_zoom(0.8),
            "screen-reader" => {
                let mut cfg = self.config.clone();
                cfg.accessibility.screen_reader = !cfg.accessibility.screen_reader;
                let on = cfg.accessibility.screen_reader;
                let _ = cfg.save();
                self.apply_config(cfg);
                crate::speech::say(
                    if on {
                        "Screen reader on"
                    } else {
                        "Screen reader off"
                    },
                    true,
                );
            }
            _ => {}
        }
    }

    /// Start an app, unless this account may not use it.
    pub fn launch(&mut self, cmd: &str) {
        if self.app_allowed(cmd) {
            crate::spawn(cmd);
        } else {
            self.internal_note(
                "Not allowed",
                "This app isn't allowed on this account.",
                "dialog-warning",
                Vec::new(),
                false,
            );
        }
    }

    fn media_key(&mut self, sym: u32) {
        use crate::quick::Osd;
        use crate::sysstate::SysCmd;
        use ferrite_ui::Glyph;
        let st = self
            .shell
            .as_ref()
            .map(|s| s.status.clone())
            .unwrap_or_default();
        let step = 0.05;
        let osd = match sym {
            keysyms::KEY_XF86AudioRaiseVolume | keysyms::KEY_XF86AudioLowerVolume => {
                let up = sym == keysyms::KEY_XF86AudioRaiseVolume;
                self.sys(SysCmd::VolumeStep(if up { step } else { -step }));
                st.volume.map(|(v, _)| {
                    let v = (v + if up { step } else { -step }).clamp(0.0, 1.0);
                    if let Some(s) = self.shell.as_mut() {
                        s.status.volume = Some((v, false));
                    }
                    Osd {
                        glyph: crate::quick::volume_glyph(Some((v, false))),
                        level: Some(v),
                        label: String::new(),
                    }
                })
            }
            keysyms::KEY_XF86AudioMute => {
                self.sys(SysCmd::ToggleMute);
                st.volume.map(|(v, m)| {
                    if let Some(s) = self.shell.as_mut() {
                        s.status.volume = Some((v, !m));
                    }
                    Osd {
                        glyph: crate::quick::volume_glyph(Some((v, !m))),
                        level: Some(if m { v } else { 0.0 }),
                        label: String::new(),
                    }
                })
            }
            keysyms::KEY_XF86AudioMicMute => {
                self.sys(SysCmd::ToggleMicMute);
                let muted = !st.mic_muted;
                if let Some(s) = self.shell.as_mut() {
                    s.status.mic_muted = muted;
                }
                Some(Osd {
                    glyph: if muted { Glyph::MicOff } else { Glyph::Mic },
                    level: None,
                    label: if muted {
                        "Microphone off".into()
                    } else {
                        "Microphone on".into()
                    },
                })
            }
            keysyms::KEY_XF86MonBrightnessUp | keysyms::KEY_XF86MonBrightnessDown => {
                let up = sym == keysyms::KEY_XF86MonBrightnessUp;
                self.sys(SysCmd::BrightnessStep(if up { step } else { -step }));
                st.brightness.map(|b| {
                    let b = (b + if up { step } else { -step }).clamp(0.02, 1.0);
                    if let Some(s) = self.shell.as_mut() {
                        s.status.brightness = Some(b);
                    }
                    Osd {
                        glyph: Glyph::Sun,
                        level: Some(b),
                        label: String::new(),
                    }
                })
            }
            keysyms::KEY_XF86AudioPlay | keysyms::KEY_XF86AudioPause => {
                self.sys(SysCmd::Media("PlayPause"));
                None
            }
            keysyms::KEY_XF86AudioNext => {
                self.sys(SysCmd::Media("Next"));
                None
            }
            keysyms::KEY_XF86AudioPrev => {
                self.sys(SysCmd::Media("Previous"));
                None
            }
            keysyms::KEY_XF86Sleep => {
                crate::spawn("systemctl suspend");
                None
            }
            keysyms::KEY_XF86Calculator if !self.locked() => {
                self.launch("ferrite-calc");
                None
            }
            keysyms::KEY_XF86Explorer if !self.locked() => {
                self.launch("ferrite-files");
                None
            }
            keysyms::KEY_XF86Tools if !self.locked() => {
                self.launch("ferrite-settings");
                None
            }
            _ => None,
        };
        if let (Some(o), Some(shell)) = (osd, self.shell.as_mut()) {
            shell.show_osd(o);
        }
    }

    /// Where pointer events go: nowhere over the shell, titlebars and during grabs.
    pub fn pointer_focus(
        &self,
        pos: Point<f64, Logical>,
    ) -> Option<(WlSurface, Point<f64, Logical>)> {
        if self.locked() || self.selecting_screenshot() || self.osk_contains(pos) {
            return None;
        }
        if self.grab.is_some() || self.shell.as_ref().is_some_and(|s| s.contains(pos)) {
            return None;
        }
        self.surface_under(pos)
    }

    /// What's under the pointer in our own parts lights up.
    pub fn shell_hover(&mut self, pos: Point<f64, Logical>) {
        if let Some(shell) = self.shell.as_mut() {
            shell.pointer(Some(pos));
        }
        if self.desktop() && self.grab.is_none() && !self.locked() {
            self.hover = self
                .hit(pos)
                .filter(|h| matches!(h.part, Part::Close | Part::Maximize | Part::Minimize))
                .map(|h| (h.window, h.part));
        }
    }

    pub fn pointer_moved(&mut self, pos: Point<f64, Logical>, time: u32) {
        let pointer = self.seat.get_pointer().unwrap();
        self.screenshot_motion(pos);
        if self.grab.is_some() {
            self.grab_motion(pos);
        }
        self.shell_hover(pos);
        let under = self.pointer_focus(pos);
        pointer.motion(
            self,
            under,
            &MotionEvent {
                location: pos,
                serial: SERIAL_COUNTER.next_serial(),
                time,
            },
        );
        self.needs_redraw = true;
    }

    /// Returns whether the client under the pointer should get the button.
    pub fn on_button(&mut self, button: u32, pressed: bool) -> bool {
        if self.selecting_screenshot() {
            if button == 0x110 {
                self.screenshot_button(pressed);
            } else if pressed {
                // Right-click cancels.
                self.finish_screenshot(false);
            }
            return false;
        }
        let pos = self.seat.get_pointer().unwrap().current_location();
        if pressed && self.osk_contains(pos) {
            if button == BTN_LEFT {
                self.osk_down(crate::osk::POINTER, pos);
            }
            return false;
        }
        if !pressed && button == BTN_LEFT && self.osk_pointer_held() {
            self.osk_up(crate::osk::POINTER);
            return false;
        }
        if !self.desktop() {
            if pressed {
                let hit = self.hit(pos).map(|h| h.window);
                if hit.is_some() {
                    self.focus_window(hit);
                }
            }
            return true;
        }
        // Release ends a grab, or goes to the shell if the press did.
        if !pressed {
            if self.grab.is_some() {
                self.end_grab();
                return true;
            }
            if std::mem::take(&mut self.shell_pressed) {
                if let Some(shell) = self.shell.as_mut() {
                    shell.button(pos, false);
                }
                return false;
            }
            return true;
        }
        let shell = self.shell.as_mut().unwrap();
        if shell.lock.is_some() {
            if button == BTN_LEFT {
                shell.button(pos, true);
                self.shell_pressed = true;
            }
            return false;
        }
        if shell.contains(pos) {
            if button == BTN_LEFT {
                shell.button(pos, true);
                self.shell_pressed = true;
            } else if button == BTN_RIGHT {
                shell.secondary(pos);
            }
            return false;
        }
        if self.overview.is_some() {
            if button == BTN_LEFT {
                self.overview_click(pos);
            }
            return false;
        }
        // Clicking anywhere else closes an open menu.
        shell.close_menu();

        let Some(hit) = self.hit(pos) else {
            self.focus_window(None);
            return true;
        };
        tracing::debug!(part = ?hit.part, button, "press");
        let window = hit.window.clone();
        self.focus_window(Some(window.clone()));
        if button != BTN_LEFT {
            return hit.part == Part::Content;
        }
        let logo = self
            .seat
            .get_keyboard()
            .is_some_and(|k| k.modifier_state().logo);
        match hit.part {
            Part::Content if logo => {
                self.start_move(window, pos);
                false
            }
            Part::Content => true,
            Part::Titlebar => {
                let double = self
                    .last_titlebar_click
                    .as_ref()
                    .is_some_and(|(w, t)| *w == window && t.elapsed() < Duration::from_millis(500));
                if double {
                    self.last_titlebar_click = None;
                    self.toggle_maximize(&window);
                } else {
                    self.last_titlebar_click = Some((window.clone(), Instant::now()));
                    self.start_move(window, pos);
                }
                false
            }
            Part::Close => {
                self.close(&window);
                false
            }
            Part::Maximize => {
                self.toggle_maximize(&window);
                false
            }
            Part::Minimize => {
                self.minimize(&window);
                false
            }
            Part::Edge(edges) => {
                self.start_resize(window, edges, pos);
                false
            }
        }
    }

    /// Carry out what the shell asked for (after it was drawn).
    pub fn run_shell_actions(&mut self, actions: Vec<ShellAction>) {
        for a in actions {
            match a {
                ShellAction::Launch(cmd) => self.launch(&cmd),
                ShellAction::Task(i) => {
                    if let Some(w) = self.task_windows().get(i).cloned() {
                        self.task_clicked(&w);
                    }
                }
                ShellAction::Lock => self.lock(),
                ShellAction::Unlocked => self.unlocked(),
                ShellAction::NoteGone(id, _) if id >= crate::screenshot::NOTE_BASE => {
                    // Kept: the notification may still be clicked in the history.
                    let _ = id;
                }
                ShellAction::NoteInvoked(id, key) if id >= crate::screenshot::NOTE_BASE => {
                    self.internal_note_action(id, &key);
                }
                ShellAction::NoteGone(id, why) => {
                    if let Some(bus) = self.notify_bus.as_ref() {
                        bus.closed(id, why);
                    }
                }
                ShellAction::NoteInvoked(id, key) => {
                    if let Some(bus) = self.notify_bus.as_ref() {
                        bus.action(id, &key);
                    }
                }
                ShellAction::LogOut => self.loop_signal.stop(),
                // A downloaded update is installed first (`ferrite restart`).
                ShellAction::Restart => self.power_off(false),
                ShellAction::PowerOff => self.power_off(true),
                ShellAction::Suspend => {
                    self.lock();
                    crate::spawn("systemctl suspend");
                }
                ShellAction::Sys(c) => self.sys(c),
                ShellAction::Workspace(i) => self.switch_workspace(i),
                ShellAction::SetDnd(on) => {
                    let mut cfg = self.config.clone();
                    cfg.notifications.do_not_disturb = on;
                    let _ = cfg.save();
                    self.apply_config(cfg);
                }
                ShellAction::SetNightLight(on) => {
                    let mut cfg = self.config.clone();
                    cfg.night_light.enabled = on;
                    cfg.night_light.scheduled = false;
                    let _ = cfg.save();
                    self.apply_config(cfg);
                }
                ShellAction::TrayClick(id, menu) => {
                    if let Some(t) = self.tray.as_ref() {
                        let (x, y) = self
                            .seat
                            .get_pointer()
                            .map(|p| p.current_location())
                            .map(|p| (p.x as i32, p.y as i32))
                            .unwrap_or_default();
                        t.send(if menu {
                            crate::tray::TrayCmd::OpenMenu(id)
                        } else {
                            crate::tray::TrayCmd::Activate(id, x, y)
                        });
                    }
                }
                ShellAction::TraySecondary(id) => {
                    if let Some(t) = self.tray.as_ref() {
                        let (x, y) = self
                            .seat
                            .get_pointer()
                            .map(|p| p.current_location())
                            .map(|p| (p.x as i32, p.y as i32))
                            .unwrap_or_default();
                        t.send(crate::tray::TrayCmd::Secondary(id, x, y));
                    }
                }
                ShellAction::TrayMenuClicked(id, entry) => {
                    if let Some(t) = self.tray.as_ref() {
                        t.send(crate::tray::TrayCmd::MenuClicked(id, entry));
                    }
                }
                ShellAction::Overview => self.toggle_overview(),
                ShellAction::Keyboard => self.toggle_osk(),
                ShellAction::TogglePin(id) => {
                    let mut cfg = self.config.clone();
                    let f = &mut cfg.launcher.favorites;
                    if let Some(i) = f.iter().position(|x| x == &id) {
                        f.remove(i);
                    } else {
                        f.push(id);
                    }
                    let _ = cfg.save();
                    self.apply_config(cfg);
                    if let Some(shell) = self.shell.as_mut()
                        && let Some((_, r)) = shell.menu.as_mut()
                    {
                        r.dirty = true;
                    }
                }
            }
            self.needs_redraw = true;
        }
    }

    /// Keep the pointer on a display: the nearest point of the nearest one.
    fn clamp(&self, pos: Point<f64, Logical>) -> Point<f64, Logical> {
        let mut best: Option<(f64, Point<f64, Logical>)> = None;
        for o in self.space.outputs() {
            let Some(geo) = self.space.output_geometry(o) else {
                continue;
            };
            let x = pos
                .x
                .clamp(geo.loc.x as f64, (geo.loc.x + geo.size.w - 1) as f64);
            let y = pos
                .y
                .clamp(geo.loc.y as f64, (geo.loc.y + geo.size.h - 1) as f64);
            let d = (x - pos.x).powi(2) + (y - pos.y).powi(2);
            if best.is_none_or(|(bd, _)| d < bd) {
                best = Some((d, (x, y).into()));
            }
        }
        best.map(|(_, p)| p).unwrap_or(pos)
    }
}

fn input_name<I: InputBackend>(e: &InputEvent<I>) -> &'static str {
    match e {
        InputEvent::Keyboard { .. } => "key",
        InputEvent::PointerMotion { .. } => "motion",
        InputEvent::PointerMotionAbsolute { .. } => "motion-abs",
        InputEvent::PointerButton { .. } => "button",
        InputEvent::PointerAxis { .. } => "axis",
        InputEvent::TouchDown { .. } => "touch-down",
        InputEvent::TouchUp { .. } => "touch-up",
        InputEvent::TabletToolProximity { .. } => "pen-proximity",
        InputEvent::TabletToolTip { .. } => "pen-tip",
        InputEvent::DeviceAdded { .. } => "device-added",
        InputEvent::DeviceRemoved { .. } => "device-removed",
        _ => "other",
    }
}
