//! The real backend: libseat session, DRM/KMS outputs, GLES rendering
//! (hardware or llvmpipe), libinput.
//!
//! One GPU; every connected display gets an output, laid out left to right
//! (order, mode and on/off come from the desktop settings). Displays can be
//! plugged in and out while running.

use std::time::Duration;

use smithay::{
    backend::{
        allocator::{
            Fourcc,
            gbm::{GbmAllocator, GbmBufferFlags, GbmDevice},
        },
        drm::{
            DrmDevice, DrmDeviceFd, DrmEvent, DrmNode, NodeType,
            compositor::{DrmCompositor, FrameFlags},
            exporter::gbm::GbmFramebufferExporter,
        },
        egl::{EGLContext, EGLDisplay},
        input::InputEvent,
        libinput::{LibinputInputBackend, LibinputSessionInterface},
        renderer::{
            ImportDma,
            element::{
                AsRenderElements, Kind,
                memory::{MemoryRenderBuffer, MemoryRenderBufferRenderElement},
                surface::WaylandSurfaceRenderElement,
            },
            gles::GlesRenderer,
        },
        session::{Event as SessionEvent, Session, libseat::LibSeatSession},
        udev::{UdevBackend, UdevEvent, primary_gpu},
    },
    desktop::layer_map_for_output,
    output::{Mode as WlMode, Output, PhysicalProperties, Subpixel},
    reexports::{
        calloop::EventLoop,
        drm::control::{Device as _, Mode as DrmMode, ModeTypeFlags, connector, crtc},
        input::{Device as InputDevice, Libinput},
        rustix::fs::OFlags,
        wayland_server::backend::GlobalId,
    },
    render_elements,
    utils::{DeviceFd, Logical, Point, Rectangle, Scale, Transform},
    wayland::shell::wlr_layer::Layer,
};

use crate::shell::Task;
use crate::state::Ferrite;
use crate::wm::{self, TITLEBAR, TitlebarKey};

type GbmDrmCompositor =
    DrmCompositor<GbmAllocator<DrmDeviceFd>, GbmFramebufferExporter<DrmDeviceFd>, (), DrmDeviceFd>;

render_elements! {
    pub FrameElement<=GlesRenderer>;
    Memory=MemoryRenderBufferRenderElement<GlesRenderer>,
    Surface=WaylandSurfaceRenderElement<GlesRenderer>,
}

pub struct Udev {
    session: LibSeatSession,
    libinput: Libinput,
    /// Pointers and touchpads, to apply settings to.
    pub input_devices: Vec<InputDevice>,
    drm: DrmDevice,
    gbm: GbmDevice<DrmDeviceFd>,
    render_node: Option<DrmNode>,
    renderer: GlesRenderer,
    pub heads: Vec<Head>,
    cursor: MemoryRenderBuffer,
}

/// One lit display.
pub struct Head {
    pub output: Output,
    global: GlobalId,
    conn: connector::Handle,
    crtc: crtc::Handle,
    mode: DrmMode,
    compositor: GbmDrmCompositor,
    /// A frame is queued and we are waiting for its vblank.
    frame_pending: bool,
    /// Needs a new frame.
    dirty: bool,
}

impl Udev {
    pub fn change_vt(&mut self, vt: i32) {
        if let Err(e) = self.session.change_vt(vt) {
            tracing::warn!("VT switch failed: {e}");
        }
    }
}

/// No preferred mode (some virtual or forced displays): the largest up to
/// 1920x1200, else the first.
fn fallback_mode(modes: &[DrmMode]) -> DrmMode {
    modes
        .iter()
        .filter(|m| {
            let (w, h) = m.size();
            w <= 1920 && h <= 1200
        })
        .max_by_key(|m| {
            let (w, h) = m.size();
            (w as u32 * h as u32, m.vrefresh())
        })
        .copied()
        .unwrap_or(modes[0])
}

fn mode_name(m: &DrmMode) -> String {
    let (w, h) = m.size();
    format!("{w}x{h}@{}", m.vrefresh())
}

