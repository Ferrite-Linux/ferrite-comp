//! Wayland protocol handlers: compositor, shm, seat, data device, output,
//! xdg-shell (windows, popups) and wlr-layer-shell (panels, wallpapers).

use smithay::{
    backend::renderer::utils::on_commit_buffer_handler,
    delegate_compositor, delegate_data_device, delegate_layer_shell, delegate_output,
    delegate_seat, delegate_shm, delegate_xdg_decoration, delegate_xdg_shell,
    desktop::{
        LayerSurface, PopupKind, Window, WindowSurfaceType, find_popup_root_surface,
        get_popup_toplevel_coords, layer_map_for_output,
    },
    input::{Seat, SeatHandler, SeatState, pointer::CursorImageStatus},
    output::Output,
    reexports::{
        wayland_protocols::xdg::{
            decoration::zv1::server::zxdg_toplevel_decoration_v1::Mode as DecorationMode,
            shell::server::xdg_toplevel,
        },
        wayland_server::{
            Client, Resource,
            protocol::{wl_buffer, wl_output, wl_seat, wl_surface::WlSurface},
        },
    },
    utils::Serial,
    wayland::{
        buffer::BufferHandler,
        compositor::{
            CompositorClientState, CompositorHandler, CompositorState, get_parent,
            is_sync_subsurface, with_states,
        },
        output::OutputHandler,
        selection::{
            SelectionHandler,
            data_device::{
                ClientDndGrabHandler, DataDeviceHandler, DataDeviceState, ServerDndGrabHandler,
                set_data_device_focus,
            },
        },
        shell::{
            wlr_layer::{
                Layer, LayerSurface as WlrLayerSurface, LayerSurfaceData, WlrLayerShellHandler,
                WlrLayerShellState,
            },
            xdg::{
                PopupSurface, PositionerState, ToplevelSurface, XdgShellHandler, XdgShellState,
                XdgToplevelSurfaceData, decoration::XdgDecorationHandler,
            },
        },
        shm::{ShmHandler, ShmState},
    },
};

use smithay::wayland::seat::WaylandFocus;

use crate::state::{ClientState, Ferrite, Focus};

// ---------- wl_compositor / wl_shm ----------

impl CompositorHandler for Ferrite {
    fn compositor_state(&mut self) -> &mut CompositorState {
        &mut self.compositor_state
    }

    fn client_compositor_state<'a>(&self, client: &'a Client) -> &'a CompositorClientState {
        if let Some(x) = client.get_data::<smithay::xwayland::XWaylandClientData>() {
            return &x.compositor_state;
        }
        &client.get_data::<ClientState>().unwrap().compositor_state
    }

    fn commit(&mut self, surface: &WlSurface) {
        on_commit_buffer_handler::<Self>(surface);
        if !is_sync_subsurface(surface) {
            let mut root = surface.clone();
            while let Some(parent) = get_parent(&root) {
                root = parent;
            }
            let found = self
                .space
                .elements()
                .find(|w| w.wl_surface().is_some_and(|s| *s == root))
                .cloned();
            if let Some(window) = found {
                let before = window.geometry().size;
                window.on_commit();
                if window.is_x11() {
                    self.resize_commit(&window);
                } else {
                    self.keep_grown_window_on_screen(&window, before);
                }
            }
        }
        self.cursor_commit(surface);
        self.handle_xdg_commit(surface);
        self.handle_layer_commit(surface);
        self.needs_redraw = true;
    }
}

impl BufferHandler for Ferrite {
    fn buffer_destroyed(&mut self, _buffer: &wl_buffer::WlBuffer) {}
}

impl ShmHandler for Ferrite {
    fn shm_state(&self) -> &ShmState {
        &self.shm_state
    }
}

delegate_compositor!(Ferrite);
delegate_shm!(Ferrite);

// ---------- seat / data device / output ----------

impl SeatHandler for Ferrite {
    type KeyboardFocus = Focus;
    type PointerFocus = WlSurface;
    type TouchFocus = WlSurface;

    fn seat_state(&mut self) -> &mut SeatState<Self> {
        &mut self.seat_state
    }

    fn cursor_image(&mut self, _seat: &Seat<Self>, image: CursorImageStatus) {
        self.cursor_image = image;
        self.needs_redraw = true;
    }

    fn focus_changed(&mut self, seat: &Seat<Self>, focused: Option<&Focus>) {
        let dh = &self.display_handle;
        let client = focused
            .and_then(|f| f.wl_surface())
            .and_then(|s| dh.get_client(s.id()).ok());
        set_data_device_focus(dh, seat, client);
        let surface = focused.and_then(|f| match f {
            Focus::Surface(s) => Some(s.clone()),
            Focus::X11(_) => None,
        });
        self.text_inputs.set_focus(surface);
        self.text_field_changed(false);
    }
}
delegate_seat!(Ferrite);

