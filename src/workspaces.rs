//! Workspaces, edge snapping, the window overview, zoom, night light, the
//! window-open animation and account restrictions (parental controls).

use std::time::{Duration, Instant};

use smithay::{
    desktop::Window,
    input::keyboard::keysyms,
    reexports::wayland_protocols::xdg::shell::server::xdg_toplevel,
    utils::{Logical, Point, Rectangle},
};

use crate::state::Ferrite;
use crate::wm::{TITLEBAR, is_maximized, win_state};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Snap {
    Left,
    Right,
    TopLeft,
    TopRight,
    BottomLeft,
    BottomRight,
}

impl Snap {
    fn left(self) -> bool {
        matches!(self, Snap::Left | Snap::TopLeft | Snap::BottomLeft)
    }

    /// Super+Up (`up`) or Super+Down from here; None: not a tiling move
    /// (Super+Up on a top quarter maximizes instead).
    pub fn vertical(self, up: bool) -> Option<Snap> {
        Some(match (self, up) {
            (Snap::Left, true) => Snap::TopLeft,
            (Snap::Right, true) => Snap::TopRight,
            (Snap::Left, false) => Snap::BottomLeft,
            (Snap::Right, false) => Snap::BottomRight,
            (Snap::BottomLeft, true) | (Snap::TopLeft, false) => Snap::Left,
            (Snap::BottomRight, true) | (Snap::TopRight, false) => Snap::Right,
            _ => return None,
        })
    }
}

/// All windows of the workspace side by side, to pick one.
pub struct Overview {
    /// Each window and where it is drawn (titlebar included).
    pub slots: Vec<(Window, Rectangle<i32, Logical>)>,
    pub selected: usize,
    /// From the windows' own places (0) to their slots (1).
    pub shown: crate::anim::Glide,
}

const OVERVIEW: Duration = Duration::from_millis(280);

impl Ferrite {
    pub fn workspace_count(&self) -> usize {
        (self.config.windows.workspaces as usize).clamp(1, 9)
    }

    pub fn window_workspace(&self, w: &Window) -> usize {
        win_state(w).borrow().workspace
    }

    /// Windows of the current workspace, in taskbar order.
    pub fn task_windows(&self) -> Vec<Window> {
        self.windows
            .iter()
            .filter(|w| self.window_workspace(w) == self.workspace)
            .cloned()
            .collect()
    }

    pub fn workspace_info(&self) -> crate::shell::WsInfo {
        let count = self.workspace_count();
        crate::shell::WsInfo {
            current: self.workspace.min(count - 1),
            count,
            occupied: (0..count)
                .map(|i| self.windows.iter().any(|w| self.window_workspace(w) == i))
                .collect(),
        }
    }

    pub fn switch_workspace(&mut self, i: usize) {
        let i = i.min(self.workspace_count() - 1);
        if i == self.workspace {
            return;
        }
        self.close_overview();
        // The higher one is on the right.
        let side = if i > self.workspace { 1.0 } else { -1.0 };
        let shown: Vec<Window> = self.space.elements().cloned().collect();
        for w in &shown {
            if self.windows.contains(w) && self.window_workspace(w) == self.workspace {
                self.slide_out(w, -side);
            }
        }
        for w in self.windows.clone() {
            if self.minimized.contains(&w) {
                continue;
            }
            let ws = self.window_workspace(&w);
            if ws == self.workspace {
                win_state(&w).borrow_mut().last_loc = self.space.element_location(&w);
                win_state(&w).borrow_mut().anim = None;
                self.space.unmap_elem(&w);
            }
        }
        self.workspace = i;
        let mut top = None;
        for w in self.windows.clone() {
            if self.minimized.contains(&w) || self.window_workspace(&w) != i {
                continue;
            }
            let loc = win_state(&w)
                .borrow()
                .last_loc
                .unwrap_or_else(|| (100, 100).into());
            self.map_window(&w, loc, false);
            self.slide_in(&w, side);
            top = Some(w);
        }
        // The window that was focused here last comes up first.
        let last = self
            .ws_focus
            .get(i)
            .cloned()
            .flatten()
            .filter(|w| self.windows.contains(w));
        self.focus_window(last.or(top));
        if let Some(shell) = self.shell.as_mut() {
            shell.show_osd(crate::quick::Osd {
                glyph: ferrite_ui::Glyph::Grid,
                level: None,
                label: format!("Workspace {}", i + 1),
            });
        }
        self.needs_redraw = true;
    }

    pub fn move_to_workspace(&mut self, w: &Window, i: usize) {
        let i = i.min(self.workspace_count() - 1);
        if self.window_workspace(w) == i {
            return;
        }
        win_state(w).borrow_mut().workspace = i;
        if i != self.workspace && !self.minimized.contains(w) {
            win_state(w).borrow_mut().last_loc = self.space.element_location(w);
            self.space.unmap_elem(w);
            let next = self.space.elements().last().cloned();
            self.focus_window(next);
        }
        self.needs_redraw = true;
    }