pub fn run(
    event_loop: &mut EventLoop<'static, Ferrite>,
    state: &mut Ferrite,
) -> Result<(), String> {
    let (mut session, notifier) = LibSeatSession::new().map_err(|e| format!("libseat: {e}"))?;
    let seat_name = session.seat();

    // ---- GPU ----
    let gpu_path = primary_gpu(&seat_name)
        .ok()
        .flatten()
        .or_else(|| {
            smithay::backend::udev::all_gpus(&seat_name)
                .ok()
                .and_then(|g| g.into_iter().next())
        })
        .ok_or("no GPU found")?;
    tracing::info!("using GPU {}", gpu_path.display());
    let fd = session
        .open(
            &gpu_path,
            OFlags::RDWR | OFlags::CLOEXEC | OFlags::NOCTTY | OFlags::NONBLOCK,
        )
        .map_err(|e| format!("open {}: {e}", gpu_path.display()))?;
    let fd = DrmDeviceFd::new(DeviceFd::from(fd));
    let (drm, drm_notifier) = DrmDevice::new(fd.clone(), true).map_err(|e| format!("drm: {e}"))?;
    let gbm = GbmDevice::new(fd.clone()).map_err(|e| format!("gbm: {e}"))?;
    let render_node = DrmNode::from_file(&fd)
        .ok()
        .and_then(|n| n.node_with_type(NodeType::Render).and_then(Result::ok));

    let egl = unsafe { EGLDisplay::new(gbm.clone()) }.map_err(|e| format!("egl: {e}"))?;
    let ctx = EGLContext::new(&egl).map_err(|e| format!("egl context: {e}"))?;
    let renderer = unsafe { GlesRenderer::new(ctx) }.map_err(|e| format!("gles: {e}"))?;

    // ---- input ----
    let mut libinput =
        Libinput::new_with_udev::<LibinputSessionInterface<LibSeatSession>>(session.clone().into());
    libinput
        .udev_assign_seat(&seat_name)
        .map_err(|_| "libinput seat")?;
    let input_backend = LibinputInputBackend::new(libinput.clone());

    let handle = event_loop.handle();
    handle
        .insert_source(input_backend, |event, _, state| {
            match &event {
                InputEvent::DeviceAdded { device } => {
                    let mut d = device.clone();
                    crate::input::configure_device(&mut d, &state.config.input);
                    if let Some(u) = state.udev.as_mut() {
                        u.input_devices.push(d);
                    }
                }
                InputEvent::DeviceRemoved { device } => {
                    if let Some(u) = state.udev.as_mut() {
                        u.input_devices.retain(|d| d != device);
                    }
                }
                _ => {}
            }
            state.process_input_event(event)
        })
        .map_err(|e| format!("input source: {e}"))?;

    handle
        .insert_source(notifier, |event, _, state| {
            let Some(udev) = state.udev.as_mut() else {
                return;
            };
            match event {
                SessionEvent::PauseSession => {
                    tracing::info!("session paused");
                    udev.libinput.suspend();
                    udev.drm.pause();
                    for h in &mut udev.heads {
                        h.frame_pending = false;
                    }
                }
                SessionEvent::ActivateSession => {
                    tracing::info!("session resumed");
                    if udev.libinput.resume().is_err() {
                        tracing::warn!("libinput resume failed");
                    }
                    if let Err(e) = udev.drm.activate(false) {
                        tracing::warn!("drm activate: {e}");
                    }
                    for h in &mut udev.heads {
                        let _ = h.compositor.reset_state();
                    }
                    state.configure_outputs();
                    state.needs_redraw = true;
                }
            }
        })
        .map_err(|e| format!("session source: {e}"))?;

    handle
        .insert_source(drm_notifier, |event, _, state| match event {
            DrmEvent::VBlank(crtc) => {
                let mut done = None;
                if let Some(udev) = state.udev.as_mut()
                    && let Some(h) = udev.heads.iter_mut().find(|h| h.crtc == crtc)
                {
                    let _ = h.compositor.frame_submitted();
                    h.frame_pending = false;
                    done = Some(h.output.clone());
                }
                if let Some(o) = done {
                    state.send_frame_callbacks(&o);
                }
            }
            DrmEvent::Error(e) => tracing::error!("drm: {e}"),
        })
        .map_err(|e| format!("drm source: {e}"))?;

    // Displays plugged in or out.
    match UdevBackend::new(&seat_name) {
        Ok(udev_backend) => {
            handle
                .insert_source(udev_backend, |event, _, state| {
                    if let UdevEvent::Changed { .. } = event {
                        tracing::info!("displays changed");
                        state.configure_outputs();
                    }
                })
                .map_err(|e| format!("udev source: {e}"))?;
        }
        Err(e) => tracing::warn!("no display hotplug: {e}"),
    }

    state.udev = Some(Udev {
        session,
        libinput,
        input_devices: Vec::new(),
        drm,
        gbm,
        render_node,
        renderer,
        heads: Vec::new(),
        cursor: cursor_buffer(),
    });
    state.configure_outputs();
    if state.udev.as_ref().is_some_and(|u| u.heads.is_empty()) {
        return Err("no connected display".into());
    }

    // Start the pointer in the middle of the primary display.
    if let Some(geo) = state.output_geometry() {
        let pointer = state.seat.get_pointer().unwrap();
        pointer.set_location(crate::state::center(geo));
    }
    state.needs_redraw = true;
    Ok(())
}

