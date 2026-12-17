//! The panel's popups beyond the launcher: quick settings, the calendar
//! with notification history, tray menus, and the volume/brightness
//! indicator (OSD).

use chrono::{Datelike, Local, NaiveDate};
use ferrite_ui::theme::text;
use ferrite_ui::{Color, FontWeight, Glyph, Hue, Key, Rect, Ui, canvas, radius, space};

use crate::notify::Note;
use crate::shell::{Action, Clicks, Menu};
use crate::sysstate::{SysCmd, SysStatus, fmt_minutes};
use crate::tray::MenuEntry;

pub const QUICK_WIDTH: i32 = 372;
pub const CALENDAR_WIDTH: i32 = 352;
pub const TRAY_MENU_WIDTH: i32 = 260;
pub const OSD_SIZE: (i32, i32) = (300, 60);

const PAD: f32 = 14.0;
const TILE_H: f32 = 58.0;

pub fn quick_height(s: &SysStatus) -> i32 {
    let mut h =
        PAD * 2.0 + 36.0 + space::M + 44.0 + space::M + 3.0 * (TILE_H + space::S) - space::S;
    if s.playback.is_some() {
        h += 44.;
    }
    if s.brightness.is_some() {
        h += 44.0;
    }
    h as i32
}

pub fn calendar_height(history: usize) -> i32 {
    let shown = history.clamp(1, 4) as f32;
    (PAD * 2.0 + 34.0 + 22.0 + 6.0 * 34.0 + space::M + 1.0 + space::M + 26.0 + shown * 62.0 + 46.0)
        as i32
}

pub fn tray_menu_height(entries: &[MenuEntry]) -> i32 {
    let h: f32 = entries
        .iter()
        .map(|e| if e.separator { 9.0 } else { 32.0 })
        .sum();
    (h + 12.0).max(44.0) as i32
}

fn background(ui: &mut Ui) {
    let t = ui.theme.clone();
    let full = Rect::new(0.0, 0.0, ui.width(), ui.area.h);
    ui.fill(full, radius::XL, t.chrome.mix(t.surface, 0.5));
    ui.stroke(full, radius::XL, 1.0, t.border.mix(t.text, 0.06));
}

/// The volume icon for a level.
pub fn volume_glyph(v: Option<(f32, bool)>) -> Glyph {
    match v {
        None => Glyph::VolumeMute,
        Some((_, true)) => Glyph::VolumeMute,
        Some((v, _)) if v < 0.01 => Glyph::VolumeMute,
        Some((v, _)) if v < 0.5 => Glyph::VolumeLow,
        _ => Glyph::Volume,
    }
}

/// A horizontal slider; returns a new value while it's being dragged.
fn slider(ui: &mut Ui, clicks: &Clicks, r: Rect, value: f32, max: f32) -> Option<f32> {
    let t = ui.theme.clone();
    let track = Rect::new(r.x, r.y + r.h / 2.0 - 3.0, r.w, 6.0);
    let f = (value / max).clamp(0.0, 1.0);
    ui.fill(track, 3.0, t.track);
    let filled = Rect::new(track.x, track.y, (track.w * f).max(track.h), track.h);
    canvas::fill_rect_gradient_h(ui.pix, filled, 3.0, t.accent, t.accent_2);
    let knob = Rect::new(
        track.x + track.w * f - 9.0,
        r.y + r.h / 2.0 - 9.0,
        18.0,
        18.0,
    );
    ui.touch_drag(r, ferrite_ui::Drag::Sideways);
    let active = clicks.pressed_in(r) && (ui.input.down || ui.input.released);
    ui.shadow(knob, 9.0, ferrite_ui::elevation::LOW);
    ui.fill(knob, 9.0, Color::hex(0xffffff));
    if active || clicks.hovered(r) {
        ui.stroke(knob, 9.0, 2.0, t.accent.with_alpha(160));
    }
    if active && let Some(p) = clicks.pointer() {
        let v = ((p.0 - track.x) / track.w).clamp(0.0, 1.0) * max;
        if (v - value).abs() > 0.004 {
            return Some(v);
        }
    }
    None
}

fn round_button(ui: &mut Ui, clicks: &Clicks, r: Rect, g: Glyph, on: bool) -> bool {
    let t = ui.theme.clone();
    if on {
        ui.fill(r, r.h / 2.0, t.accent_subtle);
    } else if clicks.hovered(r) {
        ui.fill(r, r.h / 2.0, t.surface_hover);
    }
    ui.glyph(g, r.center(18.0, 18.0), if on { t.accent } else { t.text });
    clicks.clicked(r)
}