impl SelectionHandler for Ferrite {
    /// The compositor's own clipboard content (a screenshot's PNG).
    type SelectionUserData = Option<std::sync::Arc<Vec<u8>>>;

    /// A Wayland app copied: X11 apps see it too.
    fn new_selection(
        &mut self,
        ty: smithay::wayland::selection::SelectionTarget,
        source: Option<smithay::wayland::selection::SelectionSource>,
        _seat: Seat<Self>,
    ) {
        if let Some(xwm) = self.xwm.as_mut()
            && let Err(e) = xwm.new_selection(ty, source.map(|s| s.mime_types()))
        {
            tracing::warn!("clipboard to X11: {e}");
        }
    }

    /// A Wayland app pastes what we own: a screenshot, or an X11 app's copy.
    fn send_selection(
        &mut self,
        ty: smithay::wayland::selection::SelectionTarget,
        mime_type: String,
        fd: std::os::fd::OwnedFd,
        _seat: Seat<Self>,
        user_data: &Self::SelectionUserData,
    ) {
        if let Some(png) = user_data {
            if mime_type == "image/png" {
                crate::screenshot::send_png(png.clone(), fd);
            }
            return;
        }
        if let Some(xwm) = self.xwm.as_mut()
            && let Err(e) = xwm.send_selection(ty, mime_type, fd, self.loop_handle.clone())
        {
            tracing::warn!("clipboard from X11: {e}");
        }
    }
}
impl DataDeviceHandler for Ferrite {
    fn data_device_state(&self) -> &DataDeviceState {
        &self.data_device_state
    }
}
impl ClientDndGrabHandler for Ferrite {}
impl ServerDndGrabHandler for Ferrite {}
delegate_data_device!(Ferrite);

impl OutputHandler for Ferrite {}
delegate_output!(Ferrite);

// ---------- xdg-shell ----------

impl XdgShellHandler for Ferrite {
    fn xdg_shell_state(&mut self) -> &mut XdgShellState {
        &mut self.xdg_shell_state
    }

    fn new_toplevel(&mut self, surface: ToplevelSurface) {
        // No titlebar unless the client asks for one through xdg-decoration
        // (Ferrite's apps, Qt, most terminals do). GTK apps never use that
        // protocol and draw their own header bar; a second one on top of it
        // would show two titlebars.
        let window = Window::new_wayland_window(surface);
        self.space.map_element(window.clone(), (0, 0), true);
        self.unplaced.push(window.clone());
        self.windows.push(window.clone());
        self.adopt_window(&window);
        self.focus_window(Some(window));
    }

    fn toplevel_destroyed(&mut self, surface: ToplevelSurface) {
        if let Some(w) = self
            .windows
            .iter()
            .find(|w| w.toplevel() == Some(&surface))
            .cloned()
        {
            self.close_anim(&w);
            self.forget(&w);
            self.space.unmap_elem(&w);
        }
        let next = self
            .space
            .elements()
            .rev()
            .find(|w| w.toplevel().is_some_and(|t| t != &surface))
            .cloned();
        self.focus_window(next);
        self.needs_redraw = true;
    }

    fn move_request(&mut self, surface: ToplevelSurface, _seat: wl_seat::WlSeat, _serial: Serial) {
        if !self.desktop() || self.grab.is_some() {
            return;
        }
        self.touch_takes_window();
        let pointer = self.seat.get_pointer().unwrap();
        if let Some(w) = self.window_for(&surface) {
            let pos = pointer.current_location();
            self.start_move(w, pos);
        }
    }

    fn resize_request(
        &mut self,
        surface: ToplevelSurface,
        _seat: wl_seat::WlSeat,
        _serial: Serial,
        edges: xdg_toplevel::ResizeEdge,
    ) {
        if !self.desktop() {
            return;
        }
        if let Some(w) = self.window_for(&surface) {
            self.touch_takes_window();
            self.start_resize_xdg(w, edges);
        }
    }

    fn maximize_request(&mut self, surface: ToplevelSurface) {
        match self.window_for(&surface) {
            Some(w) if self.desktop() => self.maximize(&w),
            _ => {
                if surface.is_initial_configure_sent() {
                    surface.send_configure();
                }
            }
        }
    }

    fn unmaximize_request(&mut self, surface: ToplevelSurface) {
        match self.window_for(&surface) {
            Some(w) if self.desktop() => self.unmaximize(&w, None),
            _ => {
                if surface.is_initial_configure_sent() {
                    surface.send_configure();
                }
            }
        }
    }