    /// New windows open on the current workspace.
    pub fn adopt_window(&mut self, w: &Window) {
        let mut st = win_state(w).borrow_mut();
        st.workspace = self.workspace;
        st.fresh = true;
    }

    // ---------- snapping ----------

    pub fn snap_rect(&self, work: Rectangle<i32, Logical>, side: Snap) -> Rectangle<i32, Logical> {
        let half = work.size.w / 2;
        let mid = work.size.h / 2;
        let (x, w) = if side.left() {
            (work.loc.x, half)
        } else {
            (work.loc.x + half, work.size.w - half)
        };
        let (y, h) = match side {
            Snap::Left | Snap::Right => (work.loc.y, work.size.h),
            Snap::TopLeft | Snap::TopRight => (work.loc.y, mid),
            Snap::BottomLeft | Snap::BottomRight => (work.loc.y + mid, work.size.h - mid),
        };
        Rectangle::new((x, y).into(), (w, h).into())
    }

    /// Fill half or a quarter of the screen (Super+arrows, or dragging to
    /// an edge or corner).
    pub fn snap(&mut self, window: &Window, side: Snap) {
        let Some(geo) = self.space.element_geometry(window) else {
            return;
        };
        let Some(work) = self.work_area_at(crate::state::center(geo)) else {
            return;
        };
        let already = win_state(window).borrow().snapped;
        if already == Some(side) {
            self.unsnap(window, None);
            return;
        }
        if is_maximized(window) {
            self.unmaximize(window, None);
        }
        let r = self.snap_rect(work, side);
        let tb = if self.has_ssd(window) { TITLEBAR } else { 0 };
        {
            let mut st = win_state(window).borrow_mut();
            if st.snapped.is_none() {
                st.restore = Some(geo);
            }
            st.snapped = Some(side);
        }
        self.glide_window(window);
        let size = (r.size.w, r.size.h - tb).into();
        let loc: Point<i32, Logical> = (r.loc.x, r.loc.y + tb).into();
        if let Some(t) = window.toplevel() {
            use xdg_toplevel::State::{TiledBottom, TiledLeft, TiledRight, TiledTop};
            // "Tiled" on the sides that touch another tile or the screen edge.
            let top = !matches!(side, Snap::BottomLeft | Snap::BottomRight);
            let bottom = !matches!(side, Snap::TopLeft | Snap::TopRight);
            t.with_pending_state(|s| {
                for (st, on) in [
                    (TiledTop, top),
                    (TiledBottom, bottom),
                    (TiledLeft, side.left()),
                    (TiledRight, !side.left()),
                ] {
                    if on {
                        s.states.set(st);
                    } else {
                        s.states.unset(st);
                    }
                }
            });
        }
        self.request_size(window, size);
        self.unplaced.retain(|w| w != window);
        self.map_window(window, loc, true);
        self.needs_redraw = true;
    }

    /// Back to the size it had before snapping, at `at` (or where it was).
    pub fn unsnap(&mut self, window: &Window, at: Option<Point<i32, Logical>>) {
        let restore = {
            let mut st = win_state(window).borrow_mut();
            if st.snapped.take().is_none() {
                return;
            }
            st.restore.take()
        };
        if let Some(t) = window.toplevel() {
            t.with_pending_state(|s| {
                for st in [
                    xdg_toplevel::State::TiledTop,
                    xdg_toplevel::State::TiledBottom,
                    xdg_toplevel::State::TiledLeft,
                    xdg_toplevel::State::TiledRight,
                ] {
                    s.states.unset(st);
                }
            });
        }
        if let Some(r) = restore {
            self.glide_window(window);
            self.request_size(window, r.size);
            let loc = at.unwrap_or(r.loc);
            self.map_window(window, loc, true);
        }
    }

