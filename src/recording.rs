//! Screen recording. Super+Shift+R starts recording the screen under the
//! pointer, with the computer's sound, to ~/Videos/Screen Recordings as WebM
//! (VP8 and Opus); the same keys, or Stop on the notification, end it.
//!
//! Frames are drawn the way screenshots are (pointer included), at most
//! 30 a second and only when the screen changed, and piped to ffmpeg, which
//! stamps each with the time it arrived. A writer thread keeps the
//! compositor from waiting on the encoder: when it falls behind, frames are
//! dropped rather than the desktop slowed down.

use std::io::Write;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{SyncSender, TrySendError, sync_channel};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use smithay::output::Output;
use smithay::reexports::calloop::channel::{Event, channel};

use crate::screenshot::{NoteAction, shell_quote};
use crate::state::Ferrite;

const FRAME: Duration = Duration::from_millis(33);

pub struct Recording {
    output: Output,
    size: (i32, i32),
    frames: Option<SyncSender<Vec<u8>>>,
    writer: Option<JoinHandle<()>>,
    child: Child,
    path: PathBuf,
    last: Option<Instant>,
    started: Instant,
    /// The "Recording" notification, closed when it stops.
    note: u32,
}

fn recordings_dir() -> PathBuf {
    let home = PathBuf::from(std::env::var_os("HOME").unwrap_or_else(|| "/tmp".into()));
    // XDG_VIDEOS_DIR, when xdg-user-dirs set it up.
    let videos = std::fs::read_to_string(home.join(".config/user-dirs.dirs"))
        .ok()
        .and_then(|t| {
            t.lines().find_map(|l| {
                let v = l.strip_prefix("XDG_VIDEOS_DIR=")?.trim_matches('"');
                Some(PathBuf::from(v.replace("$HOME", &home.to_string_lossy())))
            })
        })
        .unwrap_or_else(|| home.join("Videos"));
    videos.join("Screen Recordings")
}

/// ffmpeg reading raw RGBA frames on stdin (and the sound the computer
/// plays, through PipeWire's PulseAudio server, when `sound`).
fn ffmpeg(w: i32, h: i32, path: &std::path::Path, sound: bool) -> std::io::Result<Child> {
    let mut c = Command::new("ffmpeg");
    c.args(["-hide_banner", "-loglevel", "error", "-y"]);
    c.args(["-f", "rawvideo", "-pixel_format", "rgba"]);
    c.args(["-video_size", &format!("{w}x{h}")]);
    c.args(["-use_wallclock_as_timestamps", "1", "-i", "pipe:0"]);
    if sound {
        c.args([
            "-f",
            "pulse",
            "-use_wallclock_as_timestamps",
            "1",
            "-i",
            "@DEFAULT_MONITOR@",
            "-c:a",
            "libopus",
            "-b:a",
            "128k",
        ]);
    }
    c.args(["-c:v", "libvpx", "-deadline", "realtime", "-cpu-used", "8"]);
    c.args(["-b:v", "8M", "-threads", "4", "-pix_fmt", "yuv420p"]);
    // Frames come only when the screen changed: keep their times as they
    // are. The sound never ends by itself: stop with the video.
    c.args(["-fps_mode", "passthrough", "-shortest"]);
    c.arg(path);
    // What went wrong, if anything: ~/.cache/ferrite/recording.log.
    let log = std::env::var_os("HOME")
        .map(|h| PathBuf::from(h).join(".cache/ferrite"))
        .and_then(|d| {
            std::fs::create_dir_all(&d).ok()?;
            std::fs::File::create(d.join("recording.log")).ok()
        });
    c.stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(log.map(Stdio::from).unwrap_or_else(Stdio::null))
        .spawn()
}

impl Ferrite {
    pub fn toggle_recording(&mut self) {
        if self.recording.is_some() {
            self.stop_recording();
        } else {
            self.start_recording();
        }
    }

