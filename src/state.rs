//! Compositor state shared by all backends.

use std::ffi::OsString;
use std::sync::Arc;
use std::time::Instant;

use smithay::{
    desktop::{PopupManager, Space, Window, WindowSurfaceType, layer_map_for_output},
    input::{Seat, SeatState, keyboard::XkbConfig},
    output::Output,
    reexports::{
        calloop::{Interest, LoopHandle, LoopSignal, Mode, PostAction, generic::Generic},
        wayland_protocols::xdg::shell::server::xdg_toplevel::WmCapabilities,
        wayland_server::{
            Display, DisplayHandle,
            backend::{ClientData, ClientId, DisconnectReason},
            protocol::wl_surface::WlSurface,
        },
    },
    utils::{Logical, Point, Rectangle},
    wayland::{
        compositor::{CompositorClientState, CompositorState},
        output::OutputManagerState,
        selection::data_device::DataDeviceState,
        shell::{
            wlr_layer::WlrLayerShellState,
            xdg::{XdgShellState, decoration::XdgDecorationState},
        },
        shm::ShmState,
        socket::ListeningSocketSource,
    },
};

use crate::shell::Shell;
use crate::udev::Udev;
use crate::wm::{Grab, Part};

#[allow(dead_code)] // kept alive for their globals / future use
pub struct Ferrite {
    pub start_time: Instant,
    pub socket_name: OsString,
    pub display_handle: DisplayHandle,
    pub loop_handle: LoopHandle<'static, Ferrite>,
    pub loop_signal: LoopSignal,

    pub space: Space<Window>,
    pub popups: PopupManager,
    /// Toplevels mapped but not yet positioned (we place them once their size is known).
    pub unplaced: Vec<Window>,

    pub compositor_state: CompositorState,
    pub xdg_shell_state: XdgShellState,
    pub xdg_decoration_state: XdgDecorationState,
    pub layer_shell_state: WlrLayerShellState,
    pub shm_state: ShmState,
    pub output_manager_state: OutputManagerState,
    pub seat_state: SeatState<Ferrite>,
    pub data_device_state: DataDeviceState,
    pub seat: Seat<Self>,

    pub udev: Option<Udev>,
    /// Something changed on screen; render at the next opportunity.
    pub needs_redraw: bool,
    pub cursor_visible: bool,

    // ---- desktop mode (`--desktop`) ----
    /// Panel, launcher, titlebars and wallpaper. None in kiosk mode
    /// (installer, greeter): one fullscreen app, nothing else drawn.
    pub shell: Option<Shell>,
    /// Every toplevel, in the order they opened (the taskbar order).
    pub windows: Vec<Window>,
    /// Minimized windows (unmapped from the space).
    pub minimized: Vec<Window>,
    /// Interactive move / resize in progress.
    pub grab: Option<Grab>,
    /// Titlebar part under the pointer, for hover highlight.
    pub hover: Option<(Window, Part)>,
    /// The pointer went down on the shell (panel/menus): its release goes there too.
    pub shell_pressed: bool,
    /// Super went down and nothing else happened yet (release opens the launcher).
    pub logo_alone: bool,
    /// Last titlebar click, for double-click to maximize.
    pub last_titlebar_click: Option<(Window, Instant)>,
}

impl Ferrite {
    pub fn new(
        display: Display<Self>,
        loop_handle: LoopHandle<'static, Ferrite>,
        loop_signal: LoopSignal,
        desktop: bool,
    ) -> Self {
        let dh = display.handle();

        let compositor_state = CompositorState::new::<Self>(&dh);
        let xdg_shell_state = XdgShellState::new_with_capabilities::<Self>(
            &dh,
            [
                WmCapabilities::Fullscreen,
                WmCapabilities::Maximize,
                WmCapabilities::Minimize,
            ],
        );
        let xdg_decoration_state = XdgDecorationState::new::<Self>(&dh);
        let layer_shell_state = WlrLayerShellState::new::<Self>(&dh);
        let shm_state = ShmState::new::<Self>(&dh, vec![]);
        let output_manager_state = OutputManagerState::new_with_xdg_output::<Self>(&dh);
        let data_device_state = DataDeviceState::new::<Self>(&dh);
        let mut seat_state = SeatState::new();
        let mut seat: Seat<Self> = seat_state.new_wl_seat(&dh, "seat0");
        seat.add_keyboard(XkbConfig::default(), 400, 30)
            .expect("keyboard");
        seat.add_pointer();

        let socket_name = Self::listen(display, &loop_handle);

        Self {
            start_time: Instant::now(),
            socket_name,
            display_handle: dh,
            loop_handle,
            loop_signal,
            space: Space::default(),
            popups: PopupManager::default(),
            unplaced: Vec::new(),
            compositor_state,
            xdg_shell_state,
            xdg_decoration_state,
            layer_shell_state,
            shm_state,
            output_manager_state,
            seat_state,
            data_device_state,
            seat,
            udev: None,
            needs_redraw: true,
            cursor_visible: true,
            shell: desktop.then(Shell::new),
            windows: Vec::new(),
            minimized: Vec::new(),
            grab: None,
            hover: None,
            shell_pressed: false,
            logo_alone: false,
            last_titlebar_click: None,
        }
    }