    /// While dragging a window: which edge (if any) it would snap to.
    pub fn edge_target(
        &self,
        pos: Point<f64, Logical>,
    ) -> Option<(Option<Snap>, Rectangle<i32, Logical>)> {
        if !self.config.windows.edge_snapping {
            return None;
        }
        let out = self.space.outputs().find_map(|o| {
            self.space
                .output_geometry(o)
                .filter(|g| g.to_f64().contains(pos))
        })?;
        let work = self.work_area_at(pos)?;
        let m = 4.0;
        // Corners: a quarter. Touching an edge near a corner counts.
        let c = 48.0;
        let (l, r) = (out.loc.x as f64, (out.loc.x + out.size.w) as f64);
        let (t, b) = (out.loc.y as f64, (out.loc.y + out.size.h) as f64);
        let at_left = pos.x <= l + m;
        let at_right = pos.x >= r - m;
        let at_top = pos.y <= t + m;
        // The bottom corners sit just above the panel.
        let low = pos.y >= b - crate::shell::PANEL_HEIGHT as f64 - c;
        let corner = if (at_top && pos.x <= l + c) || (at_left && pos.y <= t + c) {
            Some(Snap::TopLeft)
        } else if (at_top && pos.x >= r - c) || (at_right && pos.y <= t + c) {
            Some(Snap::TopRight)
        } else if at_left && low {
            Some(Snap::BottomLeft)
        } else if at_right && low {
            Some(Snap::BottomRight)
        } else {
            None
        };
        if let Some(q) = corner {
            return Some((Some(q), self.snap_rect(work, q)));
        }
        if pos.x <= out.loc.x as f64 + m {
            Some((Some(Snap::Left), self.snap_rect(work, Snap::Left)))
        } else if pos.x >= (out.loc.x + out.size.w) as f64 - m {
            Some((Some(Snap::Right), self.snap_rect(work, Snap::Right)))
        } else if pos.y <= out.loc.y as f64 + m {
            Some((None, work))
        } else {
            None
        }
    }

    // ---------- overview ----------

    pub fn toggle_overview(&mut self) {
        if self.overview.is_some() {
            self.close_overview();
        } else {
            self.open_overview();
        }
    }

    fn open_overview(&mut self) {
        if self.locked() || self.shell.is_none() {
            return;
        }
        if let Some(shell) = self.shell.as_mut() {
            shell.close_menu();
        }
        let wins: Vec<Window> = self.task_windows();
        let pointer = self.seat.get_pointer().unwrap().current_location();
        let Some(work) = self
            .work_area_at(pointer)
            .or_else(|| self.output_geometry())
        else {
            return;
        };
        let n = wins.len().max(1);
        let cols = (n as f64).sqrt().ceil() as usize;
        let rows = n.div_ceil(cols);
        let pad = 32;
        let cw = (work.size.w - pad) / cols as i32;
        let ch = (work.size.h - pad) / rows as i32;
        let mut slots = Vec::new();
        for (i, w) in wins.iter().enumerate() {
            let size = w.geometry().size;
            let tb = if self.has_ssd(w) { TITLEBAR } else { 0 };
            let (fw, fh) = (size.w.max(1) as f64, (size.h + tb).max(1) as f64);
            let f = ((cw - pad) as f64 / fw)
                .min((ch - pad) as f64 / fh)
                .min(1.0);
            let (sw, sh) = ((fw * f) as i32, (fh * f) as i32);
            let (c, r) = ((i % cols) as i32, (i / cols) as i32);
            // The last row is centred when it isn't full.
            let in_row = if r as usize == rows - 1 {
                n - (rows - 1) * cols
            } else {
                cols
            };
            let row_off = (cols - in_row) as i32 * cw / 2;
            let x = work.loc.x + pad / 2 + row_off + c * cw + (cw - sw) / 2;
            let y = work.loc.y + pad / 2 + r * ch + (ch - sh) / 2;
            slots.push((w.clone(), Rectangle::new((x, y).into(), (sw, sh).into())));
        }
        let selected = self
            .focused_window()
            .and_then(|f| slots.iter().position(|(w, _)| *w == f))
            .unwrap_or(0);
        // Opened again while closing: from where the windows are.
        let mut shown = match self.overview_out.take() {
            Some(o) => o.shown,
            None => crate::anim::Glide::at(0.0),
        };
        shown.set(1.0, self.motion(OVERVIEW));
        self.overview = Some(Overview {
            slots,
            selected,
            shown,
        });
        self.needs_redraw = true;
    }

    pub fn close_overview(&mut self) {
        if let Some(mut o) = self.overview.take() {
            let time = self.motion(OVERVIEW);
            if !time.is_zero() && !self.locked() {
                o.shown.set(0.0, time);
                self.overview_out = Some(o);
            }
            self.needs_redraw = true;
        }
    }

    pub fn overview_click(&mut self, pos: Point<f64, Logical>) {
        let hit = self.overview.as_ref().and_then(|o| {
            o.slots
                .iter()
                .find(|(_, r)| r.to_f64().contains(pos))
                .map(|(w, _)| w.clone())
        });
        self.close_overview();
        if let Some(w) = hit {
            self.activate(&w);
        }
    }

    pub fn overview_key(&mut self, sym: u32) {
        let Some(o) = self.overview.as_mut() else {
            return;
        };
        let n = o.slots.len();
        match sym {
            keysyms::KEY_Escape => self.close_overview(),
            keysyms::KEY_Return | keysyms::KEY_KP_Enter => {
                let w = o.slots.get(o.selected).map(|(w, _)| w.clone());
                self.close_overview();
                if let Some(w) = w {
                    self.activate(&w);
                }
            }
            keysyms::KEY_Right | keysyms::KEY_Tab | keysyms::KEY_Down if n > 0 => {
                o.selected = (o.selected + 1) % n
            }
            keysyms::KEY_Left | keysyms::KEY_ISO_Left_Tab | keysyms::KEY_Up if n > 0 => {
                o.selected = (o.selected + n - 1) % n
            }
            _ => {}
        }
        self.needs_redraw = true;
    }