#[allow(clippy::too_many_arguments)]
fn tile(
    ui: &mut Ui,
    clicks: &Clicks,
    r: Rect,
    hue: Hue,
    g: Glyph,
    title: &str,
    sub: &str,
    on: bool,
    enabled: bool,
) -> bool {
    let t = ui.theme.clone();
    let hov = enabled && clicks.hovered(r);
    // On: the tile takes on its own colour (Wi-Fi teal, night light amber...)
    // with the glyph on a disc of it; off: a plain tile.
    let tint = hue.color();
    let bg = if on {
        t.surface.mix(tint, if hov { 0.3 } else { 0.22 })
    } else if hov {
        t.surface_hover
    } else {
        t.surface
    };
    ui.fill(r, radius::L, bg);
    if on {
        ui.stroke(r, radius::L, 1.0, tint.with_alpha(90));
    }
    let fg = if enabled { t.text } else { t.text_faint };
    let dim = t.text_dim;
    let disc = Rect::new(r.x + space::S + 2.0, r.y + (r.h - 30.0) / 2.0, 30.0, 30.0);
    if on {
        let (a, b) = hue.gradient();
        canvas::fill_rect_gradient(ui.pix, disc, 15.0, a, b);
    } else {
        ui.fill(
            disc,
            15.0,
            t.track.with_alpha(if t.dark { 255 } else { 160 }),
        );
    }
    ui.glyph(
        g,
        disc.center(17.0, 17.0),
        if on { Color::hex(0xffffff) } else { fg },
    );
    let x = r.x + space::M + 34.0;
    let w = r.w - (x - r.x) - space::S;
    if sub.is_empty() {
        ui.text_in(
            title,
            Rect::new(x, r.y, w, r.h),
            text::SMALL,
            FontWeight::Semibold,
            fg,
            false,
        );
    } else {
        ui.text_in(
            title,
            Rect::new(x, r.y + 10.0, w, 20.0),
            text::SMALL,
            FontWeight::Semibold,
            fg,
            false,
        );
        ui.text_in(
            sub,
            Rect::new(x, r.y + 29.0, w, 18.0),
            text::CAPTION,
            FontWeight::Regular,
            dim,
            false,
        );
    }
    enabled && clicks.clicked(r)
}

pub fn battery_text(s: &SysStatus) -> Option<String> {
    let b = s.battery.as_ref()?;
    Some(if b.full {
        format!("{:.0}% · Fully charged", b.percent)
    } else if b.charging {
        match b.minutes {
            Some(m) => format!("{:.0}% · Full in {}", b.percent, fmt_minutes(m)),
            None => format!("{:.0}% · Charging", b.percent),
        }
    } else {
        match b.minutes {
            Some(m) => format!("{:.0}% · {} left", b.percent, fmt_minutes(m)),
            None => format!("{:.0}%", b.percent),
        }
    })
}

