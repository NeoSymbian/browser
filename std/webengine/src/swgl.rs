// SPDX-License-Identifier: Apache-2.0
//! `--gl swgl`: Servo's `RenderingContext` over SWGL, WebRender's software GL (Firefox's). WebRender recognises it
//! by its renderer string ("Software WebRender"). Headless Servo 0.8 never calls `glow_gl_api` (only servoshell's
//! GUI does), so the glow context is a stub that answers glow's start-up queries and nothing else.
//! The seed of WB4's NeoUiRenderingContext.
//!
//! WB9b: WebRender composites through SWGL's own compositor (`SwCompositor`: picture-cache tiles blitted, not drawn,
//! on the main thread and its SwComposite thread) into a [`Target`]: SWGL's colour buffer, or NEOWEB's surface rows,
//! top row first. The file `C:/neowebe.drawcomp` keeps WebRender's GL drawing (rows bottom-up, no surface path).

use std::cell::Cell;
use std::ffi::{c_char, c_void};
use std::rc::Rc;
use std::sync::Arc;

use dpi::PhysicalSize;
use gleam::gl::Gl;
use servo::{DeviceIntRect, RenderingContext, RgbaImage};
use webrender::api::units::{DeviceIntPoint, DeviceIntSize};
use webrender::api::{ColorF, ExternalImageId, ImageRendering};
use webrender::sw_compositor::SwCompositor;
use webrender::{
    ClipRadius, Compositor, CompositorCapabilities, CompositorConfig, CompositorSurfaceTransform,
    Device, MappableCompositor, MappedTileInfo, NativeSurfaceId, NativeSurfaceInfo, NativeTileId,
    SWGLCompositeSurfaceInfo, WindowVisibility,
};

/// WebRender composites with SwCompositor unless the file `C:/neowebe.drawcomp` asks for its GL drawing.
pub fn sw_compositor() -> bool {
    !std::path::Path::new("C:/neowebe.drawcomp").exists()
}

/// Where frames are composited: rows of NEOWEB's surface (WB9b's direct path). XRGB8888 is SWGL's BGRA in memory.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Target {
    /// the page's top row, `stride` bytes a row, `rows` of them
    pub buf: *mut u8,
    pub stride: usize,
    pub rows: u32,
}

/// What the engine asks of its rendering context besides Servo's calls: SWGL's, or GL3's OpenGL ES one
/// (`crate::gles`).
pub trait PageContext: RenderingContext {
    /// Composite the next frames into `target` (`None`: the context's own buffer, for [`Self::copy_frame`]). A new
    /// target gets a whole frame. Call before painting; the target's memory must stay mapped while it is set.
    fn set_target(&self, target: Option<Target>);
    /// The rectangle the last frame composited (page px; empty: nothing changed), if one was composited.
    fn dirty(&self) -> Option<DeviceIntRect>;
    /// The painted frame into `dst` as RGBA8 rows top-down, `dst_stride` bytes apart, at most `max_w` × `max_h`.
    /// Returns the size written.
    fn copy_frame(
        &self,
        dst: *mut u8,
        dst_stride: usize,
        max_w: u32,
        max_h: u32,
    ) -> Option<(u32, u32)>;
    /// A paint (`WebView::paint`) returned.
    fn painted(&self) {}
    /// WebRender composites with SwCompositor, so `set_target`'s rows work (WB9b's page path).
    fn composites(&self) -> bool {
        false
    }
    /// GL3: the context drawing on the GPU, for the GPU page path.
    #[cfg(gles)]
    fn gpu(&self) -> Option<&crate::gles::GlesRenderingContext> {
        None
    }
}

/// What the rendering context and its compositor share; both live on Servo's main thread.
struct Shared {
    context: swgl::Context,
    size: Cell<PhysicalSize<u32>>,
    target: Cell<Option<Target>>,
    /// the target changed: the next frame composites everything
    full: Cell<bool>,
    /// the last frame's composited rectangle (page px)
    dirty: Cell<Option<DeviceIntRect>>,
}

