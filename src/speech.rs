//! The screen reader's voice: speech-dispatcher's `spd-say`.

use std::io::Write;
use std::process::{Command, Stdio};

/// Say `text`; `interrupt` stops what is being said first.
pub fn say(text: &str, interrupt: bool) {
    let text = text.trim();
    if text.is_empty() {
        return;
    }
    let mut cmd = Command::new("spd-say");
    cmd.args(["-N", "ferrite", "-e"]);
    if interrupt {
        cmd.arg("--cancel");
    }
    let child = cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
    match child {
        Ok(mut c) => {
            if let Some(mut i) = c.stdin.take() {
                let _ = i.write_all(text.as_bytes());
            }
            std::thread::spawn(move || c.wait());
        }
        Err(e) => tracing::warn!("spd-say: {e}"),
    }
}
