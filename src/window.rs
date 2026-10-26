use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use owning_ref::MutexGuardRef;
use smithay::backend::renderer::element::surface::WaylandSurfaceRenderElement;
use smithay::backend::renderer::element::{self, Kind};
// use smithay::desktop::Window;
use smithay::desktop::utils::{
    bbox_from_surface_tree, output_update, send_frames_surface_tree,
    take_presentation_feedback_surface_tree, under_from_surface_tree, with_surfaces_surface_tree,
    OutputPresentationFeedback,
};
use smithay::desktop::{PopupManager, WindowSurfaceType};
use smithay::output::{Output, WeakOutput};
use smithay::reexports::wayland_protocols::wp::presentation_time::server::wp_presentation_feedback;
use smithay::reexports::wayland_protocols::xdg::shell::server::xdg_toplevel::State;
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use smithay::reexports::wayland_server::Resource as _;
use smithay::utils::{IsAlive, Logical, Physical, Point, Rectangle, Scale, Serial, Size};
use smithay::wayland::background_effect::BackgroundEffectSurfaceCachedState;
use smithay::wayland::compositor::{send_surface_state, with_states, HookId, SurfaceData};
use smithay::wayland::foreign_toplevel_list::ForeignToplevelHandle;
use smithay::wayland::fractional_scale::with_fractional_scale;
use smithay::wayland::shell::xdg::{
    SurfaceCachedState, ToplevelCachedState, ToplevelSurface, XdgToplevelSurfaceData,
};

use crate::renderer::surface::push_elements_from_surface_tree;
use crate::renderer::FhtRenderer;
use crate::state::ResolvedWindowRules;
use crate::utils::region::region_to_non_overlapping_rects;

#[derive(Debug, Clone)]
pub struct Window {
    inner: Arc<WindowInner>,
}

impl PartialEq for Window {
    fn eq(&self, other: &Self) -> bool {
        self.inner.id == other.inner.id
    }
}

impl IsAlive for Window {
    fn alive(&self) -> bool {
        self.inner.toplevel.alive()
    }
}

static WINDOW_IDS: AtomicUsize = AtomicUsize::new(0);
#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq)]
pub struct WindowId(usize);
impl WindowId {
    /// Create a unique [`WindowId`].
    ///
    /// Panics when you create [`usize::MAX - 1`] items.
    pub fn unique() -> Self {
        Self(WINDOW_IDS.fetch_add(1, Ordering::SeqCst))
    }
}

impl std::ops::Deref for WindowId {
    type Target = usize;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}
impl PartialEq<usize> for WindowId {
    fn eq(&self, other: &usize) -> bool {
        self.0 == *other
    }
}

#[derive(Debug)]
struct WindowInner {
    id: WindowId,
    toplevel: ToplevelSurface,
    data: Mutex<WindowData>,
}

// NOTE: This type is public just for the sake of getting the rules out of the window
// It is not meant to be accessed by the rest of the compositor logic, but owning_ref requires that
// the type is public, soo, can't do much about that :/
#[derive(Debug)]
pub struct WindowData {
    bbox: Rectangle<i32, Logical>,
    entered_outputs: HashMap<WeakOutput, Rectangle<i32, Logical>>,
    offscreen_element_id: Option<element::Id>,
    pre_commit_hook_id: Option<HookId>,
    // Rules need to be re-resolved when window state change
    rules: ResolvedWindowRules,
    need_to_resolve_rules: bool,
    foreign_toplevel_handle: Option<ForeignToplevelHandle>,
}

impl Window {
    pub fn new(toplevel: ToplevelSurface) -> Self {
        Self {
            inner: Arc::new(WindowInner {
                id: WindowId::unique(),
                toplevel,
                data: Mutex::new(WindowData {
                    bbox: Rectangle::default(),
                    entered_outputs: HashMap::new(),
                    offscreen_element_id: None,
                    pre_commit_hook_id: None,
                    rules: ResolvedWindowRules::default(),
                    need_to_resolve_rules: false,
                    foreign_toplevel_handle: None,
                }),
            }),
        }
    }

    pub fn id(&self) -> WindowId {
        self.inner.id
    }

