use std::time::Duration;

use anyhow::Context;
use calloop::LoopHandle;
use smithay::backend::renderer::buffer_dimensions;
use smithay::backend::renderer::damage::OutputDamageTracker;
use smithay::backend::renderer::element::RenderElement;
use smithay::output::{Output, WeakOutput};
use smithay::reexports::wayland_server::protocol::wl_shm;
use smithay::utils::{Buffer, Physical, Rectangle, Scale, Size, Transform};
use smithay::wayland::foreign_toplevel_list::{ForeignToplevelHandle, ForeignToplevelWeakHandle};
use smithay::wayland::image_capture_source::{
    ImageCaptureSource, ImageCaptureSourceHandler, OutputCaptureSourceHandler,
    OutputCaptureSourceState, ToplevelCaptureSourceHandler, ToplevelCaptureSourceState,
};
use smithay::wayland::image_copy_capture::{
    BufferConstraints, CaptureFailureReason, DmabufConstraints, Frame, FrameRef,
    ImageCopyCaptureHandler, ImageCopyCaptureState, Session, SessionRef,
};

use crate::renderer::capture::{self, on_sync_point_signalled, render_into_buffer, CaptureBuffer};
use crate::renderer::{FhtRenderElement, FhtRenderer, OutputElementsResult};
use crate::state::{send_frame_for_screencast_window, Fht, State};
use crate::utils::get_monotonic_time;
use crate::window::Window;

enum CaptureTarget {
    Output(WeakOutput),
    Toplevel(ForeignToplevelWeakHandle),
}

#[derive(Debug)]
pub struct CaptureSession {
    session: Session,
    pending_frame: Option<Frame>,
    damage_tracker: Option<OutputDamageTracker>,
}

impl Fht {
    /// Get the output a source gets rendered with, and the window for toplevel sources.
    fn resolve_capture_source(
        &self,
        source: &ImageCaptureSource,
    ) -> Option<(Output, Option<Window>)> {
        match source.user_data().get::<CaptureTarget>()? {
            CaptureTarget::Output(output) => {
                // NOTE: output_state keeps disconnected outputs around, the space doesn't.
                let output = output.upgrade()?;
                let connected = self.space.outputs().any(|o| *o == output);
                connected.then_some((output, None))
            }
            CaptureTarget::Toplevel(handle) => {
                let identifier = handle.upgrade()?.identifier();
                let swap_window = self.space.interactive_swap_window();
                let window = self.space.windows().chain(swap_window).find(|window| {
                    window
                        .foreign_toplevel_handle()
                        .is_some_and(|h| h.identifier() == identifier)
                })?;
                let output = self.space.output_for_surface(&window.wl_surface())?;
                Some((output.clone(), Some(window.clone())))
            }
        }
    }

    /// Stop all the sessions capturing this `output`.
    pub fn stop_output_captures(&mut self, output: &Output) {
        self.stop_captures(|target| matches!(target, CaptureTarget::Output(o) if o == output));
    }

    /// Stop all the sessions capturing the toplevel behind `handle`.
    pub fn stop_toplevel_captures(&mut self, handle: &ForeignToplevelHandle) {
        let identifier = handle.identifier();
        self.stop_captures(|target| {
            matches!(target, CaptureTarget::Toplevel(weak)
                if weak.upgrade().is_some_and(|h| h.identifier() == identifier))
        });
    }

    fn stop_captures(&mut self, is_target: impl Fn(&CaptureTarget) -> bool) {
        // Dropping a session sends stopped and fails its frames.
        self.capture_sessions.retain(|capture| {
            let source = capture.session.source();
            !source.user_data().get().is_some_and(&is_target)
        });
    }

