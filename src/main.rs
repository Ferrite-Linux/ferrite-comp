//! ferrite-comp: Ferrite's Wayland compositor, built on Smithay.
//!
//!   ferrite-comp --desktop            the Ferrite desktop (a login session)
//!   ferrite-comp [-- COMMAND ARGS...]  kiosk: one fullscreen app (installer, greeter)
//!
//! Runs on the DRM/KMS device of the current seat (start it from a VT or a
//! systemd unit with a logind session). COMMAND is started once the Wayland
//! socket is up, with WAYLAND_DISPLAY set; when it exits, so does the
//! compositor (this is how the installer and greeter sessions work).
//!
//! Shortcuts are listed in input.rs.

mod anim;
mod apps;
mod cursor;
mod cursor_theme;
mod desktop;
mod gestures;
mod handlers;
mod input;
mod keys;
mod notify;
mod osk;
mod pam;
mod pen;
mod quick;
mod recording;
mod screenshot;
mod shell;
mod speech;
mod state;
mod sysstate;
mod text_input;
mod touch;
mod tray;
mod udev;
mod wm;
mod workspaces;
mod xwayland;

use std::os::unix::process::CommandExt;
use std::process::Command;
use std::time::Duration;

use smithay::reexports::{calloop::EventLoop, wayland_server::Display};

use state::Ferrite;

/// Desktop background, the theme's `bg` (0x15110e).
pub const BACKGROUND: [f32; 4] = [
    0x15 as f32 / 255.0,
    0x11 as f32 / 255.0,
    0x0e as f32 / 255.0,
    1.0,
];

/// The terminal the desktop opens (Super+Enter, Terminal=true apps).
pub const TERMINAL: &str = "alacritty";

/// Start a program for the user, detached from the compositor.
pub fn spawn(cmd: &str) {
    tracing::info!("starting {cmd}");
    match Command::new("/bin/sh")
        .arg("-c")
        .arg(cmd)
        .process_group(0)
        .spawn()
    {
        // Reap it when it exits.
        Ok(mut child) => {
            std::thread::spawn(move || child.wait());
        }
        Err(e) => tracing::warn!("could not start {cmd}: {e}"),
    }
}

/// KEY=VALUE lines from ~/.config/environment.d/*.conf.
fn user_environment() -> Vec<(String, String)> {
    let Some(home) = std::env::var_os("HOME") else {
        return Vec::new();
    };
    let dir = std::path::Path::new(&home).join(".config/environment.d");
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut files: Vec<_> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|e| e == "conf"))
        .collect();
    files.sort();
    let mut out = Vec::new();
    for f in files {
        for line in std::fs::read_to_string(f).unwrap_or_default().lines() {
            let line = line.trim();
            if line.starts_with('#') {
                continue;
            }
            if let Some((k, v)) = line.split_once('=')
                && !k.trim().is_empty()
                && k.trim()
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '_')
            {
                out.push((k.trim().to_string(), v.trim().trim_matches('"').to_string()));
            }
        }
    }
    out
}