impl Ferrite {
    /// Light up connected displays as the settings say, turn off the rest,
    /// and lay them out left to right.
    pub fn configure_outputs(&mut self) {
        let Some(udev) = self.udev.as_mut() else {
            return;
        };
        let Ok(res) = udev.drm.resource_handles() else {
            return;
        };
        let connected: Vec<connector::Info> = res
            .connectors()
            .iter()
            .filter_map(|&c| udev.drm.get_connector(c, true).ok())
            .filter(|c| c.state() == connector::State::Connected && !c.modes().is_empty())
            .collect();
        let name_of =
            |c: &connector::Info| format!("{}-{}", c.interface().as_str(), c.interface_id());
        let any_enabled = connected
            .iter()
            .any(|c| self.config.display(&name_of(c)).enabled);
        let wanted: Vec<(connector::Info, DrmMode)> = connected
            .iter()
            .enumerate()
            .filter(|(i, c)| self.config.display(&name_of(c)).enabled || (!any_enabled && *i == 0))
            .map(|(_, c)| {
                let cfg = self.config.display(&name_of(c));
                let mode = c
                    .modes()
                    .iter()
                    .find(|m| !cfg.mode.is_empty() && mode_name(m) == cfg.mode)
                    .or_else(|| {
                        c.modes()
                            .iter()
                            .find(|m| m.mode_type().contains(ModeTypeFlags::PREFERRED))
                    })
                    .copied()
                    .unwrap_or_else(|| fallback_mode(c.modes()));
                (c.clone(), mode)
            })
            .collect();

        // Turn off displays that went away or were switched off.
        let mut removed = Vec::new();
        udev.heads.retain(|h| {
            let keep = wanted.iter().any(|(c, _)| c.handle() == h.conn);
            if !keep {
                removed.push((h.output.clone(), h.global.clone()));
            }
            keep
        });
        for (output, global) in removed {
            tracing::info!("output {} off", output.name());
            self.space.unmap_output(&output);
            self.display_handle.remove_global::<Ferrite>(global);
        }

        for (conn, mode) in &wanted {
            let wl_mode = WlMode::from(*mode);
            if let Some(h) = udev.heads.iter_mut().find(|h| h.conn == conn.handle()) {
                if h.mode != *mode {
                    match h.compositor.use_mode(*mode) {
                        Ok(()) => {
                            h.mode = *mode;
                            h.output.add_mode(wl_mode);
                            h.output
                                .change_current_state(Some(wl_mode), None, None, None);
                            h.dirty = true;
                        }
                        Err(e) => tracing::warn!("mode change: {e:?}"),
                    }
                }
                continue;
            }
            // A new display: find a free CRTC for it.
            let used: Vec<crtc::Handle> = udev.heads.iter().map(|h| h.crtc).collect();
            let Some(crtc) = conn
                .encoders()
                .iter()
                .filter_map(|&e| udev.drm.get_encoder(e).ok())
                .flat_map(|enc| res.filter_crtcs(enc.possible_crtcs()))
                .find(|c| !used.contains(c))
            else {
                tracing::warn!("no free CRTC for {}", name_of(conn));
                continue;
            };
            let name = name_of(conn);
            let (pw, ph) = conn.size().unwrap_or((0, 0));
            let output = Output::new(
                name.clone(),
                PhysicalProperties {
                    size: (pw as i32, ph as i32).into(),
                    subpixel: Subpixel::Unknown,
                    make: "Ferrite".into(),
                    model: format!("{:?}", conn.interface()),
                },
            );
            for m in conn.modes() {
                output.add_mode(WlMode::from(*m));
            }
            output.change_current_state(Some(wl_mode), Some(Transform::Normal), None, None);
            if let Some(p) = conn
                .modes()
                .iter()
                .find(|m| m.mode_type().contains(ModeTypeFlags::PREFERRED))
            {
                output.set_preferred(WlMode::from(*p));
            }
            let surface = match udev.drm.create_surface(crtc, *mode, &[conn.handle()]) {
                Ok(s) => s,
                Err(e) => {
                    tracing::warn!("{name}: drm surface: {e}");
                    continue;
                }
            };
            let allocator = GbmAllocator::new(
                udev.gbm.clone(),
                GbmBufferFlags::RENDERING | GbmBufferFlags::SCANOUT,
            );
            let exporter = GbmFramebufferExporter::new(udev.gbm.clone(), udev.render_node);
            let compositor = match GbmDrmCompositor::new(
                &output,
                surface,
                None,
                allocator,
                exporter,
                [Fourcc::Argb8888, Fourcc::Xrgb8888],
                udev.renderer.dmabuf_formats(),
                udev.drm.cursor_size(),
                Some(udev.gbm.clone()),
            ) {
                Ok(c) => c,
                Err(e) => {
                    tracing::warn!("{name}: drm compositor: {e:?}");
                    continue;
                }
            };
            let (w, h) = mode.size();
            tracing::info!("output {name} {w}x{h}@{}", mode.vrefresh());
            let global = output.create_global::<Ferrite>(&self.display_handle);
            udev.heads.push(Head {
                output,
                global,
                conn: conn.handle(),
                crtc,
                mode: *mode,
                compositor,
                frame_pending: false,
                dirty: true,
            });
        }

        // Layout: left to right by the settings' order, then connector name.
        let mut order: Vec<(i32, String, usize)> = udev
            .heads
            .iter()
            .enumerate()
            .map(|(i, h)| {
                let name = h.output.name();
                (self.config.display(&name).order, name, i)
            })
            .collect();
        order.sort();
        let mut x = 0;
        let mut geos = Vec::new();
        for (_, _, i) in order {
            let h = &mut udev.heads[i];
            let (w, hh) = h.mode.size();
            self.space.map_output(&h.output, (x, 0));
            h.output
                .change_current_state(None, None, None, Some((x, 0).into()));
            geos.push(Rectangle::<i32, Logical>::new(
                (x, 0).into(),
                (w as i32, hh as i32).into(),
            ));
            h.dirty = true;
            x += w as i32;
        }
        let info = ferrite_config::OutputsInfo {
            outputs: connected
                .iter()
                .map(|c| {
                    let name = name_of(c);
                    let head = udev.heads.iter().find(|h| h.conn == c.handle());
                    let mut modes: Vec<String> = Vec::new();
                    for m in c.modes() {
                        let n = mode_name(m);
                        if !modes.contains(&n) {
                            modes.push(n);
                        }
                    }
                    ferrite_config::OutputInfo {
                        description: format!("{:?} display", c.interface()),
                        preferred: c
                            .modes()
                            .iter()
                            .find(|m| m.mode_type().contains(ModeTypeFlags::PREFERRED))
                            .map(mode_name)
                            .unwrap_or_default(),
                        current: head.map(|h| mode_name(&h.mode)).unwrap_or_default(),
                        enabled: head.is_some(),
                        x: head
                            .and_then(|h| self.space.output_geometry(&h.output))
                            .map(|g| g.loc.x)
                            .unwrap_or(0),
                        modes,
                        name,
                    }
                })
                .collect(),
        };
        let _ = info.save();

        let primary = self.output_geometry();
        if let (Some(shell), Some(primary)) = (self.shell.as_mut(), primary) {
            shell.set_outputs(primary, &geos);
        }
        // Bring back windows and the pointer that are now off-screen.
        let lost: Vec<_> = self
            .windows
            .iter()
            .filter(|w| !self.minimized.contains(w))
            .filter(|w| {
                self.space
                    .element_geometry(w)
                    .is_some_and(|g| !geos.iter().any(|o| o.overlaps(g)))
            })
            .cloned()
            .collect();
        let pointer = self.seat.get_pointer().unwrap();
        let pos = pointer.current_location();
        if !geos.iter().any(|g| g.to_f64().contains(pos))
            && let Some(p) = primary
        {
            pointer.set_location(crate::state::center(p));
        }
        for w in lost {
            if wm::is_maximized(&w) {
                wm::win_state(&w).borrow_mut().restore = None;
                self.unmaximize(&w, None);
            }
            self.place(&w);
        }
        self.needs_redraw = true;
    }

