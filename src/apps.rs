//! Installed applications, from freedesktop `.desktop` files.

use std::collections::BTreeMap;
use std::path::PathBuf;

#[derive(Clone, Debug)]
pub struct AppEntry {
    /// File name without `.desktop`.
    pub id: String,
    pub name: String,
    pub comment: String,
    /// `Icon=`: a theme icon name or a path.
    pub icon: String,
    /// `StartupWMClass=`: matches the window's app_id.
    pub wm_class: String,
    pub setting: Option<&'static str>,
    exec: String,
    terminal: bool,
}

impl AppEntry {
    /// An entry for previews and screenshots.
    pub fn demo(name: &str, comment: &str, icon: &str) -> Self {
        Self {
            id: name.to_lowercase(),
            name: name.into(),
            comment: comment.into(),
            icon: icon.into(),
            wm_class: String::new(),
            setting: None,
            exec: "true".into(),
            terminal: false,
        }
    }

    pub fn recent_file(name: &str, path: &str) -> Self {
        let mut entry = Self::demo(name, "Recent file", "text-x-generic");
        entry.id = String::new();
        // This is a literal shell-quoted argument, not a desktop Exec line.
        entry.exec = format!("xdg-open {}", crate::screenshot::shell_quote(path));
        entry
    }

    /// Only fixed catalogue targets become commands, never the typed query.
    pub fn destination(&self, d: &ferrite_ui::search::Destination) -> Self {
        let mut entry = self.clone();
        entry.name = d.label.into();
        if d.software() {
            entry.comment = "Osmium  ›  Find alternatives".into();
            entry.exec = format!(
                "osmium --search {}",
                crate::screenshot::shell_quote(d.label)
            );
        } else {
            entry.setting = Some(d.page);
            entry.comment = format!(
                "Settings  ›  {}",
                ferrite_ui::search::page_details(d.page).0
            );
            entry.exec = format!(
                "ferrite-settings {} --focus {}",
                d.page,
                crate::screenshot::shell_quote(d.label)
            );
        }
        entry.terminal = false;
        entry
    }

    /// Shell command line that starts the app.
    pub fn command(&self) -> String {
        if self.id.is_empty() {
            return self.exec.clone();
        }
        let exec = strip_field_codes(&self.exec);
        if self.terminal {
            // Own app_id and title, so the window gets this app's icon and name.
            format!(
                "{} --class {} -T '{}' -e {exec}",
                crate::TERMINAL,
                self.id,
                self.name.replace('\'', "")
            )
        } else {
            exec
        }
    }
}

/// Where .desktop files live, lowest priority first (later ones override).
fn dirs() -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = std::env::var("XDG_DATA_DIRS")
        .unwrap_or_else(|_| "/usr/local/share:/usr/share".into())
        .split(':')
        .rev()
        .map(PathBuf::from)
        .collect();
    dirs.push("/var/lib/flatpak/exports/share".into());
    if let Some(home) = std::env::var_os("HOME") {
        dirs.push(PathBuf::from(&home).join(".local/share/flatpak/exports/share"));
        dirs.push(PathBuf::from(home).join(".local/share"));
    }
    dirs.into_iter().map(|d| d.join("applications")).collect()
}

pub fn load() -> Vec<AppEntry> {
    let mut by_id: BTreeMap<String, Option<AppEntry>> = BTreeMap::new();
    for dir in dirs() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for e in entries.flatten() {
            let path = e.path();
            if path.extension().is_none_or(|x| x != "desktop") {
                continue;
            }
            let id = path
                .file_stem()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned();
            let parsed = std::fs::read_to_string(&path)
                .ok()
                .and_then(|t| parse(&id, &t));
            by_id.insert(id, parsed);
        }
    }
    let mut apps: Vec<AppEntry> = by_id.into_values().flatten().collect();
    apps.sort_by_key(|a| a.name.to_lowercase());
    apps
}

