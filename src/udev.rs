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
            Bind, ExportMem, ImportDma, Offscreen, TextureMapping,
            damage::OutputDamageTracker,
            element::{
                AsRenderElements, Kind,
                memory::{MemoryRenderBuffer, MemoryRenderBufferRenderElement},
                solid::{SolidColorBuffer, SolidColorRenderElement},
                surface::{WaylandSurfaceRenderElement, render_elements_from_surface_tree},
                texture::{TextureBuffer, TextureRenderElement},
                utils::RescaleRenderElement,
            },
            gles::GlesRenderer,
            gles::GlesTexture,
        },
        session::{Event as SessionEvent, Session, libseat::LibSeatSession},
        udev::{UdevBackend, UdevEvent, primary_gpu},
    },
    desktop::layer_map_for_output,
    input::pointer::CursorImageStatus,
    output::{Mode as WlMode, Output, PhysicalProperties, Subpixel},
    reexports::{
        calloop::EventLoop,
        drm::control::{Device as _, Mode as DrmMode, ModeTypeFlags, connector, crtc},
        input::{
            Device as InputDevice, Event, Libinput,
            event::{DeviceEvent, EventTrait},
        },
        rustix::fs::OFlags,
        wayland_server::backend::GlobalId,
    },
    render_elements,
    utils::{Buffer as BufferCoord, DeviceFd, Logical, Point, Rectangle, Scale, Size, Transform},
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
    Solid=SolidColorRenderElement,
    Texture=TextureRenderElement<GlesTexture>,
}