impl Shared {
    /// Point SWGL's default framebuffer at the target, else at its own buffer (the page's size).
    fn bind(&self) {
        let size = self.size.get();
        let (w, h) = (size.width as i32, size.height as i32);
        match self.target.get() {
            Some(t) => self.context.init_default_framebuffer(
                0,
                0,
                w,
                h.min(t.rows as i32),
                t.stride as i32,
                t.buf.cast(),
            ),
            // a null buffer lets SWGL allocate the colour buffer itself (stride 0 = tightly packed)
            None => self
                .context
                .init_default_framebuffer(0, 0, w, h, 0, std::ptr::null_mut()),
        }
    }
}

pub struct SwglRenderingContext {
    shared: Rc<Shared>,
    gl: Rc<dyn Gl>,
    glow: Arc<glow::Context>,
    /// WebRender composites with SwCompositor (rows top-down), not with GL draws (rows bottom-up)
    composites: bool,
}

impl SwglRenderingContext {
    pub fn new(size: PhysicalSize<u32>) -> Self {
        let context = swgl::Context::create();
        context.make_current();
        let composites = sw_compositor();
        println!(
            "neowebe: compositor {}",
            if composites {
                "SwCompositor"
            } else {
                "GL draws"
            }
        );
        let this = Self {
            shared: Rc::new(Shared {
                context,
                size: Cell::new(size),
                target: Cell::new(None),
                full: Cell::new(false),
                dirty: Cell::new(None),
            }),
            gl: Rc::new(context),
            // SAFETY: the loader only hands out the stubs below, which match glow's C signatures.
            glow: Arc::new(unsafe { glow::Context::from_loader_function(glow_stub) }),
            composites,
        };
        this.resize(size);
        this
    }
}

impl PageContext for SwglRenderingContext {
    fn set_target(&self, target: Option<Target>) {
        if self.shared.target.replace(target) != target {
            self.shared.full.set(true);
            self.shared.bind();
        }
    }

    fn composites(&self) -> bool {
        self.composites
    }

    /// SwCompositor's composited rectangle (none when WebRender drew with GL).
    fn dirty(&self) -> Option<DeviceIntRect> {
        self.shared.dirty.take()
    }

    /// One pass from SWGL's colour buffer (BGRA; rows bottom-up when WebRender draws, top-down when SwCompositor
    /// composites), instead of read_to_image's read, flip and copy.
    fn copy_frame(
        &self,
        dst: *mut u8,
        dst_stride: usize,
        max_w: u32,
        max_h: u32,
    ) -> Option<(u32, u32)> {
        let (buf, w, h, stride) = self.shared.context.get_color_buffer(0, true);
        if buf.is_null() || w <= 0 || h <= 0 {
            return None;
        }
        let (full_h, w, h) = (h as usize, (w as u32).min(max_w), (h as u32).min(max_h));
        for row in 0..h as usize {
            let src_row = if self.composites {
                row
            } else {
                full_h - 1 - row
            };
            // SAFETY: SWGL's buffer holds h rows of `stride` bytes; dst holds max_h rows of dst_stride >= 4 * w
            let (src, out) = unsafe {
                (
                    std::slice::from_raw_parts(
                        (buf as *const u8).add(src_row * stride as usize) as *const u32,
                        w as usize,
                    ),
                    std::slice::from_raw_parts_mut(
                        dst.add(row * dst_stride) as *mut u32,
                        w as usize,
                    ),
                )
            };
            for (o, &v) in out.iter_mut().zip(src) {
                // BGRA in memory (little-endian 0xAARRGGBB) to RGBA (0xAABBGGRR), opaque
                *o = 0xff00_0000 | (v & 0x0000_ff00) | ((v >> 16) & 0xff) | ((v & 0xff) << 16);
            }
        }
        Some((w, h))
    }
}

impl RenderingContext for SwglRenderingContext {
    fn read_to_image(&self, rect: DeviceIntRect) -> Option<RgbaImage> {
        // the whole frame through copy_frame (either row order), then the rectangle of it
        let size = self.size();
        let (w, h) = (size.width as usize, size.height as usize);
        let mut all = vec![0u8; w * h * 4];
        self.copy_frame(all.as_mut_ptr(), w * 4, size.width, size.height)?;
        let r = rect.intersection(&DeviceIntRect::from_size(self.size2d().to_i32()))?;
        let (x, rw) = (r.min.x as usize, r.width() as usize);
        let out = (r.min.y as usize..r.max.y as usize)
            .flat_map(|y| &all[(y * w + x) * 4..(y * w + x + rw) * 4])
            .copied()
            .collect();
        RgbaImage::from_raw(rw as u32, r.height() as u32, out)
    }