/// Parse the `[Desktop Entry]` group. None for entries that shouldn't be listed.
pub fn parse(id: &str, text: &str) -> Option<AppEntry> {
    let mut in_entry = false;
    let mut kv: BTreeMap<&str, &str> = BTreeMap::new();
    for line in text.lines() {
        let line = line.trim();
        if line.starts_with('[') {
            in_entry = line == "[Desktop Entry]";
            continue;
        }
        if !in_entry || line.starts_with('#') {
            continue;
        }
        if let Some((k, v)) = line.split_once('=') {
            kv.entry(k.trim()).or_insert(v.trim());
        }
    }
    let yes = |k: &str| kv.get(k).is_some_and(|v| *v == "true");
    if kv.get("Type").is_some_and(|t| *t != "Application") || yes("NoDisplay") || yes("Hidden") {
        return None;
    }
    if let Some(only) = kv.get("OnlyShowIn")
        && !only.split(';').any(|d| d == "Ferrite")
    {
        return None;
    }
    if kv
        .get("NotShowIn")
        .is_some_and(|n| n.split(';').any(|d| d == "Ferrite"))
    {
        return None;
    }
    Some(AppEntry {
        setting: None,
        id: id.to_string(),
        name: kv.get("Name")?.to_string(),
        comment: kv
            .get("Comment")
            .or(kv.get("GenericName"))
            .unwrap_or(&"")
            .to_string(),
        icon: kv.get("Icon").unwrap_or(&"").to_string(),
        wm_class: kv.get("StartupWMClass").unwrap_or(&"").to_string(),
        exec: kv.get("Exec")?.to_string(),
        terminal: yes("Terminal"),
    })
}

/// The icon for a window with this Wayland app_id: from the app's .desktop
/// file when one matches, else the app_id itself as an icon name.
pub fn icon_for_app_id(apps: &[AppEntry], app_id: &str) -> String {
    if app_id.is_empty() {
        return String::new();
    }
    apps.iter()
        .find(|a| {
            a.id.eq_ignore_ascii_case(app_id)
                || a.wm_class.eq_ignore_ascii_case(app_id)
                || a.id
                    .rsplit('.')
                    .next()
                    .is_some_and(|l| l.eq_ignore_ascii_case(app_id))
        })
        .map(|a| a.icon.clone())
        .filter(|i| !i.is_empty())
        .unwrap_or_else(|| app_id.to_string())
}

/// Drop %f, %U, ... from an Exec line (we never pass files), keep %% as %.
fn strip_field_codes(exec: &str) -> String {
    let mut out = String::new();
    let mut chars = exec.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '%' {
            if let Some('%') = chars.next() {
                out.push('%');
            }
        } else {
            out.push(c);
        }
    }
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn search_opens_fixed_targets() {
        let app = AppEntry::demo("Settings", "", "");
        for (query, cmd) in [
            (
                "make computer faster",
                "ferrite-settings power --focus 'Power mode'",
            ),
            ("Photoshop", "osmium --search 'Photo editors'"),
        ] {
            let result = ferrite_ui::search::find(query);
            assert_eq!(app.destination(result[0]).command(), cmd);
        }
    }

    #[test]
    fn recent_paths_are_literal() {
        let path = "/home/me/100%  live.mp3";
        assert_eq!(
            AppEntry::recent_file("song", path).command(),
            format!("xdg-open {}", crate::screenshot::shell_quote(path))
        );
    }

    #[test]
    fn parses_and_strips() {
        let a = parse(
            "x",
            "[Desktop Entry]\nType=Application\nName=Foo\nName[de]=Fu\nExec=foo --new %U\nTerminal=true\n[Desktop Action n]\nName=Bar\n",
        )
        .unwrap();
        assert_eq!(a.name, "Foo");
        assert_eq!(
            a.command(),
            format!("{} --class x -T 'Foo' -e foo --new", crate::TERMINAL)
        );
        assert!(
            parse(
                "y",
                "[Desktop Entry]\nType=Application\nName=Y\nExec=y\nNoDisplay=true\n"
            )
            .is_none()
        );
        assert!(
            parse(
                "z",
                "[Desktop Entry]\nType=Application\nName=Z\nExec=z\nOnlyShowIn=GNOME;\n"
            )
            .is_none()
        );
    }
}
