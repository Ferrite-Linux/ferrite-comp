//! Desktop session housekeeping: settings changes, the lock screen, idle
//! locking and notifications.

use std::time::{Duration, Instant};

use smithay::input::keyboard::XkbConfig;

use crate::notify::{BusEvent, Closed};
use crate::state::Ferrite;

impl Ferrite {
    /// Called every loop iteration on the desktop.
    /// ferrite-update.timer downloads updates in the background and leaves
    /// the new version in /run/ferrite/update-ready; say so once, with a
    /// button to restart into it.
    fn tick_update_ready(&mut self) {
        if self
            .update_checked
            .is_some_and(|t| t.elapsed() < Duration::from_secs(60))
        {
            return;
        }
        self.update_checked = Some(Instant::now());
        let Ok(text) = std::fs::read_to_string("/run/ferrite/update-ready") else {
            return;
        };
        let version = text.trim().to_string();
        if self.update_told.as_deref() == Some(version.as_str()) {
            return;
        }
        self.update_told = Some(version.clone());
        let body = if version.is_empty() || version == "new" {
            "A new version of Ferrite has been downloaded. Restart to apply pending changes. App changes go first."
                .to_string()
        } else {
            format!(
                "Ferrite {version} has been downloaded. Restart to apply pending changes. App changes go first."
            )
        };
        // Stays up until answered: a 6-second toast is easy to miss.
        self.internal_note_with(
            "Updates are ready",
            &body,
            "ferrite-logo",
            vec![
                (
                    "restart".into(),
                    "Restart now".into(),
                    crate::screenshot::NoteAction::Run("ferrite restart".into()),
                ),
                (
                    "later".into(),
                    "Later".into(),
                    crate::screenshot::NoteAction::Run(String::new()),
                ),
            ],
            None,
            false,
        );
    }

    /// Restart or shut down. With an update downloaded, `ferrite restart`
    /// installs it first, which takes a little while: say so, since the
    /// screen would otherwise just sit there.
    pub fn power_off(&mut self, shutdown: bool) {
        let update = std::path::Path::new("/run/ferrite/update-ready").exists();
        if update {
            self.internal_note_with(
                "Preparing pending changes",
                if shutdown {
                    "Ferrite shuts down when it's done. Keep the computer plugged in."
                } else {
                    "Ferrite restarts when it's done. Keep the computer plugged in."
                },
                "ferrite-logo",
                Vec::new(),
                None,
                true,
            );
        }
        crate::spawn(if shutdown {
            "ferrite restart --shutdown || systemctl poweroff"
        } else {
            "ferrite restart || systemctl reboot"
        });
    }

    pub fn tick_desktop(&mut self) {
        if let Some(shell) = self.shell.as_mut()
            && shell.tick()
        {
            self.needs_redraw = true;
        }
        if self.last_config_check.elapsed() >= Duration::from_secs(1) {
            self.last_config_check = Instant::now();
            let stamp = ferrite_config::Config::stamp();
            if stamp != self.config_stamp {
                self.config_stamp = stamp;
                self.apply_config(ferrite_config::Config::load());
            }
        }
        if self.last_config_check.elapsed() < Duration::from_millis(20) {
            // Once a second: schedules and limits.
            self.tick_night_light();
            self.tick_restrictions();
            self.tick_update_ready();
        }
        if self.overview.is_some() || self.shell.as_mut().is_some_and(|s| s.animating()) {
            self.needs_redraw = true;
        }
        let idle = self.config.lock.idle_minutes;
        if idle > 0
            && !self.locked()
            && self.last_activity.elapsed() >= Duration::from_secs(idle as u64 * 60)
        {
            tracing::info!("idle for {idle} min: locking");
            self.lock();
        }
    }

    /// Tell the login screen how this desktop looks.
    pub fn publish_look(&self) {
        if let Err(e) = ferrite_config::LoginLook::of(&self.config).publish() {
            tracing::warn!("the login screen keeps its own look: {e}");
        }
    }