    pub fn toplevel(&self) -> &ToplevelSurface {
        &self.inner.toplevel
    }

    pub fn wl_surface(&self) -> &WlSurface {
        self.toplevel().wl_surface()
    }

    pub fn send_pending_configure(&self) -> Option<Serial> {
        self.inner.toplevel.send_pending_configure()
    }

    pub fn send_configure(&self) -> Serial {
        self.toplevel().send_configure()
    }

    /// Returns the configure throttle state.
    ///
    /// In order to not spam the window with configure requests, we check for specific state changes
    /// (like buffer size changes) and only send if the previous value we sent is committed.
    ///
    /// This helps with stuff like interactive resize on high polling rate mice, and avoids us
    /// sending a ton of configure request calls in each loop cycle.
    ///
    /// Code is from niri, thank you very much
    pub fn configure_throttle_state(&self) -> ConfigureThrottleState {
        let toplevel = self.toplevel();
        let _span = trace_span!("Window::configure_intent", surface = ?toplevel.wl_surface().id())
            .entered();

        with_states(toplevel.wl_surface(), |states| {
            let attributes = states
                .data_map
                .get::<XdgToplevelSurfaceData>()
                .unwrap()
                .lock()
                .unwrap();
            let mut guard = states.cached_state.get::<ToplevelCachedState>();
            let current_committed = guard.current().last_acked.as_ref().map(|c| &c.state);

            if let Some(server_pending) = &attributes.server_pending {
                let current_server = attributes.current_server_state();
                if *server_pending != current_server {
                    let mut current_server_same_size = current_server.clone();
                    current_server_same_size.size = server_pending.size;
                    if current_server_same_size == *server_pending {
                        let Some(current_committed) = current_committed else {
                            error!("mapped must have had initial commit");
                            return ConfigureThrottleState::ShouldSend;
                        };

                        if current_committed.size == current_server.size {
                            // the window has commited our size change, we can now send the new size
                            // doing so will make the window recreate/update the buffer less, even
                            // if we do fast resizes.
                            trace!(
                                "current size matches server size: {:?}",
                                current_committed.size
                            );
                            return ConfigureThrottleState::CanSend;
                        } else {
                            // the window didn't commit our size change yet, don't spam one while
                            // it's still processing.
                            trace!("throttling resize");
                            return ConfigureThrottleState::Throttled;
                        }
                    } else {
                        // Something else changed other than the size; send it.
                        trace!("something changed other than the size");
                        return ConfigureThrottleState::ShouldSend;
                    }
                }
            }

            ConfigureThrottleState::NotNeeded
        })
    }

    pub fn set_rules(&self, rules: ResolvedWindowRules) {
        let mut guard = self.inner.data.lock().unwrap();
        guard.need_to_resolve_rules = false;
        guard.rules = rules;
    }

    pub fn rules(&self) -> MutexGuardRef<WindowData, ResolvedWindowRules> {
        // Mutex madness, and interior mutability, I hate you :star_struck:
        let guard = self.inner.data.lock().unwrap();
        MutexGuardRef::new(guard).map(|data| &data.rules)
    }

    fn set_need_to_resolve_rules(&self) {
        let mut guard = self.inner.data.lock().unwrap();
        guard.need_to_resolve_rules = true;
    }

    pub fn need_to_resolve_rules(&self) -> bool {
        self.inner.data.lock().unwrap().need_to_resolve_rules
    }

    /// Set the foreign toplevel handle of this toplevel.
    ///
    /// NOTE: It is up to **you** to ensure that this handle is unique.
    pub fn set_foreign_toplevel_handle(&self, handle: ForeignToplevelHandle) {
        let mut guard = self.inner.data.lock().unwrap();
        // NOTE: Maybe using Weak<...> would be better here?
        guard.foreign_toplevel_handle = Some(handle);
    }

    /// Get a reference to the foreign toplevel handle of this toplevel.
    pub fn foreign_toplevel_handle(&self) -> Option<ForeignToplevelHandle> {
        let guard = self.inner.data.lock().unwrap();
        guard.foreign_toplevel_handle.clone()
    }

