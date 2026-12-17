//! The desktop shell, drawn by the compositor itself with ferrite-ui:
//! wallpaper, bottom panel (launcher button, task list, clock, power),
//! the app launcher, the power menu, window titlebars, notification toasts
//! and the lock screen.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::mpsc::{Receiver, TryRecvError};
use std::time::{Duration, Instant};

use smithay::{
    backend::{allocator::Fourcc, renderer::element::memory::MemoryRenderBuffer},
    utils::{Logical, Point, Rectangle, Size, Transform},
};

use ferrite_ui::theme::text;
use ferrite_ui::{
    ButtonKind, Color, FontWeight, Glyph, Image, Input, Key, Rect, TextEngine, Theme, Ui, UiMemory,
    canvas, elevation, paint, radius, size, space,
};

use crate::anim::Glide;
use crate::apps::{self, AppEntry};
use crate::notify::{Closed, Note};
use crate::wm::{self, Part, TITLEBAR, TitlebarKey};

pub const PANEL_HEIGHT: i32 = 48;
const LAUNCHER_SIZE: (i32, i32) = (440, 640);
const POWER_SIZE: (i32, i32) = power_size();
const TOAST_WIDTH: i32 = 372;
/// Gap between popups and the screen edge or the panel.
const MARGIN: i32 = 10;
/// Most toasts on screen at once; older ones are dismissed.
const MAX_TOASTS: usize = 4;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Menu {
    Launcher,
    Power,
    Quick,
    Calendar,
    Tray,
}

/// What the user asked the shell to do; carried out by the compositor.
#[derive(Debug)]
pub enum Action {
    Launch(String),
    /// Panel task button for window #n of `Ferrite::windows`.
    Task(usize),
    Lock,
    LogOut,
    Restart,
    PowerOff,
    /// The lock screen accepted the password.
    Unlocked,
    NoteGone(u32, Closed),
    NoteInvoked(u32, String),
    Suspend,
    /// A change from quick settings.
    Sys(crate::sysstate::SysCmd),
    Workspace(usize),
    SetDnd(bool),
    SetNightLight(bool),
    /// A tray icon was clicked (true: right-click).
    TrayClick(String, bool),
    TrayMenuClicked(String, i32),
    /// Right-click on a tray icon without a menu.
    TraySecondary(String),
    Overview,
    /// Show or hide the on-screen keyboard.
    Keyboard,
    /// Pin an app to (or unpin it from) the launcher's favourites.
    TogglePin(String),
}

/// Workspaces as the panel shows them.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct WsInfo {
    pub current: usize,
    pub count: usize,
    /// Which have windows.
    pub occupied: Vec<bool>,
}

/// One task button's worth of window info.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Task {
    pub title: String,
    pub app_id: String,
    pub active: bool,
    pub minimized: bool,
}

/// A piece of the shell with its own pixels and input.
pub struct Region {
    pub rect: Rectangle<i32, Logical>,
    scale: i32,
    pixels: Vec<u8>,
    pub buffer: MemoryRenderBuffer,
    mem: UiMemory,
    pub input: Input,
    press: Option<(f32, f32)>,
    touch: ferrite_ui::Touch,
    pub wheel: ferrite_ui::Wheel,
    pub dirty: bool,
    last_draw: Instant,
}

thread_local! {
    /// Pixels per logical pixel for the shell's own drawing: the primary
    /// display's scale, rounded up (the GPU scales down from there).
    static SCALE: std::cell::Cell<i32> = const { std::cell::Cell::new(1) };
    /// Nothing in the shell moves (reduced motion).
    static STILL: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

pub fn shell_scale() -> i32 {
    SCALE.with(|c| c.get())
}

pub fn set_shell_scale(s: i32) {
    SCALE.with(|c| c.set(s.max(1)));
}

impl Region {
    pub(crate) fn new(rect: Rectangle<i32, Logical>) -> Self {
        let k = shell_scale();
        let (w, h) = (rect.size.w.max(1) * k, rect.size.h.max(1) * k);
        let pixels = vec![0u8; (w * h * 4) as usize];
        let buffer = buffer_from(&pixels, w, h, k);
        Self {
            scale: k,
            rect,
            pixels,
            buffer,
            mem: UiMemory::default(),
            input: Input::default(),
            press: None,
            touch: Default::default(),
            wheel: Default::default(),
            dirty: true,
            last_draw: Instant::now(),
        }
    }

    pub fn contains(&self, p: Point<f64, Logical>) -> bool {
        self.rect.to_f64().contains(p)
    }

    pub fn pixels(&self) -> &[u8] {
        &self.pixels
    }

    pub fn local(&self, p: Point<f64, Logical>) -> (f32, f32) {
        (
            (p.x - self.rect.loc.x as f64) as f32,
            (p.y - self.rect.loc.y as f64) as f32,
        )
    }

    pub fn pointer(&mut self, p: Option<Point<f64, Logical>>) {
        let local = p.filter(|p| self.contains(*p)).map(|p| self.local(p));
        if local != self.input.pointer {
            self.input.pointer = local;
            self.dirty = true;
        }
    }

    pub fn button(&mut self, pressed: bool) {
        if pressed {
            self.input.pressed = true;
            self.input.down = true;
            self.press = self.input.pointer;
        } else {
            self.input.released = true;
            self.input.down = false;
        }
        self.dirty = true;
    }

    /// Draw with `f` (twice if there was input, so the result of a click
    /// shows right away), then upload.
    pub fn draw(
        &mut self,
        text: &mut TextEngine,
        theme: &Theme,
        clear: Color,
        mut f: impl FnMut(&mut Ui, &mut Clicks),
    ) {
        if self.input.pressed && self.press.is_none() {
            // By a finger.
            self.press = self.input.pointer;
        }
        let k = self.scale;
        let (w, h) = (
            self.rect.size.w.max(1) as u32 * k as u32,
            self.rect.size.h.max(1) as u32 * k as u32,
        );
        ferrite_ui::canvas::set_scale(k as f32);
        self.mem.motion.still = STILL.with(|s| s.get());
        if self.wheel.busy() {
            self.input.scroll += self.wheel.step();
        }
        let passes = if self.input.has_events() { 2 } else { 1 };
        for _ in 0..passes {
            let mut clicks = Clicks {
                press: self.press,
                pointer: self.input.pointer,
                released: self.input.released,
            };
            paint(
                &mut self.pixels,
                w,
                h,
                text,
                &self.input,
                &mut self.mem,
                theme,
                clear,
                |ui| f(ui, &mut clicks),
            );
            if self.input.released {
                self.press = None;
            }
            self.input.end_frame();
        }
        ferrite_ui::canvas::set_scale(1.0);
        let pixels = &self.pixels;
        let _ = self.buffer.render().draw(|mem| {
            mem.copy_from_slice(pixels);
            Ok::<_, ()>(vec![Rectangle::from_size((w as i32, h as i32).into())])
        });
        self.dirty = self.touch.frame_done(&mut self.input) || self.wheel.busy();
        self.last_draw = Instant::now();
    }

    /// Something in it animates (caret, spinner) and is due for a frame.
    fn wants_frame(&self) -> bool {
        self.mem.motion.moving
            || self.mem.animating && self.last_draw.elapsed() >= Duration::from_millis(100)
    }
}

/// Click detection for custom-drawn controls: press and release inside.
pub struct Clicks {
    press: Option<(f32, f32)>,
    pointer: Option<(f32, f32)>,
    released: bool,
}

impl Clicks {
    pub(crate) fn hovered(&self, r: Rect) -> bool {
        self.pointer.is_some_and(|p| r.contains(p))
    }
    pub(crate) fn clicked(&self, r: Rect) -> bool {
        self.released && self.hovered(r) && self.press.is_some_and(|p| r.contains(p))
    }
    /// The button went down inside `r` (and may still be down).
    pub(crate) fn pressed_in(&self, r: Rect) -> bool {
        self.press.is_some_and(|p| r.contains(p))
    }
    pub(crate) fn pointer(&self) -> Option<(f32, f32)> {
        self.pointer
    }
}

/// An all-transparent buffer, filled in later.
pub fn blank_buffer(w: i32, h: i32) -> MemoryRenderBuffer {
    buffer_from(
        &vec![0u8; (w.max(1) * h.max(1) * 4) as usize],
        w.max(1),
        h.max(1),
        1,
    )
}

fn buffer_from(pixels: &[u8], w: i32, h: i32, scale: i32) -> MemoryRenderBuffer {
    // tiny-skia's RGBA bytes are DRM's ABGR8888 (little-endian).
    MemoryRenderBuffer::from_slice(
        pixels,
        Fourcc::Abgr8888,
        (w, h),
        scale,
        Transform::Normal,
        None,
    )
}

pub struct Shell {
    text: TextEngine,
    theme: Theme,
    /// The lock screen's backdrop is always dark, so its text is light in the
    /// light style too.
    pub lock_theme: Theme,
    pub panel: Region,
    /// How much of the panel shows: it goes down for a full-screen app.
    panel_slide: Glide,
    /// Where the task buttons are, on the panel.
    task_rects: Vec<Rect>,
    /// There's a touchscreen or a pen: the panel has a keyboard button.
    touch_there: bool,
    /// The on-screen keyboard, while it's up.
    keyboard: Option<Rectangle<i32, Logical>>,
    /// Parts that just closed, on their way out.
    leaving: Vec<Leaving>,
    osd_since: Option<Instant>,
    /// The wallpaper before this one, fading out.
    old_wallpapers: Option<(Vec<Wallpaper>, Instant)>,
    pub menu: Option<(Menu, Region)>,
    /// When the open menu appeared, while its animation runs.
    menu_opened: Option<Instant>,
    /// Just opened and not drawn yet: it starts to move once it is.
    menu_new: bool,
    /// Menus and notifications slide in (off with reduce motion).
    animate: bool,
    /// One per output.
    pub wallpapers: Vec<Wallpaper>,
    wallpaper_name: String,
    daylight: bool,
    layout: ferrite_config::PanelLayout,
    /// The primary output (panel, menus, toasts, lock screen).
    primary: Rectangle<i32, Logical>,
    apps: Vec<AppEntry>,
    query: String,
    selected: usize,
    tasks: Vec<Task>,
    clock_format: String,
    clock: String,
    icons: Icons,
    pub toasts: Vec<Toast>,
    pub lock: Option<LockScreen>,
    /// Things that happened outside of drawing (expired toasts, unlock).
    events: Vec<Action>,
    /// Shadows under windows (focused, unfocused), menus and toasts.
    pub shadows: Shadows,
    pub status: crate::sysstate::SysStatus,
    /// Notifications seen (or held back by do-not-disturb), newest first.
    pub history: Vec<crate::quick::Past>,
    sounds: bool,
    last_chime: Option<Instant>,
    dnd: bool,
    night: bool,
    pub osd: Option<(crate::quick::Osd, Region, Instant)>,
    ws: WsInfo,
    tray: Vec<crate::tray::TrayItem>,
    tray_menu: Option<(String, Vec<crate::tray::MenuEntry>)>,
    month_offset: i32,
    /// Right edges (panel x) of the buttons popups open from.
    anchors: HashMap<Menu, f32>,
    pub favorites: Vec<String>,
    recent: Vec<(String, String)>,
    /// Apps a restricted account may open (empty: all).
    pub allowed_apps: Vec<String>,
}

/// A screen and the picture on it.
pub type Wallpaper = (Rectangle<i32, Logical>, MemoryRenderBuffer);

#[derive(Clone, Copy, Debug, PartialEq)]
enum Piece {
    Menu,
    Toast,
    Osd,
    Lock,
}

struct Leaving {
    what: Piece,
    region: Region,
    since: Instant,
}

/// Something of the shell's as it's seen right now.
pub struct Pose<'a> {
    pub buffer: &'a MemoryRenderBuffer,
    /// The size it was drawn for.
    pub size: Size<i32, Logical>,
    pub rect: Rectangle<f64, Logical>,
    pub alpha: f32,
    pub shadow: Option<&'a ShadowTex>,
}

pub struct Shadows {
    pub window: ShadowTex,
    pub window_inactive: ShadowTex,
    pub menu: ShadowTex,
    pub toast: ShadowTex,
}

impl Shadows {
    fn new() -> Self {
        Self {
            window: ShadowTex::new(WINDOW_RADIUS, elevation::HIGH, false),
            window_inactive: ShadowTex::new(WINDOW_RADIUS, elevation::MID, false),
            menu: ShadowTex::new(radius::XL, elevation::HIGH, true),
            toast: ShadowTex::new(radius::L, elevation::MID, true),
        }
    }
}

pub struct Toast {
    pub note: Note,
    pub region: Region,
    until: Option<Instant>,
    /// When it appeared, while it slides in.
    shown: Option<Instant>,
    /// Its height on the screen, as the ones above come and go.
    y: Glide,
}

pub struct LockScreen {
    pub region: Region,
    backdrop: Option<Image>,
    password: String,
    error: Option<String>,
    checking: Option<Receiver<bool>>,
    user: String,
    name: String,
}

/// Loaded icons by (name, pixel size); None = looked for, not found.
type Icons = HashMap<(String, u32), Option<Arc<Image>>>;

fn icon(cache: &mut Icons, name: &str, size: u32) -> Option<Arc<Image>> {
    cache
        .entry((name.to_string(), size))
        .or_insert_with(|| ferrite_ui::icons::load(name, size).map(Arc::new))
        .clone()
}

/// Draw `img`, or a lettered tile for `name` when there is no icon.
fn draw_icon(ui: &mut Ui, img: Option<&Arc<Image>>, name: &str, r: Rect) {
    match img {
        Some(img) => ui.image(img, r),
        None => ui.letter_tile(name, r),
    }
}

const MENU_ANIMATION: Duration = Duration::from_millis(240);
const TOAST_ANIMATION: Duration = Duration::from_millis(340);
const LEAVE_ANIMATION: Duration = Duration::from_millis(170);
const UNLOCK_ANIMATION: Duration = Duration::from_millis(380);
const PANEL_ANIMATION: Duration = Duration::from_millis(320);
const WALLPAPER_ANIMATION: Duration = Duration::from_millis(600);

/// Eased progress (0..1) of an animation that started at `start`.
fn ease(start: Instant, length: Duration) -> Option<f32> {
    let p = start.elapsed().as_secs_f32() / length.as_secs_f32();
    (p < 1.0).then(|| crate::anim::ease_out(p as f64) as f32)
}

fn leave_time(what: Piece) -> Duration {
    if what == Piece::Lock {
        UNLOCK_ANIMATION
    } else {
        LEAVE_ANIMATION
    }
}

/// `r` at `by` of its size, its bottom edge `down` below its place.
fn posed(r: Rectangle<i32, Logical>, by: f64, down: f64) -> Rectangle<f64, Logical> {
    let (w, h) = (r.size.w as f64 * by, r.size.h as f64 * by);
    Rectangle::new(
        (
            r.loc.x as f64 + (r.size.w as f64 - w) / 2.0,
            r.loc.y as f64 + r.size.h as f64 - h + down,
        )
            .into(),
        (w, h).into(),
    )
}