fn main() {
    let filter =
        tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into());
    tracing_subscriber::fmt().with_env_filter(filter).init();

    let mut args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().is_some_and(|a| a == "--screenshot") {
        // Render the shell offscreen (no display needed) for design review.
        let dir = args.get(1).cloned().unwrap_or_else(|| ".".into());
        if let Err(e) = shell::screenshots(std::path::Path::new(&dir)) {
            eprintln!("ferrite-comp: {e}");
            std::process::exit(1);
        }
        return;
    }
    let desktop = args.first().is_some_and(|a| a == "--desktop");
    if desktop {
        args.remove(0);
    }
    let command: Vec<String> = match args.iter().position(|a| a == "--") {
        Some(i) => args[i + 1..].to_vec(),
        None if args.is_empty() => Vec::new(),
        None => {
            eprintln!("usage: ferrite-comp [--desktop] [-- COMMAND ARGS...]");
            std::process::exit(2);
        }
    };

    let mut event_loop: EventLoop<'static, Ferrite> = EventLoop::try_new().expect("event loop");
    let display: Display<Ferrite> = Display::new().expect("wayland display");
    let mut state = Ferrite::new(
        display,
        event_loop.handle(),
        event_loop.get_signal(),
        desktop,
    );

    if let Err(e) = udev::run(&mut event_loop, &mut state) {
        tracing::error!("could not start: {e}");
        std::process::exit(1);
    }
    tracing::info!("listening on {}", state.socket_name.to_string_lossy());

    // Everything we start talks Wayland to us.
    // Safety: single-threaded so far; nothing else reads the environment concurrently.
    unsafe {
        std::env::set_var("WAYLAND_DISPLAY", &state.socket_name);
        std::env::set_var("XDG_SESSION_TYPE", "wayland");
        if desktop {
            std::env::set_var("XDG_CURRENT_DESKTOP", "Ferrite");
            std::env::set_var("XDG_SESSION_DESKTOP", "ferrite");
            std::env::set_var("MOZ_ENABLE_WAYLAND", "1");
            std::env::set_var("QT_QPA_PLATFORM", "wayland;xcb");
            std::env::set_var("SDL_VIDEODRIVER", "wayland");
            std::env::set_var("_JAVA_AWT_WM_NONREPARENTING", "1");
            // Other toolkits' pointers at the size of ours, and in our style.
            let cfg = ferrite_config::Config::load();
            let px = (20.0 * cfg.accessibility.cursor_size.clamp(1.0, 3.0)).round() as u32;
            std::env::set_var("XCURSOR_SIZE", px.to_string());
            std::env::set_var("XCURSOR_THEME", cursor_theme::NAME);
            std::env::set_var(
                "GTK_THEME",
                if cfg.light() {
                    "Adwaita"
                } else {
                    "Adwaita:dark"
                },
            );
            // Proxy settings (Settings → Network) for the apps we start.
            for (k, v) in user_environment() {
                std::env::set_var(k, v);
            }
        }
    }
    if !desktop && let Some(look) = ferrite_config::LoginLook::latest() {
        // The login screen's pointer has the colour of its user's desktop.
        state.config = look.config();
        state.update_cursors();
    }
    if desktop {
        cursor_theme::update(state.config.accent());
        state.publish_look();
        xwayland::start(&mut state);
        notify::start(&mut state);
        sysstate::start(&mut state);
        tray::start(&mut state);
        state.load_restrictions();
        state.tick_night_light();
        if state.restrictions.is_none()
            && !ferrite_config::Config::path()
                .with_file_name("welcomed")
                .exists()
        {
            spawn("ferrite-settings welcome");
        }
        // Let D-Bus activated and systemd --user services find the display.
        spawn(
            "dbus-update-activation-environment --systemd WAYLAND_DISPLAY XDG_CURRENT_DESKTOP \
             XDG_SESSION_TYPE XDG_SESSION_DESKTOP XCURSOR_THEME XCURSOR_SIZE 2>/dev/null; \
             systemctl --user start ferrite-session.target",
        );
        // The polkit agent (password prompts for admin actions); started
        // again if it ever stops.
        spawn("while ferrite-polkit; [ $? -ne 127 ]; do sleep 2; done");
    }

    let mut child = command.split_first().and_then(|(prog, rest)| {
        match Command::new(prog)
            .args(rest)
            .env("WAYLAND_DISPLAY", &state.socket_name)
            .env("XDG_SESSION_TYPE", "wayland")
            .spawn()
        {
            Ok(c) => Some(c),
            Err(e) => {
                tracing::error!("could not start {prog}: {e}");
                None
            }
        }
    });

    let mut display_handle = state.display_handle.clone();
    let signal = event_loop.get_signal();
    event_loop
        .run(Some(Duration::from_millis(16)), &mut state, |state| {
            state.space.refresh();
            if state.desktop() {
                state.tick_desktop();
            }
            state.tick_osk();
            state.tick_windows();
            state.popups.cleanup();
            state.render_if_needed();
            let _ = display_handle.flush_clients();
            if let Some(c) = child.as_mut()
                && let Ok(Some(status)) = c.try_wait()
            {
                tracing::info!("session command exited: {status}");
                signal.stop();
            }
        })
        .expect("event loop");
    if desktop {
        // Stops graphical-session.target and the services bound to it
        // (the portals), so the next login starts them fresh.
        let _ = Command::new("systemctl")
            .args(["--user", "stop", "ferrite-session.target"])
            .status();
    }
}
