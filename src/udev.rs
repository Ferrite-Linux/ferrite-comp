//! The real backend: libseat session, DRM/KMS output, GLES rendering
//! (hardware or llvmpipe), libinput.
//!
//! First version: one GPU, one output (the first connected connector, its
//! preferred mode). Hotplug and multi-monitor come later.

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
        udev::primary_gpu,
    },
    desktop::layer_map_for_output,
    output::{Mode as WlMode, Output, PhysicalProperties, Subpixel},
    reexports::{
        calloop::EventLoop,
        drm::control::{Device as _, ModeTypeFlags, connector, crtc},
        input::Libinput,
        rustix::fs::OFlags,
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
    drm: DrmDevice,
    renderer: GlesRenderer,
    compositor: GbmDrmCompositor,
    pub output: Output,
    cursor: MemoryRenderBuffer,
    /// A frame is queued and we are waiting for its vblank.
    frame_pending: bool,
}

impl Udev {
    pub fn change_vt(&mut self, vt: i32) {
        if let Err(e) = self.session.change_vt(vt) {
            tracing::warn!("VT switch failed: {e}");
        }
    }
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
    let (mut drm, drm_notifier) =
        DrmDevice::new(fd.clone(), true).map_err(|e| format!("drm: {e}"))?;
    let gbm = GbmDevice::new(fd.clone()).map_err(|e| format!("gbm: {e}"))?;
    let render_node = DrmNode::from_file(&fd)
        .ok()
        .and_then(|n| n.node_with_type(NodeType::Render).and_then(Result::ok));

    let egl = unsafe { EGLDisplay::new(gbm.clone()) }.map_err(|e| format!("egl: {e}"))?;
    let ctx = EGLContext::new(&egl).map_err(|e| format!("egl context: {e}"))?;
    let renderer = unsafe { GlesRenderer::new(ctx) }.map_err(|e| format!("gles: {e}"))?;

    // ---- output: first connected connector ----
    let res = drm
        .resource_handles()
        .map_err(|e| format!("drm resources: {e}"))?;
    let (conn, mode, crtc) = res
        .connectors()
        .iter()
        .filter_map(|&c| drm.get_connector(c, true).ok())
        .filter(|c| c.state() == connector::State::Connected && !c.modes().is_empty())
        .find_map(|c| {
            let mode = c
                .modes()
                .iter()
                .find(|m| m.mode_type().contains(ModeTypeFlags::PREFERRED))
                .copied()
                .unwrap_or(c.modes()[0]);
            let crtc = pick_crtc(&drm, &c, &res)?;
            Some((c, mode, crtc))
        })
        .ok_or("no connected display")?;
    let (w, h) = mode.size();
    tracing::info!(
        "output {:?}-{} {}x{}@{}",
        conn.interface(),
        conn.interface_id(),
        w,
        h,
        mode.vrefresh()
    );

    let name = format!("{}-{}", conn.interface().as_str(), conn.interface_id());
    let (pw, ph) = conn.size().unwrap_or((0, 0));
    let output = Output::new(
        name,
        PhysicalProperties {
            size: (pw as i32, ph as i32).into(),
            subpixel: Subpixel::Unknown,
            make: "Ferrite".into(),
            model: "Display".into(),
        },
    );
    let wl_mode = WlMode::from(mode);
    output.change_current_state(
        Some(wl_mode),
        Some(Transform::Normal),
        None,
        Some((0, 0).into()),
    );
    output.set_preferred(wl_mode);
    let _global = output.create_global::<Ferrite>(&state.display_handle);
    state.space.map_output(&output, (0, 0));
    if let Some(shell) = state.shell.as_mut() {
        shell.set_output(Rectangle::from_size((w as i32, h as i32).into()));
    }

    let surface = drm
        .create_surface(crtc, mode, &[conn.handle()])
        .map_err(|e| format!("drm surface: {e}"))?;
    let allocator = GbmAllocator::new(
        gbm.clone(),
        GbmBufferFlags::RENDERING | GbmBufferFlags::SCANOUT,
    );
    let exporter = GbmFramebufferExporter::new(gbm.clone(), render_node);
    let renderer_formats = renderer.dmabuf_formats();
    let cursor_size = drm.cursor_size();
    let compositor = GbmDrmCompositor::new(
        &output,
        surface,
        None,
        allocator,
        exporter,
        [Fourcc::Argb8888, Fourcc::Xrgb8888],
        renderer_formats,
        cursor_size,
        Some(gbm.clone()),
    )
    .map_err(|e| format!("drm compositor: {e:?}"))?;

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
                    udev.frame_pending = false;
                }
                SessionEvent::ActivateSession => {
                    tracing::info!("session resumed");
                    if udev.libinput.resume().is_err() {
                        tracing::warn!("libinput resume failed");
                    }
                    if let Err(e) = udev.drm.activate(false) {
                        tracing::warn!("drm activate: {e}");
                    }
                    let _ = udev.compositor.reset_state();
                    state.needs_redraw = true;
                }
            }
        })
        .map_err(|e| format!("session source: {e}"))?;

    handle
        .insert_source(drm_notifier, |event, _, state| match event {
            DrmEvent::VBlank(_) => {
                tracing::trace!("vblank");
                if let Some(udev) = state.udev.as_mut() {
                    let _ = udev.compositor.frame_submitted();
                    udev.frame_pending = false;
                }
                state.send_frame_callbacks();
            }
            DrmEvent::Error(e) => tracing::error!("drm: {e}"),
        })
        .map_err(|e| format!("drm source: {e}"))?;

    state.udev = Some(Udev {
        session,
        libinput,
        drm,
        renderer,
        compositor,
        output,
        cursor: cursor_buffer(),
        frame_pending: false,
    });

    // Start the pointer in the middle of the screen.
    let pointer = state.seat.get_pointer().unwrap();
    pointer.set_location((w as f64 / 2.0, h as f64 / 2.0).into());
    state.needs_redraw = true;
    Ok(())
}