    fn size(&self) -> PhysicalSize<u32> {
        self.shared.size.get()
    }

    fn resize(&self, size: PhysicalSize<u32>) {
        self.shared.size.set(size);
        self.shared.full.set(true);
        self.shared.bind();
    }

    fn present(&self) {}

    fn make_current(&self) -> Result<(), surfman::Error> {
        self.shared.context.make_current();
        Ok(())
    }

    fn webrender_compositor(&self) -> Option<CompositorConfig> {
        self.composites.then(|| CompositorConfig::Native {
            compositor: Box::new(SwCompositor::new(
                self.shared.context,
                Box::new(Frames(self.shared.clone())),
                false,
            )),
        })
    }

    fn needs_full_composite(&self) -> bool {
        // kept until a frame is composited (start_compositing): a render that composites nothing leaves it set
        self.shared.full.get()
    }

    fn gleam_gl_api(&self) -> Rc<dyn Gl> {
        self.gl.clone()
    }

    fn glow_gl_api(&self) -> Arc<glow::Context> {
        self.glow.clone()
    }
}

impl Drop for SwglRenderingContext {
    fn drop(&mut self) {
        self.shared.context.destroy();
    }
}

/// SwCompositor's window: it composites into SWGL's default framebuffer, which this points at the [`Target`] at each
/// frame's start and clears where no opaque tile will cover it. The surface calls are SwCompositor's own (it forwards
/// them only to a native OS compositor).
struct Frames(Rc<Shared>);

impl Compositor for Frames {
    fn create_surface(
        &mut self,
        _: &mut Device,
        _: NativeSurfaceId,
        _: DeviceIntPoint,
        _: DeviceIntSize,
        _: bool,
    ) {
    }
    fn create_external_surface(&mut self, _: &mut Device, _: NativeSurfaceId, _: bool) {}
    fn create_backdrop_surface(&mut self, _: &mut Device, _: NativeSurfaceId, _: ColorF) {}
    fn destroy_surface(&mut self, _: &mut Device, _: NativeSurfaceId) {}
    fn create_tile(&mut self, _: &mut Device, _: NativeTileId) {}
    fn destroy_tile(&mut self, _: &mut Device, _: NativeTileId) {}
    fn attach_external_image(&mut self, _: &mut Device, _: NativeSurfaceId, _: ExternalImageId) {}
    fn bind(
        &mut self,
        _: &mut Device,
        _: NativeTileId,
        _: DeviceIntRect,
        _: DeviceIntRect,
    ) -> NativeSurfaceInfo {
        NativeSurfaceInfo {
            origin: DeviceIntPoint::zero(),
            fbo_id: 0,
        }
    }
    fn unbind(&mut self, _: &mut Device) {}
    fn begin_frame(&mut self, _: &mut Device) {}
    fn add_surface(
        &mut self,
        _: &mut Device,
        _: NativeSurfaceId,
        _: CompositorSurfaceTransform,
        _: DeviceIntRect,
        _: ImageRendering,
        _: DeviceIntRect,
        _: ClipRadius,
    ) {
    }

    fn start_compositing(
        &mut self,
        _: &mut Device,
        clear: ColorF,
        dirty: &[DeviceIntRect],
        opaque: &[DeviceIntRect],
    ) {
        let s = &self.0;
        s.bind();
        let size = s.size.get();
        let rows = s
            .target
            .get()
            .map_or(size.height, |t| t.rows.min(size.height));
        let view = DeviceIntRect::from_size(DeviceIntSize::new(size.width as i32, rows as i32));
        // no dirty rectangle: nothing changed, and SwCompositor composites nothing (our webrender, WB9b)
        if dirty.is_empty() {
            s.dirty.set(Some(DeviceIntRect::zero()));
            return;
        }
        // a new target holds someone else's pixels (Slint's picture of the page): all of it is cleared, not only
        // what no opaque tile covers, so nothing of it outlives the first frame
        let full = s.full.replace(false);
        let union = dirty.iter().fold(DeviceIntRect::zero(), |a, r| a.union(r));
        let area = if full {
            view
        } else {
            union.intersection(&view).unwrap_or_default()
        };
        s.dirty.set(Some(area));
        let bare = if full {
            vec![area]
        } else {
            uncovered(area, opaque)
        };
        for r in bare {
            s.context.clear_color_rect(
                0,
                r.min.x,
                r.min.y,
                r.width(),
                r.height(),
                clear.r,
                clear.g,
                clear.b,
                clear.a,
            );
        }
    }

