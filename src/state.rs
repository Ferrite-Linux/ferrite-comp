//! Compositor state shared by all backends.

use std::borrow::Cow;
use std::ffi::OsString;
use std::sync::Arc;
use std::time::{Instant, SystemTime};

use smithay::{
    desktop::{PopupManager, Space, Window, WindowSurfaceType, layer_map_for_output},
    input::{
        Seat, SeatState,
        keyboard::{KeyboardTarget, KeysymHandle, ModifiersState, XkbConfig},
    },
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
    utils::{IsAlive, Logical, Point, Rectangle, Serial},
    wayland::{
        compositor::{CompositorClientState, CompositorState},
        output::OutputManagerState,
        seat::WaylandFocus,
        selection::data_device::DataDeviceState,
        shell::{
            wlr_layer::WlrLayerShellState,
            xdg::{XdgShellState, decoration::XdgDecorationState},
        },
        shm::ShmState,
        socket::ListeningSocketSource,
        xwayland_shell::XWaylandShellState,
    },
    xwayland::{X11Surface, X11Wm},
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
    pub xwayland_shell_state: XWaylandShellState,
    pub fractional_scale_state: smithay::wayland::fractional_scale::FractionalScaleManagerState,
    pub viewporter_state: smithay::wayland::viewporter::ViewporterState,
    /// Pinch and swipe gestures for apps (zooming in Firefox, Images…).
    pub pointer_gestures_state: smithay::wayland::pointer_gestures::PointerGesturesState,
    /// A three- or four-finger swipe in progress (see gestures.rs).
    pub swipe: Option<crate::gestures::Swipe>,
    pub shortcuts_inhibit_state:
        smithay::wayland::keyboard_shortcuts_inhibit::KeyboardShortcutsInhibitState,
    pub seat: Seat<Self>,

    /// X11 apps (desktop only): the window manager once Xwayland is up.
    pub xwm: Option<X11Wm>,
    /// X11 menus and tooltips (override-redirect windows): shown, not managed.
    pub x11_overrides: Vec<Window>,

    /// ~/.config/ferrite/desktop.toml, reloaded when it changes.
    pub config: ferrite_config::Config,
    pub config_stamp: Option<SystemTime>,
    pub last_config_check: Instant,
    /// Focus to give back after unlocking.
    pub focus_before_lock: Option<Window>,
    /// Last keyboard or pointer input, for the idle lock.
    pub last_activity: Instant,
    /// Notifications D-Bus service (to send signals back).
    pub notify_bus: Option<crate::notify::Bus>,

    pub udev: Option<Udev>,
    /// Something changed on screen; render at the next opportunity.
    pub needs_redraw: bool,
    /// The pointer the app under it asked for (see cursor.rs).
    pub cursor_image: smithay::input::pointer::CursorImageStatus,
    /// The last input was a finger: no pointer until the mouse moves.
    pub pointer_hidden: bool,
    pub touches: crate::touch::Touches,
    pub pen: crate::pen::Pen,
    /// Apps that handle pens themselves.
    pub pen_clients: std::collections::HashSet<ClientId>,
    pub tablet_state: smithay::wayland::tablet_manager::TabletManagerState,
    pub cursor_shape_state: smithay::wayland::cursor_shape::CursorShapeManagerState,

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
    /// A screenshot being taken (see screenshot.rs).
    pub shot: crate::screenshot::Shot,
    /// The screen being recorded (see recording.rs).
    pub recording: Option<crate::recording::Recording>,
    /// Counter for the compositor's own notifications.
    pub internal_note_id: u32,
    /// What clicking our own notifications does, by id and action key.
    pub note_actions: std::collections::HashMap<u32, Vec<(String, crate::screenshot::NoteAction)>>,
    /// Sound, network, battery… (status thread) and changes to them.
    pub sys: Option<crate::sysstate::Sys>,
    /// Background apps' tray icons.
    pub tray: Option<crate::tray::Tray>,
    pub watch: crate::sysstate::Watch,
    /// Keyboard shortcuts from the settings.
    pub bindings: Vec<(String, crate::keys::Binding)>,
    pub sticky: crate::keys::Sticky,
    /// Sticky modifiers to apply after the key in hand.
    pub sticky_apply: Option<crate::keys::Mods>,
    /// The workspace shown (0-based).
    pub workspace: usize,
    /// The window last focused on each workspace.
    pub ws_focus: Vec<Option<Window>>,
    pub overview: Option<crate::workspaces::Overview>,
    /// The overview going away again.
    pub overview_out: Option<crate::workspaces::Overview>,
    /// Windows that just closed, minimized or left with their workspace.
    pub ghosts: Vec<crate::anim::Ghost>,
    /// Where a dragged window would snap to.
    pub snap_preview: Option<Rectangle<i32, Logical>>,
    /// What it grows from, and since when.
    pub snap_since: Option<(Rectangle<f64, Logical>, Instant)>,
    /// Focused text fields in apps.
    pub text_inputs: crate::text_input::TextInputs,
    /// The on-screen keyboard, once it was needed.
    pub osk: Option<crate::osk::Osk>,
    /// The last tap on an app, by a finger or the pen.
    pub last_tap: Option<(Instant, Point<f64, Logical>)>,
    /// Night light as applied: the temperature, or None when off.
    pub night_applied: Option<u32>,
    /// Night light couldn't use the display's colour tables: tint instead.
    pub night_overlay: Option<u32>,
    /// What an administrator allows this account.
    pub restrictions: Option<ferrite_sys::accounts::Restrictions>,
    /// The staged update we already told the user about (and when we last looked).
    pub update_told: Option<String>,
    pub update_checked: Option<Instant>,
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
        let xwayland_shell_state = XWaylandShellState::new::<Self>(&dh);
        let config = ferrite_config::Config::load();
        let bindings = crate::keys::bindings(&config);
        let fractional_scale_state =
            smithay::wayland::fractional_scale::FractionalScaleManagerState::new::<Self>(&dh);
        let viewporter_state = smithay::wayland::viewporter::ViewporterState::new::<Self>(&dh);
        let pointer_gestures_state =
            smithay::wayland::pointer_gestures::PointerGesturesState::new::<Self>(&dh);
        let tablet_state = smithay::wayland::tablet_manager::TabletManagerState::new::<Self>(&dh);
        let cursor_shape_state =
            smithay::wayland::cursor_shape::CursorShapeManagerState::new::<Self>(&dh);
        let shortcuts_inhibit_state =
            smithay::wayland::keyboard_shortcuts_inhibit::KeyboardShortcutsInhibitState::new::<Self>(
                &dh,
            );
        let text_inputs = crate::text_input::TextInputs::new(&dh);
        let mut seat_state = SeatState::new();
        let mut seat: Seat<Self> = seat_state.new_wl_seat(&dh, "seat0");
        let xkb = XkbConfig {
            layout: &config.input.keyboard_layout,
            variant: &config.input.keyboard_variant,
            ..XkbConfig::default()
        };
        if seat.add_keyboard(xkb, 400, 30).is_err() {
            seat.add_keyboard(XkbConfig::default(), 400, 30)
                .expect("keyboard");
        }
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
            xwayland_shell_state,
            fractional_scale_state,
            viewporter_state,
            pointer_gestures_state,
            swipe: None,
            shortcuts_inhibit_state,
            seat,
            xwm: None,
            x11_overrides: Vec::new(),
            config_stamp: ferrite_config::Config::stamp(),
            last_config_check: Instant::now(),
            focus_before_lock: None,
            last_activity: Instant::now(),
            notify_bus: None,
            udev: None,
            needs_redraw: true,
            cursor_image: smithay::input::pointer::CursorImageStatus::default_named(),
            pointer_hidden: false,
            touches: Default::default(),
            pen: Default::default(),
            pen_clients: Default::default(),
            tablet_state,
            cursor_shape_state,
            shell: desktop.then(|| Shell::new(&config)),
            config,
            windows: Vec::new(),
            minimized: Vec::new(),
            grab: None,
            hover: None,
            shell_pressed: false,
            logo_alone: false,
            last_titlebar_click: None,
            shot: Default::default(),
            recording: None,
            internal_note_id: 0,
            note_actions: Default::default(),
            sys: None,
            tray: None,
            watch: Default::default(),
            bindings,
            sticky: Default::default(),
            sticky_apply: None,
            workspace: 0,
            ws_focus: Vec::new(),
            overview: None,
            overview_out: None,
            ghosts: Vec::new(),
            snap_preview: None,
            snap_since: None,
            text_inputs,
            osk: None,
            last_tap: None,
            night_applied: None,
            night_overlay: None,
            restrictions: None,
            update_told: None,
            update_checked: None,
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

    /// The primary output: where the panel is.
    pub fn output(&self) -> Option<Output> {
        let outputs: Vec<&Output> = self.space.outputs().collect();
        outputs
            .iter()
            .find(|o| self.config.display(&o.name()).primary)
            .or(outputs.first())
            .map(|o| (*o).clone())
    }

    pub fn output_geometry(&self) -> Option<Rectangle<i32, Logical>> {
        self.output().and_then(|o| self.space.output_geometry(&o))
    }

    /// The output at `pos` (or the primary one).
    pub fn output_at(&self, pos: Point<f64, Logical>) -> Option<Output> {
        self.space
            .outputs()
            .find(|o| {
                self.space
                    .output_geometry(o)
                    .is_some_and(|g| g.to_f64().contains(pos))
            })
            .cloned()
            .or_else(|| self.output())
    }

    /// All outputs together.
    pub fn outputs_bounds(&self) -> Option<Rectangle<i32, Logical>> {
        self.space
            .outputs()
            .filter_map(|o| self.space.output_geometry(o))
            .reduce(|a, b| a.merge(b))
    }

    /// Where windows go on the output at `pos`: the output minus the panel.
    pub fn work_area_at(&self, pos: Point<f64, Logical>) -> Option<Rectangle<i32, Logical>> {
        let output = self.output_at(pos)?;
        let mut geo = self.space.output_geometry(&output)?;
        if self.desktop() && Some(&output) == self.output().as_ref() {
            geo.size.h -= crate::shell::PANEL_HEIGHT;
        }
        // The on-screen keyboard takes its part while it's up.
        if self.desktop()
            && let Some(k) = self.osk_rect()
            && k.overlaps(geo)
        {
            geo.size.h = k.loc.y - geo.loc.y;
        }
        Some(geo)
    }

    pub fn locked(&self) -> bool {
        self.shell.as_ref().is_some_and(|s| s.lock.is_some())
    }

    /// The surface under `pos`: layer surfaces above windows, then windows
    /// (not their titlebars), then background layers.
    pub fn surface_under(
        &self,
        pos: Point<f64, Logical>,
    ) -> Option<(WlSurface, Point<f64, Logical>)> {
        use smithay::wayland::shell::wlr_layer::Layer;
        if self.locked() {
            return None;
        }
        let output = self.output_at(pos)?;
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
        self.space.elements().find(|w| focus.is_window(w)).cloned()
    }

    /// Give keyboard focus to `window` and raise it.
    pub fn focus_window(&mut self, window: Option<Window>) {
        let serial = smithay::utils::SERIAL_COUNTER.next_serial();
        let keyboard = self.seat.get_keyboard().unwrap();
        match &window {
            Some(w) => {
                self.space.raise_element(w, true);
                if let (Some(xwm), Some(x)) = (self.xwm.as_mut(), w.x11_surface()) {
                    let _ = xwm.raise_window(x);
                }
                keyboard.set_focus(self, Focus::of_window(w), serial);
                let ws = crate::wm::win_state(w).borrow().workspace;
                self.ws_focus.resize(9, None);
                if ws < 9 {
                    self.ws_focus[ws] = Some(w.clone());
                }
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

/// The middle of a rectangle.
pub fn center(r: Rectangle<i32, Logical>) -> Point<f64, Logical> {
    (
        r.loc.x as f64 + r.size.w as f64 / 2.0,
        r.loc.y as f64 + r.size.h as f64 / 2.0,
    )
        .into()
}

#[derive(Default)]
pub struct ClientState {
    pub compositor_state: CompositorClientState,
}

impl ClientData for ClientState {
    fn initialized(&self, _client_id: ClientId) {}
    fn disconnected(&self, _client_id: ClientId, _reason: DisconnectReason) {}
}

/// What has keyboard focus: a Wayland surface or an X11 window.
#[derive(Clone, Debug, PartialEq)]
pub enum Focus {
    Surface(WlSurface),
    X11(X11Surface),
}

impl Focus {
    pub fn of_window(w: &Window) -> Option<Focus> {
        if let Some(x) = w.x11_surface() {
            return Some(Focus::X11(x.clone()));
        }
        w.toplevel().map(|t| Focus::Surface(t.wl_surface().clone()))
    }

    pub fn is_window(&self, w: &Window) -> bool {
        match self {
            Focus::Surface(s) => w.toplevel().is_some_and(|t| t.wl_surface() == s),
            Focus::X11(x) => w.x11_surface() == Some(x),
        }
    }
}

impl IsAlive for Focus {
    fn alive(&self) -> bool {
        match self {
            Focus::Surface(s) => s.alive(),
            Focus::X11(x) => x.alive(),
        }
    }
}

impl WaylandFocus for Focus {
    fn wl_surface(&self) -> Option<Cow<'_, WlSurface>> {
        match self {
            Focus::Surface(s) => Some(Cow::Borrowed(s)),
            Focus::X11(x) => x.wl_surface().map(Cow::Owned),
        }
    }
}

impl KeyboardTarget<Ferrite> for Focus {
    fn enter(
        &self,
        seat: &Seat<Ferrite>,
        data: &mut Ferrite,
        keys: Vec<KeysymHandle<'_>>,
        serial: Serial,
    ) {
        match self {
            Focus::Surface(s) => KeyboardTarget::enter(s, seat, data, keys, serial),
            Focus::X11(x) => KeyboardTarget::enter(x, seat, data, keys, serial),
        }
    }
    fn leave(&self, seat: &Seat<Ferrite>, data: &mut Ferrite, serial: Serial) {
        match self {
            Focus::Surface(s) => KeyboardTarget::leave(s, seat, data, serial),
            Focus::X11(x) => KeyboardTarget::leave(x, seat, data, serial),
        }
    }
    fn key(
        &self,
        seat: &Seat<Ferrite>,
        data: &mut Ferrite,
        key: KeysymHandle<'_>,
        state: smithay::backend::input::KeyState,
        serial: Serial,
        time: u32,
    ) {
        match self {
            Focus::Surface(s) => KeyboardTarget::key(s, seat, data, key, state, serial, time),
            Focus::X11(x) => KeyboardTarget::key(x, seat, data, key, state, serial, time),
        }
    }
    fn modifiers(
        &self,
        seat: &Seat<Ferrite>,
        data: &mut Ferrite,
        modifiers: ModifiersState,
        serial: Serial,
    ) {
        match self {
            Focus::Surface(s) => KeyboardTarget::modifiers(s, seat, data, modifiers, serial),
            Focus::X11(x) => KeyboardTarget::modifiers(x, seat, data, modifiers, serial),
        }
    }
}
