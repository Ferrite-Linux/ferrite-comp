//! Touchscreens. Apps get real touch points (wl_touch). On our own parts a
//! finger works the shell's widgets (see ferrite_ui::touch), or the mouse
//! button on window borders, the overview and the screenshot picker.

use std::collections::HashMap;
use std::time::Instant;

use smithay::{
    backend::input::{AbsolutePositionEvent, Event, InputBackend, TouchEvent, TouchSlot},
    input::{
        pointer,
        touch::{DownEvent, MotionEvent, UpEvent},
    },
    output::Output,
    reexports::input::{Device, DeviceCapability},
    utils::{Logical, Point, SERIAL_COUNTER},
};

use crate::input::BTN_LEFT;
use crate::state::Ferrite;
use crate::wm::Part;

/// What a finger is doing.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Target {
    App,
    /// On the shell, down at this point.
    Shell(Point<f64, Logical>),
    /// Works as the left mouse button.
    Button,
    /// On the on-screen keyboard.
    Keys,
    /// Nothing until it's lifted.
    Nothing,
}

struct Finger {
    target: Target,
    start: Point<f64, Logical>,
    at: Point<f64, Logical>,
}

#[derive(Default)]
pub struct Touches {
    fingers: HashMap<TouchSlot, Finger>,
}

impl Touches {
    fn uses(&self, t: Target) -> bool {
        self.fingers.values().any(|f| f.target == t)
    }
}

fn id(slot: TouchSlot) -> i32 {
    i32::from(slot)
}

impl Ferrite {
    /// Apps are told there's a touchscreen while one is there.
    pub fn touchscreens_changed(&mut self, devices: &[Device]) {
        let any = devices
            .iter()
            .any(|d| d.has_capability(DeviceCapability::Touch));
        match (any, self.seat.get_touch()) {
            (true, None) => {
                self.seat.add_touch();
                if let Some(shell) = self.shell.as_mut() {
                    shell.set_touch(true);
                }
                tracing::info!("touchscreen found");
            }
            (false, Some(_)) => {
                self.touch_cancel();
                self.seat.remove_touch();
            }
            _ => {}
        }
    }

    /// The screen that touchscreens and pens are part of: the built-in one.
    pub fn touch_output(&self) -> Option<Output> {
        self.space
            .outputs()
            .find(|o| {
                let name = o.name();
                ["eDP", "LVDS", "DSI"].iter().any(|p| name.starts_with(p))
            })
            .cloned()
            .or_else(|| self.output())
    }

    /// Where on the desktop a finger or pen is. The sensor turns with the
    /// screen it's on.
    pub fn touch_position<B: InputBackend, E: AbsolutePositionEvent<B>>(
        &self,
        e: &E,
    ) -> Option<Point<f64, Logical>> {
        let output = self.touch_output()?;
        let geo = self.space.output_geometry(&output)?;
        let transform = output.current_transform();
        let size = transform.invert().transform_size(geo.size);
        let p = transform.transform_point_in(e.position_transformed(size), &size.to_f64());
        Some(p + geo.loc.to_f64())
    }

    pub fn on_touch_down<B: InputBackend>(&mut self, e: B::TouchDownEvent) {
        let Some(at) = self.touch_position(&e) else {
            return;
        };
        self.pointer_hidden = true;
        self.needs_redraw = true;
        let target = self.touch_target(at);
        let slot = e.slot();
        match target {
            Target::App => {
                let under = self.surface_under(at);
                if let Some(touch) = self.seat.get_touch() {
                    let event = DownEvent {
                        slot,
                        location: at,
                        serial: SERIAL_COUNTER.next_serial(),
                        time: e.time_msec(),
                    };
                    touch.down(self, under, &event);
                }
            }
            Target::Shell(_) => {
                self.place_pointer(at, e.time_msec());
                if let Some(shell) = self.shell.as_mut() {
                    shell.touch_down(at, id(slot), Instant::now());
                }
            }
            Target::Button => {
                self.pointer_moved(at, e.time_msec());
                self.on_button(BTN_LEFT, true);
            }
            Target::Keys => self.osk_down(id(slot), at),
            Target::Nothing => {}
        }
        let start = at;
        self.touches
            .fingers
            .insert(slot, Finger { target, start, at });
    }

