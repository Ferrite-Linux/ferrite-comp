//! Window management for the desktop: server-side titlebars, hit testing,
//! move/resize, maximize, minimize, placement.

use std::cell::RefCell;

use smithay::{
    backend::renderer::element::memory::MemoryRenderBuffer,
    desktop::{Window, WindowSurfaceType},
    reexports::{
        wayland_protocols::xdg::{
            decoration::zv1::server::zxdg_toplevel_decoration_v1::Mode as DecorationMode,
            shell::server::xdg_toplevel,
        },
        wayland_server::protocol::wl_surface::WlSurface,
    },
    utils::{Logical, Point, Rectangle, Size},
    wayland::{compositor::with_states, shell::xdg::XdgToplevelSurfaceData},
};

use crate::state::Ferrite;

pub const TITLEBAR: i32 = 36;
/// Invisible resize border around decorated windows.
pub const BORDER: i32 = 6;
const MIN_SIZE: (i32, i32) = (240, 140);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Edges {
    pub left: bool,
    pub right: bool,
    pub top: bool,
    pub bottom: bool,
}

impl Edges {
    pub fn from_x11(e: smithay::xwayland::xwm::ResizeEdge) -> Self {
        use smithay::xwayland::xwm::ResizeEdge as R;
        Edges {
            left: matches!(e, R::Left | R::TopLeft | R::BottomLeft),
            right: matches!(e, R::Right | R::TopRight | R::BottomRight),
            top: matches!(e, R::Top | R::TopLeft | R::TopRight),
            bottom: matches!(e, R::Bottom | R::BottomLeft | R::BottomRight),
        }
    }