    fn start_recording(&mut self) {
        if self.locked() || self.udev.is_none() {
            return;
        }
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
        let Some(mode) = output.current_mode() else {
            return;
        };
        let size = output.current_transform().transform_size(mode.size);
        let (w, h) = (size.w, size.h);
        let dir = recordings_dir();
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join(
            chrono::Local::now()
                .format("Screen Recording %Y-%m-%d %H-%M-%S.webm")
                .to_string(),
        );
        // With the computer's sound; without it if that can't be opened.
        let mut child = None;
        for sound in [true, false] {
            match ffmpeg(w, h, &path, sound) {
                Ok(mut c) => {
                    std::thread::sleep(Duration::from_millis(300));
                    if matches!(c.try_wait(), Ok(None)) {
                        child = Some(c);
                        break;
                    }
                }
                Err(e) => tracing::warn!("ffmpeg: {e}"),
            }
        }
        let Some(mut child) = child else {
            self.internal_note(
                "Couldn't record the screen",
                "The video encoder (ffmpeg) didn't start.",
                "media-record",
                Vec::new(),
                false,
            );
            return;
        };
        let mut stdin = child.stdin.take().unwrap();
        // Two frames of slack; the compositor never waits for the encoder.
        let (tx, rx) = sync_channel::<Vec<u8>>(2);
        let writer = std::thread::spawn(move || {
            for frame in rx {
                if stdin.write_all(&frame).is_err() {
                    break;
                }
            }
            // Dropping stdin tells ffmpeg the video is complete.
        });
        self.internal_note_with(
            "Recording the screen",
            "Press Super+Shift+R again, or Stop, to finish.",
            "media-record",
            vec![("stop".into(), "Stop".into(), NoteAction::StopRecording)],
            None,
            false,
        );
        let note = crate::screenshot::NOTE_BASE + (self.internal_note_id & 0x0FFF_FFFF);
        self.recording = Some(Recording {
            output,
            size: (w, h),
            frames: Some(tx),
            writer: Some(writer),
            child,
            path,
            last: None,
            started: Instant::now(),
            note,
        });
        self.needs_redraw = true;
    }

    /// Called while drawing: hand the encoder the screen as it is now, at
    /// most every 33 ms.
    pub fn record_frame(&mut self) {
        let Some(rec) = self.recording.as_ref() else {
            return;
        };
        if rec.last.is_some_and(|l| l.elapsed() < FRAME) {
            return;
        }
        let output = rec.output.clone();
        let Some((px, w, h)) = self.capture_output_with(&output, true) else {
            return;
        };
        let Some(rec) = self.recording.as_mut() else {
            return;
        };
        if (w, h) != rec.size {
            return; // the screen changed resolution
        }
        rec.last = Some(Instant::now());
        if let Some(tx) = &rec.frames
            && let Err(TrySendError::Disconnected(_)) = tx.try_send(px)
        {
            // ffmpeg went away: finish with what there is.
            self.stop_recording();
        }
    }

    pub fn stop_recording(&mut self) {
        // The last look of the screen, so the video doesn't end early.
        if let Some(rec) = self.recording.as_mut() {
            rec.last = None;
        }
        self.record_frame();
        let Some(mut rec) = self.recording.take() else {
            return;
        };
        if let Some(shell) = self.shell.as_mut() {
            shell.close_note(rec.note);
        }
        self.note_actions.remove(&rec.note);
        drop(rec.frames.take());
        let seconds = rec.started.elapsed().as_secs();
        let (tx, rx) = channel::<bool>();
        let writer = rec.writer.take();
        let mut child = rec.child;
        // ffmpeg finishes the file in its own time; the note comes after.
        std::thread::spawn(move || {
            if let Some(w) = writer {
                let _ = w.join();
            }
            // The video has ended; give ffmpeg a few seconds to write the
            // end of the file, then ask it to (SIGINT finishes it cleanly).
            let deadline = Instant::now() + Duration::from_secs(5);
            while matches!(child.try_wait(), Ok(None)) && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(100));
            }
            if matches!(child.try_wait(), Ok(None)) {
                let _ = Command::new("kill")
                    .args(["-INT", &child.id().to_string()])
                    .status();
            }
            let ok = child
                .wait()
                .is_ok_and(|s| s.success() || s.code() == Some(255));
            let _ = tx.send(ok);
        });
        let path = rec.path;
        let _ = self
            .loop_handle
            .insert_source(rx, move |event, _, state: &mut Ferrite| {
                if let Event::Msg(ok) = event {
                    state.recording_saved(&path, ok, seconds);
                }
            });
        self.needs_redraw = true;
    }

    fn recording_saved(&mut self, path: &std::path::Path, ok: bool, seconds: u64) {
        if !ok || !path.exists() {
            self.internal_note(
                "The screen recording failed",
                "The video encoder stopped with an error.",
                "media-record",
                Vec::new(),
                false,
            );
            return;
        }
        let dir = path
            .parent()
            .map(|d| d.to_string_lossy().to_string())
            .unwrap_or_default();
        let shown = path
            .strip_prefix(
                std::env::var_os("HOME")
                    .map(PathBuf::from)
                    .unwrap_or_default(),
            )
            .map(|p| p.display().to_string())
            .unwrap_or_else(|_| path.display().to_string());
        self.internal_note(
            "Screen recording saved",
            &format!(
                "{}:{:02} long, saved to {shown}.",
                seconds / 60,
                seconds % 60
            ),
            "media-record",
            vec![
                (
                    "default".into(),
                    "Open".into(),
                    NoteAction::Run(format!(
                        "ferrite-media {}",
                        shell_quote(&path.to_string_lossy())
                    )),
                ),
                (
                    "folder".into(),
                    "Show in Files".into(),
                    NoteAction::Run(format!("ferrite-files {}", shell_quote(&dir))),
                ),
            ],
            false,
        );
    }
}