    /// Render the outputs that need a new frame and can take one.
    pub fn render_if_needed(&mut self) {
        let Some(udev) = self.udev.as_mut() else {
            return;
        };
        if self.needs_redraw {
            for h in &mut udev.heads {
                h.dirty = true;
            }
        }
        if !udev.session.is_active() {
            return;
        }
        let ready: Vec<usize> = (0..udev.heads.len())
            .filter(|&i| udev.heads[i].dirty && !udev.heads[i].frame_pending)
            .collect();
        if ready.is_empty() {
            self.needs_redraw = false;
            return;
        }
        self.needs_redraw = false;

        // Desktop: redraw the shell and titlebars that changed.
        let focused = self.focused_window();
        let mut panel_visible = false;
        if self.shell.is_some() {
            let tasks = self
                .windows
                .iter()
                .map(|w| {
                    let minimized = self.minimized.contains(w);
                    Task {
                        title: wm::title(w),
                        app_id: wm::app_id(w),
                        active: focused.as_ref() == Some(w) && !minimized,
                        minimized,
                    }
                })
                .collect();
            let actions = self.shell.as_mut().unwrap().update(tasks);
            if !actions.is_empty() {
                self.run_shell_actions(actions);
            }
            self.update_titlebars();
            panel_visible = !self.focused_window().is_some_and(|w| wm::is_fullscreen(&w));
        }
        let decorated: Vec<_> = self
            .space
            .elements()
            .filter(|w| self.has_ssd(w))
            .cloned()
            .collect();
        for i in ready {
            self.render_head(i, &decorated, panel_visible);
        }
    }

