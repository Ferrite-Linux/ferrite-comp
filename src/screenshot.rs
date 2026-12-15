//! Screenshots. Print saves the screen under the pointer; Shift+Print
//! freezes the screen and lets you drag out an area (a click takes the whole
//! screen, Esc cancels). Pictures go to ~/Pictures/Screenshots, onto the
//! clipboard as image/png, and a notification says where.

use std::path::PathBuf;
use std::sync::Arc;

use smithay::{
    backend::renderer::element::memory::MemoryRenderBuffer,
    utils::{Logical, Point, Rectangle},
    wayland::selection::data_device::set_data_device_selection,
};

use crate::notify::Note;
use crate::state::Ferrite;

/// Notifications from the compositor itself use ids from here up, apart
/// from the ones the D-Bus server hands out.
pub const NOTE_BASE: u32 = 0xF000_0000;

#[derive(Default)]
pub enum Shot {
    #[default]
    Idle,
    /// Take one at the next frame (after the key's own redraw).
    Requested { region: bool },
    /// The frozen screen, waiting for the user to pick an area.
    Selecting(Selecting),
}

pub struct Selecting {
    pub output: Rectangle<i32, Logical>,
    /// The frozen screen: straight RGBA, `w`×`h` physical pixels.
    pub pixels: Vec<u8>,
    pub w: i32,
    pub h: i32,
    pub start: Option<Point<f64, Logical>>,
    pub cur: Point<f64, Logical>,
    pub overlay: MemoryRenderBuffer,
    pub dirty: bool,
}

impl Selecting {
    /// The picked area in output-local logical pixels, if one is being dragged.
    pub fn area(&self) -> Option<Rectangle<i32, Logical>> {
        let s = self.start?;
        let (x0, x1) = (s.x.min(self.cur.x), s.x.max(self.cur.x));
        let (y0, y1) = (s.y.min(self.cur.y), s.y.max(self.cur.y));
        let o = self.output.loc.to_f64();
        let r = Rectangle::new(
            ((x0 - o.x).round() as i32, (y0 - o.y).round() as i32).into(),
            ((x1 - x0).round() as i32, (y1 - y0).round() as i32).into(),
        );
        (r.size.w >= 4 && r.size.h >= 4).then_some(r)
    }
}

/// Crop straight RGBA `src` (`w` wide) to `r`.
fn crop(src: &[u8], w: i32, r: Rectangle<i32, Logical>) -> Vec<u8> {
    let mut out = Vec::with_capacity((r.size.w * r.size.h * 4) as usize);
    for y in r.loc.y..r.loc.y + r.size.h {
        let a = ((y * w + r.loc.x) * 4) as usize;
        out.extend_from_slice(&src[a..a + (r.size.w * 4) as usize]);
    }
    out
}

fn screenshots_dir() -> PathBuf {
    let home = PathBuf::from(std::env::var_os("HOME").unwrap_or_else(|| "/tmp".into()));
    let cfg = std::fs::read_to_string(home.join(".config/user-dirs.dirs")).unwrap_or_default();
    let pictures = cfg
        .lines()
        .find_map(|l| l.strip_prefix("XDG_PICTURES_DIR="))
        .map(|v| {
            PathBuf::from(
                v.trim_matches('"')
                    .replace("$HOME", &home.to_string_lossy()),
            )
        })
        .unwrap_or_else(|| home.join("Pictures"));
    pictures.join("Screenshots")
}

fn encode_png(rgba: &[u8], w: u32, h: u32) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    {
        let mut enc = png::Encoder::new(&mut out, w, h);
        enc.set_color(png::ColorType::Rgba);
        enc.set_depth(png::BitDepth::Eight);
        enc.set_compression(png::Compression::Fast);
        let mut wr = enc.write_header().ok()?;
        wr.write_image_data(rgba).ok()?;
    }
    Some(out)
}

impl Ferrite {
    /// Print / Shift+Print.
    pub fn request_screenshot(&mut self, region: bool) {
        if self.locked() || !matches!(self.shot, Shot::Idle) {
            return;
        }
        self.shot = Shot::Requested { region };
        self.needs_redraw = true;
    }

