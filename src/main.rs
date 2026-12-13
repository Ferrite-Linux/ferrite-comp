//! ferrite-comp: Ferrite's Wayland compositor, built on Smithay.
//!
//!   ferrite-comp [-- COMMAND ARGS...]
//!
//! Runs on the DRM/KMS device of the current seat (start it from a VT or a
//! systemd unit with a logind session). COMMAND is started once the Wayland
//! socket is up, with WAYLAND_DISPLAY set; when it exits, so does the
//! compositor (this is how the installer session works).
//!
//! Shortcuts: Ctrl+Alt+Backspace quits, Ctrl+Alt+F1..F12 switches VT.

mod handlers;
mod input;
mod state;
mod udev;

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

fn main() {
    let filter =
        tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into());
    tracing_subscriber::fmt().with_env_filter(filter).init();

    let args: Vec<String> = std::env::args().skip(1).collect();
    let command: Vec<String> = match args.iter().position(|a| a == "--") {
        Some(i) => args[i + 1..].to_vec(),
        None if args.is_empty() => Vec::new(),
        None => {
            eprintln!("usage: ferrite-comp [-- COMMAND ARGS...]");
            std::process::exit(2);
        }
    };

    let mut event_loop: EventLoop<'static, Ferrite> = EventLoop::try_new().expect("event loop");
    let display: Display<Ferrite> = Display::new().expect("wayland display");
    let mut state = Ferrite::new(display, event_loop.handle(), event_loop.get_signal());

    if let Err(e) = udev::run(&mut event_loop, &mut state) {
        tracing::error!("could not start: {e}");
        std::process::exit(1);
    }
    tracing::info!("listening on {}", state.socket_name.to_string_lossy());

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
}
