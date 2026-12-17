//! Movement: how things get from one place to another on screen.

use std::time::{Duration, Instant};

use smithay::{
    backend::renderer::{element::texture::TextureBuffer, gles::GlesTexture},
    desktop::Window,
    utils::{Logical, Point, Rectangle, Size},
    wayland::seat::WaylandFocus,
};

use crate::state::Ferrite;
use crate::wm::{TITLEBAR, win_state};

/// A window opening.
const OPEN: Duration = Duration::from_millis(240);
const CLOSE: Duration = Duration::from_millis(180);
/// A window going to another place or size.
const MOVE: Duration = Duration::from_millis(260);
const MINIMIZE: Duration = Duration::from_millis(280);
const WORKSPACE: Duration = Duration::from_millis(320);
/// An app gets this much longer to draw itself at its new size.
const PATIENCE: Duration = Duration::from_millis(400);

/// Fast at first, then settling: for things that come in or move.
pub fn ease_out(p: f64) -> f64 {
    1.0 - (1.0 - p.clamp(0.0, 1.0)).powi(4)
}

/// Slow at first, then away: for things that leave.
pub fn ease_in(p: f64) -> f64 {
    p.clamp(0.0, 1.0).powi(2)
}

pub fn mix(a: f64, b: f64, p: f64) -> f64 {
    a + (b - a) * p
}

/// A value on its way to another. Changing the goal halfway goes on from
/// where it is.
#[derive(Clone, Copy, Debug)]
pub struct Glide {
    from: f64,
    to: f64,
    start: Option<Instant>,
    time: Duration,
}

impl Glide {
    pub fn at(v: f64) -> Self {
        Self {
            from: v,
            to: v,
            start: None,
            time: Duration::ZERO,
        }
    }

    pub fn goal(&self) -> f64 {
        self.to
    }

    pub fn value(&self) -> f64 {
        match self.start {
            Some(t) if !self.time.is_zero() => {
                let p = t.elapsed().as_secs_f64() / self.time.as_secs_f64();
                mix(self.from, self.to, ease_out(p))
            }
            _ => self.to,
        }
    }

    /// Head for `to`; `time` zero jumps there.
    pub fn set(&mut self, to: f64, time: Duration) {
        if to == self.to {
            return;
        }
        self.from = self.value();
        self.to = to;
        self.time = time;
        self.start = (!time.is_zero()).then(Instant::now);
    }

    /// Still moving? True once more after it arrived, so that's drawn too.
    pub fn tick(&mut self) -> bool {
        let Some(t) = self.start else {
            return false;
        };
        if t.elapsed() >= self.time {
            self.start = None;
        }
        true
    }
}

fn mix_rect(
    a: Rectangle<f64, Logical>,
    b: Rectangle<f64, Logical>,
    p: f64,
) -> Rectangle<f64, Logical> {
    Rectangle::new(
        (mix(a.loc.x, b.loc.x, p), mix(a.loc.y, b.loc.y, p)).into(),
        (mix(a.size.w, b.size.w, p), mix(a.size.h, b.size.h, p)).into(),
    )
}

/// `r` made smaller or larger about its middle.
fn scaled(r: Rectangle<f64, Logical>, by: f64) -> Rectangle<f64, Logical> {
    let (w, h) = (r.size.w * by, r.size.h * by);
    Rectangle::new(
        (
            r.loc.x + (r.size.w - w) / 2.0,
            r.loc.y + (r.size.h - h) / 2.0,
        )
            .into(),
        (w, h).into(),
    )
}

/// Where a window comes from.
#[derive(Clone, Copy, Debug)]
enum From {
    Rect(Rectangle<f64, Logical>),
    /// Its own place, smaller and a little lower.
    Small,
    /// Beside its place (another workspace).
    Beside(f64),
}

/// A window on its way to where it is.
#[derive(Clone, Copy, Debug)]
pub struct WinAnim {
    from: From,
    /// How opaque it starts.
    alpha: f64,
    /// The size (titlebar included) it was asked to take, and the one it had.
    asked: Option<(Size<i32, Logical>, Size<i32, Logical>)>,
    start: Instant,
    time: Duration,
}

impl WinAnim {
    /// Asked for a size the app hasn't drawn yet?
    fn waiting(&self, full: Rectangle<i32, Logical>) -> bool {
        self.asked
            .is_some_and(|(to, had)| to != had && full.size == had)
            && self.start.elapsed() < self.time + PATIENCE
    }