    pub fn apply_config(&mut self, cfg: ferrite_config::Config) {
        tracing::info!("settings changed");
        let old = std::mem::replace(&mut self.config, cfg);
        self.bindings = crate::keys::bindings(&self.config);
        if old.night_light != self.config.night_light {
            self.tick_night_light();
        }
        if !self.config.accessibility.sticky_keys && old.accessibility.sticky_keys {
            self.sticky = Default::default();
        }
        if self.workspace >= self.workspace_count() {
            self.switch_workspace(self.workspace_count() - 1);
        }
        // Windows on workspaces that no longer exist move to the last one.
        let last = self.workspace_count() - 1;
        for w in self.windows.clone() {
            if self.window_workspace(&w) > last {
                self.move_to_workspace(&w, last);
            }
        }
        if let Some(shell) = self.shell.as_mut() {
            shell.set_config(&self.config);
        }
        self.publish_look();
        // The pointer follows the accent colour.
        let recoloured = old.accent() != self.config.accent();
        if recoloured {
            crate::cursor_theme::update(self.config.accent());
        }
        if recoloured || old.accessibility.cursor_size != self.config.accessibility.cursor_size {
            self.update_cursors();
        }
        let i = self.config.input.clone();
        if (old.input.keyboard_layout != i.keyboard_layout
            || old.input.keyboard_variant != i.keyboard_variant)
            && let Some(kb) = self.seat.get_keyboard()
        {
            let xkb = XkbConfig {
                layout: &i.keyboard_layout,
                variant: &i.keyboard_variant,
                ..XkbConfig::default()
            };
            if let Err(e) = kb.set_xkb_config(self, xkb) {
                tracing::warn!("keyboard layout {:?}: {e:?}", i.keyboard_layout);
            }
        }
        if old.input != self.config.input
            && let Some(udev) = self.udev.as_mut()
        {
            for d in &mut udev.input_devices {
                crate::input::configure_device(d, &self.config.input);
            }
        }
        if old.displays != self.config.displays {
            self.configure_outputs();
        }
        self.osk_config_changed();
        // Titlebars are drawn with the theme: redraw them (all workspaces).
        for w in &self.windows {
            crate::wm::win_state(w).borrow_mut().titlebar = None;
        }
        for w in self.space.elements() {
            crate::wm::win_state(w).borrow_mut().titlebar = None;
        }
        self.needs_redraw = true;
    }

    pub fn lock(&mut self) {
        // A recording ends before the lock screen shows, not with it.
        if self.shell.as_ref().is_some_and(|s| s.lock.is_none()) {
            self.stop_recording();
        }
        let Some(shell) = self.shell.as_mut() else {
            return;
        };
        if shell.lock.is_some() {
            return;
        }
        shell.lock_screen();
        self.ghosts.clear();
        self.overview = None;
        self.overview_out = None;
        self.focus_before_lock = self.focused_window();
        self.grab = None;
        self.hover = None;
        self.focus_window(None);
        // Clients lose the pointer too.
        let pointer = self.seat.get_pointer().unwrap();
        let pos = pointer.current_location();
        pointer.motion(
            self,
            None,
            &smithay::input::pointer::MotionEvent {
                location: pos,
                serial: smithay::utils::SERIAL_COUNTER.next_serial(),
                time: 0,
            },
        );
        self.needs_redraw = true;
    }

    pub fn unlocked(&mut self) {
        self.last_activity = Instant::now();
        let w = self
            .focus_before_lock
            .take()
            .filter(|w| self.windows.contains(w));
        self.focus_window(w);
        self.needs_redraw = true;
    }

    pub fn on_bus_event(&mut self, event: BusEvent) {
        match event {
            BusEvent::Notify(note) => {
                if self.config.accessibility.screen_reader {
                    crate::speech::say(&format!("{}. {}", note.summary, note.body), false);
                }
                if let Some(shell) = self.shell.as_mut() {
                    if self.config.notifications.do_not_disturb && !note.critical {
                        // Not shown, but kept in the list under the clock.
                        shell.remember(note);
                    } else {
                        shell.notify(note);
                    }
                }
            }
            BusEvent::Close(id) => {
                if self.shell.as_mut().is_some_and(|s| s.close_note(id))
                    && let Some(bus) = self.notify_bus.as_ref()
                {
                    bus.closed(id, Closed::ByApp);
                }
            }
            BusEvent::Lock => self.lock(),
        }
        self.needs_redraw = true;
    }
}

/// The shell's theme for the settings (accent, high contrast, large text).
pub fn theme_for(cfg: &ferrite_config::Config) -> ferrite_ui::Theme {
    let a = &cfg.accessibility;
    ferrite_ui::Theme::for_settings(cfg.accent(), cfg.light(), a.high_contrast, a.large_text)
}