impl Shell {
    pub fn new(cfg: &ferrite_config::Config) -> Self {
        let mut shell = Self {
            text: TextEngine::new(),
            theme: Theme::default(),
            lock_theme: Theme::default(),
            panel: Region::new(Rectangle::default()),
            panel_slide: Glide::at(0.0),
            task_rects: Vec::new(),
            touch_there: false,
            keyboard: None,
            leaving: Vec::new(),
            osd_since: None,
            old_wallpapers: None,
            menu: None,
            menu_opened: None,
            menu_new: false,
            animate: true,
            wallpapers: Vec::new(),
            wallpaper_name: String::new(),
            daylight: false,
            layout: Default::default(),
            primary: Rectangle::default(),
            apps: apps::load(),
            query: String::new(),
            selected: 0,
            tasks: Vec::new(),
            clock_format: String::new(),
            clock: String::new(),
            icons: HashMap::new(),
            toasts: Vec::new(),
            lock: None,
            events: Vec::new(),
            shadows: Shadows::new(),
            status: Default::default(),
            history: Vec::new(),
            sounds: false,
            last_chime: None,
            dnd: false,
            night: false,
            osd: None,
            ws: WsInfo::default(),
            tray: Vec::new(),
            tray_menu: None,
            month_offset: 0,
            anchors: HashMap::new(),
            favorites: Vec::new(),
            recent: Vec::new(),
            allowed_apps: Vec::new(),
        };
        shell.set_config(cfg);
        shell
    }

    /// Apply desktop settings (accent, wallpaper, clock).
    pub fn set_config(&mut self, cfg: &ferrite_config::Config) {
        self.theme = crate::desktop::theme_for(cfg);
        let a = &cfg.accessibility;
        self.lock_theme = Theme::for_settings(cfg.accent(), false, a.high_contrast, a.large_text);
        self.animate = cfg.windows.animations && !cfg.accessibility.reduce_motion;
        STILL.with(|s| s.set(!self.animate));
        self.sounds = cfg.notifications.sounds;
        self.dnd = cfg.notifications.do_not_disturb;
        self.night = cfg.night_light.enabled;
        self.favorites = cfg.launcher.favorites.clone();
        let a = &cfg.appearance;
        self.clock_format = match (a.clock_24h, a.clock_seconds) {
            (true, false) => "%H:%M",
            (true, true) => "%H:%M:%S",
            (false, false) => "%-I:%M %p",
            (false, true) => "%-I:%M:%S %p",
        }
        .into();
        self.layout = a.panel_layout;
        self.daylight = a.dynamic_wallpaper;
        let name = if self.daylight {
            ferrite_config::daylight_wallpaper(chrono::Timelike::hour(&chrono::Local::now()))
        } else {
            &a.wallpaper
        };
        self.set_wallpaper(name);
        self.panel.dirty = true;
        if let Some((_, r)) = self.menu.as_mut() {
            r.dirty = true;
        }
        for t in &mut self.toasts {
            t.region.dirty = true;
        }
        if let Some(l) = self.lock.as_mut() {
            l.region.dirty = true;
        }
    }

    /// Lay the shell out: panel, menus, toasts and lock screen on `primary`,
    /// a wallpaper on every output.
    pub fn set_outputs(
        &mut self,
        primary: Rectangle<i32, Logical>,
        all: &[Rectangle<i32, Logical>],
        scale: i32,
    ) {
        let rescaled = scale != shell_scale();
        if rescaled {
            set_shell_scale(scale);
            self.wallpapers.clear();
        }
        self.primary = primary;
        let rect = Rectangle::new(
            (primary.loc.x, primary.loc.y + primary.size.h - PANEL_HEIGHT).into(),
            (primary.size.w, PANEL_HEIGHT).into(),
        );
        if self.panel.rect != rect || rescaled {
            self.panel = Region::new(rect);
            self.menu = None;
        }
        let current: Vec<_> = self.wallpapers.iter().map(|(r, _)| *r).collect();
        if current != all {
            let mut old = std::mem::take(&mut self.wallpapers);
            for r in all {
                let reuse = old
                    .iter()
                    .position(|(o, _)| o.size == r.size)
                    .map(|i| old.remove(i).1);
                let buf =
                    reuse.unwrap_or_else(|| wallpaper(r.size.w, r.size.h, &self.wallpaper_name));
                self.wallpapers.push((*r, buf));
            }
        }
        if let Some(l) = self.lock.as_mut()
            && l.region.rect != primary
        {
            let focus = l.region.mem.focus;
            l.region = Region::new(primary);
            l.region.mem.focus = focus;
            l.backdrop = Some(lock_backdrop(
                primary.size.w,
                primary.size.h,
                &self.wallpaper_name,
            ));
        }
        self.layout_toasts();
    }

    // ---------- lock screen ----------

    pub fn lock_screen(&mut self) {
        if self.lock.is_some() {
            return;
        }
        self.menu = None;
        let (user, name) = crate::pam::current_user();
        let mut region = Region::new(self.primary);
        region.mem.focus = Some(ferrite_ui::ui::id("Password"));
        let size = self.primary.size;
        self.lock = Some(LockScreen {
            backdrop: Some(lock_backdrop(size.w, size.h, &self.wallpaper_name)),
            region,
            password: String::new(),
            error: None,
            checking: None,
            user,
            name,
        });
    }

    // ---------- notifications ----------

    /// The frozen screen while picking a screenshot area: dimmed, with the
    /// picked area clear, outlined and measured, and a hint at the top.
    pub fn paint_screenshot_overlay(&mut self, sel: &mut crate::screenshot::Selecting) {
        let (w, h) = (sel.w, sel.h);
        let mut pixels = sel.pixels.clone();
        let area = sel.area();
        let theme = self.theme.clone();
        let s = w as f32 / sel.output.size.w.max(1) as f32;
        paint(
            &mut pixels,
            w as u32,
            h as u32,
            &mut self.text,
            &Input::default(),
            &mut UiMemory::default(),
            &theme,
            Color::rgb(0, 0, 0).with_alpha(0),
            |ui| {
                // `paint` cleared to transparent: put the frozen screen back.
                let img = Image::from_rgba(w as u32, h as u32, sel.pixels.clone());
                ui.image(&img, Rect::new(0.0, 0.0, w as f32, h as f32));
                let dim = Color::rgb(0, 0, 0).with_alpha(120);
                let full = Rect::new(0.0, 0.0, w as f32, h as f32);
                match area {
                    Some(a) => {
                        let r = Rect::new(
                            a.loc.x as f32 * s,
                            a.loc.y as f32 * s,
                            a.size.w as f32 * s,
                            a.size.h as f32 * s,
                        );
                        ui.fill(Rect::new(0.0, 0.0, full.w, r.y), 0.0, dim);
                        ui.fill(
                            Rect::new(0.0, r.bottom(), full.w, full.h - r.bottom()),
                            0.0,
                            dim,
                        );
                        ui.fill(Rect::new(0.0, r.y, r.x, r.h), 0.0, dim);
                        ui.fill(Rect::new(r.right(), r.y, full.w - r.right(), r.h), 0.0, dim);
                        ui.stroke(r, 0.0, 2.0, theme.accent);
                        let label = format!("{} × {}", a.size.w, a.size.h);
                        let (lw, _) = ui.measure(&label, text::SMALL, FontWeight::Semibold);
                        let below = r.bottom() + 34.0 < full.h;
                        let pill = Rect::new(
                            (r.x + (r.w - lw) / 2.0 - 10.0).clamp(4.0, full.w - lw - 24.0),
                            if below { r.bottom() + 8.0 } else { r.y - 32.0 }.max(4.0),
                            lw + 20.0,
                            24.0,
                        );
                        ui.fill(pill, 12.0, theme.surface);
                        ui.text_center(&label, pill, text::SMALL, FontWeight::Semibold, theme.text);
                    }
                    None => ui.fill(full, 0.0, dim),
                }
                let hint = "Drag to pick an area · Click for the whole screen · Esc to cancel";
                let (hw, _) = ui.measure(hint, text::SMALL, FontWeight::Medium);
                let r = Rect::new((full.w - hw) / 2.0 - 16.0, 20.0, hw + 32.0, 34.0);
                ui.fill(r, 17.0, theme.surface);
                ui.stroke(r, 17.0, 1.0, theme.border);
                ui.text_center(hint, r, text::SMALL, FontWeight::Medium, theme.text);
            },
        );
        // tiny-skia drew premultiplied; everything here is opaque, so it's the same.
        sel.overlay = buffer_from(&pixels, w, h, 1);
    }

    /// Keep a notification in the calendar's history without showing it.
    pub fn remember(&mut self, note: Note) {
        self.history.retain(|p| p.note.id != note.id);
        self.history.insert(
            0,
            crate::quick::Past {
                note,
                when: chrono::Local::now(),
            },
        );
        self.history.truncate(50);
        if self.menu_open() == Some(Menu::Calendar)
            && let Some((_, r)) = self.menu.as_mut()
        {
            r.dirty = true;
        }
    }

    pub fn notify(&mut self, note: Note) {
        self.remember(note.clone());
        if let Some(t) = self.toasts.iter_mut().find(|t| t.note.id == note.id) {
            t.until = note
                .timeout
                .map(|ms| Instant::now() + Duration::from_millis(ms));
            t.note = note;
            t.region.dirty = true;
        } else {
            if self.sounds
                && !self.dnd
                && self
                    .last_chime
                    .is_none_or(|t| t.elapsed() >= Duration::from_secs(2))
            {
                self.last_chime = Some(Instant::now());
                crate::spawn(if note.critical {
                    "pw-play /usr/share/sounds/ferrite/urgent.wav"
                } else {
                    "pw-play /usr/share/sounds/ferrite/note.wav"
                });
            }
            let until = note
                .timeout
                .map(|ms| Instant::now() + Duration::from_millis(ms));
            self.toasts.insert(
                0,
                Toast {
                    note,
                    region: Region::new(Rectangle::default()),
                    until,
                    shown: self.animate.then(Instant::now),
                    y: Glide::at(0.0),
                },
            );
            while self.toasts.len() > MAX_TOASTS {
                let old = self.toasts.pop().unwrap();
                self.events
                    .push(Action::NoteGone(old.note.id, Closed::Dismissed));
                self.leave(Piece::Toast, old.region);
            }
        }
        self.layout_toasts();
    }

    /// The app closed a notification. True if it was showing.
    pub fn close_note(&mut self, id: u32) -> bool {
        let before = self.toasts.len();
        self.drop_toasts(|t| t.note.id == id);
        self.toasts.len() != before
    }

    fn layout_toasts(&mut self) {
        let x = self.primary.loc.x + self.primary.size.w - TOAST_WIDTH - MARGIN - 4;
        let mut y = self.primary.loc.y + MARGIN + 4;
        let time = if self.animate {
            TOAST_ANIMATION
        } else {
            Duration::ZERO
        };
        for t in &mut self.toasts {
            let h = toast_height(&t.note);
            let rect = Rectangle::new((x, y).into(), (TOAST_WIDTH, h).into());
            if t.region.rect.size != rect.size {
                t.region = Region::new(rect);
                t.y = Glide::at(y as f64);
            }
            t.region.rect.loc = rect.loc;
            t.y.set(y as f64, time);
            y += h + MARGIN;
        }
    }

    pub fn menu_open(&self) -> Option<Menu> {
        self.menu.as_ref().map(|(m, _)| *m)
    }

    /// How far the open menu's entrance is (0..1, eased); None when done.
    pub fn menu_progress(&self) -> Option<f32> {
        ease(self.menu_opened?, MENU_ANIMATION)
    }

    /// The same for a notification sliding in.
    pub fn toast_progress(t: &Toast) -> Option<f32> {
        ease(t.shown?, TOAST_ANIMATION)
    }

    /// Something is moving: keep drawing frames. Forgets finished animations.
    pub fn animating(&mut self) -> bool {
        let mut was = self.menu_opened.is_some()
            || self.toasts.iter().any(|t| t.shown.is_some())
            || !self.leaving.is_empty()
            || self.osd_since.is_some()
            || self.old_wallpapers.is_some();
        was |= self.panel_slide.tick();
        for t in &mut self.toasts {
            was |= t.y.tick();
        }
        self.leaving
            .retain(|l| ease(l.since, leave_time(l.what)).is_some());
        if self
            .osd_since
            .is_some_and(|t| ease(t, MENU_ANIMATION).is_none())
        {
            self.osd_since = None;
        }
        if self
            .old_wallpapers
            .as_ref()
            .is_some_and(|(_, t)| ease(*t, WALLPAPER_ANIMATION).is_none())
        {
            self.old_wallpapers = None;
        }
        if self.menu_progress().is_none() {
            self.menu_opened = None;
        }
        for t in &mut self.toasts {
            if Self::toast_progress(t).is_none() {
                t.shown = None;
            }
        }
        // True once more after the end, so the final state gets drawn.
        was
    }

    fn leave(&mut self, what: Piece, region: Region) {
        if self.animate && region.rect.size.w > 0 {
            self.leaving.push(Leaving {
                what,
                region,
                since: Instant::now(),
            });
        }
    }

    /// Toasts for which `gone` says so slide out.
    fn drop_toasts(&mut self, gone: impl Fn(&Toast) -> bool) {
        let (out, stay): (Vec<_>, Vec<_>) = std::mem::take(&mut self.toasts)
            .into_iter()
            .partition(|t| gone(t));
        self.toasts = stay;
        for t in out {
            self.leave(Piece::Toast, t.region);
        }
        self.layout_toasts();
    }

    /// The panel goes out of the way of a full-screen app and comes back.
    pub fn set_panel_visible(&mut self, visible: bool) {
        let time = if self.animate {
            PANEL_ANIMATION
        } else {
            Duration::ZERO
        };
        self.panel_slide.set(if visible { 1.0 } else { 0.0 }, time);
    }

    fn on_panel(&self, p: Point<f64, Logical>) -> bool {
        self.panel_slide.goal() == 1.0 && self.panel.contains(p)
    }

    pub fn set_touch(&mut self, there: bool) {
        self.touch_there = there;
        self.panel.dirty = true;
    }

    /// Where the button of task `i` is on the desktop.
    pub fn task_rect(&self, i: usize) -> Option<Rectangle<f64, Logical>> {
        let r = self.task_rects.get(i)?;
        let p = self.panel.rect.loc;
        Some(Rectangle::new(
            (p.x as f64 + r.x as f64, p.y as f64 + r.y as f64).into(),
            (r.w as f64, r.h as f64).into(),
        ))
    }