    fn render_head(
        &mut self,
        i: usize,
        decorated: &[smithay::desktop::Window],
        panel_visible: bool,
    ) {
        let locked = self.locked();
        let Some(udev) = self.udev.as_mut() else {
            return;
        };
        let Udev {
            renderer,
            heads,
            cursor,
            ..
        } = udev;
        let head = &mut heads[i];
        head.dirty = false;
        let output = head.output.clone();
        let Some(out_geo) = self.space.output_geometry(&output) else {
            return;
        };
        let off = out_geo.loc;
        let scale = Scale::from(output.current_scale().fractional_scale());
        let mut elements: Vec<FrameElement> = Vec::new();
        let memory = |renderer: &mut GlesRenderer,
                      buf: &MemoryRenderBuffer,
                      loc: Point<i32, Logical>,
                      kind: Kind|
         -> Option<FrameElement> {
            MemoryRenderBufferRenderElement::from_buffer(
                renderer,
                (loc - off).to_f64().to_physical(scale),
                buf,
                None,
                None,
                None,
                kind,
            )
            .map_err(|e| tracing::warn!("memory element: {e}"))
            .ok()
            .map(FrameElement::Memory)
        };

        // A shadow under `r`: its eight pieces from the shadow texture.
        let shadow = |renderer: &mut GlesRenderer,
                      tex: &crate::shell::ShadowTex,
                      r: Rectangle<i32, Logical>|
         -> Vec<FrameElement> {
            tex.pieces(r)
                .into_iter()
                .filter_map(|(src, dst)| {
                    MemoryRenderBufferRenderElement::from_buffer(
                        renderer,
                        (dst.loc - off).to_f64().to_physical(scale),
                        &tex.buffer,
                        None,
                        Some(src),
                        Some(dst.size),
                        Kind::Unspecified,
                    )
                    .ok()
                    .map(FrameElement::Memory)
                })
                .collect()
        };

        // Front to back.
        if self.cursor_visible {
            let pos = self.seat.get_pointer().unwrap().current_location();
            if out_geo.to_f64().contains(pos) {
                elements.extend(memory(renderer, cursor, pos.to_i32_round(), Kind::Cursor));
            }
        }
        let shell = self.shell.as_ref();
        if let Some(lock) = shell.and_then(|s| s.lock.as_ref()) {
            if lock.region.rect.overlaps(out_geo) {
                elements.extend(memory(
                    renderer,
                    &lock.region.buffer,
                    lock.region.rect.loc,
                    Kind::Unspecified,
                ));
            }
        } else if let Some(shell) = shell {
            for t in &shell.toasts {
                elements.extend(memory(
                    renderer,
                    &t.region.buffer,
                    t.region.rect.loc,
                    Kind::Unspecified,
                ));
                elements.extend(shadow(renderer, &shell.shadows.toast, t.region.rect));
            }
            if panel_visible {
                if let Some((_, r)) = shell.menu.as_ref() {
                    elements.extend(memory(renderer, &r.buffer, r.rect.loc, Kind::Unspecified));
                    elements.extend(shadow(renderer, &shell.shadows.menu, r.rect));
                }
                elements.extend(memory(
                    renderer,
                    &shell.panel.buffer,
                    shell.panel.rect.loc,
                    Kind::Unspecified,
                ));
            }
        }
        if !locked {
            let layers = |renderer: &mut GlesRenderer, which: &[Layer]| -> Vec<FrameElement> {
                let map = layer_map_for_output(&output);
                let mut out = Vec::new();
                for &l in which {
                    for layer in map.layers_on(l).rev() {
                        let Some(geo) = map.layer_geometry(layer) else {
                            continue;
                        };
                        let loc = geo.loc.to_physical_precise_round(scale);
                        out.extend(
                            layer.render_elements::<FrameElement>(renderer, loc, scale, 1.0),
                        );
                    }
                }
                out
            };
            elements.extend(layers(renderer, &[Layer::Overlay, Layer::Top]));
            for w in self.space.elements().rev() {
                let Some(geo) = self.space.element_geometry(w) else {
                    continue;
                };
                let deco = decorated.contains(w);
                let full = if deco {
                    Rectangle::new(
                        (geo.loc.x, geo.loc.y - TITLEBAR).into(),
                        (geo.size.w, geo.size.h + TITLEBAR).into(),
                    )
                } else {
                    geo
                };
                if !full.overlaps(out_geo) {
                    continue;
                }
                let render_loc =
                    (geo.loc - w.geometry().loc - off).to_physical_precise_round(scale);
                elements
                    .extend(w.render_elements::<FrameElement>(renderer, render_loc, scale, 1.0));
                if deco && let Some((key, buf)) = wm::win_state(w).borrow().titlebar.as_ref() {
                    let loc = Point::from((geo.loc.x, geo.loc.y - TITLEBAR));
                    elements.extend(memory(renderer, buf, loc, Kind::Unspecified));
                    if !key.maximized
                        && let Some(shell) = shell
                    {
                        let tex = if key.active {
                            &shell.shadows.window
                        } else {
                            &shell.shadows.window_inactive
                        };
                        elements.extend(shadow(renderer, tex, full));
                    }
                }
            }
            elements.extend(layers(renderer, &[Layer::Bottom, Layer::Background]));
        }
        if let Some(shell) = shell {
            for (geo, buf) in &shell.wallpapers {
                if *geo == out_geo {
                    elements.extend(memory(renderer, buf, geo.loc, Kind::Unspecified));
                }
            }
        }

        let bg = crate::BACKGROUND;
        match head
            .compositor
            .render_frame(renderer, &elements, bg, FrameFlags::DEFAULT)
        {
            Ok(frame) => {
                if !frame.is_empty {
                    match head.compositor.queue_frame(()) {
                        Ok(()) => head.frame_pending = true,
                        Err(e) => tracing::warn!("queue frame: {e:?}"),
                    }
                } else {
                    // Nothing changed on screen; clients still want their frame callbacks.
                    self.send_frame_callbacks(&output);
                }
            }
            Err(e) => tracing::warn!("render: {e:?}"),
        }
    }

