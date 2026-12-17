//! Pens (graphics tablets and screens with a digitizer). Apps that know the
//! tablet protocol get the pen itself, with pressure and tilt. Everywhere else
//! it works as a mouse: the tip is the left button, the first button on the
//! pen the right one.

use smithay::{
    backend::input::{
        ButtonState, Event, InputBackend, ProximityState, TabletToolButtonEvent,
        TabletToolCapabilities as Caps, TabletToolDescriptor, TabletToolEvent,
        TabletToolProximityEvent, TabletToolTipEvent, TabletToolTipState,
    },
    input::pointer::{ButtonEvent, CursorImageStatus},
    reexports::{
        input::{Device, DeviceCapability},
        wayland_protocols::wp::tablet::zv2::server::{
            zwp_tablet_manager_v2::ZwpTabletManagerV2, zwp_tablet_seat_v2::ZwpTabletSeatV2,
            zwp_tablet_tool_v2::ZwpTabletToolV2, zwp_tablet_v2::ZwpTabletV2,
        },
        wayland_server::{
            Client, DataInit, DisplayHandle, GlobalDispatch, New, Resource,
            protocol::wl_surface::WlSurface,
        },
    },
    utils::{Logical, Point, SERIAL_COUNTER},
    wayland::tablet_manager::{
        TabletDescriptor, TabletHandle, TabletManagerState, TabletSeatHandler, TabletSeatTrait,
        TabletSeatUserData, TabletToolHandle, TabletToolUserData, TabletUserData,
    },
};

use crate::input::{BTN_LEFT, BTN_MIDDLE, BTN_RIGHT};
use crate::state::Ferrite;

const BTN_STYLUS: u32 = 0x14b;
const BTN_STYLUS2: u32 = 0x14c;

type Focus = (WlSurface, Point<f64, Logical>);

/// Who gets the pen between its tip going down and up again.
enum Press {
    /// An app, as a pen. It keeps it, even outside its window.
    Pen(Focus),
    /// An app, as the mouse button.
    Mouse,
    /// Us.
    Ours,
}

#[derive(Default)]
pub struct Pen {
    near: bool,
    press: Option<Press>,
    /// The app whose window the pen is over, if it's told about pens.
    over: Option<WlSurface>,
    /// Buttons held that an app was told about as a pen's.
    held: Vec<u32>,
}

impl Pen {
    pub fn near(&self) -> bool {
        self.near
    }
}

/// The pen's own buttons as a mouse has them.
fn mouse_button(button: u32) -> u32 {
    match button {
        BTN_STYLUS => BTN_RIGHT,
        BTN_STYLUS2 => BTN_MIDDLE,
        b => b,
    }
}

/// The pen's buttons as apps understand them: to toolkits the *second* one is
/// the right click, but most pens have one, and it should open menus.
fn pen_button(button: u32) -> u32 {
    match button {
        BTN_STYLUS => BTN_STYLUS2,
        BTN_STYLUS2 => BTN_STYLUS,
        b => b,
    }
}

impl Ferrite {
    /// Apps learn about a tablet when it's plugged in (or at the start).
    pub fn tablet_added(&mut self, device: &Device) {
        if device.has_capability(DeviceCapability::TabletTool) {
            let desc = TabletDescriptor::from(device);
            tracing::info!("pen tablet found: {}", desc.name);
            if let Some(shell) = self.shell.as_mut() {
                shell.set_touch(true);
            }
            self.seat
                .tablet_seat()
                .add_tablet::<Self>(&self.display_handle, &desc);
        }
    }

    pub fn tablet_removed(&mut self, device: &Device) {
        if device.has_capability(DeviceCapability::TabletTool) {
            let seat = self.seat.tablet_seat();
            seat.remove_tablet(&TabletDescriptor::from(device));
            if seat.count_tablets() == 0 {
                seat.clear_tools();
                self.pen = Pen::default();
            }
        }
    }

    fn pen_handles<B: InputBackend>(
        &mut self,
        device: &B::Device,
        tool: &TabletToolDescriptor,
    ) -> (TabletHandle, TabletToolHandle) {
        let seat = self.seat.tablet_seat();
        let dh = self.display_handle.clone();
        let tablet = seat.add_tablet::<Self>(&dh, &TabletDescriptor::from(device));
        (tablet, seat.add_tool::<Self>(self, &dh, tool))
    }