    /// The on-screen keyboard is up, there, or away: make room.
    pub fn set_keyboard(&mut self, rect: Option<Rectangle<i32, Logical>>) {
        self.keyboard = rect;
        self.panel.dirty = true;
        if let Some(m) = self.menu_open() {
            let rect = self.menu_rect(m);
            if let Some((_, r)) = self.menu.as_mut()
                && r.rect != rect
            {
                let mut region = Region::new(rect);
                region.mem.focus = r.mem.focus;
                *r = region;
            }
        }
        if let Some(l) = self.lock.as_mut() {
            l.region.dirty = true;
        }
    }

    /// Is there a text field of ours that the keyboard goes to?
    pub fn has_text_field(&self) -> bool {
        self.lock.is_some() || self.menu_open() == Some(Menu::Launcher)
    }

    /// Is `p` on it? (The lock screen is there for its password.)
    pub fn field_at(&self, p: Point<f64, Logical>) -> bool {
        if self.lock.is_some() {
            return true;
        }
        match &self.menu {
            Some((Menu::Launcher, r)) => {
                r.contains(p) && r.local(p).1 < space::M + size::CONTROL + 8.0
            }
            _ => false,
        }
    }

    /// Everything of the shell's that's over the windows, front to back.
    pub fn poses(&self) -> Vec<Pose<'_>> {
        let mut out = Vec::new();
        for l in self.leaving.iter().filter(|l| l.what == Piece::Lock) {
            let p = ease(l.since, UNLOCK_ANIMATION).unwrap_or(1.0);
            let mut rect = l.region.rect.to_f64();
            rect.loc.y -= rect.size.h * 0.25 * p as f64;
            out.push(Pose {
                buffer: &l.region.buffer,
                size: l.region.rect.size,
                rect,
                alpha: 1.0 - p,
                shadow: None,
            });
        }
        let gone = |l: &Leaving| {
            let t = l.since.elapsed().as_secs_f64() / LEAVE_ANIMATION.as_secs_f64();
            crate::anim::ease_in(t)
        };
        if let Some((_, r, _)) = self.osd.as_ref() {
            let p = self
                .osd_since
                .and_then(|t| ease(t, MENU_ANIMATION))
                .unwrap_or(1.0);
            out.push(Pose {
                buffer: &r.buffer,
                size: r.rect.size,
                rect: posed(r.rect, 0.9 + 0.1 * p as f64, (1.0 - p as f64) * 24.0),
                alpha: p,
                shadow: Some(&self.shadows.toast),
            });
        }
        for t in &self.toasts {
            // Sliding in from beyond the edge.
            let p = Self::toast_progress(t).unwrap_or(1.0);
            let mut rect = t.region.rect.to_f64();
            rect.loc.y = t.y.value();
            rect.loc.x += (1.0 - p as f64) * (TOAST_WIDTH + MARGIN) as f64 * 0.6;
            out.push(Pose {
                buffer: &t.region.buffer,
                size: t.region.rect.size,
                rect,
                alpha: p,
                shadow: Some(&self.shadows.toast),
            });
        }
        for l in &self.leaving {
            let p = gone(l);
            let (rect, shadow) = match l.what {
                Piece::Lock => continue,
                Piece::Menu => (
                    posed(l.region.rect, 1.0 - 0.05 * p, 16.0 * p),
                    &self.shadows.menu,
                ),
                Piece::Osd => (
                    posed(l.region.rect, 1.0 - 0.08 * p, 16.0 * p),
                    &self.shadows.toast,
                ),
                Piece::Toast => {
                    let mut r = l.region.rect.to_f64();
                    r.loc.x += p * (TOAST_WIDTH + MARGIN) as f64 * 0.6;
                    (r, &self.shadows.toast)
                }
            };
            out.push(Pose {
                buffer: &l.region.buffer,
                size: l.region.rect.size,
                rect,
                alpha: 1.0 - p as f32,
                shadow: Some(shadow),
            });
        }
        let up = self.panel_slide.value();
        if let Some((_, r)) = self.menu.as_ref()
            && up > 0.0
            && !self.menu_new
        {
            // Growing out of the panel.
            let p = self.menu_progress().unwrap_or(1.0);
            out.push(Pose {
                buffer: &r.buffer,
                size: r.rect.size,
                rect: posed(r.rect, 0.93 + 0.07 * p as f64, (1.0 - p as f64) * 26.0),
                alpha: p,
                shadow: Some(&self.shadows.menu),
            });
        }
        if up > 0.0 {
            let mut rect = self.panel.rect.to_f64();
            rect.loc.y += (rect.size.h * (1.0 - up)).round();
            out.push(Pose {
                buffer: &self.panel.buffer,
                size: self.panel.rect.size,
                rect,
                alpha: 1.0,
                shadow: None,
            });
        }
        out
    }

    /// The wallpaper that's fading out, and how much of it is left.
    pub fn old_wallpaper(&self) -> Option<(&[Wallpaper], f32)> {
        let (w, since) = self.old_wallpapers.as_ref()?;
        let p = since.elapsed().as_secs_f32() / WALLPAPER_ANIMATION.as_secs_f32();
        (p < 1.0).then_some((w.as_slice(), 1.0 - p))
    }

    pub fn toggle_menu(&mut self, menu: Menu) {
        if self.menu_open() == Some(menu) {
            self.close_menu();
        } else {
            self.open_menu(menu);
        }
        self.panel.dirty = true;
    }

    /// Where `menu` goes: above the panel, and above the keyboard if it's up.
    fn menu_rect(&self, menu: Menu) -> Rectangle<i32, Logical> {
        let p = self.panel.rect;
        let (w, h) = match menu {
            Menu::Launcher => LAUNCHER_SIZE,
            Menu::Power => POWER_SIZE,
            Menu::Quick => (
                crate::quick::QUICK_WIDTH,
                crate::quick::quick_height(&self.status),
            ),
            Menu::Calendar => (
                crate::quick::CALENDAR_WIDTH,
                crate::quick::calendar_height(self.history.len()),
            ),
            Menu::Tray => (
                crate::quick::TRAY_MENU_WIDTH,
                crate::quick::tray_menu_height(
                    self.tray_menu
                        .as_ref()
                        .map(|m| m.1.as_slice())
                        .unwrap_or(&[]),
                ),
            ),
        };
        let x = match menu {
            Menu::Launcher => p.loc.x + MARGIN - 2,
            Menu::Power => p.loc.x + p.size.w - w - MARGIN + 2,
            m => {
                let right = self.anchors.get(&m).copied().unwrap_or(p.size.w as f32) as i32;
                (p.loc.x + right - w + 4).clamp(p.loc.x + MARGIN, p.loc.x + p.size.w - w - MARGIN)
            }
        };
        let bottom = self
            .keyboard
            .filter(|k| k.overlaps(self.primary))
            .map_or(p.loc.y, |k| k.loc.y.min(p.loc.y));
        let h = h.min(bottom - self.primary.loc.y - 2 * MARGIN).max(100);
        Rectangle::new((x, bottom - MARGIN - h).into(), (w, h).into())
    }

    fn open_menu(&mut self, menu: Menu) {
        if menu == Menu::Calendar {
            self.month_offset = 0;
        }
        if menu == Menu::Launcher {
            self.recent = recent_files();
        }
        let rect = self.menu_rect(menu);
        // Another one was open: it goes while this one comes.
        if let Some((old, r)) = self.menu.take()
            && old != menu
        {
            self.leave(Piece::Menu, r);
        }
        let mut region = Region::new(rect);
        if menu == Menu::Launcher {
            self.apps = apps::load();
            self.query.clear();
            self.selected = 0;
            region.mem.focus = Some(ferrite_ui::ui::id("Search"));
        }
        self.menu = Some((menu, region));
        self.menu_new = true;
    }

    pub fn close_menu(&mut self) {
        if let Some((_, r)) = self.menu.take() {
            self.leave(Piece::Menu, r);
            self.menu_opened = None;
            self.panel.dirty = true;
        }
    }

    pub fn set_status(&mut self, s: crate::sysstate::SysStatus) {
        if s != self.status {
            self.status = s;
            self.panel.dirty = true;
            if matches!(self.menu_open(), Some(Menu::Quick)) {
                let h = crate::quick::quick_height(&self.status);
                if let Some((_, r)) = self.menu.as_ref()
                    && r.rect.size.h != h
                {
                    self.open_menu(Menu::Quick);
                }
                if let Some((_, r)) = self.menu.as_mut() {
                    r.dirty = true;
                }
            }
        }
    }

    /// Show the volume/brightness indicator for a moment.
    pub fn show_osd(&mut self, osd: crate::quick::Osd) {
        let (w, h) = crate::quick::OSD_SIZE;
        let rect = Rectangle::new(
            (
                self.primary.loc.x + (self.primary.size.w - w) / 2,
                self.primary.loc.y + self.primary.size.h - PANEL_HEIGHT - h - 40,
            )
                .into(),
            (w, h).into(),
        );
        let until = Instant::now() + Duration::from_millis(1600);
        match self.osd.as_mut() {
            Some((o, r, u)) if r.rect == rect => {
                if *o != osd {
                    *o = osd;
                    r.dirty = true;
                }
                *u = until;
            }
            _ => {
                self.osd = Some((osd, Region::new(rect), until));
                self.osd_since = self.animate.then(Instant::now);
            }
        }
    }

    pub fn set_tray(&mut self, items: Vec<crate::tray::TrayItem>) {
        self.tray = items;
        self.panel.dirty = true;
    }

    pub fn show_tray_menu(&mut self, id: String, entries: Vec<crate::tray::MenuEntry>) {
        if entries.is_empty() {
            return;
        }
        self.tray_menu = Some((id, entries));
        self.open_menu(Menu::Tray);
        self.panel.dirty = true;
    }

    /// A right-click on the shell (tray icons use it).
    pub fn secondary(&mut self, p: Point<f64, Logical>) {
        self.pointer(Some(p));
        if let Some((_, r)) = self.menu.as_mut()
            && r.contains(p)
        {
            r.input.secondary = true;
            r.dirty = true;
        } else if self.on_panel(p) {
            self.panel.input.secondary = true;
            self.panel.dirty = true;
        }
    }

    /// Is `p` on the shell (panel, an open menu, a toast)?
    pub fn contains(&self, p: Point<f64, Logical>) -> bool {
        self.lock.is_some()
            || self.on_panel(p)
            || self.menu.as_ref().is_some_and(|(_, r)| r.contains(p))
            || self.toasts.iter().any(|t| t.region.contains(p))
    }

    pub fn pointer(&mut self, p: Option<Point<f64, Logical>>) {
        if let Some(l) = self.lock.as_mut() {
            l.region.pointer(p);
            return;
        }
        self.panel.pointer(p);
        if let Some((_, r)) = self.menu.as_mut() {
            r.pointer(p);
        }
        for t in &mut self.toasts {
            t.region.pointer(p);
        }
    }

    /// The pointer to show over the shell at `p`.
    pub fn cursor(&self, p: Point<f64, Logical>) -> ferrite_ui::CursorIcon {
        let region = match (&self.lock, &self.menu) {
            (Some(l), _) => &l.region,
            (None, Some((_, r))) if r.contains(p) => r,
            _ => &self.panel,
        };
        region.mem.cursor
    }

    pub fn button(&mut self, p: Point<f64, Logical>, pressed: bool) {
        self.pointer(Some(p));
        if let Some(l) = self.lock.as_mut() {
            l.region.button(pressed);
            return;
        }
        if let Some((_, r)) = self.menu.as_mut()
            && (r.contains(p) || !pressed)
        {
            r.button(pressed);
        }
        if self.on_panel(p) || !pressed {
            self.panel.button(pressed);
        }
        for t in &mut self.toasts {
            if t.region.contains(p) || !pressed {
                t.region.button(pressed);
            }
        }
    }

    /// The part of the shell at `p` that a finger works.
    fn touched(&mut self, p: Point<f64, Logical>) -> Option<&mut Region> {
        let on_panel = self.on_panel(p);
        if let Some(l) = self.lock.as_mut() {
            return Some(&mut l.region);
        }
        if let Some((_, r)) = self.menu.as_mut()
            && r.contains(p)
        {
            return Some(r);
        }
        if on_panel {
            return Some(&mut self.panel);
        }
        self.toasts
            .iter_mut()
            .map(|t| &mut t.region)
            .find(|r| r.contains(p))
    }

    pub fn touch_down(&mut self, p: Point<f64, Logical>, finger: i32, now: Instant) {
        if let Some(r) = self.touched(p) {
            let at = r.local(p);
            r.touch.down(finger, at, &mut r.input, now);
            r.dirty = true;
        }
    }

    /// A finger that went down at `start` is at `p`.
    pub fn touch_motion(
        &mut self,
        start: Point<f64, Logical>,
        p: Point<f64, Logical>,
        finger: i32,
        now: Instant,
    ) {
        if let Some(r) = self.touched(start) {
            let at = r.local(p);
            r.touch.motion(finger, at, &mut r.input, &r.mem, now);
            r.dirty = true;
        }
    }

    pub fn touch_up(&mut self, start: Point<f64, Logical>, finger: i32, now: Instant) {
        if let Some(r) = self.touched(start) {
            r.touch.up(finger, &mut r.input, now);
            r.dirty = true;
        }
    }

    pub fn touch_cancel(&mut self, start: Point<f64, Logical>) {
        if let Some(r) = self.touched(start) {
            r.touch.cancel(&mut r.input);
            r.dirty = true;
        }
    }

    /// Does the keyboard go to the shell (menu open or locked)?
    pub fn wants_keys(&self) -> bool {
        self.lock.is_some() || self.menu.is_some()
    }

    /// Keyboard input while a menu is open or the screen is locked.
    pub fn key(&mut self, key: Option<Key>, text: &str) {
        if let Some(l) = self.lock.as_mut() {
            if let Some(k) = key {
                l.region.input.keys.push(k);
            }
            l.region.input.text.push_str(text);
            l.region.dirty = true;
            return;
        }
        if let Some((_, r)) = self.menu.as_mut() {
            if let Some(k) = key {
                r.input.keys.push(k);
            }
            r.input.text.push_str(text);
            r.dirty = true;
        }
    }

    fn set_wallpaper(&mut self, name: &str) -> bool {
        if self.wallpaper_name == name {
            return false;
        }
        self.wallpaper_name = name.into();
        if self.animate && !self.wallpapers.is_empty() {
            self.old_wallpapers = Some((self.wallpapers.clone(), Instant::now()));
        }
        for (r, buf) in &mut self.wallpapers {
            *buf = wallpaper(r.size.w, r.size.h, name);
        }
        true
    }

    /// Clock, toast timeouts, password check. True if something needs a redraw.
    pub fn tick(&mut self) -> bool {
        let mut redraw = false;
        let now = chrono::Local::now().format(&self.clock_format).to_string();
        if now != self.clock {
            if self.daylight {
                redraw |= self.set_wallpaper(ferrite_config::daylight_wallpaper(
                    chrono::Timelike::hour(&chrono::Local::now()),
                ));
            }
            self.clock = now;
            self.panel.dirty = true;
            if let Some(l) = self.lock.as_mut() {
                l.region.dirty = true;
            }
        }
        let before = self.toasts.len();
        let t0 = Instant::now();
        // Keep a toast while the pointer is on it.
        let expired =
            |t: &Toast| t.until.is_some_and(|u| t0 >= u) && t.region.input.pointer.is_none();
        let ids: Vec<u32> = self
            .toasts
            .iter()
            .filter(|t| expired(t))
            .map(|t| t.note.id)
            .collect();
        if !ids.is_empty() {
            self.drop_toasts(expired);
        }
        for id in ids {
            self.events.push(Action::NoteGone(id, Closed::Expired));
        }
        if self.toasts.len() != before {
            redraw = true;
        }
        if let Some(l) = self.lock.as_mut()
            && let Some(rx) = l.checking.as_ref()
        {
            match rx.try_recv() {
                Ok(true) => {
                    if let Some(l) = self.lock.take() {
                        self.leave(Piece::Lock, l.region);
                    }
                    self.events.push(Action::Unlocked);
                    self.panel.dirty = true;
                    redraw = true;
                }
                Ok(false) | Err(TryRecvError::Disconnected) => {
                    l.checking = None;
                    l.password.clear();
                    l.error = Some("That password isn't right. Try again.".into());
                    l.region.dirty = true;
                }
                Err(TryRecvError::Empty) => {}
            }
        }
        if self
            .osd
            .as_ref()
            .is_some_and(|(_, _, until)| Instant::now() >= *until)
        {
            if let Some((_, r, _)) = self.osd.take() {
                self.leave(Piece::Osd, r);
            }
            redraw = true;
        }
        // Fingers held still, and flicked lists.
        for r in [
            Some(&mut self.panel),
            self.menu.as_mut().map(|(_, r)| r),
            self.lock.as_mut().map(|l| &mut l.region),
        ]
        .into_iter()
        .flatten()
        {
            r.dirty |= r.touch.tick(&mut r.input, t0);
        }
        // Carets, spinners and what's on its way somewhere.
        if self.lock.is_none() && self.panel.wants_frame() {
            self.panel.dirty = true;
        }
        if let Some(l) = self.lock.as_mut() {
            if l.region.wants_frame() {
                l.region.dirty = true;
            }
        } else if let Some((_, r)) = self.menu.as_mut()
            && r.wants_frame()
        {
            r.dirty = true;
        }
        redraw
            || !self.events.is_empty()
            || self.menu.as_ref().is_some_and(|(_, r)| r.dirty)
            || self.panel.dirty
            || self.lock.as_ref().is_some_and(|l| l.region.dirty)
            || self.toasts.iter().any(|t| t.region.dirty)
    }

    /// Redraw whatever changed. Returns what the user clicked.
    pub fn update(&mut self, tasks: Vec<Task>, ws: WsInfo) -> Vec<Action> {
        if ws != self.ws {
            self.ws = ws;
            self.panel.dirty = true;
        }
        let mut actions = std::mem::take(&mut self.events);
        if let Some(lock) = self.lock.as_mut() {
            let LockScreen {
                region,
                backdrop,
                password,
                error,
                checking,
                user,
                name,
            } = lock;
            if region.dirty {
                let mut submit = false;
                let now = chrono::Local::now();
                let date = now.format("%A %-d %B").to_string();
                let clock = &self.clock;
                let busy = checking.is_some();
                let covered = self
                    .keyboard
                    .filter(|k| k.overlaps(region.rect))
                    .map_or(0, |k| region.rect.loc.y + region.rect.size.h - k.loc.y);
                region.draw(
                    &mut self.text,
                    &self.lock_theme,
                    Color::hex(0x0b0907),
                    |ui, _| {
                        draw_lock(
                            ui,
                            backdrop.as_ref(),
                            clock,
                            &date,
                            name,
                            password,
                            error,
                            busy,
                            covered as f32,
                            &mut submit,
                        )
                    },
                );
                if submit && !busy && !password.is_empty() {
                    let (tx, rx) = std::sync::mpsc::channel();
                    let (u, pw) = (user.clone(), std::mem::take(password));
                    std::thread::spawn(move || {
                        let _ = tx.send(crate::pam::authenticate(&u, &pw));
                    });
                    *checking = Some(rx);
                    *error = None;
                    region.dirty = true;
                }
            }
            return actions;
        }
        if tasks != self.tasks {
            self.tasks = tasks;
            self.panel.dirty = true;
        }
        let layout = self.layout;
        let keyboard = self.keyboard.is_some();
        let touch_there = self.touch_there;
        let Shell {
            task_rects,
            text,
            theme,
            panel,
            menu,
            apps,
            query,
            selected,
            tasks,
            icons,
            toasts,
            clock,
            status,
            history,
            dnd,
            night,
            osd,
            ws,
            tray,
            tray_menu,
            month_offset,
            anchors,
            favorites,
            allowed_apps,
            recent,
            ..
        } = self;
        let tray_icons: Vec<Option<Arc<Image>>> = tray
            .iter()
            .map(|t| t.pixmap.clone().or_else(|| icon(icons, &t.icon_name, 20)))
            .collect();
        let task_icons: Vec<Option<Arc<Image>>> = tasks
            .iter()
            .map(|t| icon(icons, &apps::icon_for_app_id(apps, &t.app_id), 20))
            .collect();
        let mut toggle = None;
        if let Some((kind, region)) = menu.as_mut()
            && region.dirty
        {
            let kind = *kind;
            let clear = theme.bg.with_alpha(0);
            region.draw(text, theme, clear, |ui, clicks| match kind {
                Menu::Launcher => draw_launcher(
                    ui,
                    clicks,
                    apps,
                    icons,
                    query,
                    selected,
                    favorites,
                    allowed_apps,
                    recent,
                    &mut actions,
                    &mut toggle,
                ),
                Menu::Power => draw_power(ui, clicks, &mut actions, &mut toggle),
                Menu::Quick => crate::quick::draw_quick(
                    ui,
                    clicks,
                    status,
                    *dnd,
                    *night,
                    &mut actions,
                    &mut toggle,
                ),
                Menu::Calendar => crate::quick::draw_calendar(
                    ui,
                    clicks,
                    history,
                    month_offset,
                    *dnd,
                    &mut actions,
                    &mut toggle,
                ),
                Menu::Tray => {
                    let (id, entries) = tray_menu.clone().unwrap_or_default();
                    crate::quick::draw_tray_menu(
                        ui,
                        clicks,
                        &id,
                        &entries,
                        &mut actions,
                        &mut toggle,
                    )
                }
            });
        }
        if panel.dirty {
            let open = menu.as_ref().map(|(m, _)| *m);
            // A little of the wallpaper's colour shows through the panel.
            let clear = theme.chrome.with_alpha(if theme.dark { 212 } else { 196 });
            panel.draw(text, theme, clear, |ui, clicks| {
                draw_panel(
                    ui,
                    clicks,
                    tasks,
                    &task_icons,
                    clock,
                    open,
                    &mut PanelStatus {
                        layout,
                        status: &*status,
                        ws: &*ws,
                        tray: &*tray,
                        tray_icons: &tray_icons,
                        anchors: &mut *anchors,
                        keyboard: touch_there.then_some(keyboard),
                        task_rects: &mut *task_rects,
                    },
                    &mut actions,
                    &mut toggle,
                )
            });
        }
        if let Some((o, region, _)) = osd.as_mut()
            && region.dirty
        {
            let o = o.clone();
            region.draw(text, theme, theme.bg.with_alpha(0), |ui, _| {
                crate::quick::draw_osd(ui, &o)
            });
        }
        for t in toasts.iter_mut().filter(|t| t.region.dirty) {
            let name = if t.note.icon.is_empty() {
                t.note.app.to_lowercase()
            } else {
                t.note.icon.clone()
            };
            let img = icon(icons, &name, 72);
            let note = &t.note;
            t.region
                .draw(text, theme, theme.bg.with_alpha(0), |ui, clicks| {
                    draw_toast(ui, clicks, note, img.as_ref(), &mut actions)
                });
        }
        let gone: Vec<u32> = actions
            .iter()
            .filter_map(|a| match a {
                Action::NoteGone(id, _) => Some(*id),
                _ => None,
            })
            .collect();
        if !gone.is_empty() {
            self.drop_toasts(|t| gone.contains(&t.note.id));
        }
        if let Some(t) = toggle {
            match t {
                Some(m) => self.toggle_menu(m),
                None => self.close_menu(),
            }
        }
        if actions.iter().any(|a| {
            matches!(
                a,
                Action::Launch(_)
                    | Action::Lock
                    | Action::LogOut
                    | Action::Restart
                    | Action::PowerOff
                    | Action::Suspend
                    | Action::Overview
            )
        }) {
            self.close_menu();
        }
        if self.menu_new {
            // Its first picture took a moment: it moves from now on.
            self.menu_new = false;
            self.menu_opened = self.animate.then(Instant::now);
        }
        actions
    }

    /// Render a window's titlebar (cached in its state while nothing changed).
    pub fn titlebar(&mut self, key: TitlebarKey) -> MemoryRenderBuffer {
        let k = shell_scale();
        let (w, h) = (key.width.max(1) * k, TITLEBAR * k);
        let mut pixels = vec![0u8; (w * h * 4) as usize];
        ferrite_ui::canvas::set_scale(k as f32);
        let t = self.theme.clone();
        let input = Input::default();
        let mut mem = UiMemory::default();
        let name = apps::icon_for_app_id(&self.apps, &key.app_id);
        let img = icon(&mut self.icons, &name, 18);
        paint(
            &mut pixels,
            w as u32,
            h as u32,
            &mut self.text,
            &input,
            &mut mem,
            &t,
            Color::hex(0).with_alpha(0),
            |ui| draw_titlebar(ui, &key, img.as_ref()),
        );
        ferrite_ui::canvas::set_scale(1.0);
        buffer_from(&pixels, w, h, k)
    }
}