    /// Take the foreign toplevel handle of this toplevel.
    pub fn take_foreign_toplevel_handle(&self) -> Option<ForeignToplevelHandle> {
        let mut guard = self.inner.data.lock().unwrap();
        guard.foreign_toplevel_handle.take()
    }

    pub fn request_size(&self, new_size: Size<i32, Logical>) {
        self.toplevel().with_pending_state(|state| {
            state.size = Some(new_size);
        });
    }

    pub fn reset_size(&self) {
        self.toplevel().with_pending_state(|state| {
            state.size = None;
        });
    }

    pub fn bbox(&self) -> Rectangle<i32, Logical> {
        self.inner.data.lock().unwrap().bbox
    }

    pub fn bbox_with_popups(&self) -> Rectangle<i32, smithay::utils::Logical> {
        let mut bounding_box = self.bbox();
        let surface = self.wl_surface();
        for (popup, location) in PopupManager::popups_for_surface(&surface) {
            let surface = popup.wl_surface();
            let offset = self.render_offset() + location - popup.geometry().loc;
            bounding_box = bounding_box.merge(bbox_from_surface_tree(surface, offset));
        }

        bounding_box
    }

    /// Size of the buffer needed to capture this window.
    pub fn capture_size(&self, scale: Scale<f64>) -> Size<i32, Physical> {
        self.bbox_with_popups().to_physical_precise_up(scale).size
    }

    /// Render this window with its popups to fit a [`Self::capture_size`] buffer.
    pub fn capture_elements<R: FhtRenderer>(
        &self,
        renderer: &mut R,
        scale: Scale<f64>,
    ) -> Vec<WaylandSurfaceRenderElement<R>> {
        let bbox = self.bbox_with_popups().to_physical_precise_up(scale);
        let loc = self.render_offset().to_physical_precise_round(scale) - bbox.loc;
        let mut elements = vec![];
        self.render_popup_elements(renderer, loc, scale, 1.0, &mut |e| elements.push(e));
        self.render_toplevel_elements(renderer, loc, scale, 1.0, &mut |e| elements.push(e));
        elements
    }

    pub fn size(&self) -> Size<i32, Logical> {
        let bbox = self.bbox();
        let surface = self.wl_surface();
        // It's the set geometry clamped to the bounding box with the full bounding box as the
        // fallback.
        with_states(&surface, |states| {
            states
                .cached_state
                .get::<SurfaceCachedState>()
                .current()
                .geometry
                .and_then(|geo| geo.intersection(bbox))
                .map(|geo| geo.size)
        })
        .unwrap_or(bbox.size)
    }

    /// Get the window visual's geometry start, relative to its buffer.
    /// This might be used for CSD, for example
    pub fn render_offset(&self) -> Point<i32, Logical> {
        let bbox = self.bbox();
        // It's the set geometry clamped to the bounding box with the full bounding box as the
        // fallback.
        with_states(&self.wl_surface(), |states| {
            states
                .cached_state
                .get::<SurfaceCachedState>()
                .current()
                .geometry
                .and_then(|geo| geo.intersection(bbox))
                .map(|geo| geo.loc)
        })
        .unwrap_or(bbox.loc)
    }

    /// Get the background effect region of the toplevel surface, in surface-local coordinates.
    ///
    /// Rects are non-overlapping. Empty when the client did not set a region.
    pub fn background_effect_region(&self) -> Vec<Rectangle<i32, Logical>> {
        with_states(self.wl_surface(), |states| {
            let mut cached = states
                .cached_state
                .get::<BackgroundEffectSurfaceCachedState>();
            let mut rects = Vec::new();
            if let Some(region) = &cached.current().blur_region {
                region_to_non_overlapping_rects(region, &mut rects);
            }
            rects
        })
    }

    pub fn request_fullscreen(&self, fullscreen: bool) {
        self.set_need_to_resolve_rules();
        self.toplevel().with_pending_state(|state| {
            if fullscreen {
                state.states.set(State::Fullscreen)
            } else {
                state.states.unset(State::Fullscreen)
            }
        });
    }

    pub fn fullscreen(&self) -> bool {
        self.toplevel()
            .with_pending_state(|state| state.states.contains(State::Fullscreen))
    }