    /// Re-render titlebars whose content changed.
    fn update_titlebars(&mut self) {
        let focused = self.focused_window();
        let windows: Vec<_> = self.space.elements().cloned().collect();
        for w in windows {
            if !self.has_ssd(&w) {
                continue;
            }
            let Some(geo) = self.space.element_geometry(&w) else {
                continue;
            };
            let key = TitlebarKey {
                title: wm::title(&w),
                app_id: wm::app_id(&w),
                width: geo.size.w,
                active: focused.as_ref() == Some(&w),
                maximized: wm::is_maximized(&w),
                hover: self
                    .hover
                    .as_ref()
                    .filter(|(hw, _)| *hw == w)
                    .map(|(_, p)| *p),
            };
            let state = wm::win_state(&w);
            if state.borrow().titlebar.as_ref().map(|(k, _)| k) == Some(&key) {
                continue;
            }
            let buf = self.shell.as_mut().unwrap().titlebar(key.clone());
            state.borrow_mut().titlebar = Some((key, buf));
        }
    }

    pub fn send_frame_callbacks(&mut self, output: &Output) {
        let time = self.start_time.elapsed();
        let throttle = Some(Duration::from_millis(995));
        for window in self.space.elements() {
            if self.space.outputs_for_element(window).contains(output) {
                window.send_frame(output, time, throttle, |_, _| Some(output.clone()));
            }
        }
        for layer in layer_map_for_output(output).layers() {
            layer.send_frame(output, time, throttle, |_, _| Some(output.clone()));
        }
    }
}