    /// Fulfill the pending capture frames that depend on this `output`.
    pub fn render_image_copy_captures<R: FhtRenderer>(
        &mut self,
        output: &Output,
        renderer: &mut R,
        output_elements_result: &OutputElementsResult<R>,
        target_presentation_time: Duration,
    ) where
        FhtRenderElement<R>: RenderElement<R>,
        smithay::backend::renderer::element::surface::WaylandSurfaceRenderElement<R>:
            RenderElement<R>,
    {
        crate::profile_function!();
        let mut captures = std::mem::take(&mut self.capture_sessions);

        for capture in &mut captures {
            if capture.pending_frame.is_none() {
                continue;
            }

            let Some((target_output, window)) =
                self.resolve_capture_source(&capture.session.source())
            else {
                continue;
            };
            if target_output != *output {
                continue;
            }

            if let Some(window) = window.as_ref() {
                if self.is_locked() {
                    continue; // nope
                }

                if !self
                    .space
                    .visible_windows_for_output(output)
                    .any(|w| w == window)
                {
                    // read comment of send_frame_for_screencast_window
                    send_frame_for_screencast_window(
                        output,
                        &self.output_state,
                        window,
                        target_presentation_time,
                    );
                }
            }

            let Some(mut constraints) = capture.session.current_constraints() else {
                continue;
            };

            let Some(size) = capture_size(output, window.as_ref()) else {
                continue;
            };

            let buffer_size = Size::new(size.w, size.h);
            if constraints.size != buffer_size {
                constraints.size = buffer_size;
                capture.session.update_constraints(constraints);
                capture.damage_tracker = None;
                if let Some(frame) = capture.pending_frame.take() {
                    frame.fail(CaptureFailureReason::BufferConstraints);
                }
                continue;
            }

            // The frame can predate the last constraints update. Check before computing damage,
            // otherwise the retry has to wait for new damage.
            if let Some(frame) = capture
                .pending_frame
                .take_if(|frame| buffer_dimensions(&frame.buffer()) != Some(buffer_size))
            {
                frame.fail(CaptureFailureReason::BufferConstraints);
                continue;
            }

            let scale = Scale::from(output.current_scale().integer_scale() as f64);
            let result = match window {
                Some(window) => {
                    // FIXME: capture the cursor for toplevels too
                    let elements = window.capture_elements(renderer, scale);
                    capture_frame(
                        capture,
                        &self.loop_handle,
                        renderer,
                        &elements,
                        size,
                        scale,
                        Transform::Normal,
                    )
                }
                None => capture_frame(
                    capture,
                    &self.loop_handle,
                    renderer,
                    output_elements_result.with_cursor(capture.session.draw_cursor()),
                    size,
                    scale,
                    output.current_transform(),
                ),
            };

            if let Err(err) = result {
                error!(?err, "Failed to render for image-copy-capture");
                capture.damage_tracker = None;
                if let Some(frame) = capture.pending_frame.take() {
                    frame.fail(CaptureFailureReason::Unknown);
                }
            }
        }

        self.capture_sessions = captures;
    }
}

fn capture_frame<R: FhtRenderer, E: RenderElement<R>>(
    capture: &mut CaptureSession,
    loop_handle: &LoopHandle<'static, State>,
    renderer: &mut R,
    elements: &[E],
    size: Size<i32, Physical>,
    scale: Scale<f64>,
    transform: Transform,
) -> anyhow::Result<()> {
    let dt = capture::damage_tracker(&mut capture.damage_tracker, size, scale, transform);
    let (damage, _) = dt.damage_output(1, elements)?;

    let Some(damage) = damage.cloned() else {
        return Ok(());
    };
    let Some(frame) = capture.pending_frame.take() else {
        return Ok(());
    };

    let buffer = CaptureBuffer::new(&frame.buffer()).context("unknown capture buffer")?;
    let sync = render_into_buffer(
        renderer,
        &buffer,
        size,
        scale,
        transform,
        Rectangle::from_size(size),
        elements.iter().rev(),
    )?;

    let area = transform.transform_size(size).to_logical(1);
    let damage: Vec<_> = damage
        .into_iter()
        // turn the physical damage rects into buffer-local space
        .map(|rect| rect.to_logical(1).to_buffer(1, transform.invert(), &area))
        .collect();

    let now = get_monotonic_time();
    on_sync_point_signalled(loop_handle, sync, move || {
        frame.success(transform, damage, now)
    });
    Ok(())
}