pub fn draw_quick(
    ui: &mut Ui,
    clicks: &Clicks,
    s: &SysStatus,
    dnd: bool,
    night: bool,
    actions: &mut Vec<Action>,
    toggle: &mut Option<Option<Menu>>,
) {
    let t = ui.theme.clone();
    background(ui);
    let w = ui.width();
    let x = PAD;
    let iw = w - 2.0 * PAD;
    let mut y = PAD;

    // Battery, Settings and Lock.
    if let Some(bt) = battery_text(s) {
        let g = if s.battery.as_ref().is_some_and(|b| b.charging) {
            Glyph::BatteryCharging
        } else {
            Glyph::Battery
        };
        ui.glyph(g, Rect::new(x + 2.0, y + 8.0, 20.0, 20.0), t.text);
        ui.text_in(
            &bt,
            Rect::new(x + 30.0, y, iw - 120.0, 36.0),
            text::SMALL,
            FontWeight::Medium,
            t.text,
            false,
        );
    } else {
        ui.text_in(
            "Quick settings",
            Rect::new(x + 2.0, y, iw - 120.0, 36.0),
            text::SMALL,
            FontWeight::Semibold,
            t.text_dim,
            false,
        );
    }
    if round_button(
        ui,
        clicks,
        Rect::new(w - PAD - 36.0, y, 36.0, 36.0),
        Glyph::Lock,
        false,
    ) {
        actions.push(Action::Lock);
    }
    if round_button(
        ui,
        clicks,
        Rect::new(w - PAD - 76.0, y, 36.0, 36.0),
        Glyph::Gear,
        false,
    ) {
        actions.push(Action::Launch("ferrite-settings".into()));
    }
    y += 36.0 + space::M;

    if let Some((title, paused)) = &s.playback {
        ui.text_in(
            title,
            Rect::new(x, y, w - 2. * PAD - 126., 36.),
            text::BODY,
            FontWeight::Medium,
            t.text,
            false,
        );
        for (i, (method, glyph)) in [
            ("Previous", Glyph::SkipBack),
            (
                "PlayPause",
                if *paused { Glyph::Play } else { Glyph::Pause },
            ),
            ("Next", Glyph::SkipForward),
        ]
        .into_iter()
        .enumerate()
        {
            let button = Rect::new(w - PAD - 116. + 40. * i as f32, y, 36., 36.);
            if round_button(ui, clicks, button, glyph, i == 1) {
                actions.push(Action::Sys(SysCmd::NativeMedia(method)));
            }
        }
        y += 44.;
    }
    // Volume.
    let vol = s.volume;
    if round_button(
        ui,
        clicks,
        Rect::new(x, y + 4.0, 36.0, 36.0),
        volume_glyph(vol),
        false,
    ) && vol.is_some()
    {
        actions.push(Action::Sys(SysCmd::ToggleMute));
    }
    let sr = Rect::new(x + 48.0, y, iw - 48.0 - 40.0, 44.0);
    match vol {
        Some((v, muted)) => {
            if let Some(nv) = slider(ui, clicks, sr, if muted { 0.0 } else { v }, 1.0) {
                actions.push(Action::Sys(SysCmd::Volume(nv)));
            }
        }
        None => ui.text_in(
            "No sound output",
            sr,
            text::SMALL,
            FontWeight::Regular,
            t.text_faint,
            false,
        ),
    }
    if round_button(
        ui,
        clicks,
        Rect::new(w - PAD - 36.0, y + 4.0, 36.0, 36.0),
        Glyph::ChevronRight,
        false,
    ) {
        actions.push(Action::Launch("ferrite-settings sound".into()));
    }
    y += 44.0;
    if let Some(b) = s.brightness {
        ui.glyph(Glyph::Sun, Rect::new(x + 9.0, y + 13.0, 18.0, 18.0), t.text);
        if let Some(nb) = slider(
            ui,
            clicks,
            Rect::new(x + 48.0, y, iw - 48.0 - 40.0, 44.0),
            b,
            1.0,
        ) {
            actions.push(Action::Sys(SysCmd::Brightness(nb.max(0.02))));
        }
        y += 44.0;
    }
    y += space::M;

    // Tiles.
    let tw = (iw - space::S) / 2.0;
    let cell = |i: usize, y: f32| {
        Rect::new(
            x + (i % 2) as f32 * (tw + space::S),
            y + (i / 2) as f32 * (TILE_H + space::S),
            tw,
            TILE_H,
        )
    };
    let n = &s.net;
    let wifi_sub = if !n.has_wifi {
        if n.kind == "ethernet" {
            "Wired".to_string()
        } else {
            "No Wi-Fi".to_string()
        }
    } else if !n.wifi_enabled {
        "Off".into()
    } else if n.kind == "wifi" {
        n.name.clone()
    } else {
        "Not connected".into()
    };
    if tile(
        ui,
        clicks,
        cell(0, y),
        Hue::Teal,
        if n.wifi_enabled {
            Glyph::Wifi
        } else {
            Glyph::WifiOff
        },
        "Wi-Fi",
        &wifi_sub,
        n.has_wifi && n.wifi_enabled,
        n.has_wifi,
    ) {
        actions.push(Action::Sys(SysCmd::Wifi(!n.wifi_enabled)));
    }
    let (bt_on, bt_sub) = match s.bluetooth {
        None => (false, "Not available".to_string()),
        Some((false, _)) => (false, "Off".into()),
        Some((true, 0)) => (true, "On".into()),
        Some((true, c)) => (true, format!("{c} connected")),
    };
    if tile(
        ui,
        clicks,
        cell(1, y),
        Hue::Ocean,
        Glyph::Bluetooth,
        "Bluetooth",
        &bt_sub,
        bt_on,
        s.bluetooth.is_some(),
    ) {
        actions.push(Action::Sys(SysCmd::Bluetooth(!bt_on)));
    }
    if tile(
        ui,
        clicks,
        cell(2, y),
        Hue::Violet,
        if dnd { Glyph::BellOff } else { Glyph::Bell },
        "Do not disturb",
        if dnd { "On" } else { "Off" },
        dnd,
        true,
    ) {
        actions.push(Action::SetDnd(!dnd));
    }
    if tile(
        ui,
        clicks,
        cell(3, y),
        Hue::Amber,
        Glyph::Moon,
        "Night light",
        if night { "On" } else { "Off" },
        night,
        true,
    ) {
        actions.push(Action::SetNightLight(!night));
    }
    let (prof_sub, prof_on) = match &s.profile {
        Some((p, _)) => (
            ferrite_sys::power::profile_label(p).to_string(),
            p != "balanced",
        ),
        None => ("Not available".into(), false),
    };
    if tile(
        ui,
        clicks,
        cell(4, y),
        Hue::Moss,
        Glyph::Gauge,
        "Power mode",
        &prof_sub,
        prof_on,
        s.profile.is_some(),
    ) && let Some((p, all)) = &s.profile
        && !all.is_empty()
    {
        let i = all
            .iter()
            .position(|x| x == p)
            .map(|i| (i + 1) % all.len())
            .unwrap_or(0);
        actions.push(Action::Sys(SysCmd::Profile(all[i].clone())));
    }
    if tile(
        ui,
        clicks,
        cell(5, y),
        Hue::Rose,
        if s.mic_muted {
            Glyph::MicOff
        } else {
            Glyph::Mic
        },
        "Microphone",
        if s.mic_muted { "Muted" } else { "On" },
        !s.mic_muted && s.volume.is_some(),
        s.volume.is_some(),
    ) {
        actions.push(Action::Sys(SysCmd::ToggleMicMute));
    }
    if ui.input.keys.contains(&Key::Escape) {
        *toggle = Some(None);
    }
}