    pub fn request_maximized(&self, maximize: bool) {
        self.set_need_to_resolve_rules();
        self.toplevel().with_pending_state(|state| {
            if maximize {
                state.states.set(State::Maximized)
            } else {
                state.states.unset(State::Maximized)
            }
        });
    }

    pub fn maximized(&self) -> bool {
        self.toplevel()
            .with_pending_state(|state| state.states.contains(State::Maximized))
    }

    pub fn request_bounds(&self, bounds: Option<Size<i32, Logical>>) {
        self.set_need_to_resolve_rules();
        self.toplevel()
            .with_pending_state(|state| state.bounds = bounds);
    }

    pub fn request_activated(&self, activated: bool) {
        self.set_need_to_resolve_rules();
        self.toplevel().with_pending_state(|state| {
            if activated {
                state.states.set(State::Activated)
            } else {
                state.states.unset(State::Activated)
            }
        });
    }

    // NOTE: Tiled implementation can vastly different by the client, since we have 4 possible
    // states to toggle on for tiling, and a client can check for any of these to determine whether
    // they are tiled.
    //
    // Another issue is that the clients also use the **tiled** property to check for CSD (bruh)

    pub fn request_tiled(&self, tiled: bool) {
        self.set_need_to_resolve_rules();
        self.toplevel().with_pending_state(|state| {
            if tiled {
                state.states.set(State::TiledLeft);
                state.states.set(State::TiledRight);
                state.states.set(State::TiledTop);
                state.states.set(State::TiledBottom);
            } else {
                state.states.unset(State::TiledLeft);
                state.states.unset(State::TiledRight);
                state.states.unset(State::TiledTop);
                state.states.unset(State::TiledBottom);
            }
        });
    }

    pub fn request_resizing(&self, resizing: bool) {
        self.toplevel().with_pending_state(|state| {
            if resizing {
                state.states.set(State::Resizing);
            } else {
                state.states.unset(State::Resizing);
            }
        })
    }

    pub fn tiled(&self) -> bool {
        self.toplevel().with_pending_state(|state| {
            state.states.contains(State::TiledLeft)
                || state.states.contains(State::TiledRight)
                || state.states.contains(State::TiledTop)
                || state.states.contains(State::TiledBottom)
        })
    }

    pub fn title(&self) -> Option<String> {
        with_states(self.wl_surface(), |states| {
            let data = states
                .data_map
                .get::<XdgToplevelSurfaceData>()
                .unwrap()
                .lock()
                .unwrap();
            data.title.clone()
        })
    }

    pub fn app_id(&self) -> Option<String> {
        with_states(self.wl_surface(), |states| {
            let data = states
                .data_map
                .get::<XdgToplevelSurfaceData>()
                .unwrap()
                .lock()
                .unwrap();
            data.app_id.clone()
        })
    }

    pub fn content_type(&self) -> fht_compositor_config::ContentType {
        use fht_compositor_config::ContentType;
        use smithay::reexports::wayland_protocols::wp::content_type::v1::server::wp_content_type_v1::Type;
        use smithay::wayland::content_type::ContentTypeSurfaceCachedState;

        with_states(self.wl_surface(), |states| {
            let mut guard = states.cached_state.get::<ContentTypeSurfaceCachedState>();
            match guard.current().content_type() {
                Type::Photo => ContentType::Photo,
                Type::Video => ContentType::Video,
                Type::Game => ContentType::Game,
                _ => ContentType::None,
            }
        })
    }

    pub fn set_offscreen_element_id(&self, id: Option<element::Id>) {
        let mut guard = self.inner.data.lock().unwrap();
        guard.offscreen_element_id = id
    }

    pub fn offscreen_element_id(&self) -> Option<element::Id> {
        let guard = self.inner.data.lock().unwrap();
        guard.offscreen_element_id.clone()
    }

    pub fn set_pre_commit_hook_id(&self, id: HookId) {
        let mut guard = self.inner.data.lock().unwrap();
        guard.pre_commit_hook_id = Some(id);
    }

    pub fn take_pre_commit_hook_id(&self) -> Option<HookId> {
        let mut guard = self.inner.data.lock().unwrap();
        guard.pre_commit_hook_id.take()
    }