render_elements! {
    /// What goes on screen: elements as they are, or scaled (window
    /// animations, the overview, zoom).
    pub OutputElement<=GlesRenderer>;
    Frame=FrameElement,
    Scaled=RescaleRenderElement<FrameElement>,
    Zoomed=RescaleRenderElement<RescaleRenderElement<FrameElement>>,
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
    cursors: crate::cursor::Cursors,
    /// Plain-colour overlays by name (kept so damage tracking knows them).
    solids: std::collections::HashMap<String, SolidColorBuffer>,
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
                InputEvent::DeviceAdded { device } => state.input_device_added(device),
                InputEvent::DeviceRemoved { device } => state.input_device_removed(device),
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
                    state.read_input_devices();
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
        cursors: crate::cursor::Cursors::new(
            state.config.accent(),
            state.config.accessibility.cursor_size,
        ),
        solids: Default::default(),
    });
    state.read_input_devices();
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
            let dcfg = self.config.display(&name_of(conn));
            let transform = rotation(dcfg.rotation);
            let oscale = smithay::output::Scale::Fractional(dcfg.scale.clamp(0.5, 4.0));
            if let Some(h) = udev.heads.iter_mut().find(|h| h.conn == conn.handle()) {
                if h.output.current_transform() != transform
                    || (h.output.current_scale().fractional_scale() - dcfg.scale.clamp(0.5, 4.0))
                        .abs()
                        > 0.001
                {
                    h.output
                        .change_current_state(None, Some(transform), Some(oscale), None);
                    h.dirty = true;
                }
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
            output.change_current_state(Some(wl_mode), Some(transform), Some(oscale), None);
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
            let (mw, mh) = h.mode.size();
            let logical = h
                .output
                .current_transform()
                .transform_size(Size::<i32, smithay::utils::Physical>::from((
                    mw as i32, mh as i32,
                )))
                .to_f64()
                .to_logical(h.output.current_scale().fractional_scale())
                .to_i32_round::<i32>();
            let (w, hh) = (logical.w as u16, logical.h as u16);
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
        let primary_scale = self
            .output()
            .map(|o| o.current_scale().fractional_scale().ceil() as i32)
            .unwrap_or(1);
        if let (Some(shell), Some(primary)) = (self.shell.as_mut(), primary) {
            shell.set_outputs(primary, &geos, primary_scale);
            // Titlebars are drawn at the shell's scale.
            for w in &self.windows {
                wm::win_state(w).borrow_mut().titlebar = None;
            }
        }
        if let Some(t) = self.night_applied {
            self.apply_night_light(Some(t));
        }
        self.osk_outputs_changed();
        self.refit_windows();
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

        // A screenshot asked for: grab the screen as it is now (no pointer).
        self.take_requested_screenshot();
        // Recording: the encoder gets the screen as it is now.
        self.record_frame();
        if let crate::screenshot::Shot::Selecting(sel) = &mut self.shot
            && sel.dirty
            && let Some(shell) = self.shell.as_mut()
        {
            shell.paint_screenshot_overlay(sel);
            sel.dirty = false;
        }

        // Desktop: redraw the shell and titlebars that changed.
        let focused = self.focused_window();
        if self.shell.is_some() {
            let tasks = self
                .task_windows()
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
            let ws = self.workspace_info();
            let actions = self.shell.as_mut().unwrap().update(tasks, ws);
            if !actions.is_empty() {
                self.run_shell_actions(actions);
            }
            self.update_titlebars();
            let panel_visible = !self.focused_window().is_some_and(|w| wm::is_fullscreen(&w));
            if let Some(shell) = self.shell.as_mut() {
                shell.set_panel_visible(panel_visible);
            }
        }
        let decorated: Vec<_> = self
            .space
            .elements()
            .filter(|w| self.has_ssd(w))
            .cloned()
            .collect();
        for i in ready {
            self.render_head(i, &decorated);
        }
    }

    /// Everything on `output`, front to back. The pointer (and the
    /// screenshot overlay, night light tint and zoom) only when drawing
    /// for the screen.
    fn head_elements(
        &mut self,
        output: &Output,
        decorated: &[smithay::desktop::Window],
        with_cursor: bool,
    ) -> Vec<OutputElement> {
        let locked = self.locked();
        let zoom = self.config.accessibility.zoom;
        let night = self.night_overlay;
        let pointer_pos = self.seat.get_pointer().unwrap().current_location();
        let cursor = self.cursor_at(pointer_pos);
        let hovered_slot = self.overview_hover();
        let accent = self.config.accent();
        let snap_preview = self.snap_shown();
        let ssd: Vec<smithay::desktop::Window> = self
            .overview
            .as_ref()
            .or(self.overview_out.as_ref())
            .map(|o| {
                o.slots
                    .iter()
                    .map(|(w, _)| w.clone())
                    .filter(|w| self.has_ssd(w))
                    .collect()
            })
            .unwrap_or_default();
        let Some(udev) = self.udev.as_mut() else {
            return Vec::new();
        };
        let Udev {
            renderer,
            cursors,
            solids,
            ..
        } = udev;
        let output = output.clone();
        let Some(out_geo) = self.space.output_geometry(&output) else {
            return Vec::new();
        };
        let off = out_geo.loc;
        let scale = Scale::from(output.current_scale().fractional_scale());
        let phys = |p: Point<i32, Logical>| (p - off).to_f64().to_physical(scale).to_i32_round();
        let mut elements: Vec<OutputElement> = Vec::new();
        let memory = |renderer: &mut GlesRenderer,
                      buf: &MemoryRenderBuffer,
                      loc: Point<i32, Logical>,
                      alpha: Option<f32>,
                      kind: Kind|
         -> Option<FrameElement> {
            MemoryRenderBufferRenderElement::from_buffer(
                renderer,
                (loc - off).to_f64().to_physical(scale),
                buf,
                alpha,
                None,
                None,
                kind,
            )
            .map_err(|e| tracing::warn!("memory element: {e}"))
            .ok()
            .map(FrameElement::Memory)
        };
        let mut solid = |key: &str, r: Rectangle<i32, Logical>, color: [f32; 4]| -> FrameElement {
            let buf = solids
                .entry(format!("{}/{key}", output.name()))
                .or_insert_with(|| SolidColorBuffer::new(r.size, color));
            buf.update(r.size, color);
            FrameElement::Solid(SolidColorRenderElement::from_buffer(
                buf,
                (r.loc - off).to_physical_precise_round(scale),
                scale,
                1.0,
                Kind::Unspecified,
            ))
        };
        let plain = |e: FrameElement| OutputElement::Frame(e);

        let rgba = |hex: u32, a: f32| {
            [
                ((hex >> 16) & 0xff) as f32 / 255.0 * a,
                ((hex >> 8) & 0xff) as f32 / 255.0 * a,
                (hex & 0xff) as f32 / 255.0 * a,
                a,
            ]
        };

        // Front to back.
        if let crate::screenshot::Shot::Selecting(sel) = &self.shot
            && sel.output == out_geo
            && with_cursor
        {
            elements.extend(
                memory(
                    renderer,
                    &sel.overlay,
                    sel.output.loc,
                    None,
                    Kind::Unspecified,
                )
                .map(plain),
            );
        }
        if with_cursor && out_geo.to_f64().contains(pointer_pos) {
            let at = pointer_pos.to_i32_round();
            match &cursor {
                CursorImageStatus::Hidden => {}
                CursorImageStatus::Named(icon) => {
                    let (buf, hot) = cursors.get(*icon);
                    elements
                        .extend(memory(renderer, buf, at - *hot, None, Kind::Cursor).map(plain));
                }
                // Drawn by the app itself.
                CursorImageStatus::Surface(s) => {
                    output.enter(s);
                    let loc = phys(at - crate::cursor::hotspot(s));
                    let drawn: Vec<FrameElement> = render_elements_from_surface_tree(
                        renderer,
                        s,
                        loc,
                        scale,
                        1.0,
                        Kind::Cursor,
                    );
                    elements.extend(drawn.into_iter().map(plain));
                }
            }
        }
        if let Some(k) = night
            && with_cursor
        {
            // Warm tint where the display can't change its colours itself.
            let strength = ((6500.0 - k.clamp(1000, 6500) as f32) / 5500.0) * 0.32;
            elements.push(plain(solid("night", out_geo, rgba(0xff8a1e, strength))));
        }
        // A picture of ours, at its place or on its way there.
        let posed = |renderer: &mut GlesRenderer,
                     buf: &MemoryRenderBuffer,
                     size: Size<i32, Logical>,
                     r: Rectangle<f64, Logical>,
                     alpha: f32|
         -> Option<OutputElement> {
            MemoryRenderBufferRenderElement::from_buffer(
                renderer,
                (r.loc - off.to_f64()).to_physical(scale),
                buf,
                (alpha < 1.0).then_some(alpha),
                Some(Rectangle::from_size(size.to_f64())),
                Some(r.size.to_i32_round()),
                Kind::Unspecified,
            )
            .map_err(|e| tracing::warn!("memory element: {e}"))
            .ok()
            .map(|e| OutputElement::Frame(FrameElement::Memory(e)))
        };
        let shell = self.shell.as_ref();
        // The on-screen keyboard, over everything.
        if let Some(osk) = self.osk.as_ref()
            && let Some(at) = osk.place()
        {
            let r = Rectangle::new(at, osk.region.rect.size);
            if r.overlaps(out_geo) && osk.region.rect.overlaps(out_geo) {
                elements.extend(posed(renderer, &osk.region.buffer, r.size, r.to_f64(), 1.0));
            }
        }
        if let Some(lock) = shell.and_then(|s| s.lock.as_ref()) {
            if lock.region.rect.overlaps(out_geo) {
                let r = lock.region.rect.to_f64();
                elements.extend(posed(
                    renderer,
                    &lock.region.buffer,
                    lock.region.rect.size,
                    r,
                    1.0,
                ));
            }
        } else if let Some(shell) = shell {
            for p in shell.poses() {
                if !p.rect.overlaps(out_geo.to_f64()) {
                    continue;
                }
                elements.extend(posed(renderer, p.buffer, p.size, p.rect, p.alpha));
                if let Some(tex) = p.shadow {
                    let at = p.rect.loc - off.to_f64();
                    let size = p.rect.size.to_i32_round();
                    elements.extend(
                        shadow(renderer, tex, at, size, scale, p.alpha)
                            .into_iter()
                            .map(plain),
                    );
                }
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
            elements.extend(
                layers(renderer, &[Layer::Overlay, Layer::Top])
                    .into_iter()
                    .map(plain),
            );
            for g in &self.ghosts {
                if g.on.is_some_and(|o| o != out_geo) {
                    continue;
                }
                let (r, alpha) = g.now();
                let size: Size<i32, Logical> = r.size.to_i32_round();
                if !r.overlaps(out_geo.to_f64()) || size.w < 1 || size.h < 1 {
                    continue;
                }
                elements.push(plain(FrameElement::Texture(
                    TextureRenderElement::from_texture_buffer(
                        (r.loc - off.to_f64()).to_physical(scale),
                        &g.picture,
                        Some(alpha),
                        Some(Rectangle::from_size(g.full_size().to_f64())),
                        Some(size),
                        Kind::Unspecified,
                    ),
                )));
            }
            if let Some((r, p)) = snap_preview
                && r.overlaps(out_geo)
            {
                let inner = Rectangle::new(
                    (r.loc.x + 8, r.loc.y + 8).into(),
                    ((r.size.w - 16).max(1), (r.size.h - 16).max(1)).into(),
                );
                elements.push(plain(solid("snap", inner, rgba(accent, 0.28 * p))));
            }
            let shadows = shell.map(|s| &s.shadows);
            if let Some(ov) = self.overview.as_ref().or(self.overview_out.as_ref()) {
                // The overview: every window shrunk into its slot, the rest
                // dimmed. They move there from their places, and back.
                let p = ov.shown.value();
                let open = self.overview.is_some();
                let mut order: Vec<usize> = Vec::new();
                for w in self.space.elements().rev() {
                    order.extend(ov.slots.iter().position(|(s, _)| s == w));
                }
                order.extend(
                    (0..ov.slots.len())
                        .filter(|i| !self.space.elements().any(|w| *w == ov.slots[*i].0)),
                );
                let mut rings = Vec::new();
                for i in order {
                    let (w, slot) = &ov.slots[i];
                    if !slot.overlaps(out_geo) {
                        continue;
                    }
                    let deco = decorated.contains(w) || ssd.contains(w);
                    let tb = if deco { TITLEBAR } else { 0 };
                    let shown = self.space.element_geometry(w).map(|g| {
                        Rectangle::new(
                            Point::from((g.loc.x, g.loc.y - tb)),
                            (g.size.w, g.size.h + tb).into(),
                        )
                    });
                    let size = shown.map(|r| r.size).unwrap_or_else(|| {
                        let s = w.geometry().size;
                        (s.w, s.h + tb).into()
                    });
                    let to = slot.to_f64();
                    // A minimized one fades in where it goes.
                    let (from, alpha) = match shown {
                        Some(r) => (r.to_f64(), 1.0),
                        None => (to, p as f32),
                    };
                    let m = |a: f64, b: f64| crate::anim::mix(a, b, p);
                    let seen = Rectangle::<f64, Logical>::new(
                        (m(from.loc.x, to.loc.x), m(from.loc.y, to.loc.y)).into(),
                        (m(from.size.w, to.size.w), m(from.size.h, to.size.h)).into(),
                    );
                    elements.extend(window_at(
                        renderer, w, size, deco, seen, off, scale, alpha, shadows,
                    ));
                    if open && p > 0.98 {
                        let ring = Rectangle::new(
                            (slot.loc.x - 4, slot.loc.y - 4).into(),
                            (slot.size.w + 8, slot.size.h + 8).into(),
                        );
                        if i == ov.selected {
                            rings.push(plain(solid("ov-sel", ring, rgba(accent, 1.0))));
                        } else if hovered_slot == Some(i) {
                            rings.push(plain(solid("ov-hover", ring, rgba(0xffffff, 0.35))));
                        }
                    }
                }
                elements.extend(rings);
                elements.push(plain(solid(
                    "dim",
                    out_geo,
                    rgba(0x000000, 0.55 * p as f32),
                )));
            } else {
                for w in self.space.elements().rev() {
                    let Some(geo) = self.space.element_geometry(w) else {
                        continue;
                    };
                    let deco = decorated.contains(w);
                    let tb = if deco { TITLEBAR } else { 0 };
                    let full = Rectangle::<i32, Logical>::new(
                        (geo.loc.x, geo.loc.y - tb).into(),
                        (geo.size.w, geo.size.h + tb).into(),
                    );
                    let anim = wm::win_state(w).borrow().anim;
                    let (seen, alpha) = match anim {
                        Some(a) => a.now(full),
                        None => (full.to_f64(), 1.0),
                    };
                    if !seen.overlaps(out_geo.to_f64())
                        || anim.is_some_and(|a| a.stays_on_screen())
                            && !out_geo.to_f64().contains(crate::state::center(full))
                    {
                        continue;
                    }
                    elements.extend(window_at(
                        renderer, w, full.size, deco, seen, off, scale, alpha, shadows,
                    ));
                }
            }
            elements.extend(
                layers(renderer, &[Layer::Bottom, Layer::Background])
                    .into_iter()
                    .map(plain),
            );
        }
        if let Some(shell) = shell {
            if let Some((old, left)) = shell.old_wallpaper() {
                for (geo, buf) in old.iter().filter(|(g, _)| *g == out_geo) {
                    elements.extend(posed(renderer, buf, geo.size, geo.to_f64(), left));
                }
            }
            for (geo, buf) in &shell.wallpapers {
                if *geo == out_geo {
                    elements
                        .extend(memory(renderer, buf, geo.loc, None, Kind::Unspecified).map(plain));
                }
            }
        }

        // Zoom: magnify around the pointer (it stays where it is on screen).
        if with_cursor && zoom > 1.01 {
            let origin = if out_geo.to_f64().contains(pointer_pos) {
                (pointer_pos - off.to_f64())
                    .to_physical(scale)
                    .to_i32_round()
            } else {
                phys(crate::state::center(out_geo).to_i32_round())
            };
            elements = elements
                .into_iter()
                .map(|e| match e {
                    OutputElement::Frame(e) => {
                        OutputElement::Scaled(RescaleRenderElement::from_element(e, origin, zoom))
                    }
                    OutputElement::Scaled(e) => {
                        OutputElement::Zoomed(RescaleRenderElement::from_element(e, origin, zoom))
                    }
                    other => other,
                })
                .collect();
        }
        elements
    }

    fn render_head(&mut self, i: usize, decorated: &[smithay::desktop::Window]) {
        let Some(output) = self.udev.as_ref().map(|u| u.heads[i].output.clone()) else {
            return;
        };
        if self.space.output_geometry(&output).is_none() {
            return;
        }
        let elements = self.head_elements(&output, decorated, true);
        let Some(udev) = self.udev.as_mut() else {
            return;
        };
        let Udev {
            renderer, heads, ..
        } = udev;
        let head = &mut heads[i];
        head.dirty = false;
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

    /// The screen of `output` as straight RGBA (no pointer): (pixels, w, h).
    pub fn capture_output(&mut self, output: &Output) -> Option<(Vec<u8>, i32, i32)> {
        self.capture_output_with(output, false)
    }

    /// Like [`Self::capture_output`]; `with_cursor` draws the pointer too
    /// (screen recordings).
    pub fn capture_output_with(
        &mut self,
        output: &Output,
        with_cursor: bool,
    ) -> Option<(Vec<u8>, i32, i32)> {
        let decorated: Vec<_> = self
            .space
            .elements()
            .filter(|w| self.has_ssd(w))
            .cloned()
            .collect();
        let elements = self.head_elements(output, &decorated, with_cursor);
        let size = output
            .current_transform()
            .transform_size(output.current_mode()?.size);
        let scale = Scale::from(output.current_scale().fractional_scale());
        let renderer = &mut self.udev.as_mut()?.renderer;
        let buf_size: Size<i32, BufferCoord> = (size.w, size.h).into();
        let mut tex: GlesTexture = renderer
            .create_buffer(Fourcc::Abgr8888, buf_size)
            .map_err(|e| tracing::warn!("screenshot buffer: {e:?}"))
            .ok()?;
        let mut fb = renderer.bind(&mut tex).ok()?;
        let mut damage = OutputDamageTracker::new(size, scale, Transform::Normal);
        damage
            .render_output(renderer, &mut fb, 0, &elements, crate::BACKGROUND)
            .map_err(|e| tracing::warn!("screenshot render: {e:?}"))
            .ok()?;
        let mapping = renderer
            .copy_framebuffer(&fb, Rectangle::from_size(buf_size), Fourcc::Abgr8888)
            .map_err(|e| tracing::warn!("screenshot read: {e:?}"))
            .ok()?;
        // Read back from a texture the rows come bottom row first (GL's
        // origin), while the mapping says it isn't flipped: screenshots
        // and recordings came out upside down.
        let bottom_up = !mapping.flipped();
        let data = renderer.map_texture(&mapping).ok()?;
        let (w, h) = (size.w, size.h);
        let row = (w * 4) as usize;
        let mut out = Vec::with_capacity(row * h as usize);
        for y in 0..h as usize {
            let src = if bottom_up { h as usize - 1 - y } else { y };
            out.extend_from_slice(&data[src * row..(src + 1) * row]);
        }
        // The screen is opaque, whatever the alpha channel says.
        for px in out.as_chunks_mut::<4>().0 {
            px[3] = 255;
        }
        Some((out, w, h))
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

    /// Take in the devices libinput found when it was started or resumed. It
    /// doesn't say so until one of them is used, which is too late for apps
    /// to learn that there is a touchscreen.
    fn read_input_devices(&mut self) {
        let Some(mut libinput) = self.udev.as_ref().map(|u| u.libinput.clone()) else {
            return;
        };
        if let Err(e) = libinput.dispatch() {
            tracing::warn!("libinput: {e}");
        }
        for event in &mut libinput {
            match event {
                Event::Device(DeviceEvent::Added(e)) => self.input_device_added(&e.device()),
                Event::Device(DeviceEvent::Removed(e)) => self.input_device_removed(&e.device()),
                _ => {}
            }
        }
    }

    fn input_device_added(&mut self, device: &InputDevice) {
        let mut d = device.clone();
        crate::input::configure_device(&mut d, &self.config.input);
        if let Some(u) = self.udev.as_mut() {
            u.input_devices.push(d);
        }
        self.tablet_added(device);
        self.input_devices_changed();
    }

    fn input_device_removed(&mut self, device: &InputDevice) {
        if let Some(u) = self.udev.as_mut() {
            u.input_devices.retain(|d| d != device);
        }
        self.tablet_removed(device);
        self.input_devices_changed();
    }

    fn input_devices_changed(&mut self) {
        let devices = self
            .udev
            .as_ref()
            .map(|u| u.input_devices.clone())
            .unwrap_or_default();
        self.touchscreens_changed(&devices);
    }

    pub fn send_frame_callbacks(&mut self, output: &Output) {
        let time = self.start_time.elapsed();
        let throttle = Some(Duration::from_millis(995));
        let int_scale = output.current_scale().integer_scale();
        let frac = output.current_scale().fractional_scale();
        let transform = output.current_transform();
        for window in self.space.elements() {
            if self.space.outputs_for_element(window).contains(output) {
                window.send_frame(output, time, throttle, |_, _| Some(output.clone()));
                // HiDPI: tell the app what scale to draw at.
                if let Some(surface) = smithay::wayland::seat::WaylandFocus::wl_surface(window) {
                    smithay::wayland::compositor::with_surface_tree_downward(
                        &surface,
                        (),
                        |_, _, _| smithay::wayland::compositor::TraversalAction::DoChildren(()),
                        |s, data, _| {
                            smithay::wayland::compositor::send_surface_state(
                                s, data, int_scale, transform,
                            );
                            smithay::wayland::fractional_scale::with_fractional_scale(data, |fs| {
                                fs.set_preferred_scale(frac)
                            });
                        },
                        |_, _, _| true,
                    );
                }
            }
        }
        // An app's own pointer picture may be animated.
        if let CursorImageStatus::Surface(s) = &self.cursor_image {
            smithay::desktop::utils::send_frames_surface_tree(s, output, time, throttle, |_, _| {
                Some(output.clone())
            });
        }
        for layer in layer_map_for_output(output).layers() {
            layer.send_frame(output, time, throttle, |_, _| Some(output.clone()));
        }
    }
}

/// The shadow under something `size` big at `at` (on the output).
fn shadow(
    renderer: &mut GlesRenderer,
    tex: &crate::shell::ShadowTex,
    at: Point<f64, Logical>,
    size: Size<i32, Logical>,
    scale: Scale<f64>,
    alpha: f32,
) -> Vec<FrameElement> {
    tex.pieces(Rectangle::from_size(size))
        .into_iter()
        .filter_map(|(src, dst)| {
            MemoryRenderBufferRenderElement::from_buffer(
                renderer,
                (at + dst.loc.to_f64()).to_physical(scale),
                &tex.buffer,
                (alpha < 1.0).then_some(alpha),
                Some(src),
                Some(dst.size),
                Kind::Unspecified,
            )
            .ok()
            .map(FrameElement::Memory)
        })
        .collect()
}

/// A window with its titlebar and shadow, its top left corner at `at`.
#[allow(clippy::too_many_arguments)]
fn window_elements(
    renderer: &mut GlesRenderer,
    w: &smithay::desktop::Window,
    size: Size<i32, Logical>,
    deco: bool,
    at: Point<f64, Logical>,
    scale: Scale<f64>,
    alpha: f32,
    shadows: Option<&crate::shell::Shadows>,
) -> Vec<FrameElement> {
    let tb = if deco { TITLEBAR } else { 0 };
    let content = at + Point::<i32, Logical>::from((0, tb)).to_f64() - w.geometry().loc.to_f64();
    let loc = content.to_physical(scale).to_i32_round();
    let mut out: Vec<FrameElement> = w.render_elements(renderer, loc, scale, alpha);
    if deco && let Some((key, buf)) = wm::win_state(w).borrow().titlebar.as_ref() {
        out.extend(
            MemoryRenderBufferRenderElement::from_buffer(
                renderer,
                at.to_physical(scale),
                buf,
                (alpha < 1.0).then_some(alpha),
                None,
                None,
                Kind::Unspecified,
            )
            .ok()
            .map(FrameElement::Memory),
        );
        if !key.maximized
            && let Some(s) = shadows
        {
            let tex = if key.active {
                &s.window
            } else {
                &s.window_inactive
            };
            out.extend(shadow(renderer, tex, at, size, scale, alpha));
        }
    }
    out
}

/// The same, stretched to fill `seen` (on the desktop; the output is at
/// `off`).
#[allow(clippy::too_many_arguments)]
fn window_at(
    renderer: &mut GlesRenderer,
    w: &smithay::desktop::Window,
    size: Size<i32, Logical>,
    deco: bool,
    seen: Rectangle<f64, Logical>,
    off: Point<i32, Logical>,
    scale: Scale<f64>,
    alpha: f32,
    shadows: Option<&crate::shell::Shadows>,
) -> Vec<OutputElement> {
    let at = seen.loc - off.to_f64();
    let win = window_elements(renderer, w, size, deco, at, scale, alpha, shadows);
    let full = size.to_f64();
    if (seen.size.w - full.w).abs() < 0.01 && (seen.size.h - full.h).abs() < 0.01 {
        return win.into_iter().map(OutputElement::Frame).collect();
    }
    let origin = at.to_physical(scale).to_i32_round();
    let by = Scale::from((seen.size.w / full.w.max(1.0), seen.size.h / full.h.max(1.0)));
    win.into_iter()
        .map(|e| OutputElement::Scaled(RescaleRenderElement::from_element(e, origin, by)))
        .collect()
}

impl Ferrite {
    /// A picture of a window as it is now, with its shadow, and how far that
    /// reaches around it.
    pub fn picture_of(
        &mut self,
        w: &smithay::desktop::Window,
        full: Rectangle<i32, Logical>,
    ) -> Option<(TextureBuffer<GlesTexture>, i32)> {
        let deco = self.has_ssd(w);
        let scale = self
            .output_at(crate::state::center(full))
            .map_or(1.0, |o| o.current_scale().fractional_scale());
        let shadows = self.shell.as_ref().map(|s| &s.shadows);
        let margin = shadows.map_or(0, |s| s.window.pad);
        let renderer = &mut self.udev.as_mut()?.renderer;
        // At whole pixels, so the picture is as sharp as the window.
        let px = scale.ceil() as i32;
        let s = Scale::from(px as f64);
        let m = Point::<i32, Logical>::from((margin, margin)).to_f64();
        let elements = window_elements(renderer, w, full.size, deco, m, s, 1.0, shadows);
        let (pw, ph) = (
            (full.size.w + 2 * margin) * px,
            (full.size.h + 2 * margin) * px,
        );
        let mut tex: GlesTexture = renderer
            .create_buffer(Fourcc::Abgr8888, (pw, ph).into())
            .ok()?;
        {
            let mut fb = renderer.bind(&mut tex).ok()?;
            let mut damage = OutputDamageTracker::new((pw, ph), s, Transform::Normal);
            damage
                .render_output(renderer, &mut fb, 0, &elements, [0.0; 4])
                .map_err(|e| tracing::warn!("window picture: {e:?}"))
                .ok()?;
        }
        let buffer = TextureBuffer::from_texture(renderer, tex, px, Transform::Normal, None);
        Some((buffer, margin))
    }
}

/// Display rotation from the settings (degrees clockwise).
fn rotation(deg: u32) -> Transform {
    match deg % 360 {
        90 => Transform::_90,
        180 => Transform::_180,
        270 => Transform::_270,
        _ => Transform::Normal,
    }
}

impl Ferrite {
    /// Warm the displays' colours (night light), or set them back. Uses the
    /// display's colour tables when it has them, else a tint over the screen.
    pub fn apply_night_light(&mut self, kelvin: Option<u32>) {
        let Some(udev) = self.udev.as_mut() else {
            return;
        };
        let (r, g, b) = crate::workspaces::kelvin_rgb(kelvin.unwrap_or(6500));
        let mut all_ok = true;
        for h in &udev.heads {
            let len = udev
                .drm
                .get_crtc(h.crtc)
                .map(|c| c.gamma_length() as usize)
                .unwrap_or(0);
            if len < 2 {
                all_ok = false;
                continue;
            }
            let ramp = |m: f64| -> Vec<u16> {
                (0..len)
                    .map(|i| ((i as f64 / (len - 1) as f64) * m * 65535.0) as u16)
                    .collect()
            };
            if let Err(e) = udev.drm.set_gamma(h.crtc, &ramp(r), &ramp(g), &ramp(b)) {
                tracing::debug!("gamma: {e}");
                all_ok = false;
            }
        }
        self.night_overlay = if all_ok { None } else { kelvin };
        self.needs_redraw = true;
    }
}

impl Udev {
    /// Redraw the pointer in a new accent colour.
    pub fn set_accent(&mut self, accent: u32, cursor_size: f64) {
        self.cursors = crate::cursor::Cursors::new(accent, cursor_size);
        for head in &mut self.heads {
            head.dirty = true;
        }
    }
}
