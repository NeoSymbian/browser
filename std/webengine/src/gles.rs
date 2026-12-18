// SPDX-License-Identifier: Apache-2.0
//! GL3 (docs hardware/gpu-mesa.md): Servo's `RenderingContext` over OpenGL ES 3.1 on the phone's Adreno, Mesa's
//! freedreno linked in statically (with neodrm over the NeoGpu LDD; built only when `NEOMESA_DIR` names the archives,
//! `build.rs`). WebRender takes its GL path and draws every frame into an FBO of the engine's own (a texture, rows
//! bottom-up as GL has them). From there a frame reaches NEOWEB in one of two ways:
//! - **FRAMES:** `glReadPixels` into the frame chunk (what SWGL's `copy_frame` does; the CPU reads GPU memory, slow);
//! - **the GPU page path** (protocol 1.12): a compute shader copies the frame into the page rows of one of NEOWEB's
//!   neoui 1.26 buffers (imported through `GL_EXT_memory_object_fd`; the kernel's GEM_IMPORT maps the display's
//!   chunk), which the display scans out with no copy. A6xx render targets need a 64-byte row pitch and the phone's
//!   rows are 4320 bytes, so WebRender can't draw into the buffer itself: the copy writes it as a storage buffer.
//!
//! - **the page plane** (protocol 1.14, GL5): NEOWEB's neoui video-plane buffers (XRGB8888, rows a multiple of 64
//!   bytes) imported as EGL images: WebRender draws each frame straight into a free one, rows top-down, and the
//!   display scans it out as a plane over the page rows. No copy; the two paths above take the newest frame from it.
//!
//! WebRender draws top-down (Servo's `surface_origin_is_top_left`), so the FBO's first row is the page's top too.
//!
//! The engine picks it at start unless the file `C:/neowebe.swgl` exists; any failure (no GPU on QEMU `virt`, EGL or a
//! shader) falls back to SWGL.

use std::cell::{Cell, RefCell};
use std::ffi::{CString, c_char, c_void};
use std::rc::Rc;
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use e32::server::Message;

use dpi::PhysicalSize;
use gleam::gl::{self, Gl, GlesFns};
use servo::{DeviceIntRect, RenderingContext, RgbaImage};
use webrender::api::units::DeviceIntSize;

use crate::swgl::{PageContext, Target};

const EGL_PLATFORM_SURFACELESS_MESA: u32 = 0x31DD;
const EGL_OPENGL_ES_API: u32 = 0x30A0;
const EGL_CONTEXT_MAJOR_VERSION: i32 = 0x3098;
const EGL_CONTEXT_MINOR_VERSION: i32 = 0x30FB;
const EGL_NONE: i32 = 0x3038;
const EGL_EXTENSIONS: i32 = 0x3055;

const SHADER_STORAGE_BUFFER: u32 = 0x90D2;
const COMPUTE_SHADER: u32 = 0x91B9;
const ALL_BARRIER_BITS: u32 = 0xFFFF_FFFF;
const HANDLE_TYPE_OPAQUE_FD: u32 = 0x9586;
const TIME_ELAPSED: u32 = 0x88BF;
const QUERY_RESULT: u32 = 0x8866;
const QUERY_RESULT_AVAILABLE: u32 = 0x8867;
const SYNC_GPU_COMMANDS_COMPLETE: u32 = 0x9117;
const SYNC_FLUSH_COMMANDS_BIT: u32 = 0x1;
const ALREADY_SIGNALED: u32 = 0x911A;
const CONDITION_SATISFIED: u32 = 0x911C;
const EGL_SYNC_FENCE_KHR: u32 = 0x30F9;
const EGL_CONDITION_SATISFIED_KHR: i32 = 0x30F6;
const EGL_SYNC_FLUSH_COMMANDS_BIT_KHR: i32 = 0x0001;
const KERR_TIMED_OUT: i32 = -33;
const EGL_WIDTH: i32 = 0x3057;
const EGL_HEIGHT: i32 = 0x3056;
const EGL_LINUX_DMA_BUF_EXT: u32 = 0x3270;
const EGL_LINUX_DRM_FOURCC_EXT: i32 = 0x3271;
const EGL_DMA_BUF_PLANE0_FD_EXT: i32 = 0x3272;
const EGL_DMA_BUF_PLANE0_OFFSET_EXT: i32 = 0x3273;
const EGL_DMA_BUF_PLANE0_PITCH_EXT: i32 = 0x3274;
/// DRM's ARGB8888 ('AR24'): bytes B, G, R, A, as the display's XRGB8888 (the alpha it ignores); a format freedreno
/// renders to
const DRM_FORMAT_ARGB8888: i32 = 0x3432_5241;

type CreateImage =
    unsafe extern "C" fn(*mut c_void, *mut c_void, u32, *mut c_void, *const i32) -> *mut c_void;
type DestroyImage = unsafe extern "C" fn(*mut c_void, *mut c_void) -> u32;
type TargetTexture = unsafe extern "C" fn(u32, *mut c_void);

unsafe extern "C" {
    fn eglGetPlatformDisplay(
        platform: u32,
        native: *mut c_void,
        attribs: *const isize,
    ) -> *mut c_void;
    fn eglInitialize(dpy: *mut c_void, major: *mut i32, minor: *mut i32) -> u32;
    fn eglBindAPI(api: u32) -> u32;
    fn eglCreateContext(
        dpy: *mut c_void,
        config: *mut c_void,
        share: *mut c_void,
        attribs: *const i32,
    ) -> *mut c_void;
    fn eglMakeCurrent(
        dpy: *mut c_void,
        draw: *mut c_void,
        read: *mut c_void,
        ctx: *mut c_void,
    ) -> u32;
    fn eglGetProcAddress(name: *const c_char) -> *const c_void;
    fn eglGetError() -> i32;
    fn eglDestroyContext(dpy: *mut c_void, ctx: *mut c_void) -> u32;
    fn eglTerminate(dpy: *mut c_void) -> u32;
    fn eglQueryString(dpy: *mut c_void, name: i32) -> *const c_char;
    /// fork/mesa neosymbian/neodrm: a prime fd for a chunk handle, which it takes over
    fn neodrm_prime_fd_from_chunk(chunk: i32) -> i32;
    /// neodrm's `close` (Mesa's calls are renamed to it)
    fn neosymbian_close(fd: i32) -> i32;
    fn neodrm_stats(buf: *mut c_char, len: i32) -> i32;
}

/// P.I.P.S. lacks `sync()`; Mesa's ddebug hang report calls it.
#[unsafe(no_mangle)]
pub extern "C" fn sync() {}

fn proc_address(name: &str) -> *const c_void {
    let Ok(c) = CString::new(name) else {
        return std::ptr::null();
    };
    // SAFETY: a NUL-terminated name; Mesa answers every GL entry point (EGL_KHR_get_all_proc_addresses)
    unsafe { eglGetProcAddress(c.as_ptr()) }
}

