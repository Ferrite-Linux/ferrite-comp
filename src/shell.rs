//! The desktop shell, drawn by the compositor itself with ferrite-ui:
//! wallpaper, bottom panel (launcher button, task list, clock, power),
//! the app launcher, the power menu and window titlebars.

use std::collections::HashMap;
use std::sync::Arc;

use smithay::{
    backend::{allocator::Fourcc, renderer::element::memory::MemoryRenderBuffer},
    utils::{Logical, Point, Rectangle, Transform},
};

use ferrite_ui::{
    ButtonKind, Color, FontWeight, Image, Input, Key, Rect, TextEngine, Theme, Ui, UiMemory,
    canvas, paint,
};

use crate::apps::{self, AppEntry};
use crate::wm::{self, Part, TITLEBAR, TitlebarKey};

pub const PANEL_HEIGHT: i32 = 48;
const LAUNCHER_SIZE: (i32, i32) = (460, 560);
const POWER_SIZE: (i32, i32) = (240, 176);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Menu {
    Launcher,
    Power,
}

/// What the user asked the shell to do; carried out by the compositor.
#[derive(Debug)]
pub enum Action {
    Launch(String),
    /// Panel task button for window #n of `Ferrite::windows`.
    Task(usize),
    LogOut,
    Restart,
    PowerOff,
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
    pixels: Vec<u8>,
    pub buffer: MemoryRenderBuffer,
    mem: UiMemory,
    pub input: Input,
    press: Option<(f32, f32)>,
    pub dirty: bool,
}

impl Region {
    fn new(rect: Rectangle<i32, Logical>) -> Self {
        let (w, h) = (rect.size.w.max(1), rect.size.h.max(1));
        let pixels = vec![0u8; (w * h * 4) as usize];
        let buffer = buffer_from(&pixels, w, h);
        Self {
            rect,
            pixels,
            buffer,
            mem: UiMemory::default(),
            input: Input::default(),
            press: None,
            dirty: true,
        }
    }

    pub fn contains(&self, p: Point<f64, Logical>) -> bool {
        self.rect.to_f64().contains(p)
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
    fn draw(
        &mut self,
        text: &mut TextEngine,
        theme: &Theme,
        clear: Color,
        mut f: impl FnMut(&mut Ui, &mut Clicks),
    ) {
        let (w, h) = (self.rect.size.w as u32, self.rect.size.h as u32);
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
        let pixels = &self.pixels;
        let _ = self.buffer.render().draw(|mem| {
            mem.copy_from_slice(pixels);
            Ok::<_, ()>(vec![Rectangle::from_size((w as i32, h as i32).into())])
        });
        self.dirty = false;
    }
}

/// Click detection for custom-drawn controls: press and release inside.
pub struct Clicks {
    press: Option<(f32, f32)>,
    pointer: Option<(f32, f32)>,
    released: bool,
}

impl Clicks {
    fn hovered(&self, r: Rect) -> bool {
        self.pointer.is_some_and(|p| r.contains(p))
    }
    fn clicked(&self, r: Rect) -> bool {
        self.released && self.hovered(r) && self.press.is_some_and(|p| r.contains(p))
    }
}

fn buffer_from(pixels: &[u8], w: i32, h: i32) -> MemoryRenderBuffer {
    // tiny-skia's RGBA bytes are DRM's ABGR8888 (little-endian).
    MemoryRenderBuffer::from_slice(pixels, Fourcc::Abgr8888, (w, h), 1, Transform::Normal, None)
}

pub struct Shell {
    text: TextEngine,
    theme: Theme,
    pub panel: Region,
    pub menu: Option<(Menu, Region)>,
    pub wallpaper: Option<(Rectangle<i32, Logical>, MemoryRenderBuffer)>,
    apps: Vec<AppEntry>,
    query: String,
    selected: usize,
    tasks: Vec<Task>,
    minute: String,
    icons: Icons,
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

impl Shell {
    pub fn new() -> Self {
        Self {
            text: TextEngine::new(),
            theme: Theme::default(),
            panel: Region::new(Rectangle::default()),
            menu: None,
            wallpaper: None,
            apps: apps::load(),
            query: String::new(),
            selected: 0,
            tasks: Vec::new(),
            minute: String::new(),
            icons: HashMap::new(),
        }
    }