    fn from_xdg(e: xdg_toplevel::ResizeEdge) -> Self {
        use xdg_toplevel::ResizeEdge as R;
        Edges {
            left: matches!(e, R::Left | R::TopLeft | R::BottomLeft),
            right: matches!(e, R::Right | R::TopRight | R::BottomRight),
            top: matches!(e, R::Top | R::TopLeft | R::TopRight),
            bottom: matches!(e, R::Bottom | R::BottomLeft | R::BottomRight),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Part {
    Content,
    Titlebar,
    Close,
    Maximize,
    Minimize,
    Edge(Edges),
}

pub struct Hit {
    pub window: Window,
    pub part: Part,
    /// The client surface under the pointer (for `Part::Content`).
    pub surface: Option<(WlSurface, Point<f64, Logical>)>,
}

pub enum Grab {
    Move {
        window: Window,
        start_ptr: Point<f64, Logical>,
        start_loc: Point<i32, Logical>,
    },
    Resize {
        window: Window,
        edges: Edges,
        start_ptr: Point<f64, Logical>,
        start_geo: Rectangle<i32, Logical>,
    },
}

impl Grab {
    pub fn window(&self) -> &Window {
        match self {
            Grab::Move { window, .. } | Grab::Resize { window, .. } => window,
        }
    }
}

/// Per-window state the compositor keeps (in the window's user data).
#[derive(Default)]
pub struct WinState {
    /// Geometry before maximizing.
    pub restore: Option<Rectangle<i32, Logical>>,
    /// Where it was before minimizing.
    pub last_loc: Option<Point<i32, Logical>>,
    /// Rendered titlebar and what it shows.
    pub titlebar: Option<(TitlebarKey, MemoryRenderBuffer)>,
    pub workspace: usize,
    /// Filling half the screen.
    pub snapped: Option<crate::workspaces::Snap>,
    /// On its way to where it is (see anim.rs).
    pub anim: Option<crate::anim::WinAnim>,
    /// Not shown yet.
    pub fresh: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct TitlebarKey {
    pub title: String,
    pub app_id: String,
    pub width: i32,
    pub active: bool,
    pub maximized: bool,
    pub hover: Option<Part>,
}

pub fn win_state(w: &Window) -> &RefCell<WinState> {
    w.user_data()
        .insert_if_missing(|| RefCell::new(WinState::default()));
    w.user_data().get::<RefCell<WinState>>().unwrap()
}

pub fn title(w: &Window) -> String {
    if let Some(x) = w.x11_surface() {
        let t = x.title();
        return if t.is_empty() { x.class() } else { t };
    }
    let Some(t) = w.toplevel() else {
        return String::new();
    };
    with_states(t.wl_surface(), |states| {
        let data = states
            .data_map
            .get::<XdgToplevelSurfaceData>()?
            .lock()
            .ok()?;
        data.title.clone().or_else(|| data.app_id.clone())
    })
    .unwrap_or_else(|| "Window".into())
}

pub fn app_id(w: &Window) -> String {
    if let Some(x) = w.x11_surface() {
        return x.class();
    }
    let Some(t) = w.toplevel() else {
        return String::new();
    };
    with_states(t.wl_surface(), |states| {
        states
            .data_map
            .get::<XdgToplevelSurfaceData>()?
            .lock()
            .ok()?
            .app_id
            .clone()
    })
    .unwrap_or_default()
}

/// `loc` moved as little as possible for a window of `size` (under a
/// titlebar `tb` high) to be inside `work`; its titlebar always is.
fn on_screen(
    loc: Point<i32, Logical>,
    size: Size<i32, Logical>,
    tb: i32,
    work: Rectangle<i32, Logical>,
) -> Point<i32, Logical> {
    let (left, top) = (work.loc.x, work.loc.y + tb);
    (
        loc.x.min(left + work.size.w - size.w).max(left),
        loc.y.min(work.loc.y + work.size.h - size.h).max(top),
    )
        .into()
}

pub fn is_maximized(w: &Window) -> bool {
    if let Some(x) = w.x11_surface() {
        return x.is_maximized();
    }
    w.toplevel().is_some_and(|t| {
        t.with_pending_state(|s| s.states.contains(xdg_toplevel::State::Maximized))
    })
}

pub fn is_fullscreen(w: &Window) -> bool {
    if let Some(x) = w.x11_surface() {
        return x.is_fullscreen();
    }
    w.toplevel().is_some_and(|t| {
        t.with_pending_state(|s| s.states.contains(xdg_toplevel::State::Fullscreen))
    })
}

/// The three titlebar buttons (close, maximize, minimize) in titlebar coordinates.
pub fn button_rects(width: i32) -> [(Part, Rectangle<i32, Logical>); 3] {
    let (bw, bh, gap) = (30, 30, 0);
    let y = (TITLEBAR - bh) / 2;
    let x0 = width - 6 - bw;
    [
        (Part::Close, Rectangle::new((x0, y).into(), (bw, bh).into())),
        (
            Part::Maximize,
            Rectangle::new((x0 - bw - gap, y).into(), (bw, bh).into()),
        ),
        (
            Part::Minimize,
            Rectangle::new((x0 - 2 * (bw + gap), y).into(), (bw, bh).into()),
        ),
    ]
}

impl Ferrite {
    /// Draw a titlebar for this window?
    pub fn has_ssd(&self, w: &Window) -> bool {
        if !self.desktop() || is_fullscreen(w) {
            return false;
        }
        if let Some(x) = w.x11_surface() {
            return !x.is_override_redirect() && !x.is_decorated() && !x.is_popup();
        }
        w.toplevel().is_some_and(|t| {
            t.with_pending_state(|s| s.decoration_mode) == Some(DecorationMode::ServerSide)
        })
    }

    /// Put a window at `loc` (X11 windows are told where they are).
    pub fn map_window(&mut self, w: &Window, loc: Point<i32, Logical>, activate: bool) {
        self.space.map_element(w.clone(), loc, activate);
        if let Some(x) = w.x11_surface()
            && !x.is_override_redirect()
        {
            let _ = x.configure(Rectangle::new(loc, x.geometry().size));
        }
    }

    /// Ask a window for a new size.
    pub fn request_size(&mut self, w: &Window, size: Size<i32, Logical>) {
        self.window_asked(w, size);
        if let Some(x) = w.x11_surface() {
            let loc = self.space.element_location(w).unwrap_or_default();
            let _ = x.configure(Rectangle::new(loc, size));
        } else if let Some(t) = w.toplevel() {
            t.with_pending_state(|s| s.size = Some(size));
            if t.is_initial_configure_sent() {
                t.send_pending_configure();
            }
        }
    }

    /// What is at `pos`, top-most window first.
    pub fn hit(&self, pos: Point<f64, Logical>) -> Option<Hit> {
        for w in self.space.elements().rev() {
            let Some(geo) = self.space.element_geometry(w) else {
                continue;
            };
            let render_loc = geo.loc - w.geometry().loc;
            if let Some((s, p)) = w.surface_under(pos - render_loc.to_f64(), WindowSurfaceType::ALL)
            {
                return Some(Hit {
                    window: w.clone(),
                    part: Part::Content,
                    surface: Some((s, (p + render_loc).to_f64())),
                });
            }
            if !self.has_ssd(w) {
                continue;
            }
            let tb = Rectangle::<i32, Logical>::new(
                (geo.loc.x, geo.loc.y - TITLEBAR).into(),
                (geo.size.w, TITLEBAR).into(),
            );
            let p = pos.to_i32_floor();
            if tb.contains(p) {
                let local = p - tb.loc;
                let part = button_rects(geo.size.w)
                    .into_iter()
                    .find(|(_, r)| r.contains(local))
                    .map(|(part, _)| part)
                    .unwrap_or(Part::Titlebar);
                return Some(Hit {
                    window: w.clone(),
                    part,
                    surface: None,
                });
            }
            if is_maximized(w) {
                continue;
            }
            let outer = Rectangle::<i32, Logical>::new(
                (geo.loc.x - BORDER, geo.loc.y - TITLEBAR - BORDER).into(),
                (geo.size.w + 2 * BORDER, geo.size.h + TITLEBAR + 2 * BORDER).into(),
            );
            if outer.contains(p) {
                let corner = 16;
                let left = p.x < geo.loc.x;
                let right = p.x >= geo.loc.x + geo.size.w;
                let top = p.y < geo.loc.y - TITLEBAR;
                let bottom = p.y >= geo.loc.y + geo.size.h;
                let edges = Edges {
                    left: left || ((top || bottom) && p.x < geo.loc.x + corner),
                    right: right || ((top || bottom) && p.x >= geo.loc.x + geo.size.w - corner),
                    top: top || ((left || right) && p.y < geo.loc.y - TITLEBAR + corner),
                    bottom: bottom || ((left || right) && p.y >= geo.loc.y + geo.size.h - corner),
                };
                return Some(Hit {
                    window: w.clone(),
                    part: Part::Edge(edges),
                    surface: None,
                });
            }
        }
        None
    }

    pub fn start_move(&mut self, window: Window, ptr: Point<f64, Logical>) {
        let Some(loc) = self.space.element_location(&window) else {
            return;
        };
        self.osk_forget_window(&window);
        self.grab = Some(Grab::Move {
            window,
            start_ptr: ptr,
            start_loc: loc,
        });
    }

    pub fn start_resize(&mut self, window: Window, edges: Edges, ptr: Point<f64, Logical>) {
        let Some(geo) = self.space.element_geometry(&window) else {
            return;
        };
        if let Some(t) = window.toplevel() {
            t.with_pending_state(|s| s.states.set(xdg_toplevel::State::Resizing));
        }
        self.grab = Some(Grab::Resize {
            window,
            edges,
            start_ptr: ptr,
            start_geo: geo,
        });
    }

    pub fn start_resize_xdg(&mut self, window: Window, edge: xdg_toplevel::ResizeEdge) {
        let ptr = self.seat.get_pointer().unwrap().current_location();
        self.start_resize(window, Edges::from_xdg(edge), ptr);
    }

    /// Pointer moved during a grab.
    pub fn grab_motion(&mut self, pos: Point<f64, Logical>) {
        let Some(grab) = self.grab.as_mut() else {
            return;
        };
        match grab {
            Grab::Move {
                window,
                start_ptr,
                start_loc,
            } => {
                let window = window.clone();
                let delta = pos - *start_ptr;
                let snapped = win_state(&window).borrow().snapped.is_some();
                if snapped {
                    if delta.x.abs() + delta.y.abs() < 10.0 {
                        return;
                    }
                    let w = win_state(&window)
                        .borrow()
                        .restore
                        .map(|r| r.size.w)
                        .unwrap_or(800);
                    *start_loc = (pos.x as i32 - w / 2, pos.y as i32 + TITLEBAR / 2).into();
                    *start_ptr = pos;
                    let new_loc = *start_loc;
                    self.unsnap(&window, Some(new_loc));
                    return;
                }
                if is_maximized(&window) {
                    if delta.x.abs() + delta.y.abs() < 10.0 {
                        return;
                    }
                    // Dragging a maximized window: restore it under the pointer.
                    let restore = win_state(&window).borrow().restore;
                    let w = restore.map(|r| r.size.w).unwrap_or(800);
                    *start_loc = (pos.x as i32 - w / 2, pos.y as i32 + TITLEBAR / 2).into();
                    *start_ptr = pos;
                    let new_loc = *start_loc;
                    self.unmaximize(&window, Some(new_loc));
                    return;
                }
                let mut loc = *start_loc + delta.to_i32_round();
                if let Some(work) = self.work_area_at(pos) {
                    let top = work.loc.y + if self.has_ssd(&window) { TITLEBAR } else { 0 };
                    loc.y = loc.y.clamp(top, work.loc.y + work.size.h - 8);
                }
                self.map_window(&window, loc, true);
                let preview = self.edge_target(pos).map(|(_, r)| r);
                self.set_snap_preview(preview, &window);
            }
            Grab::Resize {
                window,
                edges,
                start_ptr,
                start_geo,
            } => {
                let delta = pos - *start_ptr;
                let (dx, dy) = (delta.x as i32, delta.y as i32);
                let mut w = start_geo.size.w;
                let mut h = start_geo.size.h;
                if edges.right {
                    w += dx;
                } else if edges.left {
                    w -= dx;
                }
                if edges.bottom {
                    h += dy;
                } else if edges.top {
                    h -= dy;
                }
                let size: Size<i32, Logical> = (w.max(MIN_SIZE.0), h.max(MIN_SIZE.1)).into();
                let window = window.clone();
                self.request_size(&window, size);
            }
        }
        self.needs_redraw = true;
    }

    pub fn end_grab(&mut self) {
        let pos = self.seat.get_pointer().unwrap().current_location();
        match self.grab.take() {
            Some(Grab::Resize { window, .. }) => {
                if let Some(t) = window.toplevel() {
                    t.with_pending_state(|s| s.states.unset(xdg_toplevel::State::Resizing));
                    t.send_pending_configure();
                }
            }
            Some(Grab::Move { window, .. }) if self.snap_preview.take().is_some() => {
                match self.edge_target(pos) {
                    Some((Some(side), _)) => self.snap(&window, side),
                    Some((None, _)) => self.maximize(&window),
                    None => {}
                }
            }
            Some(Grab::Move { .. }) => {}
            None => {}
        }
        self.needs_redraw = true;
    }

    /// Keep the top/left edge anchored while resizing from it.
    pub fn resize_commit(&mut self, window: &Window) {
        let Some(Grab::Resize {
            window: gw,
            edges,
            start_geo,
            ..
        }) = &self.grab
        else {
            return;
        };
        if gw != window || !(edges.left || edges.top) {
            return;
        }
        let size = window.geometry().size;
        let Some(mut loc) = self.space.element_location(window) else {
            return;
        };
        if edges.left {
            loc.x = start_geo.loc.x + start_geo.size.w - size.w;
        }
        if edges.top {
            loc.y = start_geo.loc.y + start_geo.size.h - size.h;
        }
        self.map_window(window, loc, false);
    }

    /// A window that made itself a good deal bigger (Media going from music
    /// to a video) moves back onto the screen if it now hangs over an edge.
    pub fn keep_grown_window_on_screen(&mut self, window: &Window, before: Size<i32, Logical>) {
        let size = window.geometry().size;
        let grew = size.w - before.w > 64 || size.h - before.h > 64;
        let ours = self.grab.as_ref().is_some_and(|g| g.window() == window)
            || window
                .toplevel()
                .is_none_or(|t| t.with_pending_state(|s| s.size) == Some(size));
        if before.w <= 0
            || !grew
            || ours
            || !self.desktop()
            || self.unplaced.contains(window)
            || is_maximized(window)
            || is_fullscreen(window)
            || win_state(window).borrow().snapped.is_some()
        {
            return;
        }
        let Some(loc) = self.space.element_location(window) else {
            return;
        };
        let Some(work) = self.work_area_at(loc.to_f64()) else {
            return;
        };
        let tb = if self.has_ssd(window) { TITLEBAR } else { 0 };
        let to = on_screen(loc, size, tb, work);
        if to != loc {
            self.map_window(window, to, false);
        }
    }

    pub fn toggle_maximize(&mut self, window: &Window) {
        if win_state(window).borrow().snapped.is_some() {
            self.unsnap(window, None);
            return;
        }
        if is_maximized(window) {
            self.unmaximize(window, None);
        } else {
            self.maximize(window);
        }
    }

    pub fn maximize(&mut self, window: &Window) {
        let Some(geo) = self.space.element_geometry(window) else {
            return;
        };
        let Some(work) = self.work_area_at(crate::state::center(geo)) else {
            return;
        };
        let tb = if self.has_ssd(window) { TITLEBAR } else { 0 };
        win_state(window).borrow_mut().restore = Some(geo);
        self.glide_window(window);
        self.window_asked(window, (work.size.w, work.size.h - tb).into());
        if let Some(x) = window.x11_surface() {
            let _ = x.set_maximized(true);
            let _ = x.configure(Rectangle::new(
                (work.loc.x, work.loc.y + tb).into(),
                (work.size.w, work.size.h - tb).into(),
            ));
        }
        if let Some(t) = window.toplevel() {
            t.with_pending_state(|s| {
                s.states.set(xdg_toplevel::State::Maximized);
                s.size = Some((work.size.w, work.size.h - tb).into());
            });
            if t.is_initial_configure_sent() {
                t.send_pending_configure();
            }
        }
        self.unplaced.retain(|w| w != window);
        self.space
            .map_element(window.clone(), (work.loc.x, work.loc.y + tb), true);
        self.needs_redraw = true;
    }

    pub fn unmaximize(&mut self, window: &Window, at: Option<Point<i32, Logical>>) {
        let restore = win_state(window).borrow_mut().restore.take();
        self.glide_window(window);
        if let Some(r) = restore {
            self.window_asked(window, r.size);
        }
        if let Some(x) = window.x11_surface() {
            let _ = x.set_maximized(false);
            if let Some(r) = restore {
                let loc = at.unwrap_or(r.loc);
                let _ = x.configure(Rectangle::new(loc, r.size));
            }
        }
        if let Some(t) = window.toplevel() {
            t.with_pending_state(|s| {
                s.states.unset(xdg_toplevel::State::Maximized);
                s.size = restore.map(|r| r.size);
            });
            if t.is_initial_configure_sent() {
                t.send_pending_configure();
            }
        }
        if let Some(loc) = at.or(restore.map(|r| r.loc)) {
            self.space.map_element(window.clone(), loc, true);
        }
        self.needs_redraw = true;
    }

    pub fn minimize(&mut self, window: &Window) {
        if self.minimized.contains(window) {
            return;
        }
        self.minimize_anim(window);
        win_state(window).borrow_mut().last_loc = self.space.element_location(window);
        self.space.unmap_elem(window);
        self.minimized.push(window.clone());
        let next = self.space.elements().last().cloned();
        self.focus_window(next);
    }

    /// Bring a window back (from minimized) and focus it.
    pub fn activate(&mut self, window: &Window) {
        let ws = win_state(window).borrow().workspace;
        if ws != self.workspace {
            self.ws_focus.resize(9, None);
            self.ws_focus[ws] = Some(window.clone());
            self.switch_workspace(ws);
        }
        if let Some(i) = self.minimized.iter().position(|w| w == window) {
            self.minimized.remove(i);
            let loc = win_state(window)
                .borrow()
                .last_loc
                .unwrap_or_else(|| (100, 100).into());
            self.map_window(window, loc, true);
            self.unminimize_anim(window);
        }
        self.focus_window(Some(window.clone()));
    }

    /// Panel task button: focus, or minimize if it's already focused.
    pub fn task_clicked(&mut self, window: &Window) {
        if self.focused_window().as_ref() == Some(window) && !self.minimized.contains(window) {
            self.minimize(window);
        } else {
            self.activate(window);
        }
    }

    pub fn close(&mut self, window: &Window) {
        if let Some(t) = window.toplevel() {
            t.send_close();
        }
        if let Some(x) = window.x11_surface() {
            let _ = x.close();
        }
    }

    /// Alt+Tab: bring the bottom-most window to the top.
    pub fn cycle_focus(&mut self) {
        let next = self
            .space
            .elements()
            .find(|w| self.windows.contains(w) && win_state(w).borrow().workspace == self.workspace)
            .cloned();
        if next.is_some() {
            self.focus_window(next);
        }
    }

    /// Where a new window goes: centered in the work area, cascading.
    pub fn place(&mut self, window: &Window) {
        self.find_place(window);
        if std::mem::take(&mut win_state(window).borrow_mut().fresh) {
            self.open_anim(window);
        }
    }

    fn find_place(&mut self, window: &Window) {
        let size = window.geometry().size;
        let pointer = self.seat.get_pointer().unwrap().current_location();
        let Some(work) = self.work_area_at(pointer) else {
            return;
        };
        let tb = if self.has_ssd(window) { TITLEBAR } else { 0 };
        if self.desktop() && (size.w > work.size.w || size.h + tb > work.size.h) {
            let loc = (work.loc.x, work.loc.y + tb).into();
            self.map_window(window, loc, true);
            self.maximize(window);
            return;
        }
        let n = (self.space.elements().count() as i32 - 1).max(0) % 6;
        let offset = if self.desktop() { n * 28 } else { 0 };
        let x = work.loc.x + (work.size.w - size.w).max(0) / 2 + offset;
        let y = work.loc.y + tb + (work.size.h - tb - size.h).max(0) / 2 + offset;
        self.map_window(window, (x, y).into(), true);
    }

    /// The screens were turned or resized: windows that fill them, or a part,
    /// still do, and the others are within reach.
    pub fn refit_windows(&mut self) {
        self.refit(false);
    }

    /// Only the windows that fill the screen or a part of it.
    pub fn refit_tiled(&mut self) {
        self.refit(true);
    }

    fn refit(&mut self, tiled_only: bool) {
        if !self.desktop() {
            return;
        }
        let focused = self.focused_window();
        // From the bottom up, as moving a window puts it on top.
        let mut windows: Vec<_> = self.space.elements().cloned().collect();
        windows.extend(self.windows.iter().cloned());
        let mut seen = Vec::new();
        for w in windows {
            if seen.contains(&w) {
                continue;
            }
            seen.push(w.clone());
            let shown = self.space.element_location(&w);
            let Some(loc) = shown.or(win_state(&w).borrow().last_loc) else {
                continue;
            };
            if self.unplaced.contains(&w) {
                continue;
            }
            let at = loc.to_f64() + Point::from((1.0, 1.0));
            let (Some(output), Some(work)) = (self.output_at(at), self.work_area_at(at)) else {
                continue;
            };
            let tb = if self.has_ssd(&w) { TITLEBAR } else { 0 };
            let size = w.geometry().size;
            let snapped = win_state(&w).borrow().snapped;
            let to = if is_fullscreen(&w) {
                self.space.output_geometry(&output)
            } else if is_maximized(&w) {
                Some(work)
            } else {
                snapped.map(|side| self.snap_rect(work, side))
            };
            if to.is_none() && tiled_only {
                // Stays where it is, and in its place in the pile.
                if shown.is_some() {
                    self.space.raise_element(&w, false);
                }
                continue;
            }
            if shown.is_some() {
                self.glide_window(&w);
            }
            let (to, size) = match to {
                Some(r) if is_fullscreen(&w) => (r.loc, Some(r.size)),
                Some(r) => (
                    (r.loc.x, r.loc.y + tb).into(),
                    Some((r.size.w, r.size.h - tb).into()),
                ),
                None if shown.is_some() && (size.w > work.size.w || size.h + tb > work.size.h) => {
                    self.maximize(&w);
                    continue;
                }
                None => (on_screen(loc, size, tb, work), None),
            };
            if shown.is_some() {
                self.space.map_element(w.clone(), to, false);
            } else {
                win_state(&w).borrow_mut().last_loc = Some(to);
            }
            if let Some(size) = size {
                self.request_size(&w, size);
            } else if let Some(x) = w.x11_surface()
                && to != loc
            {
                let _ = x.configure(Rectangle::new(to, x.geometry().size));
            }
        }
        if focused.is_some() {
            self.focus_window(focused);
        }
        self.needs_redraw = true;
    }

    /// Remove a closed window from our lists.
    pub fn forget(&mut self, window: &Window) {
        self.windows.retain(|w| w != window);
        self.minimized.retain(|w| w != window);
        self.unplaced.retain(|w| w != window);
        if self.grab.as_ref().is_some_and(|g| g.window() == window) {
            self.grab = None;
        }
        if self.hover.as_ref().is_some_and(|(w, _)| w == window) {
            self.hover = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grown_windows_come_back() {
        let work = Rectangle::new((0, 0).into(), (1280, 752).into());
        let at = |x: i32, y: i32, w: i32, h: i32| {
            let p = on_screen((x, y).into(), (w, h).into(), 36, work);
            (p.x, p.y)
        };
        assert_eq!(at(480, 144, 960, 600), (320, 144)); // over the right edge
        assert_eq!(at(100, 300, 960, 600), (100, 152)); // over the bottom
        assert_eq!(at(100, 100, 320, 500), (100, 100)); // fits
        assert_eq!(at(50, 80, 2000, 900), (0, 36)); // too big: titlebar stays
    }
}