    fn over(&self, full: Rectangle<i32, Logical>) -> bool {
        self.start.elapsed() >= self.time && !self.waiting(full)
    }

    /// Only on the screen the window is on.
    pub fn stays_on_screen(&self) -> bool {
        matches!(self.from, From::Beside(_))
    }

    /// Where the window (really at `full`) is seen now, and how opaque.
    pub fn now(&self, full: Rectangle<i32, Logical>) -> (Rectangle<f64, Logical>, f32) {
        let mut goal = full;
        if self.waiting(full)
            && let Some((to, _)) = self.asked
        {
            goal.size = to;
        }
        let goal = goal.to_f64();
        let t = self.start.elapsed().as_secs_f64() / self.time.as_secs_f64().max(0.001);
        let p = ease_out(t);
        let from = match self.from {
            From::Rect(r) => r,
            From::Small => {
                let mut r = scaled(goal, 0.88);
                r.loc.y += 18.0;
                r
            }
            From::Beside(dx) => {
                let mut r = goal;
                r.loc.x += dx;
                r
            }
        };
        // Opaque well before it has arrived.
        let a = mix(self.alpha, 1.0, (t * 1.6).min(1.0));
        (mix_rect(from, goal, p), a as f32)
    }
}

/// The picture of a window that isn't there any more, on its way out.
pub struct Ghost {
    pub picture: TextureBuffer<GlesTexture>,
    /// Around the window in the picture (its shadow).
    pub margin: i32,
    size: Size<i32, Logical>,
    from: Rectangle<f64, Logical>,
    to: Rectangle<f64, Logical>,
    alpha: (f64, f64),
    /// The only screen it's on.
    pub on: Option<Rectangle<i32, Logical>>,
    start: Instant,
    time: Duration,
}

impl Ghost {
    fn over(&self) -> bool {
        self.start.elapsed() >= self.time
    }

    /// The picture's own size.
    pub fn full_size(&self) -> Size<i32, Logical> {
        (self.size.w + 2 * self.margin, self.size.h + 2 * self.margin).into()
    }

    /// Where to draw the picture, and how opaque.
    pub fn now(&self) -> (Rectangle<f64, Logical>, f32) {
        let t = self.start.elapsed().as_secs_f64() / self.time.as_secs_f64().max(0.001);
        let r = mix_rect(self.from, self.to, ease_out(t));
        let (fx, fy) = (
            r.size.w / self.size.w.max(1) as f64,
            r.size.h / self.size.h.max(1) as f64,
        );
        let m = self.margin as f64;
        let alpha = mix(self.alpha.0, self.alpha.1, ease_in(t));
        (
            Rectangle::new(
                (r.loc.x - m * fx, r.loc.y - m * fy).into(),
                (r.size.w + 2.0 * m * fx, r.size.h + 2.0 * m * fy).into(),
            ),
            alpha as f32,
        )
    }
}

impl Ferrite {
    /// How long something takes to move: no time at all with reduced motion.
    pub fn motion(&self, time: Duration) -> Duration {
        if self.config.windows.animations && !self.config.accessibility.reduce_motion {
            time
        } else {
            Duration::ZERO
        }
    }

    /// A window's place on the desktop, titlebar included.
    pub fn frame_of(&self, w: &Window) -> Option<Rectangle<i32, Logical>> {
        let mut r = self.space.element_geometry(w)?;
        if self.has_ssd(w) {
            r.loc.y -= TITLEBAR;
            r.size.h += TITLEBAR;
        }
        Some(r)
    }

    /// Where it's seen right now.
    fn seen_at(&self, w: &Window) -> Option<(Rectangle<f64, Logical>, f32)> {
        let full = self.frame_of(w)?;
        Some(match &win_state(w).borrow().anim {
            Some(a) => a.now(full),
            None => (full.to_f64(), 1.0),
        })
    }

    fn start_anim(&self, w: &Window, from: From, alpha: f64, time: Duration) {
        let time = self.motion(time);
        let mut st = win_state(w).borrow_mut();
        let asked = st.anim.take().and_then(|a| a.asked);
        if !time.is_zero() {
            st.anim = Some(WinAnim {
                from,
                alpha,
                asked,
                start: Instant::now(),
                time,
            });
        }
    }