    /// Lay the shell out on an output of this geometry.
    pub fn set_output(&mut self, out: Rectangle<i32, Logical>) {
        let rect = Rectangle::new(
            (out.loc.x, out.loc.y + out.size.h - PANEL_HEIGHT).into(),
            (out.size.w, PANEL_HEIGHT).into(),
        );
        if self.panel.rect != rect {
            self.panel = Region::new(rect);
        }
        if self.wallpaper.as_ref().map(|(r, _)| *r) != Some(out) {
            self.wallpaper = Some((out, wallpaper(out.size.w, out.size.h)));
        }
    }

    pub fn menu_open(&self) -> Option<Menu> {
        self.menu.as_ref().map(|(m, _)| *m)
    }

    pub fn toggle_menu(&mut self, menu: Menu) {
        if self.menu_open() == Some(menu) {
            self.menu = None;
        } else {
            self.open_menu(menu);
        }
        self.panel.dirty = true;
    }

    fn open_menu(&mut self, menu: Menu) {
        let p = self.panel.rect;
        let (w, h) = match menu {
            Menu::Launcher => LAUNCHER_SIZE,
            Menu::Power => POWER_SIZE,
        };
        let x = match menu {
            Menu::Launcher => p.loc.x + 8,
            Menu::Power => p.loc.x + p.size.w - w - 8,
        };
        let h = h.min(p.loc.y - 16).max(100);
        let rect = Rectangle::new((x, p.loc.y - 8 - h).into(), (w, h).into());
        let mut region = Region::new(rect);
        if menu == Menu::Launcher {
            self.apps = apps::load();
            self.query.clear();
            self.selected = 0;
            region.mem.focus = Some(ferrite_ui::ui::id("Search"));
        }
        self.menu = Some((menu, region));
    }

    pub fn close_menu(&mut self) {
        if self.menu.take().is_some() {
            self.panel.dirty = true;
        }
    }

    /// Is `p` on the shell (panel or an open menu)?
    pub fn contains(&self, p: Point<f64, Logical>) -> bool {
        self.panel.contains(p) || self.menu.as_ref().is_some_and(|(_, r)| r.contains(p))
    }

    pub fn pointer(&mut self, p: Option<Point<f64, Logical>>) {
        self.panel.pointer(p);
        if let Some((_, r)) = self.menu.as_mut() {
            r.pointer(p);
        }
    }

    pub fn button(&mut self, p: Point<f64, Logical>, pressed: bool) {
        self.pointer(Some(p));
        if let Some((_, r)) = self.menu.as_mut()
            && (r.contains(p) || !pressed)
        {
            r.button(pressed);
        }
        if self.panel.contains(p) || !pressed {
            self.panel.button(pressed);
        }
    }

    /// Keyboard input while a menu is open.
    pub fn key(&mut self, key: Option<Key>, text: &str) {
        if let Some((_, r)) = self.menu.as_mut() {
            if let Some(k) = key {
                r.input.keys.push(k);
            }
            r.input.text.push_str(text);
            r.dirty = true;
        }
    }

    /// Update the clock; true if the panel needs a redraw.
    pub fn tick(&mut self) -> bool {
        let now = chrono::Local::now().format("%H:%M").to_string();
        if now != self.minute {
            self.minute = now;
            self.panel.dirty = true;
        }
        self.panel.dirty
    }

