//! Shared bits between wlr-screencopy and ext-image-copy-capture.

use anyhow::Context;
use smithay::backend::allocator::dmabuf::Dmabuf;
use smithay::backend::allocator::Buffer as _;
use smithay::backend::renderer::damage::OutputDamageTracker;
use smithay::backend::renderer::element::RenderElement;
use smithay::backend::renderer::sync::SyncPoint;
use smithay::backend::renderer::{buffer_type, BufferType, TextureFilter};
use smithay::output::OutputModeSource;
use smithay::reexports::calloop::generic::Generic;
use smithay::reexports::calloop::{Interest, LoopHandle, Mode, PostAction};
use smithay::reexports::wayland_server::protocol::wl_buffer::WlBuffer;
use smithay::utils::{Physical, Rectangle, Scale, Size, Transform};
use smithay::wayland::dmabuf::get_dmabuf;
use smithay::wayland::shm::{
    shm_format_to_fourcc, with_buffer_contents, with_buffer_contents_mut, BufferData,
};

use super::{render_elements, render_to_texture, FhtRenderer};
use crate::state::State;

/// A client buffer we can capture into.
#[derive(Debug)]
pub enum CaptureBuffer {
    Shm(WlBuffer),
    Dma(Dmabuf),
}

impl CaptureBuffer {
    pub fn new(buffer: &WlBuffer) -> Option<Self> {
        match buffer_type(buffer)? {
            BufferType::Shm => Some(Self::Shm(buffer.clone())),
            BufferType::Dma => get_dmabuf(buffer).ok().cloned().map(Self::Dma),
            // you shouldn't be able to send a EGL or SBP.
            _ => None,
        }
    }
}

/// Get the damage tracker in `dt`, recreating it if the size, scale or transform changed.
pub fn damage_tracker(
    dt: &mut Option<OutputDamageTracker>,
    size: Size<i32, Physical>,
    scale: Scale<f64>,
    transform: Transform,
) -> &mut OutputDamageTracker {
    let _ = dt.take_if(|dt| {
        !matches!(
            dt.mode(),
            OutputModeSource::Static { size: s, scale: sc, transform: t }
                if *s == size && *sc == scale && *t == transform
        )
    });
    dt.get_or_insert_with(|| OutputDamageTracker::new(size, scale, transform))
}

/// Render `elements` (a full `size` frame) and copy `region` of it into `buffer`.
pub fn render_into_buffer<R: FhtRenderer>(
    renderer: &mut R,
    buffer: &CaptureBuffer,
    size: Size<i32, Physical>,
    scale: Scale<f64>,
    transform: Transform,
    region: Rectangle<i32, Physical>,
    elements: impl Iterator<Item = impl RenderElement<R>>,
) -> anyhow::Result<Option<SyncPoint>> {
    let buffer_region =
        region
            .to_logical(1)
            .to_buffer(1, Transform::Normal, &region.size.to_logical(1));

    match buffer {
        CaptureBuffer::Shm(buffer) => {
            let fourcc = with_buffer_contents(buffer, |_, _, data| {
                anyhow::ensure!(
                    data.width == region.size.w && data.height == region.size.h,
                    "invalid shm buffer size"
                );
                shm_format_to_fourcc(data.format).context("unsupported shm format")
            })??;

            // NOTE: we can't render into shm directly, go through a texture and read it back
            let (mut tex, _) =
                render_to_texture(renderer, size, scale, transform, fourcc, elements)?;
            let fb = renderer.bind(&mut tex)?;
            let mapping = renderer.copy_framebuffer(&fb, buffer_region, fourcc)?;
            let pixels = renderer.map_texture(&mapping)?;

            with_buffer_contents_mut(buffer, |pool, pool_len, data| {
                // SAFETY: smithay gives us a pointer valid for the whole pool length
                unsafe { copy_to_shm(pixels, pool, pool_len, data) }
            })??;

            // memcpy is done already, nothing to wait for
            Ok(None)
        }
        CaptureBuffer::Dma(dmabuf) => {
            anyhow::ensure!(dmabuf.size() == buffer_region.size, "invalid dmabuf size");
            let mut dmabuf = dmabuf.clone();

            if region == Rectangle::from_size(size) {
                // PERF: whole frame wanted, render straight into the dmabuf
                let mut fb = renderer.bind(&mut dmabuf)?;
                let sync = render_elements(renderer, &mut fb, size, scale, transform, elements)?;
                return Ok(Some(sync));
            }

            let fourcc = dmabuf.format().code;
            let (mut tex, _) =
                render_to_texture(renderer, size, scale, transform, fourcc, elements)?;
            let tex_fb = renderer.bind(&mut tex)?;
            let mut dmabuf_fb = renderer.bind(&mut dmabuf)?;
            let sync = renderer.blit(
                &tex_fb,
                &mut dmabuf_fb,
                region,
                Rectangle::from_size(region.size),
                TextureFilter::Linear,
            )?;

            Ok(Some(sync))
        }
    }
}

/// Copy tightly packed 32-bit `pixels` into the buffer described by `data`.
///
/// SAFETY: `pool` must be valid for writes of `pool_len` bytes.
unsafe fn copy_to_shm(
    pixels: &[u8],
    pool: *mut u8,
    pool_len: usize,
    data: BufferData,
) -> anyhow::Result<()> {
    crate::profile_function!();
    let offset = usize::try_from(data.offset)?;
    let stride = usize::try_from(data.stride)?;
    let height = usize::try_from(data.height)?;
    let row_len = usize::try_from(data.width)? * 4;
    anyhow::ensure!(
        row_len > 0
            && stride >= row_len
            && pixels.len() == row_len * height
            && offset + stride * height <= pool_len,
        "invalid shm buffer layout"
    );

    for (y, row) in pixels.chunks_exact(row_len).enumerate() {
        unsafe {
            std::ptr::copy_nonoverlapping(row.as_ptr(), pool.add(offset + y * stride), row_len)
        };
    }

    Ok(())
}

/// Run `f` once `sync` is signalled.
pub fn on_sync_point_signalled(
    loop_handle: &LoopHandle<'static, State>,
    sync: Option<SyncPoint>,
    f: impl FnOnce() + 'static,
) {
    let Some(sync) = sync else {
        return f();
    };
    let Some(fd) = sync.export() else {
        // No native fence support, blocking is the only way to know when its done.
        if let Err(err) = sync.wait() {
            error!(?err, "Failed to wait for capture sync point");
            return;
        }
        return f();
    };

    let mut f = Some(f);
    let source = Generic::new(fd, Interest::READ, Mode::OneShot);
    if let Err(err) = loop_handle.insert_source(source, move |_, _, _| {
        f.take().unwrap()();
        Ok(PostAction::Remove)
    }) {
        // NOTE: For both wlr-screencopy and ext-image-copy-capture, dropping the frame without
        // calling success marks it as failed. You shouldn't be using this for something else
        // anyway.
        error!(?err, "Failed to wait for capture sync point");
    }
}