    fn minimize_request(&mut self, surface: ToplevelSurface) {
        if let Some(w) = self.window_for(&surface)
            && self.desktop()
        {
            self.minimize(&w);
        }
    }

    fn new_popup(&mut self, surface: PopupSurface, _positioner: PositionerState) {
        self.unconstrain_popup(&surface);
        let _ = self.popups.track_popup(PopupKind::Xdg(surface));
    }

    fn reposition_request(
        &mut self,
        surface: PopupSurface,
        positioner: PositionerState,
        token: u32,
    ) {
        surface.with_pending_state(|state| {
            state.geometry = positioner.get_geometry();
            state.positioner = positioner;
        });
        self.unconstrain_popup(&surface);
        surface.send_repositioned(token);
    }

    fn grab(&mut self, _surface: PopupSurface, _seat: wl_seat::WlSeat, _serial: Serial) {}

    fn fullscreen_request(
        &mut self,
        surface: ToplevelSurface,
        _output: Option<wl_output::WlOutput>,
    ) {
        let pointer = self.seat.get_pointer().unwrap().current_location();
        let Some(output) = self.output_at(pointer) else {
            return;
        };
        let Some(geo) = self.space.output_geometry(&output) else {
            return;
        };
        let Ok(client) = self.display_handle.get_client(surface.wl_surface().id()) else {
            return;
        };
        let wl_output = output.client_outputs(&client).next();
        surface.with_pending_state(|s| {
            s.states.set(xdg_toplevel::State::Fullscreen);
            s.size = Some(geo.size);
            s.fullscreen_output = wl_output;
        });
        let found = self
            .space
            .elements()
            .find(|w| w.toplevel() == Some(&surface))
            .cloned();
        if let Some(w) = found {
            let first = self.unplaced.contains(&w);
            self.unplaced.retain(|u| u != &w);
            if !first {
                self.glide_window(&w);
                self.window_asked(&w, geo.size);
            }
            self.space.map_element(w.clone(), geo.loc, true);
            if first {
                crate::wm::win_state(&w).borrow_mut().fresh = false;
                self.open_anim(&w);
            }
        }
        if surface.is_initial_configure_sent() {
            surface.send_pending_configure();
        }
    }

    fn unfullscreen_request(&mut self, surface: ToplevelSurface) {
        surface.with_pending_state(|s| {
            s.states.unset(xdg_toplevel::State::Fullscreen);
            s.size = None;
            s.fullscreen_output = None;
        });
        if let Some(w) = self
            .space
            .elements()
            .find(|w| w.toplevel() == Some(&surface))
            .cloned()
        {
            self.unplaced.push(w);
        }
        surface.send_pending_configure();
    }
}
delegate_xdg_shell!(Ferrite);

// ---------- xdg-decoration: we draw titlebars on the desktop ----------

impl XdgDecorationHandler for Ferrite {
    fn new_decoration(&mut self, toplevel: ToplevelSurface) {
        let mode = if self.desktop() {
            DecorationMode::ServerSide
        } else {
            DecorationMode::ClientSide
        };
        toplevel.with_pending_state(|s| s.decoration_mode = Some(mode));
        if toplevel.is_initial_configure_sent() {
            toplevel.send_pending_configure();
        }
    }

    fn request_mode(&mut self, toplevel: ToplevelSurface, mode: DecorationMode) {
        // Kiosk mode never decorates; on the desktop, honour the client's choice.
        let mode = if self.desktop() {
            mode
        } else {
            DecorationMode::ClientSide
        };
        toplevel.with_pending_state(|s| s.decoration_mode = Some(mode));
        if toplevel.is_initial_configure_sent() {
            toplevel.send_pending_configure();
        }
        self.needs_redraw = true;
    }

    fn unset_mode(&mut self, toplevel: ToplevelSurface) {
        self.new_decoration(toplevel);
    }
}
delegate_xdg_decoration!(Ferrite);

impl Ferrite {
    pub fn window_for(&self, surface: &ToplevelSurface) -> Option<Window> {
        self.windows
            .iter()
            .find(|w| w.toplevel() == Some(surface))
            .cloned()
    }

    fn handle_xdg_commit(&mut self, surface: &WlSurface) {
        let found = self
            .space
            .elements()
            .find(|w| w.toplevel().is_some_and(|t| t.wl_surface() == surface))
            .cloned();
        if let Some(window) = found {
            let initial_configure_sent = with_states(surface, |states| {
                states
                    .data_map
                    .get::<XdgToplevelSurfaceData>()
                    .unwrap()
                    .lock()
                    .unwrap()
                    .initial_configure_sent
            });
            if !initial_configure_sent {
                window.toplevel().unwrap().send_configure();
            }
            // Place a new window once it has a size.
            if self.unplaced.contains(&window) {
                let size = window.geometry().size;
                if size.w > 0 && size.h > 0 {
                    self.unplaced.retain(|w| w != &window);
                    self.place(&window);
                }
            }
            self.resize_commit(&window);
        }

        self.popups.commit(surface);
        if let Some(PopupKind::Xdg(xdg)) = self.popups.find_popup(surface)
            && !xdg.is_initial_configure_sent()
        {
            let _ = xdg.send_configure();
        }
    }