/// GLES 3.1 calls and extensions gleam 0.15 doesn't have.
struct Ext {
    create_memory_objects: unsafe extern "C" fn(i32, *mut u32),
    delete_memory_objects: unsafe extern "C" fn(i32, *const u32),
    import_memory_fd: unsafe extern "C" fn(u32, u64, u32, i32),
    buffer_storage_mem: unsafe extern "C" fn(u32, isize, u32, u64),
    dispatch_compute: unsafe extern "C" fn(u32, u32, u32),
    memory_barrier: unsafe extern "C" fn(u32),
    bind_buffer_range: unsafe extern "C" fn(u32, u32, u32, isize, isize),
    fence_sync: unsafe extern "C" fn(u32, u32) -> *const c_void,
    client_wait_sync: unsafe extern "C" fn(*const c_void, u32, u64) -> u32,
    delete_sync: unsafe extern "C" fn(*const c_void),
    /// EGL_KHR_fence_sync: a fence another thread can wait for (GL's are the context's thread's)
    egl_create_sync: unsafe extern "C" fn(*mut c_void, u32, *const i32) -> *mut c_void,
    egl_client_wait_sync: unsafe extern "C" fn(*mut c_void, *mut c_void, i32, u64) -> i32,
    egl_destroy_sync: unsafe extern "C" fn(*mut c_void, *mut c_void) -> u32,
    /// GL_EXT_disjoint_timer_query: the GPU time of a paint (`None` without it)
    timer: Option<Timer>,
    /// GL5: EGL_EXT_image_dma_buf_import + GL_OES_EGL_image, for the page plane (`None`: no page plane)
    image: Option<(CreateImage, DestroyImage, TargetTexture)>,
}

pub(crate) struct Timer {
    pub(crate) gen_queries: unsafe extern "C" fn(i32, *mut u32),
    pub(crate) begin_query: unsafe extern "C" fn(u32, u32),
    pub(crate) end_query: unsafe extern "C" fn(u32),
    pub(crate) get_uiv: unsafe extern "C" fn(u32, u32, *mut u32),
    pub(crate) get_ui64v: unsafe extern "C" fn(u32, u32, *mut u64),
}

macro_rules! load {
    ($name:literal) => {{
        let p = proc_address($name);
        if p.is_null() {
            return Err(concat!("no ", $name).to_string());
        }
        // SAFETY: Mesa's entry point of that name, whose C signature the field declares
        unsafe { std::mem::transmute::<*const c_void, _>(p) }
    }};
}

impl Ext {
    fn load(extensions: &str, dpy: *mut c_void) -> Result<Self, String> {
        // SAFETY: a display this process initialized; EGL's static string
        let egl_extensions = unsafe {
            let p = eglQueryString(dpy, EGL_EXTENSIONS);
            if p.is_null() {
                String::new()
            } else {
                std::ffi::CStr::from_ptr(p).to_string_lossy().into_owned()
            }
        };
        let image = if egl_extensions.contains("EGL_EXT_image_dma_buf_import")
            && extensions.contains("GL_OES_EGL_image")
        {
            let f = [
                "eglCreateImageKHR",
                "eglDestroyImageKHR",
                "glEGLImageTargetTexture2DOES",
            ]
            .map(proc_address);
            // SAFETY: Mesa's entry points of those names, whose C signatures the types declare
            (!f.iter().any(|p| p.is_null())).then(|| unsafe {
                (
                    std::mem::transmute::<*const c_void, CreateImage>(f[0]),
                    std::mem::transmute::<*const c_void, DestroyImage>(f[1]),
                    std::mem::transmute::<*const c_void, TargetTexture>(f[2]),
                )
            })
        } else {
            None
        };
        let timer = if extensions.contains("GL_EXT_disjoint_timer_query") {
            Some(Timer {
                gen_queries: load!("glGenQueriesEXT"),
                begin_query: load!("glBeginQueryEXT"),
                end_query: load!("glEndQueryEXT"),
                get_uiv: load!("glGetQueryObjectuivEXT"),
                get_ui64v: load!("glGetQueryObjectui64vEXT"),
            })
        } else {
            None
        };
        Ok(Self {
            create_memory_objects: load!("glCreateMemoryObjectsEXT"),
            delete_memory_objects: load!("glDeleteMemoryObjectsEXT"),
            import_memory_fd: load!("glImportMemoryFdEXT"),
            buffer_storage_mem: load!("glBufferStorageMemEXT"),
            dispatch_compute: load!("glDispatchCompute"),
            memory_barrier: load!("glMemoryBarrier"),
            bind_buffer_range: load!("glBindBufferRange"),
            fence_sync: load!("glFenceSync"),
            client_wait_sync: load!("glClientWaitSync"),
            delete_sync: load!("glDeleteSync"),
            egl_create_sync: load!("eglCreateSyncKHR"),
            egl_client_wait_sync: load!("eglClientWaitSyncKHR"),
            egl_destroy_sync: load!("eglDestroySyncKHR"),
            timer,
            image,
        })
    }
}

/// The copy into NEOWEB's buffers: one invocation a pixel, the newest frame's row `skip + y` (rows top-down, GL5) into
/// buffer row `y` of the bound range, as XRGB8888 (`0x00RRGGBB`). A plane's texture is BGRA in memory, but GL samples
/// it as RGBA like the FBO's.
const COPY_SHADER: &str = "#version 310 es
layout(local_size_x = 64, local_size_y = 1) in;
layout(std430, binding = 0) writeonly buffer Rows { uint px[]; };
uniform highp sampler2D src;
uniform ivec4 geo; // width, rows, stride (pixels), the source row of buffer row 0
void main() {
    ivec2 p = ivec2(gl_GlobalInvocationID.xy);
    if (p.x >= geo.x || p.y >= geo.y) return;
    uvec4 c = uvec4(texelFetch(src, ivec2(p.x, geo.w + p.y), 0) * 255.0 + 0.5);
    px[p.y * geo.z + p.x] = (c.r << 16) | (c.g << 8) | c.b;
}
";

/// The bare-fence probe: a dispatch that does nothing, so a fence's round trip (submit, the GPU's interrupt, the wake)
/// can be told from the work a fill waits for.
const PROBE_SHADER: &str = "#version 310 es
layout(local_size_x = 1) in;
void main() {}
";