impl State {
    #[cfg_attr(not(feature = "udev-backend"), allow(unused_variables))]
    fn capture_dmabuf_constraints(&mut self, needs_alpha: bool) -> Option<DmabufConstraints> {
        #[cfg(feature = "udev-backend")]
        #[allow(irrefutable_let_patterns)]
        if let crate::backend::Backend::Udev(data) = &mut self.backend {
            use smithay::backend::allocator::Fourcc;

            let node = data.primary_gpu;
            let mut renderer = data.gpu_manager.single_renderer(&node).ok()?;
            let egl = renderer.as_mut().egl_context();

            // Offer everything we can render to, in a stable order since clients may rely on it
            // when renegotiating formats.
            let mut formats: Vec<(Fourcc, Vec<_>)> = Vec::new();
            for format in egl.dmabuf_render_formats().iter() {
                match formats.iter_mut().find(|(code, _)| *code == format.code) {
                    Some((_, modifiers)) => modifiers.push(format.modifier),
                    None => formats.push((format.code, vec![format.modifier])),
                }
            }
            if formats.is_empty() {
                return None;
            }

            // Some clients just pick the first format, see capture_constraints.
            let preferred = if needs_alpha {
                [Fourcc::Argb8888, Fourcc::Xrgb8888]
            } else {
                [Fourcc::Xrgb8888, Fourcc::Argb8888]
            };
            formats.sort_by_key(|(code, _)| {
                let position = preferred.iter().position(|format| format == code);
                position.unwrap_or(preferred.len())
            });

            return Some(DmabufConstraints { node, formats });
        }

        None
    }
}

impl ImageCaptureSourceHandler for State {}

impl OutputCaptureSourceHandler for State {
    fn output_capture_source_state(&mut self) -> &mut OutputCaptureSourceState {
        &mut self.fht.output_capture_source_state
    }

    fn output_source_created(&mut self, source: ImageCaptureSource, output: &Output) {
        source
            .user_data()
            .insert_if_missing(|| CaptureTarget::Output(output.downgrade()));
    }
}

impl ToplevelCaptureSourceHandler for State {
    fn toplevel_capture_source_state(&mut self) -> &mut ToplevelCaptureSourceState {
        &mut self.fht.toplevel_capture_source_state
    }

    fn toplevel_source_created(
        &mut self,
        source: ImageCaptureSource,
        toplevel: ForeignToplevelHandle,
    ) {
        source
            .user_data()
            .insert_if_missing(|| CaptureTarget::Toplevel(toplevel.downgrade()));
    }
}

impl ImageCopyCaptureHandler for State {
    fn image_copy_capture_state(&mut self) -> &mut ImageCopyCaptureState {
        &mut self.fht.image_copy_capture_state
    }

    fn capture_constraints(&mut self, source: &ImageCaptureSource) -> Option<BufferConstraints> {
        let (output, window) = self.fht.resolve_capture_source(source)?;
        let needs_alpha = window.is_some(); // a toplevel buffer might be transparent
        let size = capture_size(&output, window.as_ref())?;
        let size: Size<i32, Buffer> = Size::new(size.w, size.h);

        // NOTE: Some clients (grim, wl-mirror) pick the first available format without asking too
        // many questions, so order them by priority.
        let shm = if needs_alpha {
            vec![wl_shm::Format::Argb8888, wl_shm::Format::Xrgb8888]
        } else {
            vec![wl_shm::Format::Xrgb8888]
        };

        let dma = self.capture_dmabuf_constraints(needs_alpha);

        Some(BufferConstraints { size, shm, dma })
    }

    fn new_session(&mut self, session: Session) {
        self.fht.capture_sessions.push(CaptureSession {
            session,
            pending_frame: None,
            damage_tracker: None,
        });
    }

    fn frame(&mut self, session: &SessionRef, frame: Frame) {
        let Some(capture) = self
            .fht
            .capture_sessions
            .iter_mut()
            .find(|capture| capture.session == *session)
        else {
            frame.fail(CaptureFailureReason::Stopped);
            return;
        };
        capture.pending_frame = Some(frame);

        if let Some((output, _)) = self.fht.resolve_capture_source(&session.source()) {
            self.fht.queue_redraw(&output);
        }
    }

    fn frame_aborted(&mut self, frame: FrameRef) {
        for capture in &mut self.fht.capture_sessions {
            if capture.pending_frame.as_ref().is_some_and(|f| *f == frame) {
                capture.pending_frame = None;
            }
        }
    }

    fn session_destroyed(&mut self, session: SessionRef) {
        self.fht
            .capture_sessions
            .retain(|capture| capture.session != session);
        self.fht.image_copy_capture_state.cleanup();
    }
}

fn capture_size(output: &Output, window: Option<&Window>) -> Option<Size<i32, Physical>> {
    Some(match window {
        Some(window) => {
            let scale = Scale::from(output.current_scale().integer_scale() as f64);
            window.capture_size(scale)
        }
        None => output.current_mode()?.size,
    })
}