    /// Does the app of `surface` ask for pens?
    fn knows_pens(&self, surface: &WlSurface) -> bool {
        surface
            .client()
            .is_some_and(|c| self.pen_clients.contains(&c.id()))
    }

    /// The pen moved, or is pressed harder: any of its events.
    pub fn pen_moved<B: InputBackend, E: Event<B> + TabletToolEvent<B>>(&mut self, e: &E) {
        let Some(at) = self.touch_position(e) else {
            return;
        };
        let time = e.time_msec();
        let desc = e.tool();
        let (tablet, tool) = self.pen_handles::<B>(&e.device(), &desc);
        if !self.pen.near {
            self.pen.near = true;
            // The hand comes down with the pen.
            self.touch_cancel();
        }
        self.pointer_hidden = false;

        // A window is being dragged by the pen: no app has it any more.
        if self.grab.is_some() && matches!(self.pen.press, Some(Press::Pen(_))) {
            tool.tip_up(time);
            self.pen.press = Some(Press::Ours);
        }
        let focus = match &self.pen.press {
            Some(Press::Pen(f)) => Some(f.clone()),
            Some(_) => None,
            None => self
                .pointer_focus(at)
                .filter(|(surface, _)| self.knows_pens(surface)),
        };
        let over = focus.as_ref().map(|(s, _)| s.clone());
        if over != self.pen.over {
            self.cursor_image = CursorImageStatus::default_named();
            self.pen.over = over;
        }
        if focus.is_some() {
            self.shell_hover(at);
            self.place_pointer(at, time);
        } else {
            self.pointer_moved(at, time);
            self.seat.get_pointer().unwrap().frame(self);
        }
        let has = |c| desc.capabilities.contains(c);
        if has(Caps::PRESSURE) && e.pressure_has_changed() {
            tool.pressure(e.pressure());
        }
        if has(Caps::DISTANCE) && e.distance_has_changed() {
            tool.distance(e.distance());
        }
        if has(Caps::TILT) && e.tilt_has_changed() {
            tool.tilt(e.tilt());
        }
        if has(Caps::ROTATION) && e.rotation_has_changed() {
            tool.rotation(e.rotation());
        }
        if has(Caps::SLIDER) && e.slider_has_changed() {
            tool.slider_position(e.slider_position());
        }
        if has(Caps::WHEEL) && e.wheel_has_changed() {
            tool.wheel(e.wheel_delta(), e.wheel_delta_discrete());
        }
        tool.motion(at, focus, &tablet, SERIAL_COUNTER.next_serial(), time);
        self.needs_redraw = true;
    }

    pub fn on_pen_proximity<B: InputBackend>(&mut self, e: B::TabletToolProximityEvent) {
        if e.state() == ProximityState::In {
            self.pen_moved::<B, _>(&e);
            return;
        }
        let (_, tool) = self.pen_handles::<B>(&e.device(), &e.tool());
        self.pen_lifted(&tool, e.time_msec());
        for b in std::mem::take(&mut self.pen.held) {
            let serial = SERIAL_COUNTER.next_serial();
            tool.button(b, ButtonState::Released, serial, e.time_msec());
        }
        tool.proximity_out(e.time_msec());
        self.pen = Pen::default();
        // Away from the screen it points at nothing.
        self.pointer_hidden = true;
        self.hover = None;
        let at = self.seat.get_pointer().unwrap().current_location();
        self.place_pointer(at, e.time_msec());
        if let Some(shell) = self.shell.as_mut() {
            shell.pointer(None);
        }
        self.needs_redraw = true;
    }

    pub fn on_pen_tip<B: InputBackend>(&mut self, e: B::TabletToolTipEvent) {
        self.pen_moved::<B, _>(&e);
        let time = e.time_msec();
        let (_, tool) = self.pen_handles::<B>(&e.device(), &e.tool());
        if e.tip_state() == TabletToolTipState::Up {
            self.pen_lifted(&tool, time);
            return;
        }
        let at = self.seat.get_pointer().unwrap().current_location();
        let focus = self.pointer_focus(at);
        self.pen.press = Some(if !self.on_button(BTN_LEFT, true) {
            Press::Ours
        } else if let Some(f) = focus.filter(|(s, _)| self.knows_pens(s)) {
            tool.tip_down(SERIAL_COUNTER.next_serial(), time);
            Press::Pen(f)
        } else {
            self.pen_mouse(BTN_LEFT, ButtonState::Pressed, time);
            Press::Mouse
        });
        self.needs_redraw = true;
    }