    fn unconstrain_popup(&self, popup: &PopupSurface) {
        let Ok(root) = find_popup_root_surface(&PopupKind::Xdg(popup.clone())) else {
            return;
        };
        let Some(window) = self
            .space
            .elements()
            .find(|w| w.toplevel().is_some_and(|t| t.wl_surface() == &root))
        else {
            return;
        };
        let Some(win_loc) = self.space.element_location(window) else {
            return;
        };
        let Some(output) = self.output_at(win_loc.to_f64()) else {
            return;
        };
        let (Some(out_geo), Some(win_geo)) = (
            self.space.output_geometry(&output),
            self.space.element_geometry(window),
        ) else {
            return;
        };
        let mut target = out_geo;
        target.loc -= get_popup_toplevel_coords(&PopupKind::Xdg(popup.clone()));
        target.loc -= win_geo.loc;
        popup.with_pending_state(|state| {
            state.geometry = state.positioner.get_unconstrained_geometry(target);
        });
    }

    fn handle_layer_commit(&mut self, surface: &WlSurface) {
        let Some(output) = self
            .space
            .outputs()
            .find(|o| {
                layer_map_for_output(o)
                    .layer_for_surface(surface, WindowSurfaceType::TOPLEVEL)
                    .is_some()
            })
            .cloned()
        else {
            return;
        };
        let initial_configure_sent = with_states(surface, |states| {
            states
                .data_map
                .get::<LayerSurfaceData>()
                .unwrap()
                .lock()
                .unwrap()
                .initial_configure_sent
        });
        let mut map = layer_map_for_output(&output);
        map.arrange();
        if !initial_configure_sent
            && let Some(layer) = map.layer_for_surface(surface, WindowSurfaceType::TOPLEVEL)
        {
            layer.layer_surface().send_configure();
        }
    }
}

// ---------- wlr-layer-shell ----------

impl WlrLayerShellHandler for Ferrite {
    fn shell_state(&mut self) -> &mut WlrLayerShellState {
        &mut self.layer_shell_state
    }

    fn new_layer_surface(
        &mut self,
        surface: WlrLayerSurface,
        wl_output: Option<wl_output::WlOutput>,
        _layer: Layer,
        namespace: String,
    ) {
        let Some(output) = wl_output
            .as_ref()
            .and_then(Output::from_resource)
            .or_else(|| self.output())
        else {
            return;
        };
        let mut map = layer_map_for_output(&output);
        if let Err(e) = map.map_layer(&LayerSurface::new(surface, namespace)) {
            tracing::warn!("could not map layer surface: {e}");
        }
    }

    fn layer_destroyed(&mut self, surface: WlrLayerSurface) {
        for output in self.space.outputs() {
            let mut map = layer_map_for_output(output);
            let found = map
                .layers()
                .find(|l| l.layer_surface() == &surface)
                .cloned();
            if let Some(layer) = found {
                map.unmap_layer(&layer);
            }
        }
        self.needs_redraw = true;
    }
}
delegate_layer_shell!(Ferrite);

// HiDPI: fractional scales and viewports, for apps that support them.
impl smithay::wayland::fractional_scale::FractionalScaleHandler for Ferrite {}
smithay::delegate_fractional_scale!(Ferrite);
smithay::delegate_viewporter!(Ferrite);
smithay::delegate_pointer_gestures!(Ferrite);

// Apps name the pointer they want and we draw it.
smithay::delegate_cursor_shape!(Ferrite);

// Games and remote desktops may ask for every key (Super included).
impl smithay::wayland::keyboard_shortcuts_inhibit::KeyboardShortcutsInhibitHandler for Ferrite {
    fn keyboard_shortcuts_inhibit_state(
        &mut self,
    ) -> &mut smithay::wayland::keyboard_shortcuts_inhibit::KeyboardShortcutsInhibitState {
        &mut self.shortcuts_inhibit_state
    }

    fn new_inhibitor(
        &mut self,
        inhibitor: smithay::wayland::keyboard_shortcuts_inhibit::KeyboardShortcutsInhibitor,
    ) {
        inhibitor.activate();
    }
}
smithay::delegate_keyboard_shortcuts_inhibit!(Ferrite);