// ---------- drawing ----------

/// What the panel shows besides tasks.
pub struct PanelStatus<'a> {
    layout: ferrite_config::PanelLayout,
    pub status: &'a crate::sysstate::SysStatus,
    pub ws: &'a WsInfo,
    pub tray: &'a [crate::tray::TrayItem],
    pub tray_icons: &'a [Option<Arc<Image>>],
    pub anchors: &'a mut HashMap<Menu, f32>,
    /// The keyboard button, if there is one: is the keyboard up?
    pub keyboard: Option<bool>,
    /// Filled with where the task buttons are.
    pub task_rects: &'a mut Vec<Rect>,
}

/// A panel button: highlighted when its menu is open or hovered.
fn panel_button(ui: &mut Ui, clicks: &Clicks, r: Rect, lit: bool) -> bool {
    let t = ui.theme.clone();
    if lit {
        ui.fill(r, radius::M, t.accent_subtle);
    } else if clicks.hovered(r) {
        ui.fill(r, radius::M, t.surface_hover);
    }
    clicks.clicked(r)
}

#[allow(clippy::too_many_arguments)]
fn draw_panel(
    ui: &mut Ui,
    clicks: &Clicks,
    tasks: &[Task],
    task_icons: &[Option<Arc<Image>>],
    time: &str,
    open: Option<Menu>,
    ps: &mut PanelStatus,
    actions: &mut Vec<Action>,
    toggle: &mut Option<Option<Menu>>,
) {
    let t = ui.theme.clone();
    let w = ui.width();
    let h = PANEL_HEIGHT as f32;
    ui.fill(Rect::new(0.0, 0.0, w, 1.0), 0.0, t.border);
    let by = (h - size::CONTROL) / 2.0;

    // Launcher button
    let classic = ps.layout == ferrite_config::PanelLayout::Classic;
    let dock = ps.layout == ferrite_config::PanelLayout::Dock;
    let lb = Rect::new(space::S, by, if classic { 88. } else { 44. }, size::CONTROL);
    let lit = open == Some(Menu::Launcher);
    panel_button(ui, clicks, lb, lit);
    ui.logo(lb.x + 22., lb.y + lb.h / 2.0, 22.0);
    if classic {
        ui.text_in(
            "Start",
            Rect::new(lb.x + 40., lb.y, 48., lb.h),
            text::BODY,
            FontWeight::Semibold,
            t.text,
            false,
        );
    }
    if clicks.clicked(lb) {
        *toggle = Some(Some(Menu::Launcher));
    }
    let mut x0 = lb.right() + space::XS;

    // Workspaces: one dot each, the current one long.
    if ps.ws.count > 1 {
        let mut wx = x0 + space::XS;
        let mut rects = Vec::new();
        for i in 0..ps.ws.count {
            let cur = i == ps.ws.current;
            let ww = ui.glide(&format!("ws{i}"), if cur { 22.0 } else { 8.0 });
            rects.push((i, Rect::new(wx, h / 2.0 - 4.0, ww, 8.0)));
            wx += ww + 6.0;
        }
        let area = Rect::new(x0, by, wx - x0 + space::XS, size::CONTROL);
        if clicks.hovered(area) {
            ui.fill(area, radius::M, t.surface_hover);
        }
        for (i, r) in &rects {
            let cur = *i == ps.ws.current;
            let used = ps.ws.occupied.get(*i).copied().unwrap_or(false);
            let c = if cur {
                t.accent
            } else if used {
                t.text_dim
            } else {
                t.text_faint.with_alpha(110)
            };
            ui.fill(*r, 4.0, c);
            let hit = Rect::new(r.x - 3.0, by, r.w + 6.0, size::CONTROL);
            if clicks.clicked(hit) {
                actions.push(Action::Workspace(*i));
                *toggle = Some(None);
            }
        }
        x0 = area.right() + space::XS;
    }
    // All windows side by side.
    let ob = Rect::new(x0, by, 40.0, size::CONTROL);
    if panel_button(ui, clicks, ob, false) {
        actions.push(Action::Overview);
        *toggle = Some(None);
    }
    ui.glyph(Glyph::Grid, ob.center(18.0, 18.0), t.text_dim);
    x0 = ob.right() + space::XS;
    ui.fill(
        Rect::new(x0 + space::XS, by + 8.0, 1.0, size::CONTROL - 16.0),
        0.0,
        t.separator,
    );
    let mut x0 = x0 + space::M;

    // Right side, right to left: power, clock, status, tray.
    let pb = Rect::new(w - space::S - 40.0, by, 40.0, size::CONTROL);
    let plit = open == Some(Menu::Power);
    if panel_button(ui, clicks, pb, plit) {
        *toggle = Some(Some(Menu::Power));
    }
    ui.glyph(
        Glyph::Power,
        pb.center(18.0, 18.0),
        if plit { t.accent } else { t.text },
    );

    let now = chrono::Local::now();
    let date = now.format("%a %-d %b").to_string();
    let (tw, _) = ui.measure(time, text::BODY, FontWeight::Medium);
    let (dw, _) = ui.measure(&date, text::CAPTION, FontWeight::Regular);
    let cw = tw.max(dw) + 2.0 * space::M;
    let cb = Rect::new(pb.x - space::XS - cw, by, cw, size::CONTROL);
    if panel_button(ui, clicks, cb, open == Some(Menu::Calendar)) {
        *toggle = Some(Some(Menu::Calendar));
    }
    ps.anchors.insert(Menu::Calendar, cb.right());
    ui.draw_text(
        time,
        cb.x + (cw - tw) / 2.0,
        6.0,
        text::BODY,
        FontWeight::Medium,
        t.text,
    );
    ui.draw_text(
        &date,
        cb.x + (cw - dw) / 2.0,
        26.0,
        text::CAPTION,
        FontWeight::Regular,
        t.text_dim,
    );

    // Status: network, VPN, Bluetooth, volume, battery.
    let s = ps.status;
    let mut glyphs: Vec<(Glyph, Color)> = Vec::new();
    let n = &s.net;
    let dim = t.text_dim;
    match n.kind.as_str() {
        "ethernet" => glyphs.push((Glyph::Ethernet, t.text)),
        "wifi" => glyphs.push((Glyph::Wifi, if n.signal >= 40 { t.text } else { dim })),
        _ if n.has_wifi && !n.wifi_enabled => glyphs.push((Glyph::WifiOff, dim)),
        _ => glyphs.push((Glyph::WifiOff, t.text_faint)),
    }
    if n.vpn.is_some() {
        glyphs.push((Glyph::Shield, t.text));
    }
    if n.hotspot {
        glyphs.push((Glyph::Globe, t.accent));
    }
    if let Some((true, c)) = s.bluetooth
        && c > 0
    {
        glyphs.push((Glyph::Bluetooth, t.text));
    }
    if s.volume.is_some() {
        glyphs.push((crate::quick::volume_glyph(s.volume), t.text));
    }
    let batt = s
        .battery
        .as_ref()
        .map(|b| (b.clone(), format!("{:.0}%", b.percent)));
    let bat_w = batt
        .as_ref()
        .map(|(_, p)| ui.measure(p, text::SMALL, FontWeight::Medium).0 + 30.0)
        .unwrap_or(0.0);
    let sw = glyphs.len() as f32 * 26.0 + bat_w + 2.0 * space::M - 8.0;
    let sb = Rect::new(cb.x - space::XS - sw, by, sw, size::CONTROL);
    if panel_button(ui, clicks, sb, open == Some(Menu::Quick)) {
        *toggle = Some(Some(Menu::Quick));
    }
    ps.anchors.insert(Menu::Quick, sb.right());
    let mut gx = sb.x + space::M;
    for (g, c) in &glyphs {
        ui.glyph(*g, Rect::new(gx, h / 2.0 - 9.0, 18.0, 18.0), *c);
        gx += 26.0;
    }
    if let Some((b, pct)) = batt {
        let low = b.percent <= 10.0 && !b.charging;
        let col = if low { t.danger } else { t.text };
        let br = Rect::new(gx, h / 2.0 - 10.0, 20.0, 20.0);
        ui.glyph(
            if b.charging {
                Glyph::BatteryCharging
            } else {
                Glyph::Battery
            },
            br,
            col,
        );
        if !b.charging {
            // Level inside the outline (2.5..19.5 of 24 wide, 7..17 high).
            let s = 20.0 / 24.0;
            let inner = Rect::new(
                br.x + 4.5 * s,
                br.y + 9.0 * s,
                13.0 * s * (b.percent / 100.0).clamp(0.08, 1.0),
                6.0 * s,
            );
            ui.fill(inner, 1.0, col);
        }
        ui.draw_text(
            &pct,
            gx + 24.0,
            h / 2.0 - 9.0,
            text::SMALL,
            FontWeight::Medium,
            col,
        );
    }

    let mut tx = sb.x - space::XS;
    if let Some(up) = ps.keyboard {
        let r = Rect::new(tx - 40.0, by, 40.0, size::CONTROL);
        if panel_button(ui, clicks, r, up) {
            actions.push(Action::Keyboard);
        }
        ui.glyph(
            Glyph::Keyboard,
            r.center(20.0, 20.0),
            if up { t.accent } else { t.text },
        );
        tx = r.x;
    }
    // Tray icons.
    for (i, item) in ps.tray.iter().enumerate() {
        let r = Rect::new(tx - 34.0, by, 34.0, size::CONTROL);
        if r.x < x0 + 120.0 {
            break;
        }
        tx = r.x;
        let lit = open == Some(Menu::Tray) && clicks.hovered(r);
        panel_button(ui, clicks, r, lit);
        draw_icon(
            ui,
            ps.tray_icons.get(i).and_then(Option::as_ref),
            &item.title,
            r.center(20.0, 20.0),
        );
        if item.needs_attention {
            ui.fill(
                Rect::new(r.right() - 9.0, r.y + 6.0, 6.0, 6.0),
                3.0,
                t.accent,
            );
        }
        if clicks.clicked(r) {
            ps.anchors.insert(Menu::Tray, r.right());
            actions.push(Action::TrayClick(item.id.clone(), item.item_is_menu));
        } else if ui.input.secondary && clicks.hovered(r) {
            ps.anchors.insert(Menu::Tray, r.right());
            if item.has_menu {
                actions.push(Action::TrayClick(item.id.clone(), true));
            } else {
                actions.push(Action::TraySecondary(item.id.clone()));
            }
        }
    }
    let clock_left = tx - space::M;

    // Task buttons
    let avail = (clock_left - x0).max(0.0);
    ps.task_rects.clear();
    if !tasks.is_empty() {
        let bw = (avail / tasks.len() as f32).min(if dock { 48. } else { 200. });
        let bw = ui.glide("task width", bw);
        // The mark under the active one moves from button to button.
        let active = tasks.iter().position(|t| t.active);
        if dock {
            let width = bw * tasks.len() as f32;
            x0 = ((w - width) / 2.).min(clock_left - width).max(x0);
        }
        for (i, task) in tasks.iter().enumerate() {
            let r = Rect::new(x0 + i as f32 * bw, by, bw - space::XS, size::CONTROL);
            if r.w < 28.0 {
                break;
            }
            ps.task_rects.push(r);
            let lit = if task.active { 1.0 } else { 0.0 };
            let lit = ui.glide(&format!("task{i}"), lit);
            let hovered = clicks.hovered(r) && !task.active;
            let hover = ui.glide(&format!("task{i} hover"), if hovered { 1.0 } else { 0.0 });
            for (p, c) in [(hover, t.surface_hover), (lit, t.surface_active)] {
                if p > 0.0 {
                    ui.fill(r, radius::M, c.with_alpha((c.a as f32 * p) as u8));
                }
            }
            if active == Some(i) {
                let x = ui.glide("active task", r.x + r.w / 2.0 - 8.0);
                ui.fill(Rect::new(x, r.bottom() - 3.0, 16.0, 2.0), 1.0, t.accent);
            }
            let color = if task.minimized {
                t.text_faint
            } else if task.active {
                t.text
            } else {
                t.text.mix(t.text_dim, 0.4)
            };
            draw_icon(
                ui,
                task_icons.get(i).and_then(Option::as_ref),
                &task.title,
                if dock {
                    r.center(24., 24.)
                } else {
                    Rect::new(r.x + space::S + 2.0, r.y + (r.h - 20.0) / 2.0, 20.0, 20.0)
                },
            );
            if r.w > 64.0 {
                ui.text_in(
                    &task.title,
                    Rect::new(r.x + 38.0, r.y, r.w - 38.0 - space::S, r.h),
                    text::SMALL,
                    if task.active {
                        FontWeight::Medium
                    } else {
                        FontWeight::Regular
                    },
                    color,
                    false,
                );
            }
            if clicks.clicked(r) {
                actions.push(Action::Task(i));
                *toggle = Some(None);
            }
        }
    }
}