    /// Call before moving or resizing a window: it will glide there.
    pub fn glide_window(&mut self, w: &Window) {
        if self.unplaced.contains(w) {
            return;
        }
        if let Some((r, alpha)) = self.seen_at(w) {
            self.start_anim(w, From::Rect(r), alpha as f64, MOVE);
            if let Some(a) = win_state(w).borrow_mut().anim.as_mut() {
                a.asked = None;
            }
        }
    }

    /// The window was just asked to take this size (without its titlebar).
    pub fn window_asked(&self, w: &Window, size: Size<i32, Logical>) {
        let Some(had) = self.frame_of(w).map(|r| r.size) else {
            return;
        };
        let tb = if self.has_ssd(w) { TITLEBAR } else { 0 };
        if let Some(a) = win_state(w).borrow_mut().anim.as_mut()
            && a.start.elapsed() < Duration::from_millis(8)
        {
            a.asked = Some(((size.w, size.h + tb).into(), had));
        }
    }

    /// A window is there for the first time.
    pub fn open_anim(&self, w: &Window) {
        self.start_anim(w, From::Small, 0.0, OPEN);
    }

    /// Where a minimized window goes to and comes from: its button on the
    /// panel, or the bottom of the screen.
    fn task_place(&self, w: &Window, full: Rectangle<i32, Logical>) -> Rectangle<f64, Logical> {
        let button = self
            .task_windows()
            .iter()
            .position(|t| t == w)
            .and_then(|i| self.shell.as_ref()?.task_rect(i));
        let at = button.unwrap_or_else(|| {
            let bottom = self
                .output_at(crate::state::center(full))
                .and_then(|o| self.space.output_geometry(&o))
                .map_or(full.loc.y + full.size.h, |g| g.loc.y + g.size.h);
            Rectangle::new(
                (
                    full.loc.x as f64 + full.size.w as f64 / 2.0 - 60.0,
                    bottom as f64,
                )
                    .into(),
                (120.0, 20.0).into(),
            )
        });
        // Keep the window's shape, as wide as the button.
        let h = at.size.w * full.size.h as f64 / full.size.w.max(1) as f64;
        Rectangle::new(at.loc, (at.size.w, h.min(90.0)).into())
    }

    pub fn unminimize_anim(&self, w: &Window) {
        if let Some(full) = self.frame_of(w) {
            self.start_anim(w, From::Rect(self.task_place(w, full)), 0.0, MINIMIZE);
        }
    }

    /// Leave a picture of the window behind that goes to `to` and fades.
    fn leave_ghost(
        &mut self,
        w: &Window,
        to: impl FnOnce(&Self, Rectangle<i32, Logical>) -> Rectangle<f64, Logical>,
        fade: bool,
        on: Option<Rectangle<i32, Logical>>,
        time: Duration,
    ) {
        let time = self.motion(time);
        if time.is_zero() || self.unplaced.contains(w) || self.locked() {
            return;
        }
        if !w
            .wl_surface()
            .is_some_and(|s| smithay::reexports::wayland_server::Resource::is_alive(s.as_ref()))
        {
            return;
        }
        let (Some(full), Some((from, alpha))) = (self.frame_of(w), self.seen_at(w)) else {
            return;
        };
        let to = to(self, full);
        let Some((picture, margin)) = self.picture_of(w, full) else {
            return;
        };
        self.ghosts.push(Ghost {
            picture,
            margin,
            size: full.size,
            from,
            to,
            alpha: (alpha as f64, if fade { 0.0 } else { alpha as f64 }),
            on,
            start: Instant::now(),
            time,
        });
        self.needs_redraw = true;
    }

    /// Call while the window is still there, right before it goes.
    pub fn close_anim(&mut self, w: &Window) {
        self.leave_ghost(w, |_, r| scaled(r.to_f64(), 0.9), true, None, CLOSE);
    }

    pub fn minimize_anim(&mut self, w: &Window) {
        let win = w.clone();
        self.leave_ghost(w, move |s, r| s.task_place(&win, r), true, None, MINIMIZE);
    }

    /// The window goes `dx` screens to the side with its workspace.
    pub fn slide_out(&mut self, w: &Window, dx: f64) {
        let on = self.screen_of(w);
        let by = dx * on.map_or(0, |o| o.size.w) as f64;
        self.leave_ghost(
            w,
            move |_, r| {
                let mut r = r.to_f64();
                r.loc.x += by;
                r
            },
            false,
            on,
            WORKSPACE,
        );
    }

    pub fn slide_in(&self, w: &Window, dx: f64) {
        let by = dx * self.screen_of(w).map_or(0, |o| o.size.w) as f64;
        self.start_anim(w, From::Beside(by), 1.0, WORKSPACE);
    }