    /// Called before drawing: grab the screen if a screenshot was asked for.
    pub fn take_requested_screenshot(&mut self) {
        let Shot::Requested { region } = std::mem::take(&mut self.shot) else {
            return;
        };
        let pos = self.seat.get_pointer().unwrap().current_location();
        let Some(output) = self
            .space
            .outputs()
            .find(|o| {
                self.space
                    .output_geometry(o)
                    .is_some_and(|g| g.to_f64().contains(pos))
            })
            .or_else(|| self.space.outputs().next())
            .cloned()
        else {
            return;
        };
        let Some(geo) = self.space.output_geometry(&output) else {
            return;
        };
        let Some((pixels, w, h)) = self.capture_output(&output) else {
            self.screenshot_note(
                "Couldn't take a screenshot",
                "The screen couldn't be read.",
                None,
            );
            return;
        };
        if region {
            let overlay = crate::shell::blank_buffer(w, h);
            self.shot = Shot::Selecting(Selecting {
                output: geo,
                pixels,
                w,
                h,
                start: None,
                cur: pos,
                overlay,
                dirty: true,
            });
        } else {
            self.save_screenshot(pixels, w as u32, h as u32);
        }
        self.needs_redraw = true;
    }

    pub fn selecting_screenshot(&self) -> bool {
        matches!(self.shot, Shot::Selecting(_))
    }

    pub fn screenshot_motion(&mut self, pos: Point<f64, Logical>) {
        if let Shot::Selecting(s) = &mut self.shot {
            s.cur = pos;
            s.dirty = true;
            self.needs_redraw = true;
        }
    }

    pub fn screenshot_button(&mut self, pressed: bool) {
        let Shot::Selecting(s) = &mut self.shot else {
            return;
        };
        let pos = self.seat.get_pointer().unwrap().current_location();
        if pressed {
            s.start = Some(pos);
            s.cur = pos;
            s.dirty = true;
        } else {
            self.finish_screenshot(true);
        }
        self.needs_redraw = true;
    }

    /// Enter (or releasing the button): save the area, or the whole screen
    /// if none was dragged. `ok` false cancels.
    pub fn finish_screenshot(&mut self, ok: bool) {
        let Shot::Selecting(s) = std::mem::take(&mut self.shot) else {
            return;
        };
        self.needs_redraw = true;
        if !ok {
            return;
        }
        // Logical to physical (outputs are scale 1 today, but be exact).
        let sx = s.w as f64 / s.output.size.w.max(1) as f64;
        let sy = s.h as f64 / s.output.size.h.max(1) as f64;
        match s.area() {
            Some(a) => {
                let r: Rectangle<i32, Logical> = Rectangle::new(
                    ((a.loc.x as f64 * sx) as i32, (a.loc.y as f64 * sy) as i32).into(),
                    ((a.size.w as f64 * sx) as i32, (a.size.h as f64 * sy) as i32).into(),
                );
                let r: Rectangle<i32, Logical> = Rectangle::new(
                    (r.loc.x.clamp(0, s.w - 1), r.loc.y.clamp(0, s.h - 1)).into(),
                    (
                        r.size.w.min(s.w - r.loc.x.clamp(0, s.w - 1)),
                        r.size.h.min(s.h - r.loc.y.clamp(0, s.h - 1)),
                    )
                        .into(),
                );
                let px = crop(&s.pixels, s.w, r);
                self.save_screenshot(px, r.size.w as u32, r.size.h as u32);
            }
            None => self.save_screenshot(s.pixels, s.w as u32, s.h as u32),
        }
    }

    fn save_screenshot(&mut self, rgba: Vec<u8>, w: u32, h: u32) {
        let Some(png) = encode_png(&rgba, w, h) else {
            self.screenshot_note(
                "Couldn't take a screenshot",
                "The picture couldn't be encoded.",
                None,
            );
            return;
        };
        let png = Arc::new(png);
        // Onto the clipboard straight away.
        set_data_device_selection(
            &self.display_handle,
            &self.seat,
            vec!["image/png".into()],
            Some(png.clone()),
        );
        let dir = screenshots_dir();
        let name = chrono::Local::now()
            .format("Screenshot %Y-%m-%d %H-%M-%S.png")
            .to_string();
        let path = dir.join(name);
        let saved =
            std::fs::create_dir_all(&dir).and_then(|_| std::fs::write(&path, png.as_slice()));
        match saved {
            Ok(()) => {
                let shown = path
                    .strip_prefix(
                        std::env::var_os("HOME")
                            .map(PathBuf::from)
                            .unwrap_or_default(),
                    )
                    .map(|p| p.display().to_string())
                    .unwrap_or_else(|_| path.display().to_string());
                self.screenshot_note(
                    "Screenshot taken",
                    &format!("Saved to {shown} and copied to the clipboard."),
                    Some(path),
                );
            }
            Err(e) => self.screenshot_note(
                "Screenshot copied",
                &format!("It's on the clipboard, but couldn't be saved: {e}"),
                None,
            ),
        }
    }

