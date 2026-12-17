//! X11 apps through Xwayland. Xwayland is started with the desktop; once it
//! is ready we run Smithay's X11 window manager on it and treat X11 windows
//! like Wayland ones (titlebars, taskbar, move/resize/maximize).
//! Override-redirect windows (menus, tooltips) are shown where they ask.

use std::process::Stdio;

use std::os::fd::OwnedFd;

use smithay::wayland::selection::SelectionTarget;
use smithay::wayland::selection::data_device::{
    clear_data_device_selection, current_data_device_selection_userdata,
    request_data_device_client_selection, set_data_device_selection,
};
use smithay::{
    delegate_xwayland_shell,
    desktop::Window,
    utils::{Logical, Rectangle},
    wayland::xwayland_shell::{XWaylandShellHandler, XWaylandShellState},
    xwayland::{
        X11Surface, X11Wm, XWayland, XWaylandEvent,
        xwm::{Reorder, ResizeEdge, X11Window, XwmHandler, XwmId},
    },
};

use crate::state::Ferrite;
use crate::wm::{self, Edges};

pub fn start(state: &mut Ferrite) {
    let (xwayland, client) = match XWayland::spawn(
        &state.display_handle,
        None,
        std::iter::empty::<(String, String)>(),
        true,
        Stdio::null(),
        Stdio::null(),
        |_| (),
    ) {
        Ok(x) => x,
        Err(e) => {
            tracing::warn!("Xwayland not started (X11 apps won't run): {e}");
            return;
        }
    };
    let res = state
        .loop_handle
        .insert_source(xwayland, move |event, _, state| match event {
            XWaylandEvent::Ready {
                x11_socket,
                display_number,
            } => {
                match X11Wm::start_wm(state.loop_handle.clone(), x11_socket, client.clone()) {
                    Ok(wm) => {
                        state.xwm = Some(wm);
                        state.update_cursors();
                    }
                    Err(e) => {
                        tracing::warn!("X11 window manager: {e}");
                        return;
                    }
                }
                let x_display = format!(":{display_number}");
                tracing::info!("Xwayland ready on DISPLAY={x_display}");
                // Safety: set from the event loop thread; spawned children inherit it.
                unsafe { std::env::set_var("DISPLAY", &x_display) };
                crate::spawn("dbus-update-activation-environment --systemd DISPLAY 2>/dev/null");
            }
            XWaylandEvent::Error => tracing::warn!("Xwayland failed to start"),
        });
    if let Err(e) = res {
        tracing::warn!("Xwayland source: {e}");
    }
}

impl XWaylandShellHandler for Ferrite {
    fn xwayland_shell_state(&mut self) -> &mut XWaylandShellState {
        &mut self.xwayland_shell_state
    }
}
delegate_xwayland_shell!(Ferrite);

impl Ferrite {
    fn x11_window(&self, x: &X11Surface) -> Option<Window> {
        self.windows
            .iter()
            .chain(self.x11_overrides.iter())
            .find(|w| w.x11_surface() == Some(x))
            .cloned()
    }

    fn remove_x11(&mut self, x: &X11Surface) {
        let Some(w) = self.x11_window(x) else {
            return;
        };
        let was_focused = self.focused_window().as_ref() == Some(&w);
        if self.windows.contains(&w) {
            self.close_anim(&w);
        }
        self.forget(&w);
        self.x11_overrides.retain(|e| e != &w);
        self.space.unmap_elem(&w);
        if was_focused {
            let next = self
                .space
                .elements()
                .rev()
                .find(|e| self.windows.contains(e))
                .cloned();
            self.focus_window(next);
        }
        self.needs_redraw = true;
    }
}

impl XwmHandler for Ferrite {
    fn xwm_state(&mut self, _: XwmId) -> &mut X11Wm {
        self.xwm.as_mut().expect("xwm")
    }

    // ---- clipboard between X11 and Wayland apps ----

    /// X11 apps may read the clipboard only while one of them has the
    /// keyboard (as on Wayland, where only the focused app can paste).
    fn allow_selection_access(&mut self, _: XwmId, selection: SelectionTarget) -> bool {
        selection == SelectionTarget::Clipboard
            && self
                .seat
                .get_keyboard()
                .and_then(|k| k.current_focus())
                .is_some_and(|f| matches!(f, crate::state::Focus::X11(_)))
    }

    /// An X11 app pastes what a Wayland app (or the compositor) copied.
    fn send_selection(
        &mut self,
        _: XwmId,
        selection: SelectionTarget,
        mime_type: String,
        fd: OwnedFd,
    ) {
        if selection != SelectionTarget::Clipboard {
            return;
        }
        if let Err(e) = request_data_device_client_selection(&self.seat, mime_type.clone(), fd) {
            // Not a client's selection: maybe ours (a screenshot).
            tracing::debug!("x11 paste of {mime_type}: {e:?}");
        }
    }

    /// An X11 app copied: offer it to Wayland apps.
    fn new_selection(&mut self, _: XwmId, selection: SelectionTarget, mime_types: Vec<String>) {
        if selection == SelectionTarget::Clipboard {
            set_data_device_selection(&self.display_handle, &self.seat, mime_types, None);
        }
    }