    fn end_frame(&mut self, _: &mut Device) {}
    fn enable_native_compositor(&mut self, _: &mut Device, _: bool) {}
    fn deinit(&mut self, _: &mut Device) {}

    fn get_capabilities(&self, _: &mut Device) -> CompositorCapabilities {
        CompositorCapabilities::default()
    }

    fn get_window_visibility(&self, _: &mut Device) -> WindowVisibility {
        WindowVisibility::default()
    }
}

impl MappableCompositor for Frames {
    // only for a native OS compositor's tiles (SwCompositor's use_native_compositor)
    fn map_tile(
        &mut self,
        _: &mut Device,
        _: NativeTileId,
        _: DeviceIntRect,
        _: DeviceIntRect,
    ) -> Option<MappedTileInfo> {
        None
    }
    fn unmap_tile(&mut self, _: &mut Device) {}
    // Servo makes no compositor surfaces (no PREFER_COMPOSITOR_SURFACE images): nothing to lock
    fn lock_composite_surface(
        &mut self,
        _: &mut Device,
        _: *mut c_void,
        _: ExternalImageId,
        _: *mut SWGLCompositeSurfaceInfo,
    ) -> bool {
        false
    }
    fn unlock_composite_surface(&mut self, _: &mut Device, _: *mut c_void, _: ExternalImageId) {}
}

/// The parts of `area` that none of `opaque` covers.
fn uncovered(area: DeviceIntRect, opaque: &[DeviceIntRect]) -> Vec<DeviceIntRect> {
    let mut left = vec![area];
    for o in opaque {
        left = left
            .into_iter()
            .flat_map(|r| match r.intersection(o) {
                None => vec![r],
                // what of r lies above, below, left and right of the overlap
                Some(i) => [
                    DeviceIntRect::new(r.min, DeviceIntPoint::new(r.max.x, i.min.y)),
                    DeviceIntRect::new(DeviceIntPoint::new(r.min.x, i.max.y), r.max),
                    DeviceIntRect::new(
                        DeviceIntPoint::new(r.min.x, i.min.y),
                        DeviceIntPoint::new(i.min.x, i.max.y),
                    ),
                    DeviceIntRect::new(
                        DeviceIntPoint::new(i.max.x, i.min.y),
                        DeviceIntPoint::new(r.max.x, i.max.y),
                    ),
                ]
                .into_iter()
                .filter(|p| !p.is_empty())
                .collect(),
            })
            .collect();
    }
    left
}

/// glow's loader: only the queries `glow::Context` makes while it is created. Any other GL call through this context
/// would hit a null function pointer; headless Servo 0.8 makes none.
fn glow_stub(name: &str) -> *const c_void {
    match name {
        "glGetString" => get_string as *const c_void,
        "glGetStringi" => get_string_i as *const c_void,
        "glGetIntegerv" => get_integer_v as *const c_void,
        _ => std::ptr::null(),
    }
}

const GL_VERSION: u32 = 0x1F02;

extern "C" fn get_string(name: u32) -> *const c_char {
    let s: &'static [u8] = if name == GL_VERSION {
        b"OpenGL ES 3.0 SWGL stub\0"
    } else {
        b"\0"
    };
    s.as_ptr().cast()
}

extern "C" fn get_string_i(_name: u32, _index: u32) -> *const c_char {
    c"".as_ptr()
}

extern "C" fn get_integer_v(_name: u32, data: *mut i32) {
    if !data.is_null() {
        // SAFETY: glow passes a pointer to one i32 (NUM_EXTENSIONS).
        unsafe { *data = 0 };
    }
}