/// A 20x28 arrow cursor (white with a dark outline), ARGB8888.
fn cursor_buffer() -> MemoryRenderBuffer {
    const W: usize = 20;
    const H: usize = 28;
    // Arrow polygon in cursor pixels; the hotspot is at (0,0).
    let poly: [(f32, f32); 7] = [
        (1.0, 1.0),
        (1.0, 22.0),
        (6.5, 17.0),
        (10.5, 26.0),
        (14.0, 24.5),
        (10.0, 16.0),
        (17.0, 16.0),
    ];
    let inside = |x: f32, y: f32| {
        let mut c = false;
        let mut j = poly.len() - 1;
        for i in 0..poly.len() {
            let (xi, yi) = poly[i];
            let (xj, yj) = poly[j];
            if (yi > y) != (yj > y) && x < (xj - xi) * (y - yi) / (yj - yi) + xi {
                c = !c;
            }
            j = i;
        }
        c
    };
    let mut px = vec![0u8; W * H * 4];
    for y in 0..H {
        for x in 0..W {
            // 4x4 supersampling for smooth edges; outline = inside a 1.3px dilation.
            let (mut fill, mut edge) = (0u32, 0u32);
            for sy in 0..4 {
                for sx in 0..4 {
                    let fx = x as f32 + (sx as f32 + 0.5) / 4.0;
                    let fy = y as f32 + (sy as f32 + 0.5) / 4.0;
                    if inside(fx, fy) {
                        fill += 1;
                    } else if [
                        (-1.3, 0.0),
                        (1.3, 0.0),
                        (0.0, -1.3),
                        (0.0, 1.3),
                        (-0.9, -0.9),
                        (0.9, 0.9),
                        (-0.9, 0.9),
                        (0.9, -0.9),
                    ]
                    .iter()
                    .any(|(dx, dy)| inside(fx + dx, fy + dy))
                    {
                        edge += 1;
                    }
                }
            }
            let a = (fill + edge) as f32 / 16.0;
            let white = if fill + edge > 0 {
                fill as f32 / (fill + edge) as f32
            } else {
                0.0
            };
            let v = (255.0 * white * a) as u8; // premultiplied
            let i = (y * W + x) * 4;
            // Little-endian ARGB8888 = B, G, R, A in memory.
            px[i] = v;
            px[i + 1] = v;
            px[i + 2] = v;
            px[i + 3] = (255.0 * a) as u8;
        }
    }
    MemoryRenderBuffer::from_slice(
        &px,
        Fourcc::Argb8888,
        (W as i32, H as i32),
        1,
        Transform::Normal,
        None,
    )
}