    /// The overview slot under the pointer, for hover.
    pub fn overview_hover(&self) -> Option<usize> {
        let p = self.seat.get_pointer()?.current_location();
        self.overview
            .as_ref()?
            .slots
            .iter()
            .position(|(_, r)| r.to_f64().contains(p))
    }

    // ---------- zoom ----------

    pub fn change_zoom(&mut self, by: f64) {
        let mut cfg = self.config.clone();
        let z = (cfg.accessibility.zoom * by).clamp(1.0, 8.0);
        cfg.accessibility.zoom = if z < 1.05 { 1.0 } else { z };
        let _ = cfg.save();
        self.apply_config(cfg);
    }

    // ---------- night light ----------

    /// Is night light on right now (by the switch or the schedule)?
    pub fn night_light_active(&self) -> bool {
        use chrono::Timelike;
        let now = chrono::Local::now();
        self.config
            .night_light
            .active_at(now.hour() * 60 + now.minute())
    }

    /// Check the schedule now and then; apply a change.
    pub fn tick_night_light(&mut self) {
        let on = self.night_light_active();
        let t = self.config.night_light.temperature;
        let want = if on { Some(t) } else { None };
        if want != self.night_applied {
            self.night_applied = want;
            self.apply_night_light(want);
        }
    }

    // ---------- account restrictions ----------

    /// Load this account's restrictions (set by an administrator).
    pub fn load_restrictions(&mut self) {
        let user = std::env::var("USER").unwrap_or_default();
        self.restrictions = ferrite_sys::accounts::restrictions(&user);
        if let Some(shell) = self.shell.as_mut() {
            shell.allowed_apps = self
                .restrictions
                .as_ref()
                .map(|r| r.apps.clone())
                .unwrap_or_default();
        }
    }

    /// May this command be started on this account?
    pub fn app_allowed(&self, cmd: &str) -> bool {
        let Some(r) = self.restrictions.as_ref() else {
            return true;
        };
        if r.apps.is_empty() {
            return true;
        }
        // Opening a file, and the desktop's own Settings (to see the limits), are fine.
        let prog = cmd.split_whitespace().next().unwrap_or("");
        if matches!(prog, "xdg-open" | "ferrite-settings") {
            return true;
        }
        let Some(shell) = self.shell.as_ref() else {
            return true;
        };
        shell.app_commands(&r.apps).iter().any(|c| {
            let p = c.split_whitespace().next().unwrap_or("");
            c == cmd || (!p.is_empty() && p == prog)
        })
    }

    /// Warn once when the day's screen time is nearly used up.
    pub fn tick_restrictions(&mut self) {
        let Some(limit) = self
            .restrictions
            .as_ref()
            .map(|r| r.daily_minutes)
            .filter(|m| *m > 0)
        else {
            return;
        };
        if self
            .watch
            .last_usage_check
            .is_some_and(|t| t.elapsed() < Duration::from_secs(60))
        {
            return;
        }
        self.watch.last_usage_check = Some(Instant::now());
        let user = std::env::var("USER").unwrap_or_default();
        let used = ferrite_sys::accounts::minutes_used_today(&user);
        let left = limit.saturating_sub(used);
        if left <= 5 && !self.watch.warned_time {
            self.watch.warned_time = true;
            self.internal_note(
                "Screen time almost up",
                &format!("{left} min left today. Save your work: the session will end then."),
                "appointment-soon",
                Vec::new(),
                true,
            );
        }
    }
}

/// Night light colour multipliers (r, g, b) for a temperature in kelvin.
pub fn kelvin_rgb(k: u32) -> (f64, f64, f64) {
    let t = (k.clamp(1000, 6500) as f64) / 100.0;
    let g = (99.470_802_586_1 * t.ln() - 161.119_568_166_1) / 255.0;
    let b = if t >= 66.0 {
        1.0
    } else if t <= 19.0 {
        0.0
    } else {
        (138.517_731_223_1 * (t - 10.0).ln() - 305.044_792_730_7) / 255.0
    };
    (1.0, g.clamp(0.0, 1.0), b.clamp(0.0, 1.0))
}

#[cfg(test)]
mod tests {
    #[test]
    fn kelvin() {
        let (r, g, b) = super::kelvin_rgb(6500);
        assert!(r == 1.0 && g > 0.95 && b > 0.9);
        let (_, g, b) = super::kelvin_rgb(3000);
        assert!(g < 0.8 && b < 0.5);
    }
}