    fn screen_of(&self, w: &Window) -> Option<Rectangle<i32, Logical>> {
        let at: Point<f64, Logical> = crate::state::center(self.frame_of(w)?);
        self.output_at(at)
            .and_then(|o| self.space.output_geometry(&o))
    }

    /// Called every loop iteration: keep drawing while windows move.
    pub fn tick_windows(&mut self) {
        let moving: Vec<Window> = self
            .space
            .elements()
            .filter(|w| win_state(w).borrow().anim.is_some())
            .cloned()
            .collect();
        for w in moving {
            self.needs_redraw = true;
            if let Some(full) = self.frame_of(&w) {
                let mut st = win_state(&w).borrow_mut();
                if st.anim.is_some_and(|a| a.over(full)) {
                    st.anim = None;
                }
            }
        }
        if !self.ghosts.is_empty() {
            self.ghosts.retain(|g| !g.over());
            self.needs_redraw = true;
        }
        if self.snap_since.is_some() {
            self.needs_redraw = true;
        }
        if let Some(o) = self.overview_out.as_mut() {
            o.shown.tick();
            if o.shown.value() == 0.0 {
                self.overview_out = None;
            }
            self.needs_redraw = true;
        }
        if let Some(o) = self.overview.as_mut()
            && o.shown.tick()
        {
            self.needs_redraw = true;
        }
    }

    /// The rectangle that shows where a dragged window would go, growing
    /// out of the window.
    pub fn snap_shown(&self) -> Option<(Rectangle<i32, Logical>, f32)> {
        let to = self.snap_preview?;
        let Some((from, since)) = self.snap_since else {
            return Some((to, 1.0));
        };
        let p = since.elapsed().as_secs_f64() / SNAP.as_secs_f64();
        let r = mix_rect(from, to.to_f64(), ease_out(p));
        Some((r.to_i32_round(), p.min(1.0) as f32))
    }

    pub fn set_snap_preview(&mut self, to: Option<Rectangle<i32, Logical>>, w: &Window) {
        if to == self.snap_preview {
            if self.snap_since.is_some_and(|(_, t)| t.elapsed() > SNAP) {
                self.snap_since = None;
            }
            return;
        }
        let from = self
            .snap_shown()
            .map(|(r, _)| r.to_f64())
            .or_else(|| self.frame_of(w).map(|r| r.to_f64()));
        self.snap_preview = to;
        self.snap_since = from
            .filter(|_| to.is_some() && !self.motion(SNAP).is_zero())
            .map(|r| (r, Instant::now()));
        self.needs_redraw = true;
    }
}

const SNAP: Duration = Duration::from_millis(200);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn easing_starts_and_ends_in_place() {
        for f in [ease_in, ease_out] {
            assert_eq!(f(0.0), 0.0);
            assert_eq!(f(1.0), 1.0);
            assert_eq!(f(7.0), 1.0);
        }
        assert!(ease_out(0.5) > 0.5 && ease_in(0.5) < 0.5);
    }

    fn rect(x: i32, y: i32, w: i32, h: i32) -> Rectangle<i32, Logical> {
        Rectangle::new((x, y).into(), (w, h).into())
    }

    #[test]
    fn a_window_waits_for_its_app_to_resize() {
        let small = rect(100, 100, 400, 300);
        let a = WinAnim {
            from: From::Rect(small.to_f64()),
            alpha: 1.0,
            asked: Some(((1000, 700).into(), small.size)),
            start: Instant::now() - Duration::from_millis(300),
            time: Duration::from_millis(250),
        };
        // Moved already, but the app still draws the old size.
        let moved = rect(0, 0, 400, 300);
        assert!(!a.over(moved));
        assert_eq!(a.now(moved).0, rect(0, 0, 1000, 700).to_f64());
        // It has drawn (about) what it was asked for.
        assert!(a.over(rect(0, 0, 998, 700)));
        assert_eq!(a.now(rect(0, 0, 998, 700)).0, rect(0, 0, 998, 700).to_f64());
    }

    #[test]
    fn a_glide_without_time_jumps() {
        let mut g = Glide::at(0.0);
        g.set(1.0, Duration::ZERO);
        assert_eq!(g.value(), 1.0);
        assert!(!g.tick());
        g.set(0.0, Duration::from_secs(60));
        assert!(g.value() > 0.9 && g.tick() && g.goal() == 0.0);
    }
}