    pub fn desktop(&self) -> bool {
        self.shell.is_some()
    }

    fn listen(display: Display<Self>, handle: &LoopHandle<'static, Ferrite>) -> OsString {
        let socket = ListeningSocketSource::new_auto().expect("wayland socket");
        let name = socket.socket_name().to_os_string();
        handle
            .insert_source(socket, |stream, _, state| {
                if let Err(e) = state
                    .display_handle
                    .insert_client(stream, Arc::new(ClientState::default()))
                {
                    tracing::warn!("client rejected: {e}");
                }
            })
            .expect("socket source");
        handle
            .insert_source(
                Generic::new(display, Interest::READ, Mode::Level),
                |_, display, state| {
                    // Safety: the display is never dropped while the loop runs.
                    unsafe {
                        display.get_mut().dispatch_clients(state).unwrap();
                    }
                    Ok(PostAction::Continue)
                },
            )
            .expect("display source");
        name
    }

    pub fn output(&self) -> Option<Output> {
        self.space.outputs().next().cloned()
    }

    pub fn output_geometry(&self) -> Option<Rectangle<i32, Logical>> {
        self.output().and_then(|o| self.space.output_geometry(&o))
    }

    /// Where windows go: the output minus the panel.
    pub fn work_area(&self) -> Option<Rectangle<i32, Logical>> {
        let mut geo = self.output_geometry()?;
        if self.desktop() {
            geo.size.h -= crate::shell::PANEL_HEIGHT;
        }
        Some(geo)
    }

    /// The surface under `pos`: layer surfaces above windows, then windows
    /// (not their titlebars), then background layers.
    pub fn surface_under(
        &self,
        pos: Point<f64, Logical>,
    ) -> Option<(WlSurface, Point<f64, Logical>)> {
        use smithay::wayland::shell::wlr_layer::Layer;
        let output = self.output()?;
        let out_geo = self.space.output_geometry(&output)?;
        let layers = layer_map_for_output(&output);
        let layer_hit = |layer: Layer| {
            layers
                .layer_under(layer, pos - out_geo.loc.to_f64())
                .and_then(|l| {
                    let geo = layers.layer_geometry(l)?;
                    l.surface_under(
                        pos - out_geo.loc.to_f64() - geo.loc.to_f64(),
                        WindowSurfaceType::ALL,
                    )
                    .map(|(s, p)| (s, (p + geo.loc + out_geo.loc).to_f64()))
                })
        };
        if let Some(hit) = layer_hit(Layer::Overlay).or_else(|| layer_hit(Layer::Top)) {
            return Some(hit);
        }
        if let Some(hit) = self.hit(pos) {
            return hit.surface;
        }
        layer_hit(Layer::Bottom).or_else(|| layer_hit(Layer::Background))
    }

    /// The window with keyboard focus.
    pub fn focused_window(&self) -> Option<Window> {
        let focus = self.seat.get_keyboard()?.current_focus()?;
        self.space
            .elements()
            .find(|w| w.toplevel().is_some_and(|t| t.wl_surface() == &focus))
            .cloned()
    }

    /// Give keyboard focus to `window` and raise it.
    pub fn focus_window(&mut self, window: Option<Window>) {
        let serial = smithay::utils::SERIAL_COUNTER.next_serial();
        let keyboard = self.seat.get_keyboard().unwrap();
        match &window {
            Some(w) => {
                self.space.raise_element(w, true);
                keyboard.set_focus(self, w.toplevel().map(|t| t.wl_surface().clone()), serial);
            }
            None => keyboard.set_focus(self, None, serial),
        }
        for w in self.space.elements() {
            w.set_activated(Some(w) == window.as_ref());
            if let Some(t) = w.toplevel()
                && t.is_initial_configure_sent()
            {
                t.send_pending_configure();
            }
        }
        self.needs_redraw = true;
    }
}

#[derive(Default)]
pub struct ClientState {
    pub compositor_state: CompositorClientState,
}

impl ClientData for ClientState {
    fn initialized(&self, _client_id: ClientId) {}
    fn disconnected(&self, _client_id: ClientId, _reason: DisconnectReason) {}
}
