//! Which pointer is shown, and its images. Over an app it's what the app asked
//! for: a name we draw a shape for, or its own picture. Over our own parts
//! (window edges, panel, lock screen) it's up to us.

use std::collections::HashMap;

use ferrite_ui::CursorIcon;
use smithay::{
    backend::{allocator::Fourcc, renderer::element::memory::MemoryRenderBuffer},
    input::pointer::{CursorImageStatus, CursorImageSurfaceData},
    reexports::wayland_server::protocol::wl_surface::WlSurface,
    utils::{IsAlive, Logical, Point, Transform},
    wayland::compositor::{SurfaceAttributes, with_states},
};

use crate::state::Ferrite;
use crate::wm::{Edges, Grab, Part};

/// The normal pointer is drawn at this fraction of its design size (18.5 px
/// tall at 1x becomes about 15 px).
pub const BASE: f64 = 0.8;

type Buffer = (MemoryRenderBuffer, Point<i32, Logical>);

/// The pointers in the accent colour (see ferrite_ui::cursor) with their
/// hotspots, drawn when first needed.
pub struct Cursors {
    accent: u32,
    scale: f32,
    drawn: HashMap<CursorIcon, Buffer>,
}

impl Cursors {
    pub fn new(accent: u32, size: f64) -> Self {
        Self {
            accent,
            // Drawn at twice the size and scaled down: sharp on HiDPI screens.
            scale: (2.0 * size.clamp(1.0, 3.0) * BASE) as f32,
            drawn: HashMap::new(),
        }
    }

    pub fn get(&mut self, icon: CursorIcon) -> &Buffer {
        let (accent, scale) = (self.accent, self.scale);
        self.drawn.entry(icon).or_insert_with(|| {
            let c = ferrite_ui::cursor::draw(icon, ferrite_ui::Color::hex(accent), scale);
            let buf = MemoryRenderBuffer::from_slice(
                &c.image.data,
                // tiny-skia's RGBA bytes are DRM's ABGR8888 (little-endian).
                Fourcc::Abgr8888,
                (c.image.width as i32, c.image.height as i32),
                2,
                Transform::Normal,
                None,
            );
            (buf, (c.hotspot.0 / 2, c.hotspot.1 / 2).into())
        })
    }
}

impl Ferrite {
    /// The accent or the pointer size changed: redraw every pointer.
    pub fn update_cursors(&mut self) {
        let (accent, size) = (
            self.config.accent(),
            self.config.accessibility.cursor_size.clamp(1.0, 3.0),
        );
        if let Some(udev) = self.udev.as_mut() {
            udev.set_accent(accent, size);
        }
        // What X11 windows that ask for nothing show.
        if let Some(xwm) = self.xwm.as_mut() {
            let c = ferrite_ui::cursor::draw(
                CursorIcon::Default,
                ferrite_ui::Color::hex(accent),
                (size * BASE) as f32,
            );
            let res = xwm.set_cursor(
                &c.image.data,
                (c.image.width as u16, c.image.height as u16).into(),
                (c.hotspot.0 as u16, c.hotspot.1 as u16).into(),
            );
            if let Err(e) = res {
                tracing::warn!("X11 pointer: {e}");
            }
        }
    }
}

/// Where the pointer points in the picture an app drew for it.
pub fn hotspot(surface: &WlSurface) -> Point<i32, Logical> {
    with_states(surface, |states| {
        states
            .data_map
            .get::<CursorImageSurfaceData>()
            .map(|d| d.lock().unwrap().hotspot)
            .unwrap_or_default()
    })
}

impl Edges {
    /// The pointer for resizing at these edges.
    pub fn cursor(self) -> CursorIcon {
        match (self.left || self.right, self.top || self.bottom) {
            (true, true) if self.left == self.top => CursorIcon::NwseResize,
            (true, true) => CursorIcon::NeswResize,
            (true, false) => CursorIcon::EwResize,
            (false, true) => CursorIcon::NsResize,
            (false, false) => CursorIcon::Default,
        }
    }
}

impl Ferrite {
    /// The pointer to show at `pos`.
    pub fn cursor_at(&self, pos: Point<f64, Logical>) -> CursorImageStatus {
        if self.pointer_hidden {
            return CursorImageStatus::Hidden;
        }
        let app = match &self.cursor_image {
            CursorImageStatus::Surface(s) if !s.alive() => CursorImageStatus::default_named(),
            c => c.clone(),
        };
        if self.osk_contains(pos) {
            return CursorImageStatus::default_named();
        }
        let Some(shell) = self.shell.as_ref() else {
            return app;
        };
        CursorImageStatus::Named(if shell.lock.is_some() {
            shell.cursor(pos)
        } else if self.selecting_screenshot() {
            CursorIcon::Crosshair
        } else if let Some(grab) = &self.grab {
            match grab {
                Grab::Resize { edges, .. } => edges.cursor(),
                // A click on a titlebar isn't a drag yet.
                Grab::Move {
                    window, start_loc, ..
                } if self.space.element_location(window) == Some(*start_loc) => CursorIcon::Default,
                Grab::Move { .. } => CursorIcon::Grabbing,
            }
        } else if self.seat.get_pointer().is_some_and(|p| p.is_grabbed()) {
            // A button is down in an app (selecting text…): still the app's.
            return app;
        } else if shell.contains(pos) {
            shell.cursor(pos)
        } else if self.overview.is_some() {
            CursorIcon::Default
        } else {
            match self.hit(pos).map(|h| h.part) {
                Some(Part::Edge(edges)) => edges.cursor(),
                Some(Part::Content) => return app,
                // A layer surface, or nothing.
                None => return app,
                Some(_) => CursorIcon::Default,
            }
        })
    }

    /// An app moved the hotspot along with a new pointer picture.
    pub fn cursor_commit(&mut self, surface: &WlSurface) {
        if !matches!(&self.cursor_image, CursorImageStatus::Surface(s) if s == surface) {
            return;
        }
        with_states(surface, |states| {
            let delta = states
                .cached_state
                .get::<SurfaceAttributes>()
                .current()
                .buffer_delta
                .take();
            if let (Some(delta), Some(data)) =
                (delta, states.data_map.get::<CursorImageSurfaceData>())
            {
                data.lock().unwrap().hotspot -= delta;
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resize_cursors_follow_the_edges() {
        let e = |left, right, top, bottom| Edges {
            left,
            right,
            top,
            bottom,
        };
        for (edges, icon) in [
            (e(true, false, false, false), CursorIcon::EwResize),
            (e(false, false, false, true), CursorIcon::NsResize),
            (e(true, false, true, false), CursorIcon::NwseResize),
            (e(false, true, false, true), CursorIcon::NwseResize),
            (e(false, true, true, false), CursorIcon::NeswResize),
            (e(true, false, false, true), CursorIcon::NeswResize),
        ] {
            assert_eq!(edges.cursor(), icon);
        }
    }
}