/// One remembered notification.
pub struct Past {
    pub note: Note,
    pub when: chrono::DateTime<Local>,
}

fn ago(when: &chrono::DateTime<Local>) -> String {
    let m = (Local::now() - *when).num_minutes();
    match m {
        ..1 => "now".into(),
        1..60 => format!("{m} min ago"),
        60..1440 => when.format("%H:%M").to_string(),
        _ => when.format("%-d %b").to_string(),
    }
}

#[allow(clippy::too_many_arguments)]
pub fn draw_calendar(
    ui: &mut Ui,
    clicks: &Clicks,
    history: &mut Vec<Past>,
    month_offset: &mut i32,
    dnd: bool,
    actions: &mut Vec<Action>,
    toggle: &mut Option<Option<Menu>>,
) {
    let t = ui.theme.clone();
    background(ui);
    let w = ui.width();
    let h = ui.area.h;
    let x = PAD;
    let iw = w - 2.0 * PAD;
    let mut y = PAD;

    // Month header.
    let today = Local::now().date_naive();
    let base = NaiveDate::from_ymd_opt(today.year(), today.month(), 1).unwrap();
    let months = base.year() * 12 + base.month0() as i32 + *month_offset;
    let first = NaiveDate::from_ymd_opt(months.div_euclid(12), months.rem_euclid(12) as u32 + 1, 1)
        .unwrap();
    ui.text_in(
        &first.format("%B %Y").to_string(),
        Rect::new(x + 4.0, y, iw - 120.0, 32.0),
        text::BODY,
        FontWeight::Semibold,
        t.text,
        false,
    );
    if round_button(
        ui,
        clicks,
        Rect::new(w - PAD - 32.0, y, 32.0, 32.0),
        Glyph::ChevronRight,
        false,
    ) {
        *month_offset += 1;
    }
    if round_button(
        ui,
        clicks,
        Rect::new(w - PAD - 68.0, y, 32.0, 32.0),
        Glyph::ChevronLeft,
        false,
    ) {
        *month_offset -= 1;
    }
    if *month_offset != 0 {
        let r = Rect::new(w - PAD - 136.0, y + 2.0, 62.0, 28.0);
        if clicks.hovered(r) {
            ui.fill(r, 14.0, t.surface_hover);
        }
        ui.text_center("Today", r, text::SMALL, FontWeight::Medium, t.accent);
        if clicks.clicked(r) {
            *month_offset = 0;
        }
    }
    y += 34.0;
    let cw = iw / 7.0;
    for (i, d) in ["Mo", "Tu", "We", "Th", "Fr", "Sa", "Su"]
        .iter()
        .enumerate()
    {
        ui.text_center(
            d,
            Rect::new(x + i as f32 * cw, y, cw, 20.0),
            text::CAPTION,
            FontWeight::Medium,
            t.text_faint,
        );
    }
    y += 22.0;
    let lead = first.weekday().num_days_from_monday() as i64;
    let start = first - chrono::Duration::days(lead);
    for row in 0..6 {
        for col in 0..7 {
            let day = start + chrono::Duration::days(row * 7 + col);
            let r = Rect::new(x + col as f32 * cw, y + row as f32 * 34.0, cw, 34.0);
            let inside = day.month() == first.month();
            let is_today = day == today;
            if is_today {
                ui.fill(r.center(30.0, 30.0), 15.0, t.accent);
            }
            let color = if is_today {
                t.on_accent
            } else if !inside {
                t.text_faint
            } else if col >= 5 {
                t.text_dim
            } else {
                t.text
            };
            ui.text_center(
                &day.day().to_string(),
                r,
                text::SMALL,
                if is_today {
                    FontWeight::Semibold
                } else {
                    FontWeight::Regular
                },
                color,
            );
        }
    }
    y += 6.0 * 34.0 + space::M;
    ui.fill(Rect::new(x, y, iw, 1.0), 0.0, t.separator);
    y += 1.0 + space::M;

    // Notifications.
    ui.text_in(
        "Notifications",
        Rect::new(x + 4.0, y, iw - 80.0, 22.0),
        text::SMALL,
        FontWeight::Semibold,
        t.text_dim,
        false,
    );
    if !history.is_empty() {
        let r = Rect::new(w - PAD - 56.0, y - 2.0, 56.0, 26.0);
        if clicks.hovered(r) {
            ui.fill(r, 13.0, t.surface_hover);
        }
        ui.text_center("Clear", r, text::SMALL, FontWeight::Medium, t.accent);
        if clicks.clicked(r) {
            history.clear();
        }
    }
    y += 26.0;
    let bottom = h - PAD - 40.0;
    if history.is_empty() {
        ui.text_center(
            "No notifications",
            Rect::new(x, y, iw, 56.0),
            text::SMALL,
            FontWeight::Regular,
            t.text_faint,
        );
    }
    let mut remove = None;
    for (i, p) in history.iter().enumerate() {
        if y + 56.0 > bottom {
            break;
        }
        let r = Rect::new(x, y, iw, 56.0);
        ui.fill(
            r,
            radius::M,
            if clicks.hovered(r) {
                t.surface_hover
            } else {
                t.surface
            },
        );
        let title = if p.note.summary.is_empty() {
            p.note.app.clone()
        } else {
            p.note.summary.clone()
        };
        let when = ago(&p.when);
        let (ww, _) = ui.measure(&when, text::CAPTION, FontWeight::Regular);
        ui.text_in(
            &title,
            Rect::new(r.x + space::M, r.y + 8.0, r.w - ww - 3.0 * space::M, 20.0),
            text::SMALL,
            FontWeight::Semibold,
            t.text,
            false,
        );
        ui.draw_text(
            &when,
            r.right() - space::M - ww,
            r.y + 10.0,
            text::CAPTION,
            FontWeight::Regular,
            t.text_faint,
        );
        let body = if p.note.body.is_empty() {
            p.note.app.clone()
        } else {
            p.note.body.replace('\n', " ")
        };
        ui.text_in(
            &body,
            Rect::new(r.x + space::M, r.y + 29.0, r.w - 2.0 * space::M, 18.0),
            text::CAPTION,
            FontWeight::Regular,
            t.text_dim,
            false,
        );
        if clicks.clicked(r) {
            if p.note.actions.iter().any(|(k, _)| k == "default") {
                actions.push(Action::NoteInvoked(p.note.id, "default".into()));
                *toggle = Some(None);
            }
            remove = Some(i);
        }
        y += 62.0;
    }
    if let Some(i) = remove {
        history.remove(i);
    }
    // Do not disturb.
    let r = Rect::new(x, h - PAD - 36.0, iw, 36.0);
    ui.glyph(
        if dnd { Glyph::BellOff } else { Glyph::Bell },
        Rect::new(r.x + 6.0, r.y + 9.0, 18.0, 18.0),
        t.text_dim,
    );
    ui.text_in(
        "Do not disturb",
        Rect::new(r.x + 34.0, r.y, 200.0, r.h),
        text::SMALL,
        FontWeight::Medium,
        t.text,
        false,
    );
    let sw = Rect::new(r.right() - 46.0, r.y + 7.0, 42.0, 22.0);
    ui.fill(sw, 11.0, if dnd { t.accent } else { t.surface_active });
    ui.fill(
        Rect::new(
            if dnd { sw.right() - 20.0 } else { sw.x + 2.0 },
            sw.y + 2.0,
            18.0,
            18.0,
        ),
        9.0,
        Color::hex(0xffffff),
    );
    if clicks.clicked(r) {
        actions.push(Action::SetDnd(!dnd));
    }
    if ui.input.keys.contains(&Key::Escape) {
        *toggle = Some(None);
    }
}