    /// Redraw whatever changed. Returns what the user clicked.
    pub fn update(&mut self, tasks: Vec<Task>) -> Vec<Action> {
        let mut actions = Vec::new();
        if tasks != self.tasks {
            self.tasks = tasks;
            self.panel.dirty = true;
        }
        let Shell {
            text,
            theme,
            panel,
            menu,
            apps,
            query,
            selected,
            tasks,
            icons,
            ..
        } = self;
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
                    &mut actions,
                    &mut toggle,
                ),
                Menu::Power => draw_power(ui, clicks, &mut actions, &mut toggle),
            });
        }
        if panel.dirty {
            let open = menu.as_ref().map(|(m, _)| *m);
            let clear = Color::hex(0x1a1411);
            panel.draw(text, theme, clear, |ui, clicks| {
                draw_panel(
                    ui,
                    clicks,
                    tasks,
                    &task_icons,
                    open,
                    &mut actions,
                    &mut toggle,
                )
            });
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
                Action::Launch(_) | Action::LogOut | Action::Restart | Action::PowerOff
            )
        }) {
            self.close_menu();
        }
        actions
    }

    /// Render a window's titlebar (cached in its state while nothing changed).
    pub fn titlebar(&mut self, key: TitlebarKey) -> MemoryRenderBuffer {
        let (w, h) = (key.width.max(1), TITLEBAR);
        let mut pixels = vec![0u8; (w * h * 4) as usize];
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
        buffer_from(&pixels, w, h)
    }
}

// ---------- drawing ----------

