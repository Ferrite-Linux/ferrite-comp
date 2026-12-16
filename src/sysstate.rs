//! The system as the panel shows it (sound, network, battery, Bluetooth,
//! brightness, power mode), kept current by a thread that polls, and the
//! changes the user makes from quick settings and the media keys, carried
//! out on another thread so the desktop never waits for them.
//!
//! Also here: plugged-in drives get mounted (with a notification), the
//! battery warns when low, and captive portals ask to be signed in to.

use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender as StdSender, channel as std_channel};
use std::time::{Duration, Instant};

use ferrite_sys::{audio, bluetooth, drives, net, power};
use smithay::reexports::calloop::channel::{Event, Sender, channel};

use crate::state::Ferrite;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct SysStatus {
    /// (0..1.5, muted) of the default output; None without sound.
    pub volume: Option<(f32, bool)>,
    pub output_name: String,
    pub mic_muted: bool,
    pub brightness: Option<f32>,
    pub battery: Option<power::Battery>,
    pub on_ac: bool,
    pub net: net::Status,
    /// (powered, connected devices); None without Bluetooth.
    pub bluetooth: Option<(bool, usize)>,
    pub playback: Option<(String, bool)>,
    pub profile: Option<(String, Vec<String>)>,
}

#[derive(Debug)]
pub enum SysCmd {
    Volume(f32),
    VolumeStep(f32),
    ToggleMute,
    ToggleMicMute,
    Brightness(f32),
    BrightnessStep(f32),
    Wifi(bool),
    Bluetooth(bool),
    Profile(String),
    /// MPRIS: "PlayPause", "Next", "Previous".
    Media(&'static str),
    NativeMedia(&'static str),
    Eject(String),
}

pub enum SysEvent {
    Status(SysStatus),
    Mounted(Result<drives::Mounted, String>),
    Failed(String),
}

/// Hands commands to the worker thread.
pub struct Sys {
    tx: StdSender<SysCmd>,
}

impl Sys {
    pub fn send(&self, c: SysCmd) {
        let _ = self.tx.send(c);
    }
}

fn gather() -> SysStatus {
    let audio = audio::status().unwrap_or_default();
    SysStatus {
        volume: audio::volume(),
        output_name: audio.output().map(|d| d.name.clone()).unwrap_or_default(),
        mic_muted: audio::mic_muted(),
        brightness: power::brightness(),
        battery: power::battery(),
        on_ac: power::on_ac(),
        net: net::status().unwrap_or_default(),
        bluetooth: bluetooth::state()
            .ok()
            .flatten()
            .map(|(a, d)| (a.powered, d.iter().filter(|d| d.connected).count())),
        profile: power::profiles(),
        playback: playback(),
    }
}

fn native(method: &str) -> Option<zbus::Message> {
    let bus = zbus::blocking::connection::Builder::session()
        .ok()?
        .method_timeout(Duration::from_millis(450))
        .build()
        .ok()?;
    bus.call_method(
        Some("org.ferrite.Media"),
        "/org/ferrite/Media",
        Some("org.ferrite.Media"),
        method,
        &(),
    )
    .ok()
}
fn playback() -> Option<(String, bool)> {
    native("Status")?
        .body()
        .deserialize::<(String, bool)>()
        .ok()
        .filter(|(title, _)| !title.is_empty())
}
/// Tell the first playing (or any) media player to play/pause, skip…
fn media(method: &str) {
    let Ok(conn) = zbus::blocking::Connection::session() else {
        return;
    };
    let Ok(r) = conn.call_method(
        Some("org.freedesktop.DBus"),
        "/org/freedesktop/DBus",
        Some("org.freedesktop.DBus"),
        "ListNames",
        &(),
    ) else {
        return;
    };
    let names: Vec<String> = r.body().deserialize().unwrap_or_default();
    let players: Vec<&String> = names
        .iter()
        .filter(|n| n.starts_with("org.mpris.MediaPlayer2."))
        .collect();
    let playing = players.iter().find(|p| {
        conn.call_method(
            Some(p.as_str()),
            "/org/mpris/MediaPlayer2",
            Some("org.freedesktop.DBus.Properties"),
            "Get",
            &("org.mpris.MediaPlayer2.Player", "PlaybackStatus"),
        )
        .ok()
        .and_then(|r| r.body().deserialize::<zbus::zvariant::OwnedValue>().ok())
        .and_then(|v| String::try_from(v).ok())
        .is_some_and(|s| s == "Playing")
    });
    if let Some(p) = playing.or(players.first()) {
        let _ = conn.call_method(
            Some(p.as_str()),
            "/org/mpris/MediaPlayer2",
            Some("org.mpris.MediaPlayer2.Player"),
            method,
            &(),
        );
    }
}

pub fn start(state: &mut Ferrite) {
    let (ev_tx, ev_rx) = channel::<SysEvent>();
    let (cmd_tx, cmd_rx) = std_channel::<SysCmd>();
    let (poke_tx, poke_rx) = std_channel::<()>();

    // Poller: every few seconds, or right after a change.
    let tx = ev_tx.clone();
    std::thread::spawn(move || {
        let mut last = SysStatus::default();
        loop {
            let s = gather();
            if s != last {
                last = s.clone();
                if tx.send(SysEvent::Status(s)).is_err() {
                    return;
                }
            }
            match poke_rx.recv_timeout(Duration::from_secs(3)) {
                Ok(()) => while poke_rx.try_recv().is_ok() {},
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return,
            }
        }
    });

    // Worker: carry out changes, newest slider value only.
    let tx = ev_tx.clone();
    std::thread::spawn(move || worker(cmd_rx, poke_tx, tx));

    // Drives plugged in.
    let tx = ev_tx.clone();
    std::thread::spawn(move || {
        if let Err(e) = drives::watch(|m| {
            let _ = tx.send(SysEvent::Mounted(m));
        }) {
            tracing::warn!("drive watcher: {e}");
        }
    });

    let _ = state.loop_handle.insert_source(ev_rx, |e, _, state| {
        if let Event::Msg(m) = e {
            state.on_sys_event(m);
        }
    });
    state.sys = Some(Sys { tx: cmd_tx });
}

fn worker(rx: Receiver<SysCmd>, poke: StdSender<()>, tx: Sender<SysEvent>) {
    while let Ok(mut cmd) = rx.recv() {
        // Dragging a slider sends many values: only the last one matters.
        while let Ok(next) = rx.try_recv() {
            let same = std::mem::discriminant(&next) == std::mem::discriminant(&cmd)
                && matches!(cmd, SysCmd::Volume(_) | SysCmd::Brightness(_));
            if !same {
                run(cmd, &tx);
            }
            cmd = next;
        }
        run(cmd, &tx);
        let _ = poke.send(());
    }
}

fn run(cmd: SysCmd, tx: &Sender<SysEvent>) {
    let r = match cmd {
        SysCmd::Volume(v) => audio::set_volume(v),
        SysCmd::VolumeStep(s) => audio::change_volume(s),
        SysCmd::ToggleMute => audio::toggle_mute(),
        SysCmd::ToggleMicMute => audio::toggle_mic_mute(),
        SysCmd::Brightness(v) => power::set_brightness(v),
        SysCmd::BrightnessStep(s) => power::change_brightness(s),
        SysCmd::Wifi(on) => net::set_wifi(on),
        SysCmd::Bluetooth(on) => match bluetooth::state() {
            Ok(Some((a, _))) => bluetooth::set_powered(&a.path, on),
            Ok(None) => Err("There's no Bluetooth on this computer.".into()),
            Err(e) => Err(e),
        },
        SysCmd::Profile(p) => power::set_profile(&p),
        SysCmd::NativeMedia(m) => native(m)
            .map(|_| ())
            .ok_or_else(|| "Media is unavailable.".to_string()),
        SysCmd::Media(m) => {
            if playback().is_some() && native(m).is_some() {
                return;
            }
            media(m);
            Ok(())
        }
        SysCmd::Eject(d) => drives::eject(&d),
    };
    if let Err(e) = r {
        tracing::warn!("system change failed: {e}");
        let _ = tx.send(SysEvent::Failed(e));
    }
}

/// What the desktop remembers between status updates, for warnings.
#[derive(Default)]
pub struct Watch {
    pub warned_low: bool,
    pub warned_critical: bool,
    pub portal_noted: bool,
    pub last_usage_check: Option<Instant>,
    pub warned_time: bool,
}

impl Ferrite {
    pub fn on_sys_event(&mut self, e: SysEvent) {
        match e {
            SysEvent::Status(s) => {
                self.battery_warnings(&s);
                if s.net.connectivity == "portal" && !self.watch.portal_noted {
                    self.watch.portal_noted = true;
                    let url = net::portal_url();
                    self.internal_note(
                        "Sign in to the network",
                        &format!(
                            "{} asks you to sign in before you can use the internet.",
                            if s.net.name.is_empty() {
                                "This network"
                            } else {
                                &s.net.name
                            }
                        ),
                        "network-wireless",
                        vec![(
                            "default".into(),
                            "Sign in".into(),
                            crate::screenshot::NoteAction::Run(format!(
                                "xdg-open {}",
                                crate::screenshot::shell_quote(&url)
                            )),
                        )],
                        false,
                    );
                } else if s.net.connectivity == "full" {
                    self.watch.portal_noted = false;
                }
                if let Some(shell) = self.shell.as_mut() {
                    shell.set_status(s);
                }
            }
            SysEvent::Mounted(Ok(m)) => {
                let q = crate::screenshot::shell_quote(&m.mount_point);
                self.internal_note(
                    &m.label,
                    "This drive is ready to use.",
                    "drive-removable-media",
                    vec![
                        (
                            "default".into(),
                            "Open".into(),
                            crate::screenshot::NoteAction::Run(format!("ferrite-files {q}")),
                        ),
                        (
                            "eject".into(),
                            "Eject".into(),
                            crate::screenshot::NoteAction::Eject(m.drive.clone()),
                        ),
                    ],
                    false,
                );
            }
            SysEvent::Mounted(Err(e)) | SysEvent::Failed(e) => {
                self.internal_note("That didn't work", &e, "dialog-warning", Vec::new(), false);
            }
        }
        self.needs_redraw = true;
    }

    fn battery_warnings(&mut self, s: &SysStatus) {
        let Some(b) = &s.battery else { return };
        if b.charging || s.on_ac {
            self.watch.warned_low = false;
            self.watch.warned_critical = false;
            return;
        }
        let left = b
            .minutes
            .map(|m| format!(" About {} left.", fmt_minutes(m)))
            .unwrap_or_default();
        if b.percent <= 5.0 && !self.watch.warned_critical {
            self.watch.warned_critical = true;
            self.internal_note(
                "Battery almost empty",
                &format!(
                    "{:.0}% left. Plug in now; the computer will turn itself off soon.",
                    b.percent
                ),
                "battery-caution",
                Vec::new(),
                true,
            );
        } else if b.percent <= 10.0 && !self.watch.warned_low {
            self.watch.warned_low = true;
            self.internal_note(
                "Battery low",
                &format!("{:.0}% left.{left}", b.percent),
                "battery-low",
                Vec::new(),
                false,
            );
        }
    }

    /// Quick settings and keys ask for a change.
    pub fn sys(&mut self, c: SysCmd) {
        if let Some(sys) = self.sys.as_ref() {
            sys.send(c);
        }
    }
}

pub fn fmt_minutes(m: u32) -> String {
    match (m / 60, m % 60) {
        (0, m) => format!("{m} min"),
        (h, 0) => format!("{h} h"),
        (h, m) => format!("{h} h {m} min"),
    }
}