    /// What a finger going down at `at` will do. Gives the window there focus.
    fn touch_target(&mut self, at: Point<f64, Logical>) -> Target {
        if self.osk_contains(at) {
            return Target::Keys;
        }
        // The hand holding the pen.
        if self.pen.near() || self.touches.uses(Target::Button) {
            return Target::Nothing;
        }
        if self.touches.uses(Target::App) {
            return Target::App;
        }
        if self.desktop() {
            if self.selecting_screenshot() {
                return Target::Button;
            }
            if self.shell.as_ref().is_some_and(|s| s.contains(at)) {
                return Target::Shell(at);
            }
            if self.overview.is_some() {
                return Target::Button;
            }
        }
        match self.hit(at) {
            Some(hit) if self.desktop() && hit.part != Part::Content => Target::Button,
            hit => {
                if let Some(shell) = self.shell.as_mut() {
                    shell.close_menu();
                }
                if self.desktop() || hit.is_some() {
                    self.focus_window(hit.map(|h| h.window));
                }
                Target::App
            }
        }
    }

    pub fn on_touch_motion<B: InputBackend>(&mut self, e: B::TouchMotionEvent) {
        let Some(at) = self.touch_position(&e) else {
            return;
        };
        let slot = e.slot();
        let Some(finger) = self.touches.fingers.get_mut(&slot) else {
            return;
        };
        finger.at = at;
        match finger.target {
            Target::App => {
                let under = self.surface_under(at);
                if let Some(touch) = self.seat.get_touch() {
                    let event = MotionEvent {
                        slot,
                        location: at,
                        time: e.time_msec(),
                    };
                    touch.motion(self, under, &event);
                }
            }
            Target::Shell(start) => {
                if let Some(shell) = self.shell.as_mut() {
                    shell.touch_motion(start, at, id(slot), Instant::now());
                }
                self.needs_redraw = true;
            }
            Target::Button => self.pointer_moved(at, e.time_msec()),
            Target::Keys | Target::Nothing => {}
        }
    }

    pub fn on_touch_up<B: InputBackend>(&mut self, e: B::TouchUpEvent) {
        let slot = e.slot();
        let Some(finger) = self.touches.fingers.remove(&slot) else {
            return;
        };
        match finger.target {
            Target::App => {
                if let Some(touch) = self.seat.get_touch() {
                    let event = UpEvent {
                        slot,
                        serial: SERIAL_COUNTER.next_serial(),
                        time: e.time_msec(),
                    };
                    touch.up(self, &event);
                }
                let d = finger.at - finger.start;
                if d.x.abs() + d.y.abs() < 16.0 {
                    self.tapped(finger.at);
                }
            }
            Target::Shell(start) => {
                if let Some(shell) = self.shell.as_mut() {
                    shell.touch_up(start, id(slot), Instant::now());
                }
                self.tapped_shell(finger.at);
            }
            Target::Button => self.touch_release(),
            Target::Keys => self.osk_up(id(slot)),
            Target::Nothing => {}
        }
        self.needs_redraw = true;
    }

    pub fn on_touch_frame(&mut self) {
        if let Some(touch) = self.seat.get_touch() {
            touch.frame(self);
        }
    }

    /// The fingers are gone without being lifted.
    pub fn touch_cancel(&mut self) {
        let fingers = std::mem::take(&mut self.touches.fingers);
        if fingers.values().any(|f| f.target == Target::App)
            && let Some(touch) = self.seat.get_touch()
        {
            touch.cancel(self);
        }
        if fingers.values().any(|f| f.target == Target::Button) {
            self.touch_release();
        }
        for (slot, f) in &fingers {
            if f.target == Target::Keys {
                self.osk_up(id(*slot));
            }
            if let (Target::Shell(start), Some(shell)) = (f.target, self.shell.as_mut()) {
                shell.touch_cancel(start);
            }
        }
        self.needs_redraw = true;
    }

    /// The left button, held by a finger, goes up. Nothing stays hovered.
    fn touch_release(&mut self) {
        self.on_button(BTN_LEFT, false);
        self.hover = None;
        if let Some(shell) = self.shell.as_mut() {
            shell.pointer(None);
        }
    }

    /// An app wants its window moved or resized. If it's a finger that drags
    /// it, the finger is ours from here on and the pointer goes where it is.
    pub fn touch_takes_window(&mut self) {
        let Some((&slot, at)) = self
            .touches
            .fingers
            .iter()
            .find(|(_, f)| f.target == Target::App)
            .map(|(s, f)| (s, f.at))
        else {
            return;
        };
        if let Some(touch) = self.seat.get_touch() {
            touch.cancel(self);
        }
        for (s, f) in &mut self.touches.fingers {
            f.target = if *s == slot {
                Target::Button
            } else {
                Target::Nothing
            };
        }
        self.place_pointer(at, self.start_time.elapsed().as_millis() as u32);
    }

    /// Move the pointer without any app noticing it there.
    pub fn place_pointer(&mut self, at: Point<f64, Logical>, time: u32) {
        let p = self.seat.get_pointer().unwrap();
        let event = pointer::MotionEvent {
            location: at,
            serial: SERIAL_COUNTER.next_serial(),
            time,
        };
        p.motion(self, None, &event);
        p.frame(self);
    }
}