/// The background of a popup surface (menus, the launcher, notifications).
/// Its shadow is drawn by the compositor.
fn popup_background(ui: &mut Ui, rad: f32, border: Color) {
    let t = ui.theme.clone();
    let full = Rect::new(0.0, 0.0, ui.width(), ui.area.h);
    ui.fill(full, rad, t.chrome.mix(t.surface, 0.5));
    ui.stroke(full, rad, 1.0, border);
}

#[path = "../../ferrite-calc/src/eval.rs"]
mod calculator;

/// How well an app's name matches a search: 0 it's the name, 1 the name
/// starts with it ("di" for Disks), 2 it's elsewhere.
fn name_rank(name: &str, q: &str) -> u8 {
    let name = name.to_lowercase();
    if name == q {
        0
    } else if name.starts_with(q) {
        1
    } else {
        2
    }
}

fn calculation(q: &str) -> Option<String> {
    let expression = q.strip_prefix('=').unwrap_or(q);
    if expression.len() > 128
        || !expression.contains(|c: char| c.is_ascii_digit())
        || !expression.contains(['+', '-', '*', '/', '×', '÷', '^', '%', '('])
    {
        return None;
    }
    calculator::eval(expression, 0., false)
        .ok()
        .map(calculator::format)
}

#[allow(clippy::too_many_arguments)]
fn draw_launcher(
    ui: &mut Ui,
    clicks: &Clicks,
    apps: &[AppEntry],
    icons: &mut Icons,
    query: &mut String,
    selected: &mut usize,
    favorites: &[String],
    allowed: &[String],
    recent: &[(String, String)],
    actions: &mut Vec<Action>,
    toggle: &mut Option<Option<Menu>>,
) {
    // A tap beside the field doesn't take the keyboard from it.
    if ui.mem.focus.is_none() {
        ui.mem.focus = Some(ferrite_ui::ui::id("Search"));
    }
    let t = ui.theme.clone();
    popup_background(ui, radius::XL, t.border.mix(t.text, 0.06));
    let apps: Vec<AppEntry> = apps
        .iter()
        .filter(|a| {
            allowed.is_empty()
                || allowed
                    .iter()
                    .any(|x| x.trim_end_matches(".desktop") == a.id)
        })
        .cloned()
        .collect();
    let apps = apps.as_slice();
    let full = Rect::new(0.0, 0.0, ui.width(), ui.area.h);
    let inner = full.shrink(space::M);
    let input = ui.input.clone();
    ui.scope(inner, |ui| {
        let sr = ui.allocate(size::CONTROL + 4.0);
        if ui.text_field_at("Search", sr, query, "Search apps and settings", false) {
            *selected = 0;
        }
        // Search icon on the right of the field.
        ui.glyph(
            Glyph::Search,
            Rect::new(sr.right() - 30.0, sr.y + (sr.h - 16.0) / 2.0, 16.0, 16.0),
            t.text_faint,
        );
        ui.space(space::M);
        let q = query.trim().to_lowercase();
        let mut destinations: Vec<_> = ferrite_ui::search::find(&q)
            .into_iter()
            .filter_map(|d| {
                let id = if d.software() {
                    "osmium"
                } else {
                    "ferrite-settings"
                };
                apps.iter().find(|a| a.id == id).map(|a| a.destination(d))
            })
            .collect();
        if let Some(answer) = calculation(&q)
            && let Some(calc) = apps.iter().find(|a| a.id == "ferrite-calc")
        {
            let mut result = calc.clone();
            result.name = format!("= {answer}");
            result.comment = "Calculator".into();
            destinations.insert(0, result);
        }
        if !q.is_empty() && allowed.is_empty() {
            destinations.extend(
                recent
                    .iter()
                    .filter(|(name, _)| name.to_lowercase().contains(&q))
                    .take(5)
                    .map(|(name, path)| AppEntry::recent_file(name, path)),
            );
        }
        let mut matches: Vec<&AppEntry> = apps
            .iter()
            .filter(|a| {
                q.is_empty()
                    || a.name.to_lowercase().contains(&q)
                    || a.comment.to_lowercase().contains(&q)
            })
            .collect();
        if !q.is_empty() {
            matches.sort_by_key(|a| name_rank(&a.name, &q));
            // A sum, or a setting's whole name, goes before half an app name.
            let sure = destinations
                .first()
                .is_some_and(|d| d.name.starts_with("= ") || d.name.to_lowercase() == q);
            let first = matches
                .iter()
                .take_while(|a| name_rank(&a.name, &q) <= u8::from(!sure))
                .count();
            matches.splice(first..first, destinations.iter());
        }
        *selected = (*selected).min(matches.len().saturating_sub(1));
        for k in &input.keys {
            match k {
                Key::Down => *selected = (*selected + 1).min(matches.len().saturating_sub(1)),
                Key::Up => *selected = selected.saturating_sub(1),
                Key::Enter => {
                    if let Some(a) = matches.get(*selected) {
                        actions.push(Action::Launch(a.command()));
                    }
                }
                Key::Escape => *toggle = Some(None),
                _ => {}
            }
        }
        if q.is_empty() {
            // Favourites: a row of icons. Right-click any app to pin or unpin it.
            let favs: Vec<&AppEntry> = favorites
                .iter()
                .filter_map(|f| apps.iter().find(|a| &a.id == f))
                .collect();
            let lr = ui.allocate(18.0);
            ui.draw_text(
                "Favourites",
                lr.x + space::S,
                lr.y,
                text::CAPTION,
                FontWeight::Semibold,
                t.text_dim,
            );
            ui.space(space::XS);
            let row = ui.allocate(72.0);
            if favs.is_empty() {
                ui.text_in(
                    "Right-click an app to add it here.",
                    row.shrink(space::S),
                    text::SMALL,
                    FontWeight::Regular,
                    t.text_faint,
                    false,
                );
            }
            let cw = row.w / 6.0;
            for (i, app) in favs.iter().take(6).enumerate() {
                let r = Rect::new(row.x + i as f32 * cw, row.y, cw, row.h);
                if clicks.hovered(r) {
                    ui.fill(r.shrink(2.0), radius::M, t.surface_hover);
                }
                let img = icon(icons, &app.icon, 64);
                draw_icon(
                    ui,
                    img.as_ref(),
                    &app.name,
                    Rect::new(r.x + (r.w - 36.0) / 2.0, r.y + 6.0, 36.0, 36.0),
                );
                ui.text_center(
                    &app.name,
                    Rect::new(r.x + 2.0, r.y + 46.0, r.w - 4.0, 20.0),
                    text::CAPTION,
                    FontWeight::Regular,
                    t.text_dim,
                );
                if clicks.clicked(r) {
                    actions.push(Action::Launch(app.command()));
                } else if input.secondary && clicks.hovered(r) {
                    actions.push(Action::TogglePin(app.id.clone()));
                }
            }
            ui.space(space::S);
            if allowed.is_empty() && !recent.is_empty() {
                let lr = ui.allocate(18.0);
                ui.draw_text(
                    "Recent files",
                    lr.x + space::S,
                    lr.y,
                    text::CAPTION,
                    FontWeight::Semibold,
                    t.text_dim,
                );
                ui.space(space::XS);
                for (name, path) in recent.iter().take(3) {
                    let r = ui.allocate(32.0);
                    if clicks.hovered(r) {
                        ui.fill(r, radius::M, t.surface_hover);
                    }
                    ui.glyph(
                        crate::shell::file_glyph(name),
                        Rect::new(r.x + space::S + 4.0, r.y + 7.0, 18.0, 18.0),
                        t.text_dim,
                    );
                    ui.text_in(
                        name,
                        Rect::new(r.x + 40.0, r.y, r.w - 48.0, r.h),
                        text::SMALL,
                        FontWeight::Regular,
                        t.text,
                        false,
                    );
                    if clicks.clicked(r) {
                        actions.push(Action::Launch(format!(
                            "xdg-open {}",
                            crate::screenshot::shell_quote(path)
                        )));
                    }
                }
                ui.space(space::S);
            }
        }
        let label = if q.is_empty() { "All apps" } else { "Results" };
        let lr = ui.allocate(18.0);
        ui.draw_text(
            label,
            lr.x + space::S,
            lr.y,
            text::CAPTION,
            FontWeight::Semibold,
            t.text_dim,
        );
        ui.space(space::XS);
        if matches.is_empty() {
            ui.empty_state("No results", "Try an app, a setting or a task.");
            return;
        }
        const ROW: f32 = 52.0;
        let rows = (((inner.bottom() - ui.cursor) / (ROW + space::XXS)).floor() as usize).max(1);
        // The wheel and fingers scroll it a row at a time; the keyboard's
        // choice stays in view.
        let step = ROW + space::XXS;
        let view = Rect::new(inner.x, ui.cursor, inner.w, rows as f32 * step);
        if !input.text.is_empty() || input.key(Key::Backspace) {
            ui.set_scroll("apps", 0.0);
        } else if input.key(Key::Down) || input.key(Key::Up) {
            ui.scroll_into_view("apps", *selected as f32 * step, step, view.h);
        }
        let off = ui.scroll_area("apps", view, matches.len() as f32 * step);
        let first = (off / step).round() as usize;
        for (i, app) in matches.iter().enumerate().skip(first).take(rows) {
            let r = ui.allocate(ROW);
            ui.space(space::XXS);
            let hovered = clicks.hovered(r);
            if i == *selected {
                ui.fill(r, radius::M, t.accent_subtle);
            } else if hovered {
                ui.fill(r, radius::M, t.surface_hover);
            }
            let icon_area = Rect::new(r.x + space::S + 2.0, r.y + 10.0, 32.0, 32.0);
            if let Some(page) = app.setting {
                let (_, glyph, hue) = ferrite_ui::search::page_details(page);
                ui.badge(glyph, hue, icon_area);
            } else {
                let img = icon(icons, &app.icon, 64);
                draw_icon(ui, img.as_ref(), &app.name, icon_area);
            }
            let x = r.x + 54.0;
            let tw = r.w - 54.0 - space::M;
            if app.comment.is_empty() {
                ui.text_in(
                    &app.name,
                    Rect::new(x, r.y, tw, r.h),
                    text::BODY,
                    FontWeight::Medium,
                    t.text,
                    false,
                );
            } else {
                ui.text_in(
                    &app.name,
                    Rect::new(x, r.y + 7.0, tw, 20.0),
                    text::BODY,
                    FontWeight::Medium,
                    t.text,
                    false,
                );
                ui.text_in(
                    &app.comment,
                    Rect::new(x, r.y + 26.0, tw, 18.0),
                    text::SMALL,
                    FontWeight::Regular,
                    t.text_dim,
                    false,
                );
            }
            if app.setting.is_none() && favorites.contains(&app.id) {
                ui.glyph(
                    Glyph::Star,
                    Rect::new(r.right() - 26.0, r.y + 18.0, 14.0, 14.0),
                    t.text_faint,
                );
            }
            if clicks.clicked(r) {
                actions.push(Action::Launch(app.command()));
            } else if input.secondary && hovered && app.setting.is_none() && !app.id.is_empty() {
                actions.push(Action::TogglePin(app.id.clone()));
            }
        }
    });
}

