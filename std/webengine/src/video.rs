// SPDX-License-Identifier: Apache-2.0
//! GL4 (docs apps/browser/gl4.md): inline video on the GPU. media-neo's players leave each player's newest picture in
//! `media_neo::gpu`; before each paint ([`Video::convert`], from `prepare_for_rendering`) every newer one becomes an
//! RGB texture of the player's own, and WebRender samples that texture where the page shows the video: Servo's media
//! frame renderer names it as an external image ([`images`], the painter's handler for media images).
//! - **Venus's pictures** (NeoVideo 1.1 `SHARED`): each picture buffer is imported once, where Venus wrote it (a prime
//!   fd for its chunk, two EGLImages over it, `EGL_EXT_image_dma_buf_import`): Y as R8, CbCr as GR88. No copy.
//! - **Planes in memory** (software decoders, VENUSD 1.0's copy): uploaded as three R8 textures.
//!
//! Either way one draw converts limited-range BT.709 (720 lines and up) or BT.601 to RGB, as Files' `yuv` does.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::ffi::{CStr, c_char, c_void};
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use euclid::default::Size2D;
use gleam::gl::{self, Gl};
use media_neo::gpu::{self, Picture, Planes, Slot};
use paint_api::WebRenderExternalImageApi;
use webrender::api::ExternalImageSource;

use crate::gles::Timer;

const EGL_EXTENSIONS: i32 = 0x3055;
const EGL_WIDTH: i32 = 0x3057;
const EGL_HEIGHT: i32 = 0x3056;
const EGL_NONE: i32 = 0x3038;
const EGL_LINUX_DMA_BUF_EXT: u32 = 0x3270;
const EGL_LINUX_DRM_FOURCC_EXT: i32 = 0x3271;
const EGL_DMA_BUF_PLANE0_FD_EXT: i32 = 0x3272;
const EGL_DMA_BUF_PLANE0_OFFSET_EXT: i32 = 0x3273;
const EGL_DMA_BUF_PLANE0_PITCH_EXT: i32 = 0x3274;
/// DRM fourccs: one byte a pixel; two (the first byte red, here Cb)
const DRM_FORMAT_R8: i32 = 0x2020_3852;
const DRM_FORMAT_GR88: i32 = 0x3838_5247;
const TIME_ELAPSED: u32 = 0x88BF;
const QUERY_RESULT: u32 = 0x8866;
const QUERY_RESULT_AVAILABLE: u32 = 0x8867;

unsafe extern "C" {
    fn eglQueryString(dpy: *mut c_void, name: i32) -> *const c_char;
    fn eglGetError() -> i32;
    /// fork/mesa neosymbian/neodrm: a prime fd for a chunk handle, which it takes over
    fn neodrm_prime_fd_from_chunk(chunk: i32) -> i32;
    /// neodrm's `close`
    fn neosymbian_close(fd: i32) -> i32;
}

type CreateImage =
    unsafe extern "C" fn(*mut c_void, *mut c_void, u32, *mut c_void, *const i32) -> *mut c_void;
type DestroyImage = unsafe extern "C" fn(*mut c_void, *mut c_void) -> u32;
type TargetTexture = unsafe extern "C" fn(u32, *mut c_void);

const VERTEX: &str = "#version 300 es
void main() {
    // one triangle over the viewport
    vec2 p = vec2(float((gl_VertexID & 1) << 2), float((gl_VertexID & 2) << 1)) - 1.0;
    gl_Position = vec4(p, 0.0, 1.0);
}
";

const FRAGMENT: &str = "#version 300 es
precision highp float;
uniform sampler2D ytex;
uniform sampler2D ctex;
uniform sampler2D vtex;
uniform vec4 crop;  // the visible picture's first pixel and its size, in luma texels
uniform vec4 sizes; // the luma texture's size, the chroma textures'
uniform int nv12;   // CbCr interleaved in ctex (else Cb in ctex, Cr in vtex)
uniform vec4 coef;  // red from Cr, green from Cb and Cr, blue from Cb
out vec4 color;
void main() {
    // WebRender samples the texture bottom-up: the output's top row is the picture's first
    vec2 l = crop.xy + vec2(gl_FragCoord.x, crop.w - gl_FragCoord.y);
    float y = (texture(ytex, l / sizes.xy).r - 16.0 / 255.0) * 1.164;
    vec2 c = l * 0.5 / sizes.zw;
    vec2 uv = (nv12 == 1 ? texture(ctex, c).rg : vec2(texture(ctex, c).r, texture(vtex, c).r)) - 0.5;
    color = vec4(y + coef.x * uv.y, y - coef.y * uv.x - coef.z * uv.y, y + coef.w * uv.x, 1.0);
}
";