    pub fn enter_output(&self, output: &Output, overlap: Rectangle<i32, Logical>) {
        let mut guard = self.inner.data.lock().unwrap();
        guard.entered_outputs.insert(output.downgrade(), overlap);
        guard.entered_outputs.retain(|k, _| k.is_alive());
    }

    pub fn configure_for_output(&self, output: &Output) {
        let transform = output.current_transform();
        let scale = output.current_scale();
        self.with_surfaces(|surface, data| {
            send_surface_state(surface, data, scale.integer_scale(), transform);
        });

        self.with_surfaces(|_, data| {
            with_fractional_scale(data, |fractional_scale_state| {
                fractional_scale_state.set_preferred_scale(scale.fractional_scale());
            })
        });
    }

    pub fn leave_output(&self, output: &Output) {
        let mut guard = self.inner.data.lock().unwrap();
        let _ = guard.entered_outputs.remove(&output.downgrade());
        guard.entered_outputs.retain(|k, _| k.is_alive());
    }

    pub fn send_frame<T, F>(
        &self,
        output: &Output,
        time: T,
        throttle: Option<Duration>,
        primary_scan_out_output: F,
    ) where
        T: Into<Duration>,
        F: FnMut(&WlSurface, &SurfaceData) -> Option<Output> + Copy,
    {
        let time = time.into();
        let surface = self.wl_surface();
        send_frames_surface_tree(&surface, output, time, throttle, primary_scan_out_output);
        for (popup, _) in PopupManager::popups_for_surface(&surface) {
            let surface = popup.wl_surface();
            send_frames_surface_tree(surface, output, time, throttle, primary_scan_out_output);
        }
    }

