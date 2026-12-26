use smithay::backend::renderer::element::solid::SolidColorRenderElement;
use smithay::backend::renderer::element::surface::WaylandSurfaceRenderElement;
use smithay::backend::renderer::element::Kind;
use smithay::output::Output;
use smithay::reexports::wayland_protocols::ext::session_lock::v1::server::ext_session_lock_v1::ExtSessionLockV1;
use smithay::reexports::wayland_server::protocol::wl_output::WlOutput;
use smithay::reexports::wayland_server::Resource;
use smithay::utils::Point;
use smithay::wayland::compositor::{send_surface_state, with_states};
use smithay::wayland::fractional_scale::with_fractional_scale;
use smithay::wayland::session_lock::{self, LockSurface, SessionLockHandler, SessionLocker};

use crate::output::OutputExt;
use crate::renderer::surface::push_elements_from_surface_tree;
use crate::renderer::FhtRenderer;
use crate::state::{Fht, State};

crate::fht_render_elements! {
    SessionLockRenderElement<R> => {
        ClearBackdrop = SolidColorRenderElement,
        LockSurface = WaylandSurfaceRenderElement<R>,
    }
}

impl SessionLockHandler for State {
    fn lock_state(&mut self) -> &mut session_lock::SessionLockManagerState {
        &mut self.fht.session_lock_manager_state
    }

    fn lock(&mut self, locker: session_lock::SessionLocker) {
        if let LockState::Locked(lock) = &self.fht.lock_state {
            // We are already locked:
            // 1. If the previous lock is still working, don't handle the new one. This could be an
            //    attack trying to replace the existing screenlock with one that accepts anything
            // 2. If the previous lock is dead, allow the new lock. This can be used as a fallback
            //    mechanism, for example this happened quite a lot when testing my lockscreen with
            //    quickshell.
            if lock.is_alive() {
                info!("Ignoring new lock request as session is already locked");
                return;
            }

            info!("locking session with new session lock");
            let lock = locker.ext_session_lock().clone();
            locker.lock();

            // No need to reset rendered_with_lock, the lock surface will just replace the previous
            // one in the next frame.
            self.fht.lock_state = LockState::Locked(lock);

            return;
        }

        info!("locking session");
        // We are not locked already. We first need to wait for the lock client to create surfaces
        // for all the outputs, so that when we confirm the lock, all outputs are covered
        // properly.
        // Whenever the lock client commits a surface, we try to pass into the locked state.
        self.fht.lock_state = LockState::WaitingForSurfaces(locker);
        for state in self.fht.output_state.values_mut() {
            state.rendered_with_lock = false;
        }

        self.fht.queue_redraw_all();
    }

    fn unlock(&mut self) {
        self.fht.lock_state = LockState::Unlocked;
        // "Unlock" all the outputs
        let outputs = self.fht.space.outputs().cloned().collect::<Vec<_>>();
        for output in &outputs {
            let output_state = self.fht.output_state.get_mut(output).unwrap();
            output_state.rendered_with_lock = false;
            let _ = output_state.lock_surface.take();
        }

        self.update_keyboard_focus();
        self.fht.queue_redraw_all();
    }

    fn new_surface(&mut self, lock_surface: LockSurface, wl_output: WlOutput) {
        trace!(id = %lock_surface.wl_surface().id(), "new lock surface");
        let Some(output) = Output::from_resource(&wl_output) else {
            return;
        };

        // Configure our surface for the output
        let output_size = output.geometry().size;
        lock_surface.with_pending_state(|state| {
            state.size = Some((output_size.w as u32, output_size.h as u32).into());
        });
        let scale = output.current_scale();
        let transform = output.current_transform();
        let wl_surface = lock_surface.wl_surface();
        with_states(wl_surface, |data| {
            send_surface_state(wl_surface, data, scale.integer_scale(), transform);
            with_fractional_scale(data, |fractional| {
                fractional.set_preferred_scale(scale.fractional_scale());
            });
        });

        lock_surface.send_configure();

        let output_state = self.fht.output_state.get_mut(&output).unwrap();
        output_state.lock_surface = Some(lock_surface.clone());
        output_state.redraw_state.queue();

        if output == *self.fht.space.active_output() {
            // Focus the newly placed lock surface.
            self.set_keyboard_focus(Some(lock_surface.wl_surface().clone()));
        }
    }