/// A CRTC that one of the connector's encoders can drive.
fn pick_crtc(
    drm: &DrmDevice,
    conn: &connector::Info,
    res: &smithay::reexports::drm::control::ResourceHandles,
) -> Option<crtc::Handle> {
    conn.encoders()
        .iter()
        .filter_map(|&e| drm.get_encoder(e).ok())
        .flat_map(|enc| res.filter_crtcs(enc.possible_crtcs()))
        .next()
}

impl Ferrite {
    /// Render a frame if something changed and the previous one is on screen.
    pub fn render_if_needed(&mut self) {
        if !self.needs_redraw {
            return;
        }
        let Some(udev) = self.udev.as_ref() else {
            return;
        };
        if udev.frame_pending || !udev.session.is_active() {
            tracing::trace!(
                pending = udev.frame_pending,
                active = udev.session.is_active(),
                "render skipped"
            );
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
        let udev = self.udev.as_mut().unwrap();
        let output = udev.output.clone();
        let scale = Scale::from(output.current_scale().fractional_scale());
        let renderer = &mut udev.renderer;
        let mut elements: Vec<FrameElement> = Vec::new();
        let memory = |renderer: &mut GlesRenderer,
                      buf: &MemoryRenderBuffer,
                      loc: Point<i32, Logical>,
                      kind: Kind|
         -> Option<FrameElement> {
            MemoryRenderBufferRenderElement::from_buffer(
                renderer,
                loc.to_f64().to_physical(scale),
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

        // Front to back.
        if self.cursor_visible {
            let pos = self.seat.get_pointer().unwrap().current_location();
            elements.extend(memory(
                renderer,
                &udev.cursor,
                pos.to_i32_round(),
                Kind::Cursor,
            ));
        }
        if let Some(shell) = self.shell.as_ref()
            && panel_visible
        {
            if let Some((_, r)) = shell.menu.as_ref() {
                elements.extend(memory(renderer, &r.buffer, r.rect.loc, Kind::Unspecified));
            }
            elements.extend(memory(
                renderer,
                &shell.panel.buffer,
                shell.panel.rect.loc,
                Kind::Unspecified,
            ));
        }
        let out_loc = self
            .space
            .output_geometry(&output)
            .map(|g| g.loc)
            .unwrap_or_default();
        let layers = |renderer: &mut GlesRenderer, which: &[Layer]| -> Vec<FrameElement> {
            let map = layer_map_for_output(&output);
            let mut out = Vec::new();
            for &l in which {
                for layer in map.layers_on(l).rev() {
                    let Some(geo) = map.layer_geometry(layer) else {
                        continue;
                    };
                    let loc = (geo.loc + out_loc).to_physical_precise_round(scale);
                    out.extend(layer.render_elements::<FrameElement>(renderer, loc, scale, 1.0));
                }
            }
            out
        };
        elements.extend(layers(renderer, &[Layer::Overlay, Layer::Top]));
        for w in self.space.elements().rev() {
            let Some(geo) = self.space.element_geometry(w) else {
                continue;
            };
            let render_loc = (geo.loc - w.geometry().loc).to_physical_precise_round(scale);
            elements.extend(w.render_elements::<FrameElement>(renderer, render_loc, scale, 1.0));
            if self.shell.is_some()
                && let Some((_, buf)) = wm::win_state(w).borrow().titlebar.as_ref()
                && decorated.contains(w)
            {
                let loc = Point::from((geo.loc.x, geo.loc.y - TITLEBAR));
                elements.extend(memory(renderer, buf, loc, Kind::Unspecified));
            }
        }
        elements.extend(layers(renderer, &[Layer::Bottom, Layer::Background]));
        if let Some((geo, buf)) = self.shell.as_ref().and_then(|s| s.wallpaper.as_ref()) {
            elements.extend(memory(renderer, buf, geo.loc, Kind::Unspecified));
        }

        let bg = crate::BACKGROUND;
        match udev
            .compositor
            .render_frame(&mut udev.renderer, &elements, bg, FrameFlags::DEFAULT)
        {
            Ok(frame) => {
                tracing::trace!(
                    empty = frame.is_empty,
                    elements = elements.len(),
                    "rendered"
                );
                if !frame.is_empty {
                    match udev.compositor.queue_frame(()) {
                        Ok(()) => udev.frame_pending = true,
                        Err(e) => tracing::warn!("queue frame: {e:?}"),
                    }
                } else {
                    // Nothing changed on screen; clients still want their frame callbacks.
                    self.send_frame_callbacks();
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

    pub fn send_frame_callbacks(&mut self) {
        let Some(output) = self.output() else { return };
        let time = self.start_time.elapsed();
        let throttle = Some(Duration::from_millis(995));
        for window in self.space.elements() {
            window.send_frame(&output, time, throttle, |_, _| Some(output.clone()));
        }
        for layer in layer_map_for_output(&output).layers() {
            layer.send_frame(&output, time, throttle, |_, _| Some(output.clone()));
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
