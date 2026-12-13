//! Desktop session housekeeping: settings changes, the lock screen, idle
//! locking and notifications.

use std::time::{Duration, Instant};

use smithay::input::keyboard::XkbConfig;

use crate::notify::{BusEvent, Closed};
use crate::state::Ferrite;

impl Ferrite {
    /// Called every loop iteration on the desktop.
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
        let idle = self.config.lock.idle_minutes;
        if idle > 0
            && !self.locked()
            && self.last_activity.elapsed() >= Duration::from_secs(idle as u64 * 60)
        {
            tracing::info!("idle for {idle} min: locking");
            self.lock();
        }
    }

    fn apply_config(&mut self, cfg: ferrite_config::Config) {
        tracing::info!("settings changed");
        let old = std::mem::replace(&mut self.config, cfg);
        if let Some(shell) = self.shell.as_mut() {
            shell.set_config(&self.config);
        }
        // The pointer follows the accent colour.
        if old.accent() != self.config.accent()
            && let Some(udev) = self.udev.as_mut()
        {
            udev.set_accent(self.config.accent());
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
        // Titlebars are drawn with the theme: redraw them.
        for w in self.space.elements() {
            crate::wm::win_state(w).borrow_mut().titlebar = None;
        }
        self.needs_redraw = true;
    }

    pub fn lock(&mut self) {
        let Some(shell) = self.shell.as_mut() else {
            return;
        };
        if shell.lock.is_some() {
            return;
        }
        shell.lock_screen();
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
                if self.config.notifications.do_not_disturb && !note.critical {
                    return;
                }
                if let Some(shell) = self.shell.as_mut() {
                    shell.notify(note);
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