/// The process's open handles (`RThread::HandleCount`): a leak of kernel objects shows as a climb, and at
/// `KObjectIxMaxHandles` (32768) every new mutex, semaphore or chunk fails.
/// GL6: the painter's thread (this one) above Servo's (EPriorityMore): a fence or NEOWEB's FILL wakes it at once
/// instead of behind a 20 ms timeslice of the layout and raster threads. Returns the priority it has now (10).
pub(crate) fn raise_priority() -> i32 {
    const EPRIORITY_MORE: u32 = 10;
    let me = e32::sys::KCURRENT_THREAD_HANDLE as u32;
    // SAFETY: Exec::ThreadSetPriority(thread handle, TThreadPriority) and Exec::ThreadPriority(thread handle) on the
    // current thread; a relative priority needs no capability
    unsafe {
        e32::sys::swi::exec4::<{ e32::sys::execs::slow::THREAD_SET_PRIORITY }>(
            me,
            EPRIORITY_MORE,
            0,
            0,
        );
        e32::sys::swi::exec4::<{ e32::sys::execs::slow::THREAD_PRIORITY }>(me, 0, 0, 0) as i32
    }
}

pub(crate) fn handles() -> i32 {
    let (mut process, mut thread) = (0i32, 0i32);
    // SAFETY: Exec::HandleCount(thread handle, TInt& process count, TInt& thread count) writes the two counts
    unsafe {
        e32::sys::swi::exec4::<{ e32::sys::execs::slow::HANDLE_COUNT }>(
            e32::sys::KCURRENT_THREAD_HANDLE as u32,
            &mut process as *mut i32 as u32,
            &mut thread as *mut i32 as u32,
            0,
        )
    };
    process
}

/// GL7: GPU work NEOWEB waits for (a FILL's copy; GL5: a frame drawn into a plane): its EGL fence (an `EGLSync`),
/// what to do once it is done (true) or failed, and when it was flushed.
struct Fill {
    sync: usize,
    done: Box<dyn FnOnce(bool) + Send>,
    at: Instant,
    /// GL5: a plane frame's fence (counted apart)
    plane: bool,
}

/// GL5: one of NEOWEB's display-plane buffers as an EGL image, its texture and the FBO WebRender draws into.
struct Plane {
    image: *mut c_void,
    tex: u32,
    fbo: u32,
}

/// NEOWEB's buffers on the GPU page path.
struct Page {
    /// per index: the GL buffer over the imported chunk and its memory object
    bufs: Vec<Option<(u32, u32)>>,
    /// pixels a row
    width: usize,
    /// the page rows above the first one written (0 or 1: the written rows start on an even buffer row)
    skip: usize,
    top: usize,
    rows: usize,
}

/// Paint and copy timing, every 2 s on the debug log (GL3's numbers for the Pixel).
#[derive(Default)]
struct Times {
    since: Option<Instant>,
    paints: u32,
    gpu_ns: u64,
    gpu_n: u32,
    fills: u32,
    /// a fill on the painter's thread: the copy's dispatch and flush (GL7: the wait is the fill thread's)
    copy_cpu: Duration,
    /// `painted`'s flush of WebRender's frame to the GPU (Mesa's batch flush and submit: CPU time)
    flushes: u32,
    flush: Duration,
    reads: u32,
    read: Duration,
    /// a paint's query: begun (until the paint ends), then ended (until its result is read); spare names
    open: Option<u32>,
    pending: Option<u32>,
    free: Vec<u32>,
}

pub struct GlesRenderingContext {
    dpy: *mut c_void,
    egl: *mut c_void,
    gl: Rc<dyn Gl>,
    glow: Arc<glow::Context>,
    ext: Ext,
    renderer: String,
    size: Cell<PhysicalSize<u32>>,
    fbo: u32,
    /// the FBO's colour texture and depth-stencil renderbuffer (made again on a resize)
    color: Cell<u32>,
    depth: Cell<u32>,
    /// WebRender rendered since `dirty` was last asked
    rendered: Cell<bool>,
    copy: u32,
    copy_src: i32,
    copy_geo: i32,
    probe: u32,
    /// GL7: FILLs whose copy is on the GPU, for the fill thread to complete once it is in memory
    fills: Sender<Fill>,
    /// fills completed by the fill thread and their time from the copy's flush to its fence; GL5: the same for plane
    /// frames
    copy_waits: Arc<Mutex<(u32, Duration)>>,
    plane_waits: Arc<Mutex<(u32, Duration)>>,
    /// GL5: the page plane's buffers (by index), their size, and the depth-stencil renderbuffer they share
    planes: RefCell<Vec<Option<Plane>>>,
    plane_size: Cell<(i32, i32)>,
    plane_depth: Cell<u32>,
    /// GL5: the plane the next paint draws into (`None`: the FBO), and where the newest frame is
    target: Cell<Option<usize>>,
    newest: Cell<Option<usize>>,
    page: RefCell<Option<Page>>,
    times: RefCell<Times>,
    /// GL4: inline video's pictures to RGB before each paint (`None`: its program didn't build)
    video: RefCell<Option<crate::video::Video>>,
}

