//! D-Bus services of the desktop session:
//! - org.freedesktop.Notifications: apps' notifications become toasts
//!   (`notify-send`, browsers, mail clients...).
//! - logind: lock the screen on `loginctl lock-session` and before sleep.
//!
//! zbus runs these on its own threads; events reach the compositor's event
//! loop through a calloop channel.

use std::collections::HashMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU32, Ordering};

use smithay::reexports::calloop::channel::{Event, Sender, channel};
use zbus::zvariant::{OwnedObjectPath, OwnedValue};

use crate::state::Ferrite;

const NAME: &str = "org.freedesktop.Notifications";
const PATH: &str = "/org/freedesktop/Notifications";

#[derive(Clone, Debug)]
pub struct Note {
    pub id: u32,
    pub app: String,
    pub icon: String,
    pub summary: String,
    pub body: String,
    /// (key, label) pairs; "default" is invoked by clicking the toast.
    pub actions: Vec<(String, String)>,
    /// Milliseconds; None = stays until dismissed.
    pub timeout: Option<u64>,
    pub critical: bool,
}

pub enum BusEvent {
    Notify(Note),
    Close(u32),
    Lock,
}

/// Why a notification went away (the spec's reasons).
#[derive(Clone, Copy, Debug)]
pub enum Closed {
    Expired = 1,
    Dismissed = 2,
    ByApp = 3,
}

pub struct Bus {
    conn: zbus::blocking::Connection,
}

impl Bus {
    pub fn closed(&self, id: u32, why: Closed) {
        let _ = self.conn.emit_signal(
            None::<&str>,
            PATH,
            NAME,
            "NotificationClosed",
            &(id, why as u32),
        );
    }

    pub fn action(&self, id: u32, key: &str) {
        let _ = self
            .conn
            .emit_signal(None::<&str>, PATH, NAME, "ActionInvoked", &(id, key));
    }
}

struct Server {
    tx: Mutex<Sender<BusEvent>>,
    next: AtomicU32,
}

#[zbus::interface(name = "org.freedesktop.Notifications")]
impl Server {
    fn get_capabilities(&self) -> Vec<String> {
        ["body", "actions", "icon-static", "persistence"]
            .map(String::from)
            .to_vec()
    }

    #[allow(clippy::too_many_arguments)]
    fn notify(
        &self,
        app_name: String,
        replaces_id: u32,
        app_icon: String,
        summary: String,
        body: String,
        actions: Vec<String>,
        hints: HashMap<String, OwnedValue>,
        expire_timeout: i32,
    ) -> u32 {
        let id = if replaces_id != 0 {
            replaces_id
        } else {
            self.next.fetch_add(1, Ordering::Relaxed)
        };
        let critical = hints
            .get("urgency")
            .and_then(|v| u8::try_from(v).ok())
            .is_some_and(|u| u >= 2);
        let icon = if app_icon.is_empty() {
            hints
                .get("image-path")
                .and_then(|v| String::try_from(v.clone()).ok())
                .unwrap_or_default()
        } else {
            app_icon
        };
        let timeout = match expire_timeout {
            0 => None,
            t if t < 0 => (!critical).then_some(6000),
            t => Some(t as u64),
        };
        let note = Note {
            id,
            app: app_name,
            icon: icon.trim_start_matches("file://").to_string(),
            summary: strip_markup(&summary),
            body: strip_markup(&body),
            actions: actions
                .chunks(2)
                .filter(|c| c.len() == 2)
                .map(|c| (c[0].clone(), c[1].clone()))
                .collect(),
            timeout,
            critical,
        };
        let _ = self.tx.lock().unwrap().send(BusEvent::Notify(note));
        id
    }

    fn close_notification(&self, id: u32) {
        let _ = self.tx.lock().unwrap().send(BusEvent::Close(id));
    }

    fn get_server_information(&self) -> (String, String, String, String) {
        (
            "Ferrite".into(),
            "Ferrite".into(),
            env!("CARGO_PKG_VERSION").into(),
            "1.2".into(),
        )
    }
}

/// Notification bodies may carry a little HTML; we show plain text.
fn strip_markup(s: &str) -> String {
    let mut out = String::new();
    let mut in_tag = false;
    for c in s.chars() {
        match c {
            '<' => in_tag = true,
            '>' if in_tag => in_tag = false,
            _ if !in_tag => out.push(c),
            _ => {}
        }
    }
    out.replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
}

pub fn start(state: &mut Ferrite) {
    let (tx, rx) = channel::<BusEvent>();
    if let Err(e) = state.loop_handle.insert_source(rx, |event, _, state| {
        if let Event::Msg(m) = event {
            state.on_bus_event(m);
        }
    }) {
        tracing::warn!("bus channel: {e}");
        return;
    }
    let server = Server {
        tx: Mutex::new(tx.clone()),
        next: AtomicU32::new(1),
    };
    let built = zbus::blocking::connection::Builder::session()
        .and_then(|b| b.name(NAME))
        .and_then(|b| b.serve_at(PATH, server))
        .and_then(|b| b.build());
    match built {
        Ok(conn) => state.notify_bus = Some(Bus { conn }),
        Err(e) => tracing::warn!("notifications service not started: {e}"),
    }
    std::thread::spawn(move || {
        if let Err(e) = watch_logind(tx) {
            tracing::warn!("logind: {e}");
        }
    });
}

/// Lock on `loginctl lock-session` (our session's Lock signal) and before sleep.
fn watch_logind(tx: Sender<BusEvent>) -> zbus::Result<()> {
    let conn = zbus::blocking::Connection::system()?;
    let manager = zbus::blocking::Proxy::new(
        &conn,
        "org.freedesktop.login1",
        "/org/freedesktop/login1",
        "org.freedesktop.login1.Manager",
    )?;
    let path: OwnedObjectPath = match std::env::var("XDG_SESSION_ID") {
        Ok(id) if !id.is_empty() => manager.call("GetSession", &(id,))?,
        _ => manager.call("GetSessionByPID", &(std::process::id(),))?,
    };
    let session = zbus::blocking::Proxy::new(
        &conn,
        "org.freedesktop.login1",
        path,
        "org.freedesktop.login1.Session",
    )?;
    let sleep_tx = tx.clone();
    let sleep_conn = conn.clone();
    std::thread::spawn(move || -> zbus::Result<()> {
        let manager = zbus::blocking::Proxy::new(
            &sleep_conn,
            "org.freedesktop.login1",
            "/org/freedesktop/login1",
            "org.freedesktop.login1.Manager",
        )?;
        for msg in manager.receive_signal("PrepareForSleep")? {
            if msg.body().deserialize::<bool>().unwrap_or(false) {
                let _ = sleep_tx.send(BusEvent::Lock);
            }
        }
        Ok(())
    });
    for _ in session.receive_signal("Lock")? {
        let _ = tx.send(BusEvent::Lock);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn markup_is_stripped() {
        assert_eq!(
            super::strip_markup("<b>Hi</b> &amp; <i>bye</i>"),
            "Hi & bye"
        );
    }
}
