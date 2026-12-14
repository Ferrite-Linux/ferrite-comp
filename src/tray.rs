//! Tray icons: the StatusNotifierItem protocol that background apps
//! (chat, sync clients, Steam…) use to put an icon in the panel.
//!
//! We own `org.kde.StatusNotifierWatcher` on the session bus, so items
//! register with us, and we are also the host that shows them. Talking to
//! items happens on a thread of its own; results reach the compositor
//! through a calloop channel.

use std::collections::HashMap;
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender as StdSender, channel as std_channel};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use smithay::reexports::calloop::channel::{Event, Sender, channel};
use zbus::blocking::Connection;
use zbus::zvariant::{OwnedValue, Value};

use crate::state::Ferrite;

const WATCHER: &str = "org.kde.StatusNotifierWatcher";
const ITEM: &str = "org.kde.StatusNotifierItem";
const MENU: &str = "com.canonical.dbusmenu";

#[derive(Clone)]
pub struct TrayItem {
    /// "busname/object/path": how we address it.
    pub id: String,
    pub title: String,
    pub icon_name: String,
    pub pixmap: Option<Arc<ferrite_ui::Image>>,
    /// Clicking opens the menu instead of activating.
    pub item_is_menu: bool,
    pub has_menu: bool,
    pub needs_attention: bool,
}