impl GlesRenderingContext {
    /// EGL on Mesa's surfaceless platform, a GLES 3.1 context, the FBO and the copy shader.
    pub fn new(size: PhysicalSize<u32>) -> Result<Self, String> {
        // SAFETY: plain EGL calls; every pointer argument is null or an attribute list ending in EGL_NONE
        let (dpy, egl) = unsafe {
            let dpy = eglGetPlatformDisplay(
                EGL_PLATFORM_SURFACELESS_MESA,
                std::ptr::null_mut(),
                std::ptr::null(),
            );
            let (mut major, mut minor) = (0, 0);
            if dpy.is_null() || eglInitialize(dpy, &mut major, &mut minor) == 0 {
                return Err(format!("eglInitialize: {:#x}", eglGetError()));
            }
            if eglBindAPI(EGL_OPENGL_ES_API) == 0 {
                eglTerminate(dpy);
                return Err(format!("eglBindAPI: {:#x}", eglGetError()));
            }
            let attribs = [
                EGL_CONTEXT_MAJOR_VERSION,
                3,
                EGL_CONTEXT_MINOR_VERSION,
                1,
                EGL_NONE,
            ];
            // EGL_NO_CONFIG_KHR: a context for FBOs only (EGL_KHR_no_config_context)
            let egl = eglCreateContext(
                dpy,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                attribs.as_ptr(),
            );
            if egl.is_null() {
                let e = eglGetError();
                eglTerminate(dpy);
                return Err(format!("eglCreateContext: {e:#x}"));
            }
            if eglMakeCurrent(dpy, std::ptr::null_mut(), std::ptr::null_mut(), egl) == 0 {
                let e = eglGetError();
                eglDestroyContext(dpy, egl);
                eglTerminate(dpy);
                return Err(format!("eglMakeCurrent: {e:#x}"));
            }
            (dpy, egl)
        };
        let fail = |e: String| {
            // SAFETY: the display and context made above, current on this thread
            unsafe {
                eglMakeCurrent(
                    dpy,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                );
                eglDestroyContext(dpy, egl);
                eglTerminate(dpy);
            }
            e
        };
        // SAFETY: the loader answers Mesa's GLES entry points, which match gleam's and glow's C signatures
        let gl: Rc<dyn Gl> = unsafe { GlesFns::load_with(proc_address) };
        let glow = Arc::new(unsafe { glow::Context::from_loader_function(proc_address) });
        let renderer = gl.get_string(gl::RENDERER);
        let version = gl.get_string(gl::VERSION);
        let mut n = [0];
        // SAFETY: one integer into a one-element slice
        unsafe { gl.get_integer_v(gl::NUM_EXTENSIONS, &mut n) };
        let extensions = (0..n[0].max(0) as u32)
            .map(|i| gl.get_string_i(gl::EXTENSIONS, i))
            .collect::<Vec<_>>()
            .join(" ");
        println!("neowebe: gles {renderer}, {version}");
        let ext = Ext::load(&extensions, dpy).map_err(&fail)?;
        let copy = compile_copy(&*gl, COPY_SHADER).map_err(&fail)?;
        let probe = compile_copy(&*gl, PROBE_SHADER).map_err(&fail)?;
        let video = crate::video::Video::new(&*gl, dpy, &extensions, proc_address)
            .inspect_err(|e| println!("neowebe: video on the GPU off: {e}"))
            .ok();
        // GL7: the copy's wait off the painter's thread: it paints the next frame meanwhile (the GPU runs the copy
        // before anything drawn after it), NEOWEB's FILL returns when the copy is in memory, as before
        let (fills, rx) = std::sync::mpsc::channel::<Fill>();
        let copy_waits = Arc::new(Mutex::new((0, Duration::ZERO)));
        let plane_waits = Arc::new(Mutex::new((0, Duration::ZERO)));
        {
            let (waits, pwaits, display) = (copy_waits.clone(), plane_waits.clone(), dpy as usize);
            let (wait, destroy) = (ext.egl_client_wait_sync, ext.egl_destroy_sync);
            std::thread::Builder::new()
                .name("neowebe-fill".into())
                .stack_size(32 * 1024)
                .spawn(move || {
                    raise_priority();
                    for f in rx {
                        let (dpy, sync) = (display as *mut c_void, f.sync as *mut c_void);
                        // SAFETY: a fence the painter's thread made on this display; EGL fences may be waited for
                        // and destroyed on any thread
                        let r = unsafe {
                            let r = wait(dpy, sync, 0, 1_000_000_000);
                            destroy(dpy, sync);
                            r
                        };
                        let mut w = if f.plane { pwaits.lock() } else { waits.lock() }.unwrap();
                        w.0 += 1;
                        w.1 += f.at.elapsed();
                        drop(w);
                        let ok = r == EGL_CONDITION_SATISFIED_KHR;
                        if !ok {
                            println!("neowebe: gpu page path: fence {r:#x}");
                        }
                        (f.done)(ok);
                    }
                })
                .map_err(|e| fail(format!("fill thread: {e}")))?;
        }
        let this = Self {
            dpy,
            egl,
            copy_src: gl.get_uniform_location(copy, "src"),
            copy_geo: gl.get_uniform_location(copy, "geo"),
            fbo: gl.gen_framebuffers(1)[0],
            gl,
            glow,
            ext,
            renderer,
            size: Cell::new(size),
            color: Cell::new(0),
            depth: Cell::new(0),
            rendered: Cell::new(false),
            copy,
            probe,
            fills,
            copy_waits,
            plane_waits,
            planes: RefCell::new(Vec::new()),
            plane_size: Cell::new((0, 0)),
            plane_depth: Cell::new(0),
            target: Cell::new(None),
            newest: Cell::new(None),
            page: RefCell::new(None),
            times: RefCell::new(Times::default()),
            video: RefCell::new(video),
        };
        // from here a failure drops `this`, which ends the context and the display (`fail` would end them twice)
        this.storage(size)?;
        this.runs()?;
        Ok(this)
    }

    /// GL14: whether the GPU runs what it is sent. EGL and GL start on a GPU that isn't up (`gpuinit` and the
    /// monitor's `gpu cp` not done), but every submit then fails, and Mesa, out of buffers after a few, called a null
    /// function (the engine's KERN-EXEC 3): a clear read back as its colour or SWGL.
    fn runs(&self) -> Result<(), String> {
        let gl = &self.gl;
        gl.bind_framebuffer(gl::FRAMEBUFFER, self.fbo);
        gl.clear_color(0.0, 0.5, 1.0, 1.0);
        gl.clear(gl::COLOR_BUFFER_BIT);
        let px = gl.read_pixels(0, 0, 1, 1, gl::RGBA, gl::UNSIGNED_BYTE);
        gl.clear_color(1.0, 1.0, 1.0, 1.0);
        gl.clear(gl::COLOR_BUFFER_BIT);
        let ok = px.len() >= 4
            && px[..4]
                .iter()
                .zip([0u8, 128, 255, 255])
                .all(|(&a, b)| a.abs_diff(b) <= 1);
        if !ok {
            return Err(format!(
                "the GPU ran nothing (a clear read back as {:?}; gpuinit and gpu cp?)",
                &px[..px.len().min(4)]
            ));
        }
        Ok(())
    }

    pub fn renderer(&self) -> &str {
        &self.renderer
    }