/// An icon for a file by its extension.
pub fn file_glyph(name: &str) -> Glyph {
    let ext = name
        .rsplit_once('.')
        .map(|(_, e)| e.to_lowercase())
        .unwrap_or_default();
    match ext.as_str() {
        "png" | "jpg" | "jpeg" | "gif" | "webp" | "svg" | "bmp" => Glyph::Image,
        "mp3" | "flac" | "ogg" | "wav" | "opus" | "m4a" => Glyph::Music,
        "mp4" | "mkv" | "webm" | "mov" | "avi" => Glyph::Video,
        "zip" | "tar" | "gz" | "xz" | "zst" | "7z" => Glyph::Archive,
        "pdf" | "txt" | "md" | "rs" | "toml" | "json" | "odt" | "docx" => Glyph::FileText,
        _ => Glyph::File,
    }
}

/// The newest files from ~/.local/share/recently-used.xbel: (name, path).
pub fn recent_files() -> Vec<(String, String)> {
    let Some(home) = std::env::var_os("HOME") else {
        return Vec::new();
    };
    let path = std::path::Path::new(&home).join(".local/share/recently-used.xbel");
    let Ok(xml) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    let mut out: Vec<(String, String, String)> = Vec::new();
    for chunk in xml.split("<bookmark ").skip(1) {
        let attr = |k: &str| {
            let key = format!("{k}=\"");
            chunk
                .find(&key)
                .and_then(|i| chunk[i + key.len()..].split('"').next())
                .map(str::to_string)
        };
        let Some(href) = attr("href") else { continue };
        let Some(p) = href.strip_prefix("file://") else {
            continue;
        };
        let p = percent_decode(p);
        if !std::path::Path::new(&p).is_file() {
            continue;
        }
        let when = attr("modified")
            .or_else(|| attr("visited"))
            .unwrap_or_default();
        let name = p.rsplit('/').next().unwrap_or(&p).to_string();
        out.push((when, name, p));
    }
    out.sort_by(|a, b| b.0.cmp(&a.0));
    out.dedup_by(|a, b| a.2 == b.2);
    out.into_iter().take(8).map(|(_, n, p)| (n, p)).collect()
}

fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%'
            && i + 2 < b.len()
            && let Ok(v) =
                u8::from_str_radix(std::str::from_utf8(&b[i + 1..i + 3]).unwrap_or(""), 16)
        {
            out.push(v);
            i += 3;
            continue;
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Power menu entries: (label, icon, destructive).
const POWER_ITEMS: [(&str, Glyph, bool); 6] = [
    ("Settings", Glyph::Gear, false),
    ("Lock", Glyph::Lock, false),
    ("Log out", Glyph::LogOut, false),
    ("Suspend", Glyph::Moon, false),
    ("Restart", Glyph::Restart, false),
    ("Shut down", Glyph::Power, true),
];

/// The power menu's size for its items (one separator before Restart).
pub const fn power_size() -> (i32, i32) {
    (220, 2 * 6 + 6 * 36 + 9)
}

fn draw_power(
    ui: &mut Ui,
    clicks: &Clicks,
    actions: &mut Vec<Action>,
    toggle: &mut Option<Option<Menu>>,
) {
    let t = ui.theme.clone();
    popup_background(ui, radius::L, t.border.mix(t.text, 0.06));
    let w = ui.width();
    let mut y = 6.0;
    for (i, (label, glyph, danger)) in POWER_ITEMS.into_iter().enumerate() {
        if i == 4 {
            ui.fill(
                Rect::new(space::M, y + 4.0, w - 2.0 * space::M, 1.0),
                0.0,
                t.separator,
            );
            y += 9.0;
        }
        let r = Rect::new(6.0, y, w - 12.0, 36.0);
        let hovered = clicks.hovered(r);
        if hovered {
            ui.fill(
                r,
                radius::S,
                if danger { t.danger } else { t.surface_hover },
            );
        }
        let fg = if hovered && danger {
            Color::hex(0xffffff)
        } else if danger {
            t.danger.mix(t.text, 0.3)
        } else {
            t.text
        };
        ui.glyph(glyph, Rect::new(r.x + 10.0, r.y + 10.0, 16.0, 16.0), fg);
        ui.text_in(
            label,
            Rect::new(r.x + 36.0, r.y, r.w - 44.0, r.h),
            text::BODY,
            FontWeight::Regular,
            fg,
            false,
        );
        if clicks.clicked(r) {
            actions.push(match i {
                0 => Action::Launch("ferrite-settings".into()),
                1 => Action::Lock,
                2 => Action::LogOut,
                3 => Action::Suspend,
                4 => Action::Restart,
                _ => Action::PowerOff,
            });
        }
        y += 36.0;
    }
    if ui.input.keys.contains(&Key::Escape) {
        *toggle = Some(None);
    }
}

/// Titlebar colours, shared with the compositor's window outline.
pub fn titlebar_color(t: &Theme, active: bool) -> Color {
    if active {
        t.surface.mix(t.chrome, 0.1)
    } else {
        t.chrome
    }
}

fn draw_titlebar(ui: &mut Ui, key: &TitlebarKey, img: Option<&Arc<Image>>) {
    let t = ui.theme.clone();
    let w = key.width as f32;
    let h = TITLEBAR as f32;
    let bg = titlebar_color(&t, key.active);
    let rad = if key.maximized { 0.0 } else { WINDOW_RADIUS };
    ui.fill_corners(Rect::new(0.0, 0.0, w, h), [rad, rad, 0.0, 0.0], bg);
    // Keep the content separator inside the window and the top edge clean.
    ui.fill(Rect::new(0.0, h - 1.0, w, 1.0), 0.0, t.separator);
    let fg = if key.active { t.text } else { t.text_faint };

    let buttons = wm::button_rects(key.width);
    let ix = space::M;
    if key.active {
        draw_icon(
            ui,
            img,
            &key.title,
            Rect::new(ix, (h - 18.0) / 2.0, 18.0, 18.0),
        );
    } else {
        // Inactive windows: a dimmed icon.
        draw_icon(
            ui,
            img,
            &key.title,
            Rect::new(ix, (h - 18.0) / 2.0, 18.0, 18.0),
        );
        ui.fill(
            Rect::new(ix - 1.0, (h - 20.0) / 2.0, 20.0, 20.0),
            radius::S,
            bg.with_alpha(110),
        );
    }
    let text_room = buttons[2].1.loc.x as f32 - (ix + 26.0) - space::S;
    ui.text_in(
        &key.title,
        Rect::new(ix + 26.0, 0.0, text_room, h),
        text::SMALL,
        FontWeight::Medium,
        fg,
        false,
    );

    for (part, r) in buttons {
        let r = Rect::new(
            r.loc.x as f32,
            r.loc.y as f32,
            r.size.w as f32,
            r.size.h as f32,
        );
        let hovered = key.hover == Some(part);
        let circle = r.center(24.0, 24.0);
        if hovered {
            ui.fill(
                circle,
                12.0,
                if part == Part::Close {
                    t.danger
                } else {
                    t.surface_active.mix(t.text, 0.06)
                },
            );
        }
        let c = if hovered && part == Part::Close {
            Color::hex(0xffffff)
        } else if hovered {
            t.text
        } else {
            fg.mix(t.text_dim, 0.3)
        };
        let g = match part {
            Part::Close => Glyph::Close,
            Part::Maximize if key.maximized => Glyph::Restore,
            Part::Maximize => Glyph::Maximize,
            _ => Glyph::Minimize,
        };
        ui.glyph(g, circle.center(14.0, 14.0), c);
    }
}

/// Corner radius of decorated windows (their titlebar's top corners).
pub const WINDOW_RADIUS: f32 = radius::L;

/// `text` shortened with an ellipsis to fit `max` pixels.
fn fit(ui: &mut Ui, text: &str, max: f32, size: f32, weight: FontWeight) -> String {
    ui.fit(text, max, size, weight)
}

/// A wallpaper: a built-in one by name, or a PNG file, scaled to cover.
fn wallpaper(w: i32, h: i32, name: &str) -> MemoryRenderBuffer {
    let k = shell_scale();
    let pix = wallpaper_pixmap(w * k, h * k, name);
    buffer_from(pix.data(), w * k, h * k, k)
}

fn wallpaper_pixmap(w: i32, h: i32, name: &str) -> tiny_skia::Pixmap {
    let (w, h) = (w.max(1) as u32, h.max(1) as u32);
    if name.contains('/')
        && let Some(pix) = ferrite_ui::wallpaper::render_file(w, h, name)
    {
        return pix;
    }
    let wp = ferrite_config::WALLPAPERS
        .iter()
        .find(|wp| wp.name.eq_ignore_ascii_case(name))
        .unwrap_or(&ferrite_config::WALLPAPERS[0]);
    ferrite_ui::wallpaper::render_preset(w, h, wp)
}

/// The lock screen's backdrop: the wallpaper, heavily blurred and darkened.
fn lock_backdrop(w: i32, h: i32, name: &str) -> Image {
    let small = wallpaper_pixmap((w / 24).max(4), (h / 24).max(4), name);
    ferrite_ui::wallpaper::backdrop(&small, w.max(1) as u32, h.max(1) as u32)
}

// ---------- shadows ----------

/// A soft shadow cut into nine pieces, so one small texture can sit under a
/// rectangle of any size.
pub struct ShadowTex {
    pub buffer: MemoryRenderBuffer,
    /// How far the shadow reaches past the rectangle.
    pub pad: i32,
    /// The rectangle's corner radius (the size of the corner pieces past `pad`).
    pub corner: i32,
}

impl ShadowTex {
    pub fn new(rad: f32, s: ferrite_ui::Shadow, outline: bool) -> Self {
        let pad = (s.blur * 0.6 + s.y.abs()).ceil() as i32 + 2;
        let corner = rad.ceil() as i32 + 2;
        let side = 2 * (pad + corner) + 1;
        let mut pix = tiny_skia::Pixmap::new(side as u32, side as u32).expect("shadow size");
        let obj = Rect::new(
            pad as f32,
            pad as f32,
            (2 * corner + 1) as f32,
            (2 * corner + 1) as f32,
        );
        canvas::shadow(&mut pix.as_mut(), obj, rad, s);
        // Cut the shape itself out, so transparent corners above stay clear.
        if let Some(path) = canvas::rounded_rect(obj, rad) {
            let paint = tiny_skia::Paint {
                blend_mode: tiny_skia::BlendMode::Clear,
                anti_alias: true,
                ..Default::default()
            };
            pix.fill_path(
                &path,
                &paint,
                tiny_skia::FillRule::Winding,
                tiny_skia::Transform::identity(),
                None,
            );
        }
        if outline {
            // A hairline just outside the edge: on dark wallpapers it, more than
            // the shadow, shows where a window ends.
            canvas::stroke_rect(
                &mut pix.as_mut(),
                Rect::new(obj.x - 1.0, obj.y - 1.0, obj.w + 2.0, obj.h + 2.0),
                rad + 1.0,
                1.0,
                Color::hex(0xffffff).with_alpha(20),
            );
        }
        Self {
            buffer: buffer_from(pix.data(), side, side, 1),
            pad,
            corner,
        }
    }

    /// The eight pieces around `r` (the middle is left out: something opaque
    /// covers it): (source rect in the texture, destination rect on screen).
    pub fn pieces(
        &self,
        r: Rectangle<i32, Logical>,
    ) -> Vec<(Rectangle<f64, Logical>, Rectangle<i32, Logical>)> {
        let (p, c) = (self.pad, self.corner);
        let e = p + c; // size of a corner piece
        let (x, y, w, h) = (r.loc.x, r.loc.y, r.size.w, r.size.h);
        let mid_w = (w - 2 * c).max(0);
        let mid_h = (h - 2 * c).max(0);
        let src = |sx: i32, sy: i32, sw: i32, sh: i32| {
            Rectangle::<f64, Logical>::new(
                (sx as f64, sy as f64).into(),
                (sw as f64, sh as f64).into(),
            )
        };
        let dst = |dx: i32, dy: i32, dw: i32, dh: i32| {
            Rectangle::<i32, Logical>::new((dx, dy).into(), (dw, dh).into())
        };
        let mut v = vec![
            (src(0, 0, e, e), dst(x - p, y - p, e, e)),
            (src(e + 1, 0, e, e), dst(x + w - c, y - p, e, e)),
            (src(0, e + 1, e, e), dst(x - p, y + h - c, e, e)),
            (src(e + 1, e + 1, e, e), dst(x + w - c, y + h - c, e, e)),
        ];
        if mid_w > 0 {
            v.push((src(e, 0, 1, e), dst(x + c, y - p, mid_w, e)));
            v.push((src(e, e + 1, 1, e), dst(x + c, y + h - c, mid_w, e)));
        }
        if mid_h > 0 {
            v.push((src(0, e, e, 1), dst(x - p, y + c, e, mid_h)));
            v.push((src(e + 1, e, e, 1), dst(x + w - c, y + c, e, mid_h)));
        }
        v
    }
}

fn toast_height(note: &Note) -> i32 {
    let actions = note.actions.iter().any(|(k, _)| k != "default");
    if actions { 128 } else { 84 }
}

fn draw_toast(
    ui: &mut Ui,
    clicks: &Clicks,
    note: &Note,
    img: Option<&Arc<Image>>,
    actions: &mut Vec<Action>,
) {
    let t = ui.theme.clone();
    popup_background(
        ui,
        radius::L,
        if note.critical {
            t.danger.mix(t.border, 0.3)
        } else {
            t.border.mix(t.text, 0.06)
        },
    );
    let full = Rect::new(0.0, 0.0, ui.width(), ui.area.h);
    let pad = space::L;
    draw_icon(ui, img, &note.app, Rect::new(pad, pad, 36.0, 36.0));
    let x = pad + 36.0 + space::M;
    let text_w = full.w - x - 40.0;
    ui.text_in(
        &note.summary,
        Rect::new(x, pad - 2.0, text_w, 20.0),
        text::BODY,
        FontWeight::Semibold,
        t.text,
        false,
    );
    let body: String = note.body.chars().take(160).collect();
    let mut y = pad + 20.0;
    // Up to two lines of body text.
    let mut rest = body.as_str();
    for i in 0..2 {
        if rest.is_empty() {
            break;
        }
        let line = if i == 1 {
            fit(ui, rest, text_w + 24.0, text::SMALL, FontWeight::Regular)
        } else {
            take_line(ui, rest, text_w + 24.0)
        };
        ui.draw_text(&line, x, y, text::SMALL, FontWeight::Regular, t.text_dim);
        rest = rest[line.len().min(rest.len())..].trim_start();
        y += 18.0;
    }
    // Close button, shown on hover.
    let close = Rect::new(full.w - 34.0, 10.0, 24.0, 24.0);
    let hover_any = clicks.hovered(full);
    let hover_close = clicks.hovered(close);
    if hover_close {
        ui.fill(close, 12.0, t.surface_active);
    }
    if hover_any {
        ui.glyph(
            Glyph::Close,
            close.center(12.0, 12.0),
            if hover_close { t.text } else { t.text_dim },
        );
    }
    if clicks.clicked(close) {
        actions.push(Action::NoteGone(note.id, Closed::Dismissed));
        return;
    }
    // Action buttons
    let buttons: Vec<&(String, String)> = note
        .actions
        .iter()
        .filter(|(k, _)| k != "default")
        .take(3)
        .collect();
    let mut on_button = false;
    if !buttons.is_empty() {
        let n = buttons.len() as f32;
        let bw = (full.w - 2.0 * pad - (n - 1.0) * space::S) / n;
        for (i, (key, label)) in buttons.iter().enumerate() {
            let r = Rect::new(
                pad + i as f32 * (bw + space::S),
                full.h - pad - size::CONTROL_S - 2.0,
                bw,
                size::CONTROL_S + 2.0,
            );
            on_button |= clicks.hovered(r);
            if ui.button_at(label, r, ButtonKind::Secondary, true) {
                actions.push(Action::NoteInvoked(note.id, key.clone()));
                actions.push(Action::NoteGone(note.id, Closed::Dismissed));
                return;
            }
        }
    }
    if !on_button && !hover_close && clicks.clicked(full) {
        if note.actions.iter().any(|(k, _)| k == "default") {
            actions.push(Action::NoteInvoked(note.id, "default".into()));
        }
        actions.push(Action::NoteGone(note.id, Closed::Dismissed));
    }
}

/// The longest start of `text` (at a word boundary) that fits in `max` pixels.
fn take_line(ui: &mut Ui, text: &str, max: f32) -> String {
    let size = text::SMALL;
    if ui.measure(text, size, FontWeight::Regular).0 <= max {
        return text.to_string();
    }
    let mut best = String::new();
    for (i, c) in text.char_indices() {
        if c == ' ' {
            let cand = &text[..i];
            if ui.measure(cand, size, FontWeight::Regular).0 > max {
                break;
            }
            best = cand.to_string();
        }
    }
    if best.is_empty() {
        fit(ui, text, max, size, FontWeight::Regular)
    } else {
        best
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_lock(
    ui: &mut Ui,
    backdrop: Option<&Image>,
    clock: &str,
    date: &str,
    name: &str,
    password: &mut String,
    error: &Option<String>,
    busy: bool,
    // How much of the bottom is under the on-screen keyboard.
    covered: f32,
    submit: &mut bool,
) {
    // A tap beside the field doesn't take the keyboard from it.
    if ui.mem.focus.is_none() {
        ui.mem.focus = Some(ferrite_ui::ui::id("Password"));
    }
    let t = ui.theme.clone();
    let w = ui.width();
    let h = ui.area.h;
    if let Some(img) = backdrop {
        ui.image(img, Rect::new(0.0, 0.0, w, h));
    }
    let covered = ui.glide("covered", covered);
    let h = h - covered;
    let (cw, ch) = ui.measure(clock, text::DISPLAY, FontWeight::Light);
    let top = (h * 0.14).max(if covered > 0.0 { 12.0 } else { 30.0 });
    ui.draw_text(
        clock,
        (w - cw) / 2.0,
        top,
        text::DISPLAY,
        FontWeight::Light,
        t.text,
    );
    let (dw, _) = ui.measure(date, text::TITLE3, FontWeight::Regular);
    ui.draw_text(
        date,
        (w - dw) / 2.0,
        top + ch + space::XS,
        text::TITLE3,
        FontWeight::Regular,
        t.text.mix(t.text_dim, 0.5),
    );

    let col_w = 300.0;
    let col = Rect::new(
        (w - col_w) / 2.0,
        (h * 0.52)
            .max(top + ch + 80.0)
            // The password field stays in sight, whatever it covers.
            .min((h - 190.0).max(if covered > 0.0 { 0.0 } else { top + ch + 80.0 })),
        col_w,
        240.0,
    );
    ui.avatar(name, col.x + col.w / 2.0, col.y + 36.0, 36.0);
    let (nw, _) = ui.measure(name, text::TITLE3, FontWeight::Semibold);
    ui.draw_text(
        name,
        col.x + (col.w - nw) / 2.0,
        col.y + 84.0,
        text::TITLE3,
        FontWeight::Semibold,
        t.text,
    );
    let field = Rect::new(col.x, col.y + 124.0, col.w, 42.0);
    if ui.password_entry("Password", field, password, busy) {
        *submit = true;
    }
    if let Some(e) = error {
        let (ew, _) = ui.measure(e, text::SMALL, FontWeight::Medium);
        ui.draw_text(
            e,
            col.x + (col.w - ew) / 2.0,
            field.bottom() + space::M,
            text::SMALL,
            FontWeight::Medium,
            t.danger.mix(t.text, 0.35),
        );
    }
    let hint = "Locked";
    let (hw, _) = ui.measure(hint, text::SMALL, FontWeight::Medium);
    let total = hw + 22.0;
    let hx = (w - total) / 2.0;
    ui.glyph(Glyph::Lock, Rect::new(hx, h - 44.0, 14.0, 14.0), t.text_dim);
    ui.draw_text(
        hint,
        hx + 22.0,
        h - 44.0,
        text::SMALL,
        FontWeight::Medium,
        t.text_dim,
    );
}

// ---------- screenshots ----------

/// Draw with `f` into a fresh `w`x`h` pixmap.
fn piece(
    text: &mut TextEngine,
    theme: &Theme,
    w: i32,
    h: i32,
    input: &Input,
    f: impl FnOnce(&mut Ui, &mut Clicks),
) -> tiny_skia::Pixmap {
    let mut pixels = vec![0u8; (w * h * 4) as usize];
    let mut mem = UiMemory::default();
    let mut clicks = Clicks {
        press: None,
        pointer: input.pointer,
        released: false,
    };
    paint(
        &mut pixels,
        w as u32,
        h as u32,
        text,
        input,
        &mut mem,
        theme,
        Color::TRANSPARENT,
        |ui| f(ui, &mut clicks),
    );
    tiny_skia::Pixmap::from_vec(
        pixels,
        tiny_skia::IntSize::from_wh(w as u32, h as u32).unwrap(),
    )
    .unwrap()
}

fn blit(dst: &mut tiny_skia::Pixmap, src: &tiny_skia::Pixmap, x: f32, y: f32) {
    dst.draw_pixmap(
        x as i32,
        y as i32,
        src.as_ref(),
        &tiny_skia::PixmapPaint::default(),
        tiny_skia::Transform::identity(),
        None,
    );
}

/// Render a made-up desktop (windows, panel, launcher, a notification), the
/// power menu and the lock screen to PNGs in `dir`.
pub fn screenshots(dir: &std::path::Path) -> Result<(), String> {
    std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    // The user's style and wallpaper, so both styles can be reviewed.
    let cfg = ferrite_config::Config::load();
    let mut shell = Shell::new(&cfg);
    if shell.apps.len() < 6 {
        shell.apps = vec![
            AppEntry::demo("Alacritty", "A fast, cross-platform terminal", "Alacritty"),
            AppEntry::demo("Files", "Browse your files", "system-file-manager"),
            AppEntry::demo("Firefox", "Browse the web", "firefox"),
            AppEntry::demo("Krita", "Digital painting", "krita"),
            AppEntry::demo(
                "Settings",
                "Appearance, displays, network and more",
                "ferrite-settings",
            ),
            AppEntry::demo("Text Editor", "Edit plain text files", "text-editor"),
            AppEntry::demo("xclock", "", ""),
        ];
    }
    shell.clock = "14:32".into();
    let (w, h) = (1280, 800);
    let theme = shell.theme.clone();
    let save = |pix: &tiny_skia::Pixmap, name: &str| {
        pix.save_png(dir.join(name)).map_err(|e| e.to_string())
    };
    let none = Input::default();

    let mut desk = wallpaper_pixmap(w, h, &cfg.appearance.wallpaper);
    let mut clean = desk.clone();
    // Two windows: an inactive one behind, an active one in front.
    for (x, y, ww, wh, title, app, active) in [
        (90.0, 70.0, 620.0, 400.0, "xclock", "xclock", false),
        (330.0, 150.0, 720.0, 470.0, "Alacritty", "Alacritty", true),
    ] {
        let r = Rect::new(x, y, ww, wh);
        canvas::shadow(
            &mut desk.as_mut(),
            r,
            WINDOW_RADIUS,
            if active {
                elevation::HIGH
            } else {
                elevation::MID
            },
        );
        let key = TitlebarKey {
            title: title.into(),
            app_id: app.into(),
            width: ww as i32,
            active,
            maximized: false,
            hover: if active { Some(Part::Close) } else { None },
        };
        let img = icon(
            &mut shell.icons,
            &apps::icon_for_app_id(&shell.apps, app),
            18,
        );
        let tb = piece(
            &mut shell.text,
            &theme,
            ww as i32,
            TITLEBAR,
            &none,
            |ui, _| draw_titlebar(ui, &key, img.as_ref()),
        );
        blit(&mut desk, &tb, x, y);
        let body = piece(
            &mut shell.text,
            &theme,
            ww as i32,
            (wh - TITLEBAR as f32) as i32,
            &none,
            |ui, _| {
                ui.fill(Rect::new(0.0, 0.0, ww, wh), 0.0, Color::hex(0x161312));
                let lines = [
                    "[ferrite@ferrite ~]$ sudo dnf install krita",
                    "Installed: krita (ready to use now).",
                    "[ferrite@ferrite ~]$ █",
                ];
                for (i, l) in lines.iter().enumerate() {
                    ui.draw_text(
                        l,
                        14.0,
                        12.0 + i as f32 * 22.0,
                        14.0,
                        FontWeight::Regular,
                        // A terminal's own colours, whatever the style.
                        Color::hex(0xece6e2),
                    );
                }
            },
        );
        blit(&mut desk, &body, x, y + TITLEBAR as f32);
    }
    // Panel
    let tasks = vec![
        Task {
            title: "xclock".into(),
            app_id: "xclock".into(),
            active: false,
            minimized: false,
        },
        Task {
            title: "Alacritty".into(),
            app_id: "Alacritty".into(),
            active: true,
            minimized: false,
        },
        Task {
            title: "Settings".into(),
            app_id: "ferrite-settings".into(),
            active: false,
            minimized: true,
        },
    ];
    let task_icons: Vec<_> = tasks
        .iter()
        .map(|t| {
            icon(
                &mut shell.icons,
                &apps::icon_for_app_id(&shell.apps, &t.app_id),
                20,
            )
        })
        .collect();
    let clock = shell.clock.clone();
    let status = demo_status();
    let ws = WsInfo {
        current: 0,
        count: 4,
        occupied: vec![true, true, false, false],
    };
    let mut anchors = HashMap::new();
    let mut panel = piece(&mut shell.text, &theme, w, PANEL_HEIGHT, &none, |ui, c| {
        ui.fill(
            Rect::new(0.0, 0.0, w as f32, PANEL_HEIGHT as f32),
            0.0,
            ui.theme.chrome,
        );
        draw_panel(
            ui,
            c,
            &tasks,
            &task_icons,
            &clock,
            Some(Menu::Launcher),
            &mut PanelStatus {
                layout: cfg.appearance.panel_layout,
                status: &status,
                ws: &ws,
                tray: &[],
                tray_icons: &[],
                anchors: &mut anchors,
                keyboard: None,
                task_rects: &mut Vec::new(),
            },
            &mut Vec::new(),
            &mut None,
        )
    });
    blit(&mut desk, &panel, 0.0, (h - PANEL_HEIGHT) as f32);
    blit(&mut clean, &panel, 0., (h - PANEL_HEIGHT) as f32);
    // Notification, with the pointer on it.
    let note = Note {
        id: 1,
        app: "Updates".into(),
        icon: "ferrite-settings".into(),
        summary: "Updates are ready".into(),
        body: "Restart when you’re ready to use the new system.".into(),
        actions: vec![
            ("restart".into(), "Restart now".into()),
            ("later".into(), "Later".into()),
        ],
        timeout: None,
        critical: false,
    };
    let th = toast_height(&note);
    let tx = (w - TOAST_WIDTH - MARGIN - 4) as f32;
    let ty = (MARGIN + 4) as f32;
    canvas::shadow(
        &mut desk.as_mut(),
        Rect::new(tx, ty, TOAST_WIDTH as f32, th as f32),
        radius::L,
        elevation::MID,
    );
    let hover = Input {
        pointer: Some((200.0, 30.0)),
        ..Input::default()
    };
    let nimg = icon(&mut shell.icons, "ferrite-settings", 72);
    let toast = piece(&mut shell.text, &theme, TOAST_WIDTH, th, &hover, |ui, c| {
        draw_toast(ui, c, &note, nimg.as_ref(), &mut Vec::new())
    });
    blit(&mut desk, &toast, tx, ty);
    save(&desk, "desktop.png")?;

    // Launcher open, the second app hovered.
    let (lw, lh) = LAUNCHER_SIZE;
    let lx = (MARGIN - 2) as f32;
    let ly = (h - PANEL_HEIGHT - MARGIN - lh) as f32;
    let mut with_launcher = desk.clone();
    canvas::shadow(
        &mut with_launcher.as_mut(),
        Rect::new(lx, ly, lw as f32, lh as f32),
        radius::XL,
        elevation::HIGH,
    );
    let hover = Input {
        pointer: Some((200.0, 190.0)),
        ..Input::default()
    };
    let mut query = String::new();
    let mut selected = 0;
    let Shell {
        apps, icons, text, ..
    } = &mut shell;
    let launcher = piece(text, &theme, lw, lh, &hover, |ui, c| {
        draw_launcher(
            ui,
            c,
            apps,
            icons,
            &mut query,
            &mut selected,
            &[
                "files".to_string(),
                "firefox".to_string(),
                "text editor".to_string(),
                "settings".to_string(),
                "alacritty".to_string(),
            ],
            &[],
            &[
                ("Holiday plan.odt".to_string(), String::new()),
                (
                    "Screenshot 2026-12-13 14-02-11.png".to_string(),
                    String::new(),
                ),
                ("budget.csv".to_string(), String::new()),
            ],
            &mut Vec::new(),
            &mut None,
        )
    });
    blit(&mut with_launcher, &launcher, lx, ly);
    save(&with_launcher, "launcher.png")?;
    let mut sample = AppEntry::demo("Settings", "System preferences", "ferrite-settings");
    sample.id = "ferrite-settings".into();
    let mut query = "make computer faster".to_string();
    let search = piece(text, &theme, lw, lh, &none, |ui, c| {
        draw_launcher(
            ui,
            c,
            &[sample],
            icons,
            &mut query,
            &mut selected,
            &[],
            &[],
            &[],
            &mut Vec::new(),
            &mut None,
        )
    });
    let mut searched = clean.clone();
    blit(&mut searched, &search, lx, ly);
    save(&searched, "launcher-search.png")?;

    // Power menu
    let (pw, ph) = POWER_SIZE;
    let px = (w - pw - MARGIN + 2) as f32;
    let py = (h - PANEL_HEIGHT - MARGIN - ph) as f32;
    let mut with_power = desk.clone();
    panel = piece(&mut shell.text, &theme, w, PANEL_HEIGHT, &none, |ui, c| {
        ui.fill(
            Rect::new(0.0, 0.0, w as f32, PANEL_HEIGHT as f32),
            0.0,
            ui.theme.chrome,
        );
        draw_panel(
            ui,
            c,
            &tasks,
            &task_icons,
            &clock,
            Some(Menu::Power),
            &mut PanelStatus {
                layout: cfg.appearance.panel_layout,
                status: &status,
                ws: &ws,
                tray: &[],
                tray_icons: &[],
                anchors: &mut anchors,
                keyboard: None,
                task_rects: &mut Vec::new(),
            },
            &mut Vec::new(),
            &mut None,
        )
    });
    blit(&mut with_power, &panel, 0.0, (h - PANEL_HEIGHT) as f32);
    canvas::shadow(
        &mut with_power.as_mut(),
        Rect::new(px, py, pw as f32, ph as f32),
        radius::L,
        elevation::HIGH,
    );
    let hover = Input {
        pointer: Some((100.0, 64.0)),
        ..Input::default()
    };
    let power = piece(&mut shell.text, &theme, pw, ph, &hover, |ui, c| {
        draw_power(ui, c, &mut Vec::new(), &mut None)
    });
    blit(&mut with_power, &power, px, py);
    save(&with_power, "power.png")?;

    // Lock screen, after a wrong password.
    let backdrop = lock_backdrop(w, h, &cfg.appearance.wallpaper);
    let mut pw_text = "secret".to_string();
    let err = Some("That password isn't right. Try again.".to_string());
    let lock = piece(&mut shell.text, &theme, w, h, &none, |ui, _| {
        draw_lock(
            ui,
            Some(&backdrop),
            "14:32",
            "Sunday 13 December",
            "Mateo",
            &mut pw_text,
            &err,
            false,
            0.0,
            &mut false,
        )
    });
    save(&lock, "lock.png")?;

    // The on-screen keyboard, as it is and with Shift.
    for (shift, name) in [(false, "keyboard.png"), (true, "keyboard-shift.png")] {
        let layout = &cfg.input.keyboard_layout;
        let (px, kw, kh) = crate::osk::picture(layout, shift, w, h, &theme);
        let size = tiny_skia::IntSize::from_wh(kw as u32, kh as u32).ok_or("keyboard size")?;
        let pix = tiny_skia::Pixmap::from_vec(px, size).ok_or("keyboard pixels")?;
        save(&pix, name)?;
    }

    // Quick settings, the calendar and the volume indicator.
    for (menu, name) in [(Menu::Quick, "quick.png"), (Menu::Calendar, "calendar.png")] {
        let mut pix = clean.clone();
        let mut anchors = HashMap::new();
        let panel = piece(&mut shell.text, &theme, w, PANEL_HEIGHT, &none, |ui, c| {
            ui.fill(
                Rect::new(0.0, 0.0, w as f32, PANEL_HEIGHT as f32),
                0.0,
                ui.theme.chrome,
            );
            draw_panel(
                ui,
                c,
                &tasks,
                &task_icons,
                &clock,
                Some(menu),
                &mut PanelStatus {
                    layout: cfg.appearance.panel_layout,
                    status: &status,
                    ws: &ws,
                    tray: &[],
                    tray_icons: &[],
                    anchors: &mut anchors,
                    keyboard: None,
                    task_rects: &mut Vec::new(),
                },
                &mut Vec::new(),
                &mut None,
            )
        });
        blit(&mut pix, &panel, 0.0, (h - PANEL_HEIGHT) as f32);
        let mut history: Vec<crate::quick::Past> = vec![
            crate::quick::Past {
                note: Note {
                    id: 1,
                    app: "Updates".into(),
                    icon: String::new(),
                    summary: "Updates are ready".into(),
                    body: "Restart to use the new system.".into(),
                    actions: vec![],
                    timeout: None,
                    critical: false,
                },
                when: chrono::Local::now() - chrono::Duration::minutes(4),
            },
            crate::quick::Past {
                note: Note {
                    id: 2,
                    app: "Ferrite".into(),
                    icon: String::new(),
                    summary: "KINGSTON".into(),
                    body: "This drive is ready to use.".into(),
                    actions: vec![],
                    timeout: None,
                    critical: false,
                },
                when: chrono::Local::now() - chrono::Duration::minutes(38),
            },
        ];
        let (mw, mh) = match menu {
            Menu::Quick => (
                crate::quick::QUICK_WIDTH,
                crate::quick::quick_height(&status),
            ),
            _ => (
                crate::quick::CALENDAR_WIDTH,
                crate::quick::calendar_height(history.len()),
            ),
        };
        let right = anchors.get(&menu).copied().unwrap_or(w as f32) as i32;
        let mx = (right - mw + 4).clamp(MARGIN, w - mw - MARGIN) as f32;
        let my = (h - PANEL_HEIGHT - MARGIN - mh) as f32;
        canvas::shadow(
            &mut pix.as_mut(),
            Rect::new(mx, my, mw as f32, mh as f32),
            radius::XL,
            elevation::HIGH,
        );
        let hover = Input {
            pointer: Some((90.0, 200.0)),
            ..Input::default()
        };
        let mut offset = 0;
        let popup = piece(
            &mut shell.text,
            &theme,
            mw,
            mh,
            &hover,
            |ui, c| match menu {
                Menu::Quick => crate::quick::draw_quick(
                    ui,
                    c,
                    &status,
                    false,
                    true,
                    &mut Vec::new(),
                    &mut None,
                ),
                _ => crate::quick::draw_calendar(
                    ui,
                    c,
                    &mut history,
                    &mut offset,
                    false,
                    &mut Vec::new(),
                    &mut None,
                ),
            },
        );
        blit(&mut pix, &popup, mx, my);
        save(&pix, name)?;
        if menu == Menu::Quick {
            let (ow, oh) = crate::quick::OSD_SIZE;
            let osd = piece(&mut shell.text, &theme, ow, oh, &none, |ui, _| {
                crate::quick::draw_osd(
                    ui,
                    &crate::quick::Osd {
                        glyph: Glyph::Volume,
                        level: Some(0.6),
                        label: String::new(),
                    },
                )
            });
            blit(
                &mut pix,
                &osd,
                ((w - ow) / 2) as f32,
                (h - PANEL_HEIGHT - oh - 40) as f32,
            );
            save(&pix, "volume.png")?;
        }
    }
    Ok(())
}

/// Plausible laptop status for the screenshots.
fn demo_status() -> crate::sysstate::SysStatus {
    crate::sysstate::SysStatus {
        playback: Some(("Evening light".into(), false)),
        volume: Some((0.6, false)),
        output_name: "Speakers".into(),
        mic_muted: false,
        brightness: Some(0.8),
        battery: Some(ferrite_sys::power::Battery {
            percent: 72.0,
            charging: false,
            full: false,
            minutes: Some(190),
        }),
        on_ac: false,
        net: ferrite_sys::net::Status {
            wifi_enabled: true,
            has_wifi: true,
            kind: "wifi".into(),
            name: "Home".into(),
            signal: 78,
            ..Default::default()
        },
        bluetooth: Some((true, 1)),
        profile: Some((
            "balanced".into(),
            vec![
                "power-saver".into(),
                "balanced".into(),
                "performance".into(),
            ],
        )),
    }
}

impl Shell {
    /// The commands of these apps (desktop file ids, with or without ".desktop").
    pub fn app_commands(&self, ids: &[String]) -> Vec<String> {
        self.apps
            .iter()
            .filter(|a| ids.iter().any(|i| i.trim_end_matches(".desktop") == a.id))
            .map(|a| a.command())
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn app_names_go_before_settings() {
        // "di" + Enter is the Disks app, not the Displays settings...
        assert_eq!(first_hit("di"), "ferrite-disks");
        // ...but a setting's whole name, or a task, still opens the setting.
        for (q, page) in [("displays", "displays"), ("make computer faster", "power")] {
            let want = format!("ferrite-settings {page} ");
            assert!(first_hit(q).starts_with(&want), "{q}");
        }
    }

    /// What Enter starts after typing `query` in the launcher.
    fn first_hit(query: &str) -> String {
        let app = |id: &str, name: &str| {
            let text = format!("[Desktop Entry]\nType=Application\nName={name}\nExec={id}\n");
            crate::apps::parse(id, &text).unwrap()
        };
        let apps = [
            app("ferrite-settings", "Settings"),
            app("ferrite-disks", "Disks"),
            app("displays-tool", "Displays Tool"),
        ];
        let (w, h) = LAUNCHER_SIZE;
        let input = Input {
            keys: vec![Key::Enter],
            ..Input::default()
        };
        let mut actions = Vec::new();
        let mut text = TextEngine::new();
        piece(&mut text, &Theme::default(), w, h, &input, |ui, c| {
            draw_launcher(
                ui,
                c,
                &apps,
                &mut Icons::default(),
                &mut query.to_string(),
                &mut 0,
                &[],
                &[],
                &[],
                &mut actions,
                &mut None,
            )
        });
        actions
            .into_iter()
            .find_map(|a| match a {
                Action::Launch(cmd) => Some(cmd),
                _ => None,
            })
            .expect("something to open")
    }

    #[test]
    fn launcher_calculations() {
        assert_eq!(calculation("=2+3*4").as_deref(), Some("14"));
        for q in ["1/0", "3D", "42", "firefox", "1+".repeat(200).as_str()] {
            assert!(calculation(q).is_none());
        }
    }

    #[test]
    fn titlebar_top_matches_fill_and_keeps_corners_clear() {
        let mut text = TextEngine::new();
        for active in [true, false] {
            let key = TitlebarKey {
                title: "Files".into(),
                app_id: String::new(),
                width: 480,
                active,
                maximized: false,
                hover: None,
            };
            let bar = piece(
                &mut text,
                &Theme::default(),
                key.width,
                TITLEBAR,
                &Input::default(),
                |ui, _| draw_titlebar(ui, &key, None),
            );
            assert_eq!(bar.pixel(0, 0).unwrap().alpha(), 0);
            assert_eq!(bar.pixel(240, 0), bar.pixel(240, 2));
        }
    }
}