pub fn draw_tray_menu(
    ui: &mut Ui,
    clicks: &Clicks,
    id: &str,
    entries: &[MenuEntry],
    actions: &mut Vec<Action>,
    toggle: &mut Option<Option<Menu>>,
) {
    let t = ui.theme.clone();
    background(ui);
    let w = ui.width();
    let mut y = 6.0;
    if entries.is_empty() {
        ui.text_center(
            "Nothing here",
            Rect::new(0.0, 0.0, w, ui.area.h),
            text::SMALL,
            FontWeight::Regular,
            t.text_faint,
        );
    }
    for e in entries {
        if e.separator {
            ui.fill(
                Rect::new(space::M, y + 4.0, w - 2.0 * space::M, 1.0),
                0.0,
                t.separator,
            );
            y += 9.0;
            continue;
        }
        let r = Rect::new(6.0, y, w - 12.0, 32.0);
        let hov = e.enabled && clicks.hovered(r);
        if hov {
            ui.fill(r, radius::S, t.surface_hover);
        }
        let indent = e.depth as f32 * 14.0;
        if e.checked == Some(true) {
            ui.glyph(
                Glyph::Check,
                Rect::new(r.x + 8.0 + indent, r.y + 8.0, 16.0, 16.0),
                t.accent,
            );
        }
        let tx = r.x + 32.0 + indent;
        ui.text_in(
            &e.label,
            Rect::new(tx, r.y, r.right() - tx - 8.0, r.h),
            text::SMALL,
            FontWeight::Regular,
            if e.enabled { t.text } else { t.text_faint },
            false,
        );
        if hov && clicks.clicked(r) {
            actions.push(Action::TrayMenuClicked(id.to_string(), e.id));
            *toggle = Some(None);
        }
        y += 32.0;
    }
    if ui.input.keys.contains(&Key::Escape) {
        *toggle = Some(None);
    }
}