    fn screenshot_note(&mut self, summary: &str, body: &str, open: Option<PathBuf>) {
        let mut actions = Vec::new();
        if let Some(p) = open {
            let dir = p
                .parent()
                .map(|d| d.to_string_lossy().to_string())
                .unwrap_or_default();
            actions.push((
                "default".into(),
                "Open".into(),
                NoteAction::Run(format!(
                    "ferrite-images {}",
                    shell_quote(&p.to_string_lossy())
                )),
            ));
            actions.push((
                "folder".into(),
                "Show in Files".into(),
                NoteAction::Run(format!("ferrite-files {}", shell_quote(&dir))),
            ));
        }
        self.internal_note(summary, body, "camera-photo", actions, false);
    }

    /// Show a notification of the desktop's own. `actions` are (key,
    /// label, what to do); "default" is clicking the notification.
    pub fn internal_note(
        &mut self,
        summary: &str,
        body: &str,
        icon: &str,
        actions: Vec<(String, String, NoteAction)>,
        critical: bool,
    ) {
        let timeout = if critical { None } else { Some(6000) };
        self.internal_note_with(summary, body, icon, actions, timeout, critical);
    }

    /// Like [`Self::internal_note`], with the time on screen in ms (`None`:
    /// stays until the user closes it).
    pub fn internal_note_with(
        &mut self,
        summary: &str,
        body: &str,
        icon: &str,
        actions: Vec<(String, String, NoteAction)>,
        timeout: Option<u64>,
        critical: bool,
    ) {
        self.internal_note_id = self.internal_note_id.wrapping_add(1);
        let id = NOTE_BASE + (self.internal_note_id & 0x0FFF_FFFF);
        let labels = actions
            .iter()
            .map(|(k, l, _)| (k.clone(), l.clone()))
            .collect();
        if !actions.is_empty() {
            self.note_actions
                .insert(id, actions.into_iter().map(|(k, _, a)| (k, a)).collect());
        }
        let note = Note {
            id,
            app: "Ferrite".into(),
            icon: icon.into(),
            summary: summary.into(),
            body: body.into(),
            actions: labels,
            timeout,
            critical,
        };
        if let Some(shell) = self.shell.as_mut() {
            if self.config.notifications.do_not_disturb && !critical {
                shell.remember(note);
            } else {
                shell.notify(note);
            }
        }
        self.needs_redraw = true;
    }

    /// A click on one of our own notifications.
    pub fn internal_note_action(&mut self, id: u32, key: &str) {
        let Some(actions) = self.note_actions.remove(&id) else {
            return;
        };
        match actions.into_iter().find(|(k, _)| k == key).map(|(_, a)| a) {
            // An empty command is a button that only closes the note.
            Some(NoteAction::Run(cmd)) if cmd.is_empty() => {}
            Some(NoteAction::Run(cmd)) => crate::spawn(&cmd),
            Some(NoteAction::Eject(drive)) => self.sys(crate::sysstate::SysCmd::Eject(drive)),
            Some(NoteAction::StopRecording) => self.stop_recording(),
            None => {}
        }
    }
}

/// What clicking one of the desktop's own notifications does.
#[derive(Clone, Debug)]
pub enum NoteAction {
    Run(String),
    Eject(String),
    StopRecording,
}

pub fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// Write the clipboard's PNG to a client that pasted.
pub fn send_png(png: Arc<Vec<u8>>, fd: std::os::fd::OwnedFd) {
    std::thread::spawn(move || {
        use std::io::Write;
        let mut f = std::fs::File::from(fd);
        let _ = f.write_all(&png);
    });
}