    /// GL4: inline video goes through the GPU (`Some`), importing Venus's buffers (`Some("")`) or uploading (why not).
    pub fn video(&self) -> Option<&'static str> {
        self.video.borrow().as_ref().map(|v| v.why_not())
    }

    /// The FBO's storage for `size`: an RGBA8 texture (the copy samples it) and a depth-stencil renderbuffer.
    fn storage(&self, size: PhysicalSize<u32>) -> Result<(), String> {
        let gl = &self.gl;
        let (w, h) = (size.width.max(1) as i32, size.height.max(1) as i32);
        if self.color.get() != 0 {
            gl.delete_textures(&[self.color.get()]);
            gl.delete_renderbuffers(&[self.depth.get()]);
        }
        let color = gl.gen_textures(1)[0];
        gl.bind_texture(gl::TEXTURE_2D, color);
        gl.tex_storage_2d(gl::TEXTURE_2D, 1, gl::RGBA8, w, h);
        gl.tex_parameter_i(gl::TEXTURE_2D, gl::TEXTURE_MIN_FILTER, gl::NEAREST as i32);
        gl.tex_parameter_i(gl::TEXTURE_2D, gl::TEXTURE_MAG_FILTER, gl::NEAREST as i32);
        gl.bind_texture(gl::TEXTURE_2D, 0);
        let depth = gl.gen_renderbuffers(1)[0];
        gl.bind_renderbuffer(gl::RENDERBUFFER, depth);
        gl.renderbuffer_storage(gl::RENDERBUFFER, gl::DEPTH24_STENCIL8, w, h);
        gl.bind_renderbuffer(gl::RENDERBUFFER, 0);
        gl.bind_framebuffer(gl::FRAMEBUFFER, self.fbo);
        gl.framebuffer_texture_2d(
            gl::FRAMEBUFFER,
            gl::COLOR_ATTACHMENT0,
            gl::TEXTURE_2D,
            color,
            0,
        );
        gl.framebuffer_renderbuffer(
            gl::FRAMEBUFFER,
            gl::DEPTH_STENCIL_ATTACHMENT,
            gl::RENDERBUFFER,
            depth,
        );
        let status = gl.check_frame_buffer_status(gl::FRAMEBUFFER);
        self.color.set(color);
        self.depth.set(depth);
        if status != gl::FRAMEBUFFER_COMPLETE {
            return Err(format!("FBO {w}x{h}: status {status:#x}"));
        }
        gl.clear_color(1.0, 1.0, 1.0, 1.0);
        gl.clear(gl::COLOR_BUFFER_BIT);
        Ok(())
    }

    /// GL3's `func::BUFFERS`: NEOWEB's buffer `index` of `count` (a chunk handle this takes over), `width` pixels a
    /// row; the page goes into buffer rows `top..top + rows`, from its row `skip`. Index 0 drops the buffers held.
    pub fn import(
        &self,
        index: usize,
        count: usize,
        chunk: i32,
        width: usize,
        (skip, top, rows): (usize, usize, usize),
    ) -> Result<(), String> {
        if index == 0 {
            self.end();
        }
        let mut page = self.page.borrow_mut();
        let p = page.get_or_insert_with(|| Page {
            bufs: vec![None; count],
            width,
            skip,
            top,
            rows,
        });
        if index >= p.bufs.len() || (p.width, p.skip, p.top, p.rows) != (width, skip, top, rows) {
            // SAFETY: the handle is ours to close: as a neodrm fd, closed at once
            unsafe {
                let fd = neodrm_prime_fd_from_chunk(chunk);
                if fd >= 0 {
                    neosymbian_close(fd);
                }
            }
            return Err("buffers out of order".into());
        }
        let bytes = ((top + rows) * width * 4) as isize;
        // SAFETY: neodrm takes the handle over; the fd is Mesa's once imported (it closes it)
        let fd = unsafe { neodrm_prime_fd_from_chunk(chunk) };
        if fd < 0 {
            return Err(format!("prime fd: {fd}"));
        }
        let gl = &self.gl;
        let _ = gl.get_error();
        let mut mem = 0;
        let buf = gl.gen_buffers(1)[0];
        // SAFETY: the extension calls with a live memory object and buffer name
        unsafe {
            (self.ext.create_memory_objects)(1, &mut mem);
            (self.ext.import_memory_fd)(mem, bytes as u64, HANDLE_TYPE_OPAQUE_FD, fd);
            gl.bind_buffer(SHADER_STORAGE_BUFFER, buf);
            (self.ext.buffer_storage_mem)(SHADER_STORAGE_BUFFER, bytes, mem, 0);
            gl.bind_buffer(SHADER_STORAGE_BUFFER, 0);
        }
        let e = gl.get_error();
        if e != gl::NO_ERROR {
            gl.delete_buffers(&[buf]);
            // SAFETY: the memory object made above
            unsafe { (self.ext.delete_memory_objects)(1, &mem) };
            return Err(format!("import buffer {index}: GL error {e:#x}"));
        }
        p.bufs[index] = Some((buf, mem));
        Ok(())
    }

    /// The GPU page path ends: NEOWEB's buffers are let go.
    pub fn end(&self) {
        if let Some(p) = self.page.borrow_mut().take() {
            for (buf, mem) in p.bufs.into_iter().flatten() {
                self.gl.delete_buffers(&[buf]);
                // SAFETY: a memory object this made
                unsafe { (self.ext.delete_memory_objects)(1, &mem) };
            }
        }
    }

    /// Whether NEOWEB's buffers are in (all of them).
    pub fn has_page(&self) -> bool {
        self.page
            .borrow()
            .as_ref()
            .is_some_and(|p| p.bufs.iter().all(Option::is_some))
    }

    /// GL3's `func::FILL`: the newest frame into buffer `index`'s page rows. GL7: the copy is dispatched and flushed
    /// here; `m` completes on the fill thread once the copy is in memory.
    pub fn fill(&self, index: usize, m: Message) -> Result<(), (String, Message)> {
        let t = Instant::now();
        let page = self.page.borrow();
        let Some(p) = page.as_ref() else {
            return Err(("no buffers".into(), m));
        };
        let Some((buf, _)) = p.bufs.get(index).copied().flatten() else {
            return Err(("no such buffer".into(), m));
        };
        let (tex, sw, sh) = self.newest_frame();
        let w = (sw as usize).min(p.width);
        let rows = p.rows.min((sh as usize).saturating_sub(p.skip));
        let gl = &self.gl;
        let stride = p.width * 4;
        gl.use_program(self.copy);
        gl.active_texture(gl::TEXTURE0);
        gl.bind_texture(gl::TEXTURE_2D, tex);
        gl.uniform_1i(self.copy_src, 0);
        // GL5: rows top-down: buffer row 0 is the frame's row `skip`
        gl.uniform_4i(
            self.copy_geo,
            w as i32,
            rows as i32,
            p.width as i32,
            p.skip as i32,
        );
        // SAFETY: GLES 3.1 calls on the buffer imported for `index`; the range lies inside its storage. The EGL fence
        // flushes the copy to the GPU (it is made in this thread's current context)
        let sync = unsafe {
            (self.ext.bind_buffer_range)(
                SHADER_STORAGE_BUFFER,
                0,
                buf,
                (p.top * stride) as isize,
                (rows.max(1) * stride) as isize,
            );
            if rows > 0 && w > 0 {
                (self.ext.dispatch_compute)(w.div_ceil(64) as u32, rows as u32, 1);
            }
            (self.ext.memory_barrier)(ALL_BARRIER_BITS);
            let none = [EGL_NONE];
            let sync = (self.ext.egl_create_sync)(self.dpy, EGL_SYNC_FENCE_KHR, none.as_ptr());
            (self.ext.bind_buffer_range)(SHADER_STORAGE_BUFFER, 0, 0, 0, 0);
            sync
        };
        gl.bind_texture(gl::TEXTURE_2D, 0);
        gl.use_program(0);
        let mut times = self.times.borrow_mut();
        times.fills += 1;
        times.copy_cpu += t.elapsed();
        if sync.is_null() {
            return Err(("copy fence: eglCreateSyncKHR failed".into(), m));
        }
        // GL18: the fence flushed here, on the context's thread (a 0 timeout returns at once): unflushed, the fill
        // thread's wait flushed it from there (freedreno's fence_flush with no context: its batch and the deferred
        // submits), and the batch's last reference could go there too, freeing a submit Main still used (Mesa's
        // hash_table_search on a freed table, at an address-bar tap while video played)
        // SAFETY: the fence made above, on this display, with this thread's context current
        unsafe {
            (self.ext.egl_client_wait_sync)(self.dpy, sync, EGL_SYNC_FLUSH_COMMANDS_BIT_KHR, 0)
        };
        let at = Instant::now();
        // the fill thread lives as long as this: a send fails only with it gone, and then m completes as it drops
        let _ = self.fills.send(Fill {
            sync: sync as usize,
            done: Box::new(move |ok| m.complete(if ok { 0 } else { KERR_TIMED_OUT })),
            at,
            plane: false,
        });
        Ok(())
    }

    /// GL5: the newest frame's texture and size: a plane's, or the FBO's.
    fn newest_frame(&self) -> (u32, u32, u32) {
        if let Some(i) = self.newest.get()
            && let Some(Some(p)) = self.planes.borrow().get(i)
        {
            let (w, h) = self.plane_size.get();
            return (p.tex, w as u32, h as u32);
        }
        let size = self.size.get();
        (self.color.get(), size.width, size.height)
    }

    /// GL5's `func::PLANE`: NEOWEB's display-plane buffer `index` of `count` (a chunk handle this takes over), `w` x
    /// `h` pixels, `stride` bytes a row, as a target WebRender draws into. Index 0 replaces the planes held.
    pub fn plane(
        &self,
        index: usize,
        count: usize,
        chunk: i32,
        (w, h, stride): (i32, i32, i32),
    ) -> Result<(), String> {
        let close = || {
            // SAFETY: the handle is ours to close: as a neodrm fd, closed at once
            unsafe {
                let fd = neodrm_prime_fd_from_chunk(chunk);
                if fd >= 0 {
                    neosymbian_close(fd);
                }
            }
        };
        let Some((create, _, target)) = self.ext.image else {
            close();
            return Err("no EGL image import".into());
        };
        if index == 0 {
            self.end_planes();
            *self.planes.borrow_mut() = (0..count).map(|_| None).collect();
            self.plane_size.set((w, h));
        }
        if index >= self.planes.borrow().len()
            || self.plane_size.get() != (w, h)
            || w <= 0
            || h <= 0
        {
            close();
            return Err("planes out of order".into());
        }
        let gl = &self.gl;
        if index == 0 {
            let depth = gl.gen_renderbuffers(1)[0];
            gl.bind_renderbuffer(gl::RENDERBUFFER, depth);
            gl.renderbuffer_storage(gl::RENDERBUFFER, gl::DEPTH24_STENCIL8, w, h);
            gl.bind_renderbuffer(gl::RENDERBUFFER, 0);
            self.plane_depth.set(depth);
        }
        // SAFETY: neodrm takes the handle over; the image holds the buffer once made, so the fd is closed after
        let fd = unsafe { neodrm_prime_fd_from_chunk(chunk) };
        if fd < 0 {
            return Err(format!("prime fd: {fd}"));
        }
        let attribs = [
            EGL_WIDTH,
            w,
            EGL_HEIGHT,
            h,
            EGL_LINUX_DRM_FOURCC_EXT,
            DRM_FORMAT_ARGB8888,
            EGL_DMA_BUF_PLANE0_FD_EXT,
            fd,
            EGL_DMA_BUF_PLANE0_OFFSET_EXT,
            0,
            EGL_DMA_BUF_PLANE0_PITCH_EXT,
            stride,
            EGL_NONE,
        ];
        // SAFETY: EGL_NO_CONTEXT and no client buffer, as dma-buf import wants; the list ends in EGL_NONE
        let image = unsafe {
            let image = create(
                self.dpy,
                std::ptr::null_mut(),
                EGL_LINUX_DMA_BUF_EXT,
                std::ptr::null_mut(),
                attribs.as_ptr(),
            );
            neosymbian_close(fd);
            image
        };
        if image.is_null() {
            // SAFETY: plain EGL
            return Err(format!("plane {index}: eglCreateImage {:#x}", unsafe {
                eglGetError()
            }));
        }
        let _ = gl.get_error();
        let tex = gl.gen_textures(1)[0];
        gl.bind_texture(gl::TEXTURE_2D, tex);
        // SAFETY: an image of this display, a texture of this context
        unsafe { target(gl::TEXTURE_2D, image) };
        gl.tex_parameter_i(gl::TEXTURE_2D, gl::TEXTURE_MIN_FILTER, gl::NEAREST as i32);
        gl.tex_parameter_i(gl::TEXTURE_2D, gl::TEXTURE_MAG_FILTER, gl::NEAREST as i32);
        gl.bind_texture(gl::TEXTURE_2D, 0);
        let fbo = gl.gen_framebuffers(1)[0];
        gl.bind_framebuffer(gl::FRAMEBUFFER, fbo);
        gl.framebuffer_texture_2d(
            gl::FRAMEBUFFER,
            gl::COLOR_ATTACHMENT0,
            gl::TEXTURE_2D,
            tex,
            0,
        );
        gl.framebuffer_renderbuffer(
            gl::FRAMEBUFFER,
            gl::DEPTH_STENCIL_ATTACHMENT,
            gl::RENDERBUFFER,
            self.plane_depth.get(),
        );
        let status = gl.check_frame_buffer_status(gl::FRAMEBUFFER);
        gl.bind_framebuffer(gl::FRAMEBUFFER, self.fbo);
        let plane = Plane { image, tex, fbo };
        let e = gl.get_error();
        if status != gl::FRAMEBUFFER_COMPLETE || e != gl::NO_ERROR {
            self.drop_plane(plane);
            return Err(format!(
                "plane {index} {w}x{h}: status {status:#x}, GL error {e:#x}"
            ));
        }
        self.planes.borrow_mut()[index] = Some(plane);
        Ok(())
    }

    fn drop_plane(&self, p: Plane) {
        self.gl.delete_framebuffers(&[p.fbo]);
        self.gl.delete_textures(&[p.tex]);
        if let Some((_, destroy, _)) = self.ext.image {
            // SAFETY: an image this made on this display
            unsafe { destroy(self.dpy, p.image) };
        }
    }

    /// GL5: the page plane ends (NEOWEB's buffers let go); the next paint draws into the FBO again.
    pub fn end_planes(&self) {
        // the newest frame into the FBO first: a FILL or a read-back before the next paint takes it from there
        if let Some(i) = self.newest.get()
            && let Some(Some(p)) = self.planes.borrow().get(i)
        {
            let (w, h) = self.plane_size.get();
            let size = self.size2d().to_i32();
            let (w, h) = (w.min(size.width), h.min(size.height));
            let gl = &self.gl;
            gl.bind_framebuffer(gl::READ_FRAMEBUFFER, p.fbo);
            gl.bind_framebuffer(gl::DRAW_FRAMEBUFFER, self.fbo);
            gl.blit_framebuffer(0, 0, w, h, 0, 0, w, h, gl::COLOR_BUFFER_BIT, gl::NEAREST);
            gl.bind_framebuffer(gl::FRAMEBUFFER, self.fbo);
        }
        let planes = std::mem::take(&mut *self.planes.borrow_mut());
        for p in planes.into_iter().flatten() {
            self.drop_plane(p);
        }
        if self.plane_depth.get() != 0 {
            self.gl.delete_renderbuffers(&[self.plane_depth.replace(0)]);
        }
        self.target.set(None);
        self.newest.set(None);
    }

    /// GL5: how many planes are in (all of them), 0 without the page plane.
    pub fn planes(&self) -> usize {
        let p = self.planes.borrow();
        if p.iter().all(Option::is_some) {
            p.len()
        } else {
            0
        }
    }

    /// GL5: the next paint draws into plane `i` (`None`: the FBO).
    pub fn draw_into(&self, i: Option<usize>) {
        self.target
            .set(i.filter(|&i| matches!(self.planes.borrow().get(i), Some(Some(_)))));
    }

    /// GL5: the frame just painted into a plane goes to the fill thread's wait; `done` runs once the GPU drew it.
    pub fn plane_done(&self, done: Box<dyn FnOnce(bool) + Send>) {
        let none = [EGL_NONE];
        // SAFETY: a fence on this display, made and flushed on this thread with its context current (GL18's rule)
        let sync = unsafe {
            let sync = (self.ext.egl_create_sync)(self.dpy, EGL_SYNC_FENCE_KHR, none.as_ptr());
            if !sync.is_null() {
                (self.ext.egl_client_wait_sync)(self.dpy, sync, EGL_SYNC_FLUSH_COMMANDS_BIT_KHR, 0);
            }
            sync
        };
        if sync.is_null() {
            done(false);
            return;
        }
        let _ = self.fills.send(Fill {
            sync: sync as usize,
            done,
            at: Instant::now(),
            plane: true,
        });
    }

    /// The timing line, every 2 s while frames come.
    pub fn report(&self) {
        let mut t = self.times.borrow_mut();
        let Some(since) = t.since else { return };
        let span = since.elapsed();
        if span < Duration::from_secs(2) {
            return;
        }
        let avg = |d: Duration, n: u32| d.as_micros() as f64 / 1000.0 / n.max(1) as f64;
        let gpu = if t.gpu_n > 0 {
            format!("{:.1}", t.gpu_ns as f64 / 1e6 / t.gpu_n as f64)
        } else {
            "-".into()
        };
        let waits = std::mem::take(&mut *self.copy_waits.lock().unwrap());
        let pwaits = std::mem::take(&mut *self.plane_waits.lock().unwrap());
        let probe = self.probe().map_or("-".into(), |d| {
            format!("{:.2}", d.as_micros() as f64 / 1000.0)
        });
        println!(
            "neowebe: gl {} paints/{} ms ({:.1} fps): gpu avg {gpu} ms, flush avg {:.1} ms; fill {} cpu avg {:.1} ms, \
             copy {} in memory after avg {:.1} ms; plane {} drawn after avg {:.1} ms; probe {probe} ms; read {} avg {:.1} ms; \
             handles {}",
            t.paints,
            span.as_millis(),
            t.paints as f64 / span.as_secs_f64(),
            avg(t.flush, t.flushes),
            t.fills,
            avg(t.copy_cpu, t.fills),
            waits.0,
            avg(waits.1, waits.0),
            pwaits.0,
            avg(pwaits.1, pwaits.0),
            t.reads,
            avg(t.read, t.reads),
            handles(),
        );
        // GL7: where the painter's thread meets the kernel (calls/total us per NeoGpu control since the last line)
        let mut drm = [0u8; 200];
        // SAFETY: neodrm writes at most `len` bytes, NUL included, and returns the text's length
        let n = unsafe { neodrm_stats(drm.as_mut_ptr().cast(), drm.len() as i32) };
        println!(
            "neowebe: drm{}",
            String::from_utf8_lossy(&drm[..n.clamp(0, drm.len() as i32 - 1) as usize])
        );
        let (open, pending, free) = (t.open.take(), t.pending.take(), std::mem::take(&mut t.free));
        *t = Times {
            open,
            pending,
            free,
            ..Times::default()
        };
    }

    /// A bare fence's round trip: an empty dispatch, flushed and waited for (`None`: the fence failed).
    fn probe(&self) -> Option<Duration> {
        let t = Instant::now();
        self.gl.use_program(self.probe);
        // SAFETY: GLES 3.1 calls; the fence is deleted here
        let r = unsafe {
            (self.ext.dispatch_compute)(1, 1, 1);
            let sync = (self.ext.fence_sync)(SYNC_GPU_COMMANDS_COMPLETE, 0);
            let r = (self.ext.client_wait_sync)(sync, SYNC_FLUSH_COMMANDS_BIT, 1_000_000_000);
            (self.ext.delete_sync)(sync);
            r
        };
        self.gl.use_program(0);
        (r == ALREADY_SIGNALED || r == CONDITION_SATISFIED).then(|| t.elapsed())
    }

    /// The last paint's GPU time, if its query has a result; the query goes back to the free list.
    fn collect(&self, t: &mut Times) {
        let (Some(timer), Some(q)) = (&self.ext.timer, t.pending) else {
            return;
        };
        let mut ready = 0;
        // SAFETY: a query this made, ended
        unsafe { (timer.get_uiv)(q, QUERY_RESULT_AVAILABLE, &mut ready) };
        if ready != 0 {
            let mut ns = 0u64;
            // SAFETY: as above
            unsafe { (timer.get_ui64v)(q, QUERY_RESULT, &mut ns) };
            t.gpu_ns += ns;
            t.gpu_n += 1;
            t.pending = None;
            t.free.push(q);
        }
    }
}