/// The volume/brightness indicator: an icon and a level bar, or a label.
#[derive(Clone, Debug, PartialEq)]
pub struct Osd {
    pub glyph: Glyph,
    pub level: Option<f32>,
    pub label: String,
}

pub fn draw_osd(ui: &mut Ui, osd: &Osd) {
    let t = ui.theme.clone();
    let w = ui.width();
    let h = ui.area.h;
    let full = Rect::new(0.0, 0.0, w, h);
    ui.fill(full, h / 2.0, t.chrome.mix(t.surface, 0.6));
    ui.stroke(full, h / 2.0, 1.0, t.border.mix(t.text, 0.08));
    ui.glyph(
        osd.glyph,
        Rect::new(22.0, (h - 22.0) / 2.0, 22.0, 22.0),
        t.text,
    );
    match osd.level {
        Some(l) => {
            let bar = Rect::new(60.0, h / 2.0 - 3.0, w - 60.0 - 64.0, 6.0);
            ui.fill(bar, 3.0, t.surface_active);
            ui.fill(
                Rect::new(bar.x, bar.y, bar.w * l.clamp(0.0, 1.0), bar.h),
                3.0,
                t.accent,
            );
            ui.text_in(
                &format!("{:.0}", l * 100.0),
                Rect::new(w - 56.0, 0.0, 36.0, h),
                text::SMALL,
                FontWeight::Semibold,
                t.text,
                true,
            );
        }
        None => ui.text_in(
            &osd.label,
            Rect::new(60.0, 0.0, w - 80.0, h),
            text::BODY,
            FontWeight::Medium,
            t.text,
            false,
        ),
    }
}