    fn pen_lifted(&mut self, tool: &TabletToolHandle, time: u32) {
        let Some(press) = self.pen.press.take() else {
            return;
        };
        let at = self.seat.get_pointer().unwrap().current_location();
        let keys = self.osk_pointer_held();
        self.on_button(BTN_LEFT, false);
        if !keys {
            match press {
                Press::Ours => self.tapped_shell(at),
                _ => self.tapped(at),
            }
        }
        match press {
            Press::Pen(_) => tool.tip_up(time),
            Press::Mouse => self.pen_mouse(BTN_LEFT, ButtonState::Released, time),
            Press::Ours => {}
        }
        self.needs_redraw = true;
    }

    pub fn on_pen_button<B: InputBackend>(&mut self, e: B::TabletToolButtonEvent) {
        let time = e.time_msec();
        let (_, tool) = self.pen_handles::<B>(&e.device(), &e.tool());
        let button = pen_button(e.button());
        let serial = SERIAL_COUNTER.next_serial();
        let state = e.button_state();
        if state == ButtonState::Released {
            if let Some(i) = self.pen.held.iter().position(|b| *b == button) {
                self.pen.held.remove(i);
                tool.button(button, state, serial, time);
            } else {
                self.pen_mouse(mouse_button(e.button()), state, time);
            }
            return;
        }
        if !self.on_button(mouse_button(e.button()), true) {
            return;
        }
        if self.pen.over.is_some() {
            self.pen.held.push(button);
            tool.button(button, state, serial, time);
        } else {
            self.pen_mouse(mouse_button(e.button()), state, time);
        }
        self.needs_redraw = true;
    }

    /// A mouse button for the app under the pointer.
    fn pen_mouse(&mut self, button: u32, state: ButtonState, time: u32) {
        let pointer = self.seat.get_pointer().unwrap();
        let event = ButtonEvent {
            button,
            state,
            serial: SERIAL_COUNTER.next_serial(),
            time,
        };
        pointer.button(self, &event);
        pointer.frame(self);
    }
}

// ---------- the tablet protocol ----------

impl TabletSeatHandler for Ferrite {
    fn tablet_tool_image(&mut self, _: &TabletToolDescriptor, image: CursorImageStatus) {
        self.cursor_image = image;
        self.needs_redraw = true;
    }
}

/// Binding the global is how an app says it knows pens.
impl GlobalDispatch<ZwpTabletManagerV2, ()> for Ferrite {
    fn bind(
        state: &mut Self,
        dh: &DisplayHandle,
        client: &Client,
        resource: New<ZwpTabletManagerV2>,
        data: &(),
        init: &mut DataInit<'_, Self>,
    ) {
        // Apps that are gone since.
        state
            .pen_clients
            .retain(|id| dh.backend_handle().get_client_data(id.clone()).is_ok());
        state.pen_clients.insert(client.id());
        <TabletManagerState as GlobalDispatch<_, _, Self>>::bind(
            state, dh, client, resource, data, init,
        );
    }
}

smithay::reexports::wayland_server::delegate_dispatch!(Ferrite: [ZwpTabletManagerV2: ()] => TabletManagerState);
smithay::reexports::wayland_server::delegate_dispatch!(Ferrite: [ZwpTabletSeatV2: TabletSeatUserData] => TabletManagerState);
smithay::reexports::wayland_server::delegate_dispatch!(Ferrite: [ZwpTabletToolV2: TabletToolUserData] => TabletManagerState);
smithay::reexports::wayland_server::delegate_dispatch!(Ferrite: [ZwpTabletV2: TabletUserData] => TabletManagerState);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_first_pen_button_opens_menus() {
        assert_eq!(mouse_button(BTN_STYLUS), BTN_RIGHT);
        assert_eq!(pen_button(BTN_STYLUS), BTN_STYLUS2);
        assert_eq!(pen_button(BTN_STYLUS2), BTN_STYLUS);
    }
}