thread_local! {
    /// Each player's texture and size, for WebRender's lock (the painter's thread is the engine's main thread).
    static TEXTURES: RefCell<HashMap<u64, (u32, i32, i32)>> = RefCell::new(HashMap::new());
    /// A black 2×2 texture for a player without a picture yet.
    static EMPTY: Cell<u32> = const { Cell::new(0) };
}

/// Servo's painter's handler for media images: the player's texture as [`Video::convert`] left it.
struct VideoImages;

impl WebRenderExternalImageApi for VideoImages {
    fn lock(&mut self, id: u64) -> (ExternalImageSource<'_>, Size2D<i32>) {
        let (tex, w, h) = TEXTURES
            .with(|t| t.borrow().get(&id).copied())
            .unwrap_or_else(|| (EMPTY.get(), 2, 2));
        (ExternalImageSource::NativeTexture(tex), Size2D::new(w, h))
    }

    fn unlock(&mut self, _: u64) {}
}

/// The handler Servo's painter installs for media images (`media::set_embedder_media_handler`).
pub fn images() -> Box<dyn WebRenderExternalImageApi> {
    Box::new(VideoImages)
}

/// A player's output: its texture and FBO, the picture in it and the one before (the GPU may still read that).
struct Player {
    out: u32,
    fbo: u32,
    size: (u32, u32),
    seq: u64,
    pics: [Option<Arc<Picture>>; 2],
    /// the upload path's R8 textures (Y, Cb, Cr) and the luma size they have
    planes: [u32; 3],
    planes_size: (u32, u32),
}

/// One of Venus's buffers, imported: its two EGLImages and textures (zeros: the import failed).
struct Import {
    slot: Weak<Slot>,
    images: [*mut c_void; 2],
    tex: [u32; 2],
}

/// The 5 s numbers.
#[derive(Default)]
struct Stats {
    since: Option<Instant>,
    shown: u32,
    imported: u32,
    uploaded: u32,
    imports: u32,
    import: Duration,
    upload: Duration,
    cpu: Duration,
    gpu_ns: u64,
    gpu_n: u32,
}

pub struct Video {
    dpy: *mut c_void,
    /// EGL dma-buf import (else Venus's pictures come copied, for the reason in `why`)
    egl: Option<(CreateImage, DestroyImage, TargetTexture)>,
    why: &'static str,
    program: u32,
    crop: i32,
    sizes: i32,
    nv12: i32,
    coef: i32,
    players: HashMap<u64, Player>,
    imports: HashMap<usize, Import>,
    stats: Stats,
    /// the conversions' GPU time: a query begun and ended around them, read once its result is there
    query: Option<u32>,
    pending: bool,
}

impl Video {
    /// The conversion program, and EGL's import if the display has it (`gl_extensions`: the context's).
    pub fn new(
        gl: &dyn Gl,
        dpy: *mut c_void,
        gl_extensions: &str,
        proc_address: fn(&str) -> *const c_void,
    ) -> Result<Self, String> {
        // SAFETY: a display this process initialized; EGL's static string
        let egl_extensions = unsafe {
            let p = eglQueryString(dpy, EGL_EXTENSIONS);
            if p.is_null() {
                String::new()
            } else {
                CStr::from_ptr(p).to_string_lossy().into_owned()
            }
        };
        let fns = [
            "eglCreateImageKHR",
            "eglDestroyImageKHR",
            "glEGLImageTargetTexture2DOES",
        ]
        .map(proc_address);
        let why = if !egl_extensions.contains("EGL_EXT_image_dma_buf_import") {
            "EGL has no EGL_EXT_image_dma_buf_import"
        } else if !gl_extensions.contains("GL_OES_EGL_image") {
            "GLES has no GL_OES_EGL_image"
        } else if fns.iter().any(|p| p.is_null()) {
            "no EGL image entry points"
        } else {
            ""
        };
        let egl = why.is_empty().then(|| {
            // SAFETY: Mesa's entry points of those names, whose C signatures the types declare
            unsafe {
                (
                    std::mem::transmute::<*const c_void, CreateImage>(fns[0]),
                    std::mem::transmute::<*const c_void, DestroyImage>(fns[1]),
                    std::mem::transmute::<*const c_void, TargetTexture>(fns[2]),
                )
            }
        });
        let program = link(gl)?;
        gl.use_program(program);
        for (i, name) in ["ytex", "ctex", "vtex"].into_iter().enumerate() {
            gl.uniform_1i(gl.get_uniform_location(program, name), i as i32);
        }
        gl.use_program(0);
        let empty = gl.gen_textures(1)[0];
        gl.bind_texture(gl::TEXTURE_2D, empty);
        gl.tex_image_2d(
            gl::TEXTURE_2D,
            0,
            gl::RGBA8 as i32,
            2,
            2,
            0,
            gl::RGBA,
            gl::UNSIGNED_BYTE,
            Some(&[0, 0, 0, 255].repeat(4)),
        );
        gl.bind_texture(gl::TEXTURE_2D, 0);
        EMPTY.set(empty);
        Ok(Video {
            dpy,
            egl,
            why,
            crop: gl.get_uniform_location(program, "crop"),
            sizes: gl.get_uniform_location(program, "sizes"),
            nv12: gl.get_uniform_location(program, "nv12"),
            coef: gl.get_uniform_location(program, "coef"),
            program,
            players: HashMap::new(),
            imports: HashMap::new(),
            stats: Stats::default(),
            query: None,
            pending: false,
        })
    }