    fn cleared_selection(&mut self, _: XwmId, selection: SelectionTarget) {
        if selection == SelectionTarget::Clipboard
            && current_data_device_selection_userdata(&self.seat).is_some()
        {
            clear_data_device_selection(&self.display_handle, &self.seat);
        }
    }

    fn new_window(&mut self, _: XwmId, _: X11Surface) {}
    fn new_override_redirect_window(&mut self, _: XwmId, _: X11Surface) {}

    fn map_window_request(&mut self, _: XwmId, x: X11Surface) {
        if x.set_mapped(true).is_err() {
            return;
        }
        let w = Window::new_x11_window(x.clone());
        self.windows.push(w.clone());
        self.adopt_window(&w);
        self.space.map_element(w.clone(), x.geometry().loc, false);
        self.place(&w);
        self.focus_window(Some(w));
    }

    fn mapped_override_redirect_window(&mut self, _: XwmId, x: X11Surface) {
        let loc = x.geometry().loc;
        let w = Window::new_x11_window(x);
        self.space.map_element(w.clone(), loc, true);
        self.x11_overrides.push(w);
        self.needs_redraw = true;
    }

    fn unmapped_window(&mut self, _: XwmId, x: X11Surface) {
        self.remove_x11(&x);
        if !x.is_override_redirect() {
            let _ = x.set_mapped(false);
        }
    }

    fn destroyed_window(&mut self, _: XwmId, x: X11Surface) {
        self.remove_x11(&x);
    }

    fn configure_request(
        &mut self,
        _: XwmId,
        x: X11Surface,
        nx: Option<i32>,
        ny: Option<i32>,
        w: Option<u32>,
        h: Option<u32>,
        _: Option<Reorder>,
    ) {
        let mut geo = x.geometry();
        match self.x11_window(&x).filter(|w| self.windows.contains(w)) {
            Some(win) => {
                // A managed window: we decide where it is; size changes are fine
                // unless it is maximized or fullscreen.
                if wm::is_maximized(&win) || wm::is_fullscreen(&win) {
                    let _ = x.configure(None);
                    return;
                }
                if let Some(loc) = self.space.element_location(&win) {
                    geo.loc = loc;
                }
            }
            None => {
                if let Some(nx) = nx {
                    geo.loc.x = nx;
                }
                if let Some(ny) = ny {
                    geo.loc.y = ny;
                }
            }
        }
        if let Some(w) = w {
            geo.size.w = w as i32;
        }
        if let Some(h) = h {
            geo.size.h = h as i32;
        }
        let _ = x.configure(geo);
    }

    fn configure_notify(
        &mut self,
        _: XwmId,
        x: X11Surface,
        geometry: Rectangle<i32, Logical>,
        _: Option<X11Window>,
    ) {
        if let Some(w) = self
            .x11_overrides
            .iter()
            .find(|e| e.x11_surface() == Some(&x))
            .cloned()
        {
            self.space.map_element(w, geometry.loc, false);
            self.needs_redraw = true;
        }
    }

    fn resize_request(&mut self, _: XwmId, x: X11Surface, _: u32, edge: ResizeEdge) {
        if let Some(w) = self.x11_window(&x)
            && self.grab.is_none()
        {
            self.touch_takes_window();
            let ptr = self.seat.get_pointer().unwrap().current_location();
            self.start_resize(w, Edges::from_x11(edge), ptr);
        }
    }

    fn move_request(&mut self, _: XwmId, x: X11Surface, _: u32) {
        if let Some(w) = self.x11_window(&x)
            && self.grab.is_none()
        {
            self.touch_takes_window();
            let ptr = self.seat.get_pointer().unwrap().current_location();
            self.start_move(w, ptr);
        }
    }

    fn maximize_request(&mut self, _: XwmId, x: X11Surface) {
        if let Some(w) = self.x11_window(&x) {
            self.maximize(&w);
        }
    }

    fn unmaximize_request(&mut self, _: XwmId, x: X11Surface) {
        if let Some(w) = self.x11_window(&x) {
            self.unmaximize(&w, None);
        }
    }

    fn fullscreen_request(&mut self, _: XwmId, x: X11Surface) {
        let Some(w) = self.x11_window(&x) else { return };
        let loc = self.space.element_location(&w).unwrap_or_default();
        let Some(out) = self.output_at(loc.to_f64()) else {
            return;
        };
        let Some(geo) = self.space.output_geometry(&out) else {
            return;
        };
        wm::win_state(&w).borrow_mut().restore = self.space.element_geometry(&w);
        let _ = x.set_fullscreen(true);
        let _ = x.configure(geo);
        self.space.map_element(w.clone(), geo.loc, true);
        self.focus_window(Some(w));
    }

    fn unfullscreen_request(&mut self, _: XwmId, x: X11Surface) {
        let Some(w) = self.x11_window(&x) else { return };
        let _ = x.set_fullscreen(false);
        if let Some(r) = wm::win_state(&w).borrow_mut().restore.take() {
            let _ = x.configure(r);
            self.space.map_element(w.clone(), r.loc, true);
        }
        self.needs_redraw = true;
    }

    fn minimize_request(&mut self, _: XwmId, x: X11Surface) {
        if let Some(w) = self.x11_window(&x) {
            self.minimize(&w);
        }
    }
}