/// A compute program (the copy, the probe), or why it didn't build.
fn compile_copy(gl: &dyn Gl, source: &str) -> Result<u32, String> {
    let shader = gl.create_shader(COMPUTE_SHADER);
    gl.shader_source(shader, &[source.as_bytes()]);
    gl.compile_shader(shader);
    let mut ok = [0];
    // SAFETY: one integer into a one-element slice
    unsafe { gl.get_shader_iv(shader, gl::COMPILE_STATUS, &mut ok) };
    if ok[0] == 0 {
        let log = gl.get_shader_info_log(shader);
        gl.delete_shader(shader);
        return Err(format!("copy shader: {log}"));
    }
    let program = gl.create_program();
    gl.attach_shader(program, shader);
    gl.link_program(program);
    gl.delete_shader(shader);
    // SAFETY: as above
    unsafe { gl.get_program_iv(program, gl::LINK_STATUS, &mut ok) };
    if ok[0] == 0 {
        let log = gl.get_program_info_log(program);
        gl.delete_program(program);
        return Err(format!("copy program: {log}"));
    }
    Ok(program)
}

impl PageContext for GlesRenderingContext {
    /// SURFACE's rows (WB9b) are SwCompositor's: the engine refuses that path (`composites` is false).
    fn set_target(&self, _: Option<Target>) {}