    /// Whether Venus's buffers can be imported.
    pub fn imports(&self) -> bool {
        self.egl.is_some()
    }

    /// Why they can't (empty when they can).
    pub fn why_not(&self) -> &'static str {
        self.why
    }

    /// Before a paint: every player's newer picture into its texture. GL state left as WebRender's frame start resets
    /// it (textures, program, framebuffer), the rest as found off (blend, depth, scissor, stencil).
    pub fn convert(&mut self, gl: &dyn Gl, timer: Option<&Timer>) {
        let t0 = Instant::now();
        self.collect(timer);
        let newest = gpu::newest();
        // players gone, buffers whose session ended
        self.players.retain(|id, p| {
            let keep = newest.iter().any(|(i, ..)| i == id);
            if !keep {
                gl.delete_framebuffers(&[p.fbo]);
                gl.delete_textures(&[p.out]);
                gl.delete_textures(&p.planes);
                TEXTURES.with(|t| t.borrow_mut().remove(id));
            }
            keep
        });
        let destroy = self.egl.map(|e| e.1);
        let dpy = self.dpy;
        self.imports.retain(|_, i| {
            let keep = i.slot.strong_count() > 0;
            if !keep {
                gl.delete_textures(&i.tex);
                for img in i.images.into_iter().filter(|p| !p.is_null()) {
                    // SAFETY: an image this made on this display
                    unsafe { destroy.unwrap()(dpy, img) };
                }
            }
            keep
        });
        let mut drew = false;
        for (id, seq, pic) in newest {
            if self.players.get(&id).is_some_and(|p| p.seq == seq) {
                continue;
            }
            if !drew {
                drew = true;
                if let (Some(t), Some(q)) = (timer, self.query.filter(|_| !self.pending)) {
                    // SAFETY: a query of ours, no other TIME_ELAPSED query active (the paint's begins after this)
                    unsafe { (t.begin_query)(TIME_ELAPSED, q) };
                }
            }
            self.draw(gl, id, seq, pic);
        }
        if drew {
            if let (Some(t), Some(_)) = (timer, self.query.filter(|_| !self.pending)) {
                // SAFETY: the query begun above
                unsafe { (t.end_query)(TIME_ELAPSED) };
                self.pending = true;
            }
            gl.use_program(0);
            for unit in (0..3).rev() {
                gl.active_texture(gl::TEXTURE0 + unit);
                gl.bind_texture(gl::TEXTURE_2D, 0);
            }
            gl.pixel_store_i(gl::UNPACK_ROW_LENGTH, 0);
            self.stats.cpu += t0.elapsed();
        }
        if self.query.is_none()
            && let Some(t) = timer
        {
            let mut q = 0;
            // SAFETY: one name into q
            unsafe { (t.gen_queries)(1, &mut q) };
            self.query = Some(q);
        }
        self.report();
    }

    /// Player `id`'s picture `seq` into its texture.
    fn draw(&mut self, gl: &dyn Gl, id: u64, seq: u64, pic: Arc<Picture>) {
        let (w, h) = (pic.width.max(1), pic.height.max(1));
        let p = self.players.entry(id).or_insert_with(|| Player {
            out: 0,
            fbo: gl.gen_framebuffers(1)[0],
            size: (0, 0),
            seq: 0,
            pics: [None, None],
            planes: [0; 3],
            planes_size: (0, 0),
        });
        p.seq = seq;
        if p.size != (w, h) {
            gl.delete_textures(&[p.out]);
            p.out = gl.gen_textures(1)[0];
            gl.bind_texture(gl::TEXTURE_2D, p.out);
            gl.tex_storage_2d(gl::TEXTURE_2D, 1, gl::RGBA8, w as i32, h as i32);
            for (k, v) in [
                (gl::TEXTURE_MIN_FILTER, gl::LINEAR),
                (gl::TEXTURE_MAG_FILTER, gl::LINEAR),
                (gl::TEXTURE_WRAP_S, gl::CLAMP_TO_EDGE),
                (gl::TEXTURE_WRAP_T, gl::CLAMP_TO_EDGE),
            ] {
                gl.tex_parameter_i(gl::TEXTURE_2D, k, v as i32);
            }
            gl.bind_framebuffer(gl::FRAMEBUFFER, p.fbo);
            gl.framebuffer_texture_2d(
                gl::FRAMEBUFFER,
                gl::COLOR_ATTACHMENT0,
                gl::TEXTURE_2D,
                p.out,
                0,
            );
            p.size = (w, h);
        }
        // the planes' textures, their sizes, the visible picture's origin, NV12 or not
        let planes = match &pic.planes {
            Planes::Nv12 {
                slot,
                stride,
                rows,
                uv_offset,
                x,
                y,
            } => {
                let (stride, rows) = (*stride as i32, *rows as i32);
                let tex = import(
                    &mut self.imports,
                    &mut self.stats,
                    self.dpy,
                    self.egl,
                    gl,
                    slot,
                    (stride, rows, *uv_offset as i32),
                );
                let Some([yt, ct]) = tex else { return };
                self.stats.imported += 1;
                (
                    [yt, ct, ct],
                    [stride, rows, stride / 2, rows / 2],
                    (*x as f32, *y as f32),
                    1,
                )
            }
            Planes::I420(f) => {
                let t = Instant::now();
                let (cw, ch) = (w.div_ceil(2) as i32, h.div_ceil(2) as i32);
                if p.planes_size != (w, h) {
                    gl.delete_textures(&p.planes);
                    let tex = gl.gen_textures(3);
                    for (i, &t) in tex.iter().enumerate() {
                        let (tw, th) = if i == 0 {
                            (w as i32, h as i32)
                        } else {
                            (cw, ch)
                        };
                        gl.bind_texture(gl::TEXTURE_2D, t);
                        gl.tex_storage_2d(gl::TEXTURE_2D, 1, gl::R8, tw, th);
                        params(gl);
                    }
                    p.planes = [tex[0], tex[1], tex[2]];
                    p.planes_size = (w, h);
                }
                gl.pixel_store_i(gl::UNPACK_ALIGNMENT, 1);
                for (i, (data, stride)) in
                    [(&f.y, f.y_stride), (&f.u, f.uv_stride), (&f.v, f.uv_stride)]
                        .into_iter()
                        .enumerate()
                {
                    let (tw, th) = if i == 0 {
                        (w as i32, h as i32)
                    } else {
                        (cw, ch)
                    };
                    let need = stride * (th as usize - 1) + tw as usize;
                    if data.len() < need {
                        return; // shorter than its size says: not shown
                    }
                    gl.pixel_store_i(gl::UNPACK_ROW_LENGTH, stride as i32);
                    gl.bind_texture(gl::TEXTURE_2D, p.planes[i]);
                    gl.tex_sub_image_2d(
                        gl::TEXTURE_2D,
                        0,
                        0,
                        0,
                        tw,
                        th,
                        gl::RED,
                        gl::UNSIGNED_BYTE,
                        &data[..need],
                    );
                }
                self.stats.uploaded += 1;
                self.stats.upload += t.elapsed();
                (p.planes, [w as i32, h as i32, cw, ch], (0.0, 0.0), 0)
            }
        };
        let (tex, sizes, (x, y), nv12) = planes;
        gl.bind_framebuffer(gl::FRAMEBUFFER, p.fbo);
        gl.viewport(0, 0, w as i32, h as i32);
        for cap in [
            gl::BLEND,
            gl::DEPTH_TEST,
            gl::SCISSOR_TEST,
            gl::STENCIL_TEST,
            gl::CULL_FACE,
        ] {
            gl.disable(cap);
        }
        gl.use_program(self.program);
        for (unit, &t) in tex.iter().enumerate() {
            gl.active_texture(gl::TEXTURE0 + unit as u32);
            gl.bind_texture(gl::TEXTURE_2D, t);
        }
        let [a, b, c, d] = sizes.map(|v| v as f32);
        gl.uniform_4f(self.crop, x, y, w as f32, h as f32);
        gl.uniform_4f(self.sizes, a, b, c, d);
        gl.uniform_1i(self.nv12, nv12);
        // Files' yuv: BT.709 from 720 lines up, BT.601 below (x 256 there)
        let coef = if h >= 720 {
            [459.0, 55.0, 136.0, 541.0]
        } else {
            [409.0, 100.0, 208.0, 516.0]
        }
        .map(|v: f32| v / 256.0);
        gl.uniform_4f(self.coef, coef[0], coef[1], coef[2], coef[3]);
        gl.draw_arrays(gl::TRIANGLES, 0, 3);
        // the picture before this one goes back to its decoder (the GPU is done with it by the next paint)
        p.pics = [Some(pic), p.pics[0].take()];
        let (out, size) = (p.out, (w as i32, h as i32));
        TEXTURES.with(|t| t.borrow_mut().insert(id, (out, size.0, size.1)));
        self.stats.shown += 1;
    }

    fn collect(&mut self, timer: Option<&Timer>) {
        let (Some(t), Some(q), true) = (timer, self.query, self.pending) else {
            return;
        };
        let mut ready = 0;
        // SAFETY: a query this made, ended
        unsafe { (t.get_uiv)(q, QUERY_RESULT_AVAILABLE, &mut ready) };
        if ready != 0 {
            let mut ns = 0u64;
            // SAFETY: as above
            unsafe { (t.get_ui64v)(q, QUERY_RESULT, &mut ns) };
            self.stats.gpu_ns += ns;
            self.stats.gpu_n += 1;
            self.pending = false;
        }
    }

    /// Every 5 s while video plays: the pictures shown and how they came, Servo's handed and dropped, the costs.
    fn report(&mut self) {
        let s = &mut self.stats;
        let since = *s.since.get_or_insert_with(Instant::now);
        let span = since.elapsed();
        if span < Duration::from_secs(5) {
            return;
        }
        let (handed, dropped) = gpu::take_counts();
        if s.shown > 0 || handed > 0 {
            let ms = |d: Duration, n: u32| d.as_micros() as f64 / 1000.0 / n.max(1) as f64;
            let gpu = if s.gpu_n > 0 {
                format!("{:.2}", s.gpu_ns as f64 / 1e6 / s.gpu_n as f64)
            } else {
                "-".into()
            };
            println!(
                "neowebe: video {} ms: {} shown ({:.1} fps, {} zero-copy, {} uploaded), {handed} handed, {dropped} \
                 dropped; {} imports avg {:.1} ms, upload avg {:.1} ms, convert cpu avg {:.2} ms, gpu avg {gpu} ms; \
                 handles {}",
                span.as_millis(),
                s.shown,
                s.shown as f64 / span.as_secs_f64(),
                s.imported,
                s.uploaded,
                s.imports,
                ms(s.import, s.imports),
                ms(s.upload, s.uploaded),
                ms(s.cpu, s.shown),
                crate::gles::handles(),
            );
        }
        *s = Stats::default();
    }
}