impl PartialEq for TrayItem {
    fn eq(&self, o: &Self) -> bool {
        self.id == o.id
            && self.title == o.title
            && self.icon_name == o.icon_name
            && self.needs_attention == o.needs_attention
            && self.pixmap.as_ref().map(|p| p.data.len()) == o.pixmap.as_ref().map(|p| p.data.len())
            && self
                .pixmap
                .as_ref()
                .map(|p| p.data.iter().map(|b| *b as u32).sum::<u32>())
                == o.pixmap
                    .as_ref()
                    .map(|p| p.data.iter().map(|b| *b as u32).sum::<u32>())
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct MenuEntry {
    pub id: i32,
    pub label: String,
    pub enabled: bool,
    pub separator: bool,
    /// Checkbox or radio state.
    pub checked: Option<bool>,
    /// Submenus are shown inline, indented.
    pub depth: u8,
}

pub enum TrayEvent {
    Items(Vec<TrayItem>),
    /// The menu of item `id`, to show.
    Menu(String, Vec<MenuEntry>),
}

pub enum TrayCmd {
    Activate(String, i32, i32),
    Secondary(String, i32, i32),
    OpenMenu(String),
    MenuClicked(String, i32),
}

/// Sends commands to the tray thread.
#[derive(Clone)]
pub struct Tray {
    tx: StdSender<TrayCmd>,
}

impl Tray {
    pub fn send(&self, c: TrayCmd) {
        let _ = self.tx.send(c);
    }
}

struct Watcher {
    items: Arc<Mutex<Vec<String>>>,
    poke: Mutex<StdSender<TrayCmd>>,
}

#[zbus::interface(name = "org.kde.StatusNotifierWatcher")]
impl Watcher {
    fn register_status_notifier_item(
        &self,
        service: String,
        #[zbus(header)] hdr: zbus::message::Header<'_>,
    ) {
        let sender = hdr.sender().map(|s| s.to_string()).unwrap_or_default();
        // Either a bus name (path is the default) or an object path (on the sender).
        let id = if service.starts_with('/') {
            format!("{sender}{service}")
        } else {
            format!("{service}/StatusNotifierItem")
        };
        if let Ok(mut items) = self.items.lock()
            && !items.contains(&id)
        {
            items.push(id);
        }
        if let Ok(p) = self.poke.lock() {
            let _ = p.send(TrayCmd::OpenMenu(String::new()));
        }
    }

    fn register_status_notifier_host(&self, _service: String) {}

    #[zbus(property)]
    fn registered_status_notifier_items(&self) -> Vec<String> {
        self.items.lock().map(|i| i.clone()).unwrap_or_default()
    }

    #[zbus(property)]
    fn is_status_notifier_host_registered(&self) -> bool {
        true
    }

    #[zbus(property)]
    fn protocol_version(&self) -> i32 {
        0
    }
}

fn split_id(id: &str) -> (&str, &str) {
    match id.find('/') {
        Some(i) => (&id[..i], &id[i..]),
        None => (id, "/StatusNotifierItem"),
    }
}

fn props(
    conn: &Connection,
    dest: &str,
    path: &str,
    iface: &str,
) -> Option<HashMap<String, OwnedValue>> {
    let r = conn
        .call_method(
            Some(dest),
            path,
            Some("org.freedesktop.DBus.Properties"),
            "GetAll",
            &(iface,),
        )
        .ok()?;
    r.body().deserialize().ok()
}

fn s(p: &HashMap<String, OwnedValue>, k: &str) -> String {
    p.get(k)
        .and_then(|v| String::try_from(v.try_clone().ok()?).ok())
        .unwrap_or_default()
}

/// The best of the item's ARGB pixmaps for a ~20 px icon.
fn pixmap(v: &OwnedValue) -> Option<Arc<ferrite_ui::Image>> {
    let list: Vec<(i32, i32, Vec<u8>)> = v.try_clone().ok()?.try_into().ok()?;
    let (w, h, argb) = list
        .into_iter()
        .filter(|(w, h, d)| *w > 0 && *h > 0 && d.len() == (*w * *h * 4) as usize)
        .min_by_key(|(w, _, _)| if *w >= 20 { *w - 20 } else { 1000 - *w })?;
    let mut rgba = Vec::with_capacity(argb.len());
    for px in argb.as_chunks::<4>().0 {
        rgba.extend_from_slice(&[px[1], px[2], px[3], px[0]]);
    }
    Some(Arc::new(ferrite_ui::Image::from_rgba(
        w as u32, h as u32, rgba,
    )))
}

fn fetch(conn: &Connection, id: &str) -> Option<TrayItem> {
    let (dest, path) = split_id(id);
    let p = props(conn, dest, path, ITEM)?;
    let status = s(&p, "Status");
    if status == "Passive" {
        return None;
    }
    let attention = status == "NeedsAttention";
    let icon_name = if attention && !s(&p, "AttentionIconName").is_empty() {
        s(&p, "AttentionIconName")
    } else {
        s(&p, "IconName")
    };
    let pix = if attention {
        p.get("AttentionIconPixmap").and_then(pixmap)
    } else {
        None
    }
    .or_else(|| p.get("IconPixmap").and_then(pixmap));
    let title = {
        let t = s(&p, "Title");
        if t.is_empty() {
            // Tooltip: (icon name, icon data, title, body).
            p.get("ToolTip")
                .and_then(|v| {
                    <(String, Vec<(i32, i32, Vec<u8>)>, String, String)>::try_from(
                        v.try_clone().ok()?,
                    )
                    .ok()
                })
                .map(|t| t.2)
                .unwrap_or_else(|| s(&p, "Id"))
        } else {
            t
        }
    };
    let menu = p
        .get("Menu")
        .and_then(|v| zbus::zvariant::OwnedObjectPath::try_from(v.try_clone().ok()?).ok());
    Some(TrayItem {
        id: id.to_string(),
        title,
        icon_name,
        pixmap: pix,
        item_is_menu: p
            .get("ItemIsMenu")
            .and_then(|v| bool::try_from(v).ok())
            .unwrap_or(false),
        has_menu: menu.is_some_and(|m| m.as_str() != "/"),
        needs_attention: attention,
    })
}

type Layout = (i32, HashMap<String, OwnedValue>, Vec<OwnedValue>);

/// Read a dbusmenu layout `(ia{sv}av)` into flat entries.
fn walk(node: Layout, depth: u8, out: &mut Vec<MenuEntry>) {
    let (id, props, children) = node;
    let get_bool = |k: &str, d: bool| {
        props
            .get(k)
            .and_then(|v| bool::try_from(v).ok())
            .unwrap_or(d)
    };
    if depth > 0 {
        if !get_bool("visible", true) {
            return;
        }
        let kind = s(&props, "type");
        let toggle = s(&props, "toggle-type");
        out.push(MenuEntry {
            id,
            label: s(&props, "label")
                .replace("__", "\u{1}")
                .replace('_', "")
                .replace('\u{1}', "_"),
            enabled: get_bool("enabled", true),
            separator: kind == "separator",
            checked: (!toggle.is_empty()).then(|| {
                props
                    .get("toggle-state")
                    .and_then(|v| i32::try_from(v).ok())
                    == Some(1)
            }),
            depth: depth - 1,
        });
    }
    for c in children {
        let v: Value<'static> = c.into();
        let v = match v {
            Value::Value(inner) => *inner,
            v => v,
        };
        if let Ok(n) = Layout::try_from(v) {
            walk(n, depth + 1, out);
        }
    }
}

fn menu(conn: &Connection, id: &str) -> Vec<MenuEntry> {
    let (dest, path) = split_id(id);
    let Some(p) = props(conn, dest, path, ITEM) else {
        return Vec::new();
    };
    let Some(mpath) = p
        .get("Menu")
        .and_then(|v| zbus::zvariant::OwnedObjectPath::try_from(v.try_clone().ok()?).ok())
    else {
        return Vec::new();
    };
    let _ = conn.call_method(
        Some(dest),
        mpath.as_str(),
        Some(MENU),
        "AboutToShow",
        &(0i32,),
    );
    let Ok(r) = conn.call_method(
        Some(dest),
        mpath.as_str(),
        Some(MENU),
        "GetLayout",
        &(0i32, -1i32, Vec::<String>::new()),
    ) else {
        return Vec::new();
    };
    let body = r.body();
    let Ok((_rev, layout)) = body.deserialize::<(u32, Layout)>() else {
        return Vec::new();
    };
    let mut out = Vec::new();
    walk(layout, 0, &mut out);
    // No separators at the ends or twice in a row.
    out.dedup_by(|b, a| a.separator && b.separator);
    while out.first().is_some_and(|e| e.separator) {
        out.remove(0);
    }
    while out.last().is_some_and(|e| e.separator) {
        out.pop();
    }
    out
}

pub fn start(state: &mut Ferrite) {
    let (ev_tx, ev_rx) = channel::<TrayEvent>();
    let (cmd_tx, cmd_rx) = std_channel::<TrayCmd>();
    let items = Arc::new(Mutex::new(Vec::<String>::new()));
    let conn = zbus::blocking::connection::Builder::session()
        .and_then(|b| b.name(WATCHER))
        .and_then(|b| {
            b.serve_at(
                "/StatusNotifierWatcher",
                Watcher {
                    items: items.clone(),
                    poke: Mutex::new(cmd_tx.clone()),
                },
            )
        })
        .and_then(|b| b.build());
    let conn = match conn {
        Ok(c) => c,
        Err(e) => {
            tracing::warn!("tray: {e}");
            return;
        }
    };
    let _ = conn.emit_signal(
        None::<&str>,
        "/StatusNotifierWatcher",
        WATCHER,
        "StatusNotifierHostRegistered",
        &(),
    );
    std::thread::spawn(move || run(conn, items, cmd_rx, ev_tx));
    let _ = state.loop_handle.insert_source(ev_rx, |e, _, state| {
        if let Event::Msg(m) = e {
            state.on_tray_event(m);
        }
    });
    state.tray = Some(Tray { tx: cmd_tx });
}

fn run(
    conn: Connection,
    items: Arc<Mutex<Vec<String>>>,
    rx: Receiver<TrayCmd>,
    tx: Sender<TrayEvent>,
) {
    let mut shown: Vec<TrayItem> = Vec::new();
    let refresh = |shown: &mut Vec<TrayItem>| {
        let ids = items.lock().map(|i| i.clone()).unwrap_or_default();
        let mut alive = Vec::new();
        let mut now = Vec::new();
        for id in ids {
            let (dest, _) = split_id(&id);
            let has_owner = conn
                .call_method(
                    Some("org.freedesktop.DBus"),
                    "/org/freedesktop/DBus",
                    Some("org.freedesktop.DBus"),
                    "NameHasOwner",
                    &(dest,),
                )
                .ok()
                .and_then(|r| r.body().deserialize::<bool>().ok())
                .unwrap_or(false);
            if !has_owner {
                continue;
            }
            alive.push(id.clone());
            if let Some(item) = fetch(&conn, &id) {
                now.push(item);
            }
        }
        if let Ok(mut i) = items.lock() {
            i.retain(|x| alive.contains(x));
        }
        if now != *shown {
            *shown = now.clone();
            let _ = tx.send(TrayEvent::Items(now));
        }
    };
    loop {
        match rx.recv_timeout(Duration::from_secs(2)) {
            Ok(TrayCmd::OpenMenu(id)) if id.is_empty() => refresh(&mut shown),
            Ok(TrayCmd::OpenMenu(id)) => {
                let m = menu(&conn, &id);
                let _ = tx.send(TrayEvent::Menu(id, m));
            }
            Ok(TrayCmd::Activate(id, x, y)) | Ok(TrayCmd::Secondary(id, x, y)) if id.is_empty() => {
                let _ = (x, y);
            }
            Ok(TrayCmd::Activate(id, x, y)) => {
                let (dest, path) = split_id(&id);
                if conn
                    .call_method(Some(dest), path, Some(ITEM), "Activate", &(x, y))
                    .is_err()
                {
                    // No Activate: show the menu instead.
                    let m = menu(&conn, &id);
                    let _ = tx.send(TrayEvent::Menu(id, m));
                }
            }
            Ok(TrayCmd::Secondary(id, x, y)) => {
                let (dest, path) = split_id(&id);
                let _ =
                    conn.call_method(Some(dest), path, Some(ITEM), "SecondaryActivate", &(x, y));
            }
            Ok(TrayCmd::MenuClicked(id, entry)) => {
                let (dest, path) = split_id(&id);
                if let Some(p) = props(&conn, dest, path, ITEM)
                    && let Some(m) = p.get("Menu").and_then(|v| {
                        zbus::zvariant::OwnedObjectPath::try_from(v.try_clone().ok()?).ok()
                    })
                {
                    let _ = conn.call_method(
                        Some(dest),
                        m.as_str(),
                        Some(MENU),
                        "Event",
                        &(entry, "clicked", Value::from(0i32), 0u32),
                    );
                }
                refresh(&mut shown);
            }
            Err(RecvTimeoutError::Timeout) => refresh(&mut shown),
            Err(RecvTimeoutError::Disconnected) => return,
        }
    }
}

impl Ferrite {
    pub fn on_tray_event(&mut self, e: TrayEvent) {
        if let Some(shell) = self.shell.as_mut() {
            match e {
                TrayEvent::Items(items) => shell.set_tray(items),
                TrayEvent::Menu(id, entries) => shell.show_tray_menu(id, entries),
            }
        }
        self.needs_redraw = true;
    }
}