    fn dirty(&self) -> Option<DeviceIntRect> {
        // WebRender's GL path draws whole frames (buffer age 0)
        self.rendered
            .take()
            .then(|| DeviceIntRect::from_size(self.size2d().to_i32()))
    }

    fn copy_frame(
        &self,
        dst: *mut u8,
        dst_stride: usize,
        max_w: u32,
        max_h: u32,
    ) -> Option<(u32, u32)> {
        let t = Instant::now();
        // GL5: the newest frame (a plane's or the FBO's), rows top-down
        let (fbo, (sw, sh)) = match self.newest.get().and_then(|i| {
            self.planes
                .borrow()
                .get(i)
                .and_then(|p| p.as_ref().map(|p| p.fbo))
        }) {
            Some(fbo) => {
                let (w, h) = self.plane_size.get();
                (fbo, (w as u32, h as u32))
            }
            None => (self.fbo, (self.size.get().width, self.size.get().height)),
        };
        let (w, h) = (sw.min(max_w), sh.min(max_h));
        if w == 0 || h == 0 {
            return None;
        }
        let gl = &self.gl;
        gl.bind_framebuffer(gl::READ_FRAMEBUFFER, fbo);
        let pixels = gl.read_pixels(0, 0, w as i32, h as i32, gl::RGBA, gl::UNSIGNED_BYTE);
        gl.bind_framebuffer(gl::READ_FRAMEBUFFER, self.fbo);
        if pixels.len() < (w * h * 4) as usize {
            return None;
        }
        let row = w as usize * 4;
        for y in 0..h as usize {
            let src = &pixels[y * row..][..row];
            // SAFETY: dst holds max_h rows of dst_stride >= 4 * max_w bytes (the frame chunk's buffer)
            unsafe { std::ptr::copy_nonoverlapping(src.as_ptr(), dst.add(y * dst_stride), row) };
        }
        let mut times = self.times.borrow_mut();
        times.reads += 1;
        times.read += t.elapsed();
        Some((w, h))
    }