/// Venus's buffer `slot` as two textures (Y, CbCr), imported the first time it comes: `(stride, rows, uv_offset)`.
fn import(
    imports: &mut HashMap<usize, Import>,
    stats: &mut Stats,
    dpy: *mut c_void,
    egl: Option<(CreateImage, DestroyImage, TargetTexture)>,
    gl: &dyn Gl,
    slot: &Arc<Slot>,
    (stride, rows, uv_offset): (i32, i32, i32),
) -> Option<[u32; 2]> {
    let key = Arc::as_ptr(slot) as usize;
    if let Some(i) = imports.get(&key) {
        return (i.tex[0] != 0).then_some(i.tex);
    }
    let t = Instant::now();
    let mut i = Import {
        slot: Arc::downgrade(slot),
        images: [std::ptr::null_mut(); 2],
        tex: [0; 2],
    };
    let r = (|| {
        let (create, _, target) = egl.ok_or("no dma-buf import")?;
        let h = slot.take().ok_or("no handle")?;
        // SAFETY: neodrm takes the handle over (closed with the fd)
        let fd = unsafe { neodrm_prime_fd_from_chunk(h) };
        if fd < 0 {
            return Err(format!("prime fd: {fd}"));
        }
        let planes = [
            (stride, rows, DRM_FORMAT_R8, 0),
            (stride / 2, rows / 2, DRM_FORMAT_GR88, uv_offset),
        ];
        for (k, (pw, ph, fourcc, offset)) in planes.into_iter().enumerate() {
            let attribs = [
                EGL_WIDTH,
                pw,
                EGL_HEIGHT,
                ph,
                EGL_LINUX_DRM_FOURCC_EXT,
                fourcc,
                EGL_DMA_BUF_PLANE0_FD_EXT,
                fd,
                EGL_DMA_BUF_PLANE0_OFFSET_EXT,
                offset,
                EGL_DMA_BUF_PLANE0_PITCH_EXT,
                stride,
                EGL_NONE,
            ];
            // SAFETY: EGL_NO_CONTEXT and no client buffer, as dma-buf import wants; the list ends in EGL_NONE
            i.images[k] = unsafe {
                create(
                    dpy,
                    std::ptr::null_mut(),
                    EGL_LINUX_DMA_BUF_EXT,
                    std::ptr::null_mut(),
                    attribs.as_ptr(),
                )
            };
        }
        // the images hold the buffer (Mesa imported it): the fd isn't needed any more
        // SAFETY: the fd made above
        unsafe { neosymbian_close(fd) };
        if i.images.iter().any(|p| p.is_null()) {
            // SAFETY: plain EGL
            return Err(format!("eglCreateImage: {:#x}", unsafe { eglGetError() }));
        }
        let _ = gl.get_error();
        let tex = gl.gen_textures(2);
        for (k, &t) in tex.iter().enumerate() {
            gl.bind_texture(gl::TEXTURE_2D, t);
            // SAFETY: an image of this display, a texture of this context
            unsafe { target(gl::TEXTURE_2D, i.images[k]) };
            params(gl);
        }
        i.tex = [tex[0], tex[1]];
        match gl.get_error() {
            gl::NO_ERROR => Ok(()),
            e => Err(format!("image texture: GL error {e:#x}")),
        }
    })();
    if let Err(e) = r {
        println!("neowebe: video: buffer import failed: {e}; pictures by copy from here");
        gpu::no_imports();
        gl.delete_textures(&i.tex);
        i.tex = [0; 2];
    }
    stats.imports += 1;
    stats.import += t.elapsed();
    let tex = (i.tex[0] != 0).then_some(i.tex);
    imports.insert(key, i);
    tex
}