    fn lock_destroyed(&mut self, lock: &ExtSessionLockV1) {
        // Only the pending lock can cancel locking, other clients must not unlock the session.
        if let LockState::WaitingForSurfaces(locker) | LockState::Locking(locker) =
            &self.fht.lock_state
        {
            if locker.ext_session_lock() == lock {
                self.unlock();
            }
        }
    }
}

impl Fht {
    pub fn is_locked(&self) -> bool {
        // Fail closed: as soon as a lock is requested, session contents and input must be hidden,
        // even if the lock client is slow (or never) providing surfaces.
        matches!(
            &self.lock_state,
            LockState::Locked(_) | LockState::Locking(_) | LockState::WaitingForSurfaces(_)
        )
    }

    pub fn try_continue_locking(&mut self) {
        if !matches!(self.lock_state, LockState::WaitingForSurfaces(_)) {
            return;
        }

        let has_surfaces = self
            .output_state
            .iter()
            // State of disconnected outputs is never removed, and they will never get a lock
            // surface, so only wait for outputs that still exist.
            .filter(|(output, _)| self.space.outputs().any(|o| o == *output))
            .all(|(_, state)| state.lock_surface.is_some());
        if !has_surfaces {
            trace!("not locking session, waiting for other lock surfaces");
            // still didn't map everything.
            return;
        }

        // Even though we have mapped surfaces, we still need to render a single frame with a clear
        // color backdrop. This is done in order to not leak session contents.
        let LockState::WaitingForSurfaces(locker) = std::mem::take(&mut self.lock_state) else {
            unreachable!()
        };

        trace!("starting lock procedure");
        self.lock_state = LockState::Locking(locker);
        // Initiate the redrawing with the lock backdrop
        self.queue_redraw_all();
    }

    pub fn render_session_lock<R: FhtRenderer>(
        &mut self,
        renderer: &mut R,
        output: &Output,
        push: &mut dyn FnMut(SessionLockRenderElement<R>),
    ) {
        let scale = output.current_scale().integer_scale() as f64;
        if !self.is_locked() {
            return;
        }

        // Black while the lock client is still mapping its surfaces, red once locked, where it
        // can only be seen if a lock surface is missing (the lock client died, new output, etc).
        let backdrop_color = if matches!(self.lock_state, LockState::Locked(_)) {
            [1., 0., 0., 1.]
        } else {
            [0., 0., 0., 1.]
        };

        let output_state = self.output_state.get_mut(output).unwrap();
        // Inform that we finally rendered this output with its designated lock surface.
        output_state.rendered_with_lock = true;

        if let Some(lock_surface) = output_state.lock_surface.as_ref() {
            push_elements_from_surface_tree(
                renderer,
                lock_surface.wl_surface(),
                Point::default(),
                scale,
                1.0,
                Kind::ScanoutCandidate,
                &mut |e| push(e.into()),
            );
        }

        // Always cover the output unless xray is enabled, so nothing leaks when there's no lock
        // surface (yet), for example on a newly connected output or if the lock client died.
        if !self.config.general.session_lock_xray {
            output_state
                .lock_backdrop
                .update(output.geometry().size, backdrop_color);
            push(SessionLockRenderElement::ClearBackdrop(
                SolidColorRenderElement::from_buffer(
                    &output_state.lock_backdrop,
                    Point::default(),
                    scale,
                    1.0,
                    Kind::Unspecified,
                ),
            ));
        }
    }
}

/// The locking state of the compositor.
#[derive(Default, Debug)]
pub enum LockState {
    /// The compositor is unlocked and displays content as usual.
    #[default]
    Unlocked,
    /// We are waiting for all lock surfaces to appear.
    WaitingForSurfaces(SessionLocker),
    /// The session is locking.
    Locking(SessionLocker),
    /// The session is locked.
    Locked(ExtSessionLockV1),
}