#[allow(clippy::too_many_arguments)]
fn draw_panel(
    ui: &mut Ui,
    clicks: &Clicks,
    tasks: &[Task],
    task_icons: &[Option<Arc<Image>>],
    open: Option<Menu>,
    actions: &mut Vec<Action>,
    toggle: &mut Option<Option<Menu>>,
) {
    let t = ui.theme.clone();
    let w = ui.width();
    let h = PANEL_HEIGHT as f32;
    ui.fill(Rect::new(0.0, 0.0, w, 1.0), 0.0, t.border);

    // Launcher button
    let lb = Rect::new(8.0, 6.0, 44.0, 36.0);
    let lit = open == Some(Menu::Launcher);
    if lit || clicks.hovered(lb) {
        ui.fill(
            lb,
            8.0,
            if lit {
                t.surface_hover.mix(t.accent, 0.25)
            } else {
                t.surface_hover
            },
        );
    }
    ui.logo(lb.x + lb.w / 2.0, lb.y + lb.h / 2.0, 24.0);
    if clicks.clicked(lb) {
        *toggle = Some(Some(Menu::Launcher));
    }

    // Power button and clock on the right
    let pb = Rect::new(w - 52.0, 6.0, 44.0, 36.0);
    let plit = open == Some(Menu::Power);
    if plit || clicks.hovered(pb) {
        ui.fill(pb, 8.0, t.surface_hover);
    }
    power_icon(
        ui,
        pb.x + pb.w / 2.0,
        pb.y + pb.h / 2.0,
        if plit { t.accent } else { t.text },
    );
    if clicks.clicked(pb) {
        *toggle = Some(Some(Menu::Power));
    }
    let now = chrono::Local::now();
    let time = now.format("%H:%M").to_string();
    let date = now.format("%a %-d %b").to_string();
    let (tw, _) = ui.measure(&time, 15.0, FontWeight::Medium);
    let (dw, _) = ui.measure(&date, 12.0, FontWeight::Regular);
    let right = pb.x - 12.0;
    ui.draw_text(
        &time,
        right - tw.max(dw) + (tw.max(dw) - tw) / 2.0,
        6.0,
        15.0,
        FontWeight::Medium,
        t.text,
    );
    ui.draw_text(
        &date,
        right - tw.max(dw) + (tw.max(dw) - dw) / 2.0,
        26.0,
        12.0,
        FontWeight::Regular,
        t.text_dim,
    );
    let clock_left = right - tw.max(dw) - 16.0;

    // Task buttons
    let x0 = 64.0;
    let avail = (clock_left - x0).max(0.0);
    if !tasks.is_empty() {
        let bw = (avail / tasks.len() as f32).min(220.0);
        for (i, task) in tasks.iter().enumerate() {
            let r = Rect::new(x0 + i as f32 * bw, 6.0, bw - 6.0, h - 12.0);
            if r.w < 24.0 {
                break;
            }
            let hovered = clicks.hovered(r);
            if task.active || hovered {
                ui.fill(
                    r,
                    8.0,
                    if task.active {
                        t.surface_hover
                    } else {
                        t.surface
                    },
                );
            }
            if task.active {
                ui.fill(
                    Rect::new(r.x + r.w / 2.0 - 12.0, r.bottom() - 3.0, 24.0, 3.0),
                    1.5,
                    t.accent,
                );
            }
            let color = if task.minimized { t.text_dim } else { t.text };
            draw_icon(
                ui,
                task_icons.get(i).and_then(Option::as_ref),
                &task.title,
                Rect::new(r.x + 10.0, r.y + (r.h - 20.0) / 2.0, 20.0, 20.0),
            );
            let label = fit(ui, &task.title, r.w - 48.0, 14.0, FontWeight::Regular);
            ui.draw_text(
                &label,
                r.x + 38.0,
                r.y + 9.0,
                14.0,
                FontWeight::Regular,
                color,
            );
            if clicks.clicked(r) {
                actions.push(Action::Task(i));
                *toggle = Some(None);
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_launcher(
    ui: &mut Ui,
    clicks: &Clicks,
    apps: &[AppEntry],
    icons: &mut Icons,
    query: &mut String,
    selected: &mut usize,
    actions: &mut Vec<Action>,
    toggle: &mut Option<Option<Menu>>,
) {
    let t = ui.theme.clone();
    let full = Rect::new(0.0, 0.0, ui.width(), ui.area.h);
    ui.fill(full, 14.0, t.bg);
    ui.stroke(full.shrink(0.5), 14.0, 1.0, t.border);
    let inner = full.shrink(18.0);
    let input = ui.input.clone();
    ui.scope(inner, |ui| {
        if ui.text_field("Search", query, "Type to search apps", false) {
            *selected = 0;
        }
        let q = query.to_lowercase();
        let matches: Vec<&AppEntry> = apps
            .iter()
            .filter(|a| {
                q.is_empty()
                    || a.name.to_lowercase().contains(&q)
                    || a.comment.to_lowercase().contains(&q)
            })
            .collect();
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
        if matches.is_empty() {
            ui.dim("No apps match.");
            return;
        }
        const ROW: f32 = 60.0;
        let rows = (((inner.bottom() - ui.cursor) / (ROW + 4.0)).floor() as usize).max(1);
        let first = selected.saturating_sub(rows - 1);
        for (i, app) in matches.iter().enumerate().skip(first).take(rows) {
            let r = ui.allocate(ROW);
            ui.space(4.0);
            let hovered = clicks.hovered(r);
            if i == *selected {
                ui.fill(r, 10.0, t.accent.mix(t.surface, 0.8));
            } else if hovered {
                ui.fill(r, 10.0, t.surface_hover);
            }
            let img = icon(icons, &app.icon, 40);
            draw_icon(
                ui,
                img.as_ref(),
                &app.name,
                Rect::new(r.x + 10.0, r.y + 10.0, 40.0, 40.0),
            );
            let name = fit(ui, &app.name, r.w - 76.0, t.body, FontWeight::Medium);
            ui.draw_text(
                &name,
                r.x + 64.0,
                r.y + 10.0,
                t.body,
                FontWeight::Medium,
                t.text,
            );
            let detail = fit(ui, &app.comment, r.w - 76.0, t.small, FontWeight::Regular);
            ui.draw_text(
                &detail,
                r.x + 64.0,
                r.y + 33.0,
                t.small,
                FontWeight::Regular,
                t.text_dim,
            );
            if clicks.clicked(r) {
                actions.push(Action::Launch(app.command()));
            }
        }
    });
}

fn draw_power(
    ui: &mut Ui,
    _clicks: &Clicks,
    actions: &mut Vec<Action>,
    toggle: &mut Option<Option<Menu>>,
) {
    let t = ui.theme.clone();
    let full = Rect::new(0.0, 0.0, ui.width(), ui.area.h);
    ui.fill(full, 14.0, t.bg);
    ui.stroke(full.shrink(0.5), 14.0, 1.0, t.border);
    let inner = full.shrink(12.0);
    let bh = 44.0;
    let items = [
        ("Log out", ButtonKind::Secondary),
        ("Restart", ButtonKind::Secondary),
        ("Shut down", ButtonKind::Danger),
    ];
    for (i, (label, kind)) in items.into_iter().enumerate() {
        let r = Rect::new(inner.x, inner.y + i as f32 * (bh + 8.0), inner.w, bh);
        if ui.button_at(label, r, kind, true) {
            actions.push(match i {
                0 => Action::LogOut,
                1 => Action::Restart,
                _ => Action::PowerOff,
            });
        }
    }
    if ui.input.keys.contains(&Key::Escape) {
        *toggle = Some(None);
    }
}

fn draw_titlebar(ui: &mut Ui, key: &TitlebarKey, img: Option<&Arc<Image>>) {
    let t = ui.theme.clone();
    let w = key.width as f32;
    let h = TITLEBAR as f32;
    let bg = if key.active {
        Color::hex(0x2b221c)
    } else {
        Color::hex(0x1f1916)
    };
    let radius = if key.maximized { 0.0 } else { 10.0 };
    ui.fill(Rect::new(0.0, 0.0, w, h), radius, bg);
    if radius > 0.0 {
        ui.fill(Rect::new(0.0, h - radius, w, radius), 0.0, bg); // square bottom corners
    }
    ui.fill(Rect::new(0.0, h - 1.0, w, 1.0), 0.0, t.border);
    let fg = if key.active { t.text } else { t.text_dim };

    let buttons = wm::button_rects(key.width);
    draw_icon(
        ui,
        img,
        &key.title,
        Rect::new(12.0, (h - 18.0) / 2.0, 18.0, 18.0),
    );
    let text_room = buttons[2].1.loc.x as f32 - 50.0;
    let title = fit(ui, &key.title, text_room, 14.0, FontWeight::Medium);
    let (_, th) = ui.measure(&title, 14.0, FontWeight::Medium);
    ui.draw_text(&title, 38.0, (h - th) / 2.0, 14.0, FontWeight::Medium, fg);

    for (part, r) in buttons {
        let r = Rect::new(
            r.loc.x as f32,
            r.loc.y as f32,
            r.size.w as f32,
            r.size.h as f32,
        );
        let hovered = key.hover == Some(part);
        if hovered {
            ui.fill(
                r,
                6.0,
                if part == Part::Close {
                    t.danger
                } else {
                    t.surface_hover
                },
            );
        }
        let (cx, cy) = (r.x + r.w / 2.0, r.y + r.h / 2.0);
        let c = if hovered && part == Part::Close {
            t.on_accent
        } else {
            fg
        };
        let s = 5.0;
        match part {
            Part::Close => {
                canvas::stroke_polyline(ui.pix, &[(cx - s, cy - s), (cx + s, cy + s)], 1.6, c);
                canvas::stroke_polyline(ui.pix, &[(cx - s, cy + s), (cx + s, cy - s)], 1.6, c);
            }
            Part::Maximize if key.maximized => {
                canvas::stroke_rect(
                    ui.pix,
                    Rect::new(cx - s + 2.0, cy - s, 2.0 * s - 2.0, 2.0 * s - 2.0),
                    1.5,
                    1.4,
                    c,
                );
                canvas::stroke_rect(
                    ui.pix,
                    Rect::new(cx - s, cy - s + 2.5, 2.0 * s - 2.0, 2.0 * s - 2.0),
                    1.5,
                    1.4,
                    c,
                );
            }
            Part::Maximize => {
                canvas::stroke_rect(
                    ui.pix,
                    Rect::new(cx - s, cy - s, 2.0 * s, 2.0 * s),
                    2.0,
                    1.4,
                    c,
                );
            }
            Part::Minimize => {
                canvas::stroke_polyline(ui.pix, &[(cx - s, cy + 1.0), (cx + s, cy + 1.0)], 1.6, c);
            }
            _ => {}
        }
    }
}

fn power_icon(ui: &mut Ui, cx: f32, cy: f32, color: Color) {
    let r = 8.0;
    // An open circle with the gap at the top (y grows downwards), and a stem.
    let pts: Vec<(f32, f32)> = (0..=40)
        .map(|i| {
            let a = (-55.0f32 + i as f32 * 290.0 / 40.0).to_radians();
            (cx + r * a.cos(), cy + r * a.sin())
        })
        .collect();
    canvas::stroke_polyline(ui.pix, &pts, 1.8, color);
    canvas::stroke_polyline(ui.pix, &[(cx, cy - r - 2.0), (cx, cy - 1.0)], 1.8, color);
}

/// `text` shortened with an ellipsis to fit `max` pixels.
fn fit(ui: &mut Ui, text: &str, max: f32, size: f32, weight: FontWeight) -> String {
    if ui.measure(text, size, weight).0 <= max {
        return text.to_string();
    }
    let mut chars: Vec<char> = text.chars().collect();
    while !chars.is_empty() {
        chars.pop();
        let s: String = chars.iter().collect::<String>() + "…";
        if ui.measure(&s, size, weight).0 <= max {
            return s;
        }
    }
    String::new()
}

/// The default wallpaper: warm dark gradient, a rust-orange glow and a
/// faint Ferrite mark.
fn wallpaper(w: i32, h: i32) -> MemoryRenderBuffer {
    use tiny_skia::{
        Color as SColor, GradientStop, LinearGradient, Paint, Pixmap, Point as SPoint,
        RadialGradient, Rect as SRect, SpreadMode, Transform as STransform,
    };
    let mut pix = Pixmap::new(w.max(1) as u32, h.max(1) as u32).expect("wallpaper size");
    let (fw, fh) = (w as f32, h as f32);
    let full = SRect::from_xywh(0.0, 0.0, fw, fh).unwrap();
    let rgba = |c: u32, a: f32| {
        SColor::from_rgba8((c >> 16) as u8, (c >> 8) as u8, c as u8, (a * 255.0) as u8)
    };
    let mut paint = Paint {
        anti_alias: true,
        ..Paint::default()
    };
    paint.shader = LinearGradient::new(
        SPoint::from_xy(0.0, 0.0),
        SPoint::from_xy(fw * 0.3, fh),
        vec![
            GradientStop::new(0.0, rgba(0x1d1714, 1.0)),
            GradientStop::new(1.0, rgba(0x0f0c0a, 1.0)),
        ],
        SpreadMode::Pad,
        STransform::identity(),
    )
    .unwrap();
    pix.fill_rect(full, &paint, STransform::identity(), None);
    for (x, y, r, c, a) in [
        (0.82, 1.05, 0.75, 0xd9631e, 0.30),
        (0.10, -0.10, 0.55, 0x8a3a12, 0.18),
    ] {
        if let Some(shader) = RadialGradient::new(
            SPoint::from_xy(fw * x, fh * y),
            0.0,
            SPoint::from_xy(fw * x, fh * y),
            fw * r,
            vec![
                GradientStop::new(0.0, rgba(c, a)),
                GradientStop::new(1.0, rgba(c, 0.0)),
            ],
            SpreadMode::Pad,
            STransform::identity(),
        ) {
            paint.shader = shader;
            pix.fill_rect(full, &paint, STransform::identity(), None);
        }
    }
    // The Ferrite mark, drawn opaque on its own layer and blended in faintly.
    let size = fh.min(fw) * 0.28;
    let side = (size * 1.4).ceil() as u32;
    if let Some(mut mark) = Pixmap::new(side, side) {
        let c = side as f32 / 2.0;
        canvas::draw_logo(
            &mut mark.as_mut(),
            c,
            c,
            size,
            Color::hex(0xd9631e),
            Color::hex(0x15110e),
        );
        pix.draw_pixmap(
            (fw / 2.0 - c) as i32,
            (fh * 0.46 - c) as i32,
            mark.as_ref(),
            &tiny_skia::PixmapPaint {
                opacity: 0.08,
                ..Default::default()
            },
            STransform::identity(),
            None,
        );
    }
    buffer_from(pix.data(), w, h)
}