/// Linear filtering, clamped: the conversion samples between texels (chroma) and at the edges.
fn params(gl: &dyn Gl) {
    for (k, v) in [
        (gl::TEXTURE_MIN_FILTER, gl::LINEAR),
        (gl::TEXTURE_MAG_FILTER, gl::LINEAR),
        (gl::TEXTURE_WRAP_S, gl::CLAMP_TO_EDGE),
        (gl::TEXTURE_WRAP_T, gl::CLAMP_TO_EDGE),
    ] {
        gl.tex_parameter_i(gl::TEXTURE_2D, k, v as i32);
    }
}

/// The conversion program, or why it didn't build.
fn link(gl: &dyn Gl) -> Result<u32, String> {
    let program = gl.create_program();
    for (kind, src) in [(gl::VERTEX_SHADER, VERTEX), (gl::FRAGMENT_SHADER, FRAGMENT)] {
        let shader = gl.create_shader(kind);
        gl.shader_source(shader, &[src.as_bytes()]);
        gl.compile_shader(shader);
        let mut ok = [0];
        // SAFETY: one integer into a one-element slice
        unsafe { gl.get_shader_iv(shader, gl::COMPILE_STATUS, &mut ok) };
        if ok[0] == 0 {
            let log = gl.get_shader_info_log(shader);
            gl.delete_shader(shader);
            gl.delete_program(program);
            return Err(format!("video shader: {log}"));
        }
        gl.attach_shader(program, shader);
        gl.delete_shader(shader);
    }
    gl.link_program(program);
    let mut ok = [0];
    // SAFETY: as above
    unsafe { gl.get_program_iv(program, gl::LINK_STATUS, &mut ok) };
    if ok[0] == 0 {
        let log = gl.get_program_info_log(program);
        gl.delete_program(program);
        return Err(format!("video program: {log}"));
    }
    Ok(program)
}