    fn painted(&self) {
        let mut t = self.times.borrow_mut();
        if let (Some(timer), Some(q)) = (&self.ext.timer, t.open.take()) {
            // SAFETY: the query begun in prepare_for_rendering
            unsafe { (timer.end_query)(TIME_ELAPSED) };
            t.pending = Some(q);
        }
        // the frame to the GPU now, not when NEOWEB asks for its FILL: surfaceless EGL has no SwapBuffers to flush it
        let t0 = Instant::now();
        self.gl.flush();
        t.flushes += 1;
        t.flush += t0.elapsed();
    }

    fn gpu(&self) -> Option<&GlesRenderingContext> {
        Some(self)
    }
}

impl RenderingContext for GlesRenderingContext {
    fn prepare_for_rendering(&self) {
        // GL4: the players' newer pictures into their textures, before WebRender's frame samples them
        if let Some(v) = self.video.borrow_mut().as_mut() {
            v.convert(&*self.gl, self.ext.timer.as_ref());
        }
        // GL5: into the plane chosen for this paint, else the FBO; that is where the newest frame is then
        let fbo = self.target.get().and_then(|i| {
            self.planes
                .borrow()
                .get(i)
                .and_then(|p| p.as_ref().map(|p| p.fbo))
        });
        self.gl
            .bind_framebuffer(gl::FRAMEBUFFER, fbo.unwrap_or(self.fbo));
        self.newest.set(fbo.and(self.target.get()));
        self.rendered.set(true);
        let mut t = self.times.borrow_mut();
        t.since.get_or_insert_with(Instant::now);
        t.paints += 1;
        // the GPU time of this paint, if the last one's query is back
        self.collect(&mut t);
        if let Some(timer) = &self.ext.timer
            && t.open.is_none()
            && t.pending.is_none()
        {
            let q = t.free.pop().unwrap_or_else(|| {
                let mut q = 0;
                // SAFETY: one name into q
                unsafe { (timer.gen_queries)(1, &mut q) };
                q
            });
            // SAFETY: a query name of ours, no other TIME_ELAPSED query active
            unsafe { (timer.begin_query)(TIME_ELAPSED, q) };
            t.open = Some(q);
        }
    }

    fn read_to_image(&self, rect: DeviceIntRect) -> Option<RgbaImage> {
        let size = self.size.get();
        let (w, h) = (size.width as usize, size.height as usize);
        let mut all = vec![0u8; w * h * 4];
        self.copy_frame(all.as_mut_ptr(), w * 4, size.width, size.height)?;
        let r = rect.intersection(&DeviceIntRect::from_size(DeviceIntSize::new(
            w as i32, h as i32,
        )))?;
        let (x, rw) = (r.min.x as usize, r.width() as usize);
        let out = (r.min.y as usize..r.max.y as usize)
            .flat_map(|y| &all[(y * w + x) * 4..(y * w + x + rw) * 4])
            .copied()
            .collect();
        RgbaImage::from_raw(rw as u32, r.height() as u32, out)
    }

    fn size(&self) -> PhysicalSize<u32> {
        self.size.get()
    }

    fn resize(&self, size: PhysicalSize<u32>) {
        if size != self.size.get() {
            self.size.set(size);
            if let Err(e) = self.storage(size) {
                println!("neowebe: gles resize: {e}");
            }
        }
    }

    fn present(&self) {}

    /// GL5: the planes are scanned out top-down; the FBO and the copies follow
    fn surface_origin_is_top_left(&self) -> bool {
        true
    }

    fn make_current(&self) -> Result<(), surfman::Error> {
        // SAFETY: the display and context this owns
        let ok = unsafe {
            eglMakeCurrent(
                self.dpy,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                self.egl,
            )
        };
        if ok == 0 {
            return Err(surfman::Error::Failed);
        }
        Ok(())
    }

    fn gleam_gl_api(&self) -> Rc<dyn Gl> {
        self.gl.clone()
    }

    fn glow_gl_api(&self) -> Arc<glow::Context> {
        self.glow.clone()
    }
}

impl Drop for GlesRenderingContext {
    fn drop(&mut self) {
        self.end();
        self.end_planes();
        // SAFETY: the display and context this made
        unsafe {
            eglMakeCurrent(
                self.dpy,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            );
            eglDestroyContext(self.dpy, self.egl);
            eglTerminate(self.dpy);
        }
    }
}