    #[cfg(feature = "udev-backend")]
    pub fn send_dmabuf_feedback<'a, P, F>(
        &self,
        output: &Output,
        primary_scan_out_output: P,
        select_dmabuf_feedback: F,
    ) where
        P: FnMut(&WlSurface, &SurfaceData) -> Option<Output> + Copy,
        F: Fn(&WlSurface, &SurfaceData) -> &'a smithay::wayland::dmabuf::DmabufFeedback + Copy,
    {
        use smithay::desktop::utils::send_dmabuf_feedback_surface_tree;

        let surface = self.wl_surface();
        send_dmabuf_feedback_surface_tree(
            &surface,
            output,
            primary_scan_out_output,
            select_dmabuf_feedback,
        );
        for (popup, _) in PopupManager::popups_for_surface(&surface) {
            let surface = popup.wl_surface();
            send_dmabuf_feedback_surface_tree(
                surface,
                output,
                primary_scan_out_output,
                select_dmabuf_feedback,
            );
        }
    }

    pub fn take_presentation_feedback<F1, F2>(
        &self,
        output_feedback: &mut OutputPresentationFeedback,
        primary_scan_out_output: F1,
        presentation_feedback_flags: F2,
    ) where
        F1: FnMut(&WlSurface, &SurfaceData) -> Option<Output> + Copy,
        F2: FnMut(&WlSurface, &SurfaceData) -> wp_presentation_feedback::Kind + Copy,
    {
        let surface = self.wl_surface();
        take_presentation_feedback_surface_tree(
            &surface,
            output_feedback,
            primary_scan_out_output,
            presentation_feedback_flags,
        );
        for (popup, _) in PopupManager::popups_for_surface(&surface) {
            let surface = popup.wl_surface();
            take_presentation_feedback_surface_tree(
                surface,
                output_feedback,
                primary_scan_out_output,
                presentation_feedback_flags,
            );
        }
    }

    pub fn with_surfaces<F>(&self, mut processor: F)
    where
        F: FnMut(&WlSurface, &SurfaceData),
    {
        let surface = self.wl_surface();
        with_surfaces_surface_tree(&surface, &mut processor);
        for (popup, _) in PopupManager::popups_for_surface(&surface) {
            let surface = popup.wl_surface();
            with_surfaces_surface_tree(surface, &mut processor);
        }
    }

    pub fn on_commit(&self) {
        let surface = self.wl_surface();
        self.inner.data.lock().unwrap().bbox = bbox_from_surface_tree(surface, (0, 0));
    }

    pub fn refresh(&self) {
        let guard = self.inner.data.lock().unwrap();
        let surface = self.wl_surface();
        for (weak, overlap) in guard.entered_outputs.iter() {
            if let Some(output) = weak.upgrade() {
                output_update(&output, Some(*overlap), &surface);
                for (popup, location) in PopupManager::popups_for_surface(&surface) {
                    let mut overlap = *overlap;
                    overlap.loc -= location;
                    output_update(&output, Some(overlap), popup.wl_surface());
                }
            }
        }
    }

    pub fn surface_under<P: Into<Point<f64, Logical>>>(
        &self,
        point: P,
        surface_type: WindowSurfaceType,
    ) -> Option<(WlSurface, Point<i32, Logical>)> {
        let point = point.into();
        let surface = self.wl_surface();
        if surface_type.contains(WindowSurfaceType::POPUP) {
            for (popup, location) in PopupManager::popups_for_surface(&surface) {
                let offset = self.render_offset() + location - popup.geometry().loc;
                if let Some(result) =
                    under_from_surface_tree(popup.wl_surface(), point, offset, surface_type)
                {
                    return Some(result);
                }
            }
        }

        if surface_type.contains(WindowSurfaceType::TOPLEVEL) {
            return under_from_surface_tree(&surface, point, (0, 0), surface_type);
        }

        None
    }

    pub fn render_toplevel_elements<R: FhtRenderer>(
        &self,
        renderer: &mut R,
        mut location: Point<i32, Physical>,
        scale: impl Into<Scale<f64>>,
        alpha: f32,
        push: &mut dyn FnMut(WaylandSurfaceRenderElement<R>),
    ) {
        let scale = scale.into();
        let surface = self.wl_surface();

        location -= self.render_offset().to_physical_precise_round(scale);
        push_elements_from_surface_tree(
            renderer,
            &surface,
            location,
            scale,
            alpha,
            element::Kind::ScanoutCandidate,
            push,
        );
    }

    pub fn render_popup_elements<R: FhtRenderer>(
        &self,
        renderer: &mut R,
        location: Point<i32, Physical>,
        scale: impl Into<Scale<f64>>,
        alpha: f32,
        push: &mut dyn FnMut(WaylandSurfaceRenderElement<R>),
    ) {
        let surface = self.wl_surface();
        let scale = scale.into();

        for (popup, popup_offset) in PopupManager::popups_for_surface(&*surface) {
            let offset = (popup_offset - popup.geometry().loc)
                .to_f64()
                .to_physical_precise_round(scale);
            push_elements_from_surface_tree::<_>(
                renderer,
                popup.wl_surface(),
                location + offset,
                scale,
                alpha,
                Kind::Unspecified,
                push,
            )
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub enum ConfigureThrottleState {
    /// A configure is not needed (no changes to server pending state).
    NotNeeded,
    /// A configure is throttled (due to resizing too fast for example).
    Throttled,
    /// Can send the configure if it isn't throttled externally (only size changed).
    CanSend,
    /// Should send the configure regardless of external throttling (something other than size
    /// changed).
    ShouldSend,
}

/// Tile that was just removed from the layout.
// Put the weak window reference implementation behind a module since we don't make use of it unless
// we are using pipewire (since CastTarget keep a weak ref to the window) in order to make cargo
// shut up.
#[cfg(feature = "xdg-screencast-portal")]
mod weak {
    #[derive(Clone, Debug)]
    pub struct WeakWindow {
        inner: std::sync::Weak<super::WindowInner>,
    }

    impl PartialEq for WeakWindow {
        #[inline]
        fn eq(&self, other: &Self) -> bool {
            std::sync::Weak::ptr_eq(&self.inner, &other.inner)
        }
    }

    impl Eq for WeakWindow {}

    impl WeakWindow {
        pub fn upgrade(&self) -> Option<super::Window> {
            self.inner.upgrade().map(|inner| super::Window { inner })
        }
    }

    impl super::Window {
        pub fn downgrade(&self) -> WeakWindow {
            WeakWindow {
                inner: std::sync::Arc::downgrade(&self.inner),
            }
        }
    }
}
#[allow(unused_imports)]
#[cfg(feature = "xdg-screencast-portal")]
pub use weak::WeakWindow;
