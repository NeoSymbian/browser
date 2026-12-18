// SPDX-License-Identifier: Apache-2.0
//! NEOWEBE.EXE (docs browser/wb4-servo.md): Servo on NeoSymbian, rendered with SWGL, or with OpenGL ES on the GPU when
//! built with Mesa (GL3, `gles.rs`).
//!
//! `neowebe --shot URL OUT.png [--size WxH] [--dpr D] [--timeout SECS]` loads one page headless, waits until it is
//! loaded and painted, writes the frame as a PNG and prints the time, frames and memory (WB4b).
//! `neowebe --serve [--log LEVEL]` is the engine process behind NEOWEB (WB4c, `serve.rs`).

unsafe extern "C" {
    /// cxxrt: User::Heap().Check(), panics on a corrupt heap
    pub(crate) fn cxxrt_heap_check();
    /// cxxrt: the heap's committed bytes and maximum (cheap)
    pub(crate) fn cxxrt_heap_size(committed: *mut i32, max: *mut i32);
    /// cxxrt: the bytes allocated on the heap (walks it under its lock)
    pub(crate) fn cxxrt_heap_used() -> i32;
}

mod downloads;
#[cfg(gles)]
mod gles;
mod logins;
#[cfg(gles)]
mod neodiag;
mod random;
mod resources;
mod serve;
mod siteinfo;
mod swgl;
mod tabs;
#[cfg(gles)]
mod video;

use std::cell::Cell;
use std::rc::Rc;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use cxxrt as _;
use dpi::PhysicalSize;
use euclid::Scale;
use servo::{
    ConsoleLogLevel, EventLoopWaker, LoadStatus, PrefValue, Preferences, ServoBuilder, WebView,
    WebViewBuilder, WebViewDelegate,
};

#[cfg(not(gles))]
e32::main!(main);
// GL3: with Mesa, the engine runs under a TRAP (src/trap.cpp): Mesa's P.I.P.S. calls push onto the cleanup stack
#[cfg(gles)]
e32::main!(trapped_main);

#[cfg(gles)]
unsafe extern "C" {
    fn neowebe_trapped(main: extern "C" fn() -> i32, leave: *mut i32) -> i32;
}

#[cfg(gles)]
fn trapped_main() -> i32 {
    extern "C" fn run() -> i32 {
        main()
    }
    let mut leave = 0;
    // SAFETY: the shim calls `run` once, on this thread, and writes `leave`
    let r = unsafe { neowebe_trapped(run, &mut leave) };
    if leave != 0 {
        println!("neowebe: left with {leave}");
        return leave;
    }
    r
}

/// Interpreter-only JavaScript (WB3); a `jit` build turns the Baseline tiers on unless JIT_OFF is there (WB9b).
const INTERPRETER_PREFS: &[(&str, bool)] = &[
    ("js_disable_jit", true),
    ("js_baseline_interpreter_enabled", false),
    ("js_baseline_jit_enabled", false),
    ("js_ion_enabled", false),
    ("js_native_regex_enabled", false),
    ("js_wasm_enabled", false),
    ("js_asmjs_enabled", false),
    // rustls' webpki verifier: there is no platform verifier; its roots are ROOTS (or webpki's built-in ones)
    ("network_use_webpki_roots", true),
    // contenteditable: typing, Backspace and Enter in an editing host go through execCommand (browser WB5a)
    ("dom_exec_command_enabled", true),
    // IndexedDB (W6 B1): off in Servo by default; its SQLite files open with unix-dotfile on Symbian
    ("dom_indexeddb_enabled", true),
    // where a frame's time goes (fork/servo painter.rs), every 2 s on the debug log while painting (WB5b)
    ("paint_timing_log", true),
    // the DOM features real sites need (WB8b, docs apps/browser/wb8-sites.md), off in Servo 0.8 by default. Left off:
    // dom_web_animations_enabled (Element.animate returns an Animation without play/finished/onfinish, so sites that
    // find animate() break where CSS transitions work) and layout_css_container_queries_enabled (Servo's
    // query_container_size is todo!(): the first @container would abort the engine)
    ("dom_intersection_observer_enabled", true),
    ("dom_fontface_enabled", true),
    ("viewport_meta_enabled", true),
    ("dom_visual_viewport_enabled", true),
    // parsed only: Servo lays a multicol element out as one column
    ("layout_css_columns_enabled", true),
    // Media Source Extensions (WB7b, the fork's MediaSource/SourceBuffer over std/media-neo's parsers): YouTube needs it
    ("dom_media_source_enabled", true),
    // CSS masks (WB8c): icons drawn as `background: currentColor` + `mask-image` were solid squares
    ("layout_css_masking_enabled", true),
];

/// WB9b: with the feature `jit`, the Baseline Interpreter, the Baseline JIT and native regexps are on unless this file
/// is in the engine's private folder (asm.js stays off; Ion and wasm: ION_ON, WASM_ON). The engine writes or deletes it
/// when Settings' JIT switch arrives ([`neoweb_proto::Command::Prefs`]; NEOWEB can't write here) and reads it at its
/// next start.
pub(crate) const JIT_OFF: &str = "C:/Private/e0007008/jit.off";
#[cfg(feature = "jit")]
const BASELINE_PREFS: &[(&str, bool)] = &[
    ("js_disable_jit", false),
    ("js_baseline_interpreter_enabled", true),
    ("js_baseline_jit_enabled", true),
    ("js_native_regex_enabled", true),
];

/// WB10f: Servo sizes its thread pools from `available_parallelism`, which this target lacks (std's unix fallback:
/// "unsupported"), so each took `thread_pool_fallback_workers` (3) on our 8 cores. 6 gives tokio 6 workers (the
/// connections' TLS and decompression) and the global pool (image decoding) and WebRender their maximum of 4.
/// `session_history_max_length` 2 (default 20): a tab keeps the documents of two pages back alive, not twenty, so a
/// long session doesn't slow down (Pixel soak: YouTube after four sites 17 s with 20, 8 s with 2); older pages reload.
const THREAD_PREFS: &[(&str, i64)] = &[
    ("thread_pool_fallback_workers", 6),
    ("session_history_max_length", 2),
];

/// WB10f: `name=value` lines that override any of Servo's prefs at the engine's start (timing runs without a new
/// build). In the engine's private folder: only the engine and AllFiles tools (fshell) can write it.
const PREFS_FILE: &str = "C:/Private/e0007008/prefs.txt";

fn file_prefs(prefs: &mut Preferences) {
    let Ok(text) = std::fs::read_to_string(PREFS_FILE) else {
        return;
    };
    for line in text
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
    {
        let Some((name, value)) = line.split_once('=') else {
            continue;
        };
        let value = PrefValue::from_booleanish_str(value.trim());
        // set_value panics on an unknown name or a value of the wrong type
        let set = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            prefs.set_value(name.trim(), value)
        }));
        println!(
            "neowebe: pref {line}: {}",
            if set.is_ok() { "set" } else { "refused" }
        );
    }
}

/// WB10i/WB10j: Ion and WebAssembly are off unless these files are in the engine's private folder (for A/B runs on
/// the phone; no setting yet). Both need the JIT: they apply only when the Baseline tiers are on.
#[cfg(feature = "jit")]
const ION_ON: &str = "C:/Private/e0007008/ion.on";
#[cfg(feature = "jit")]
const WASM_ON: &str = "C:/Private/e0007008/wasm.on";

/// The user agent: Firefox for Android's form (its Android version is frozen at 10), so sites send their modern mobile
/// pages, with Servo named. Servo's own default on target_os = "symbian" is its X11 desktop one. Desktop site swaps it
/// for serve.rs's DESKTOP_AGENT.
const MOBILE_AGENT: &str =
    "Mozilla/5.0 (Android 10; Mobile; rv:153.0) Gecko/153.0 Firefox/153.0 Servo/0.8.0";

/// WB10d: hosts that get another user agent (the servo fork's pref `user_agent_overrides`, its requests and
/// `navigator.userAgent`). Google's sign-in refuses browsers it doesn't know, so it sees a common mobile Chrome (Chrome's
/// reduced form: Android 10, model "K"); if it still refuses, that is noted, not worked around (owner, WB10).
/// shortcut: a fixed Chrome version, refresh it when Google calls it too old.
const AGENT_OVERRIDES: &str = "accounts.google.com\tMozilla/5.0 (Linux; Android 10; K) AppleWebKit/537.36 \
(KHTML, like Gecko) Chrome/156.0.0.0 Mobile Safari/537.36";

/// The engine's private folder (its SID, 0xE0007008): profile, storage, caches.
const CONFIG_DIR: &str = "C:/Private/e0007008/profile";

/// The root certificates (WB8e): a PEM bundle, Mozilla's in the ROM (`data.txt`), the copy on C: first (where roots a
/// user adds go). The fork takes a file as the whole root store; with neither, webpki's built-in roots. Files' certificate
/// viewer opens the same file.
const ROOTS: [&str; 2] = [
    "C:/resource/neoweb/certs/roots.pem",
    "Z:/resource/neoweb/certs/roots.pem",
];

/// Servo's log (the `log` crate) on the debug log: warnings and errors, or everything to `level` when NEOWEBE is
/// started with `--log debug|info|trace`.
pub(crate) struct DebugLog;

impl log::Log for DebugLog {
    fn enabled(&self, m: &log::Metadata) -> bool {
        m.level() <= log::max_level()
    }

    fn log(&self, r: &log::Record) {
        if self.enabled(r.metadata()) {
            let line = format!("neowebe-log {} {}: {}", r.level(), r.target(), r.args());
            // the debug port takes under 256 bytes a line
            println!("{}", &line[..line.floor_char_boundary(240)]);
        }
    }

    fn flush(&self) {}
}

/// Wakes the embedder loop when Servo has work for it.
#[derive(Clone, Default)]
pub(crate) struct Waker(Arc<(Mutex<bool>, Condvar)>);

impl EventLoopWaker for Waker {
    fn clone_box(&self) -> Box<dyn EventLoopWaker> {
        Box::new(self.clone())
    }

    fn wake(&self) {
        let (woken, cv) = &*self.0;
        *woken.lock().unwrap() = true;
        cv.notify_one();
    }
}

impl Waker {
    pub(crate) fn wait(&self, timeout: Duration) {
        let (woken, cv) = &*self.0;
        let guard = woken.lock().unwrap();
        let (mut guard, _) = cv.wait_timeout_while(guard, timeout, |w| !*w).unwrap();
        *guard = false;
    }
}

/// Servo's notifications to the embedder.
#[derive(Default)]
struct State {
    complete: Cell<bool>,
    frame_ready: Cell<bool>,
    crashed: Cell<bool>,
}

impl WebViewDelegate for State {
    fn notify_load_status_changed(&self, _: WebView, status: LoadStatus) {
        println!("neowebe: load {status:?}");
        if matches!(status, LoadStatus::Complete) {
            self.complete.set(true);
        }
    }

    fn notify_new_frame_ready(&self, _: WebView) {
        self.frame_ready.set(true);
    }

    fn show_console_message(&self, _: WebView, level: ConsoleLogLevel, message: String) {
        println!("neowebe: console {level:?} {message}");
    }

    fn notify_crashed(&self, _: WebView, reason: String, _backtrace: Option<String>) {
        println!("neowebe: crashed: {reason}");
        self.crashed.set(true);
    }
}

struct Shot {
    url: url::Url,
    out: String,
    size: PhysicalSize<u32>,
    dpr: f32,
    timeout: Duration,
    /// Also print the PNG on the debug log as base64 lines (`neowebe-png NAME N DATA`), for emulators without file access.
    dump: bool,
    /// How long without a new frame counts as finished (WebRender builds frames on its own thread: slow emulators
    /// need more).
    settle: Duration,
    /// Servo's log on the debug log, up to this level.
    log: log::LevelFilter,
}

fn parse(args: &[String]) -> Result<Shot, String> {
    let mut it = args.iter();
    let (Some(flag), Some(url), Some(out)) = (it.next(), it.next(), it.next()) else {
        return Err(
            "usage: neowebe --shot URL OUT.png [--size WxH] [--dpr D] [--timeout SECS] [--dump 1] [--log LEVEL] [--settle SECS]".into(),
        );
    };
    if flag != "--shot" {
        return Err(format!("{flag}: only --shot so far"));
    }
    let mut shot = Shot {
        url: url::Url::parse(url).map_err(|e| format!("{url}: {e}"))?,
        out: out.clone(),
        size: PhysicalSize::new(1080, 2037),
        dpr: 2.75,
        timeout: Duration::from_secs(120),
        dump: false,
        settle: Duration::from_secs(3),
        log: log::LevelFilter::Warn,
    };
    while let Some(flag) = it.next() {
        let value = it.next().ok_or(format!("{flag}: no value"))?;
        match flag.as_str() {
            "--size" => {
                let (w, h) = value.split_once('x').ok_or("--size WxH")?;
                shot.size = PhysicalSize::new(
                    w.parse().map_err(|_| "--size WxH")?,
                    h.parse().map_err(|_| "--size WxH")?,
                );
            }
            "--dpr" => shot.dpr = value.parse().map_err(|_| "--dpr D")?,
            "--dump" => shot.dump = value == "1",
            "--settle" => {
                shot.settle = Duration::from_secs(value.parse().map_err(|_| "--settle SECS")?)
            }
            "--log" => {
                shot.log = value
                    .parse()
                    .map_err(|_| "--log off|error|warn|info|debug|trace")?
            }
            "--timeout" => {
                shot.timeout = Duration::from_secs(value.parse().map_err(|_| "--timeout SECS")?)
            }
            _ => return Err(format!("{flag}: unknown")),
        }
    }
    Ok(shot)
}

/// GL3: OpenGL ES on the GPU unless this file exists (or the GPU can't: QEMU `virt`); else SWGL.
#[cfg(gles)]
const SWGL_ONLY: &str = "C:/neowebe.swgl";
/// GL6: Mesa's threaded context (Gallium's driver thread) as before, for an A/B, if this file exists.
#[cfg(gles)]
const GALLIUM_THREAD: &str = "C:/neowebe.tc";

/// The rendering context: GL3's OpenGL ES one when Mesa is linked in and the GPU answers, else SWGL.
/// shortcut: WebRender compiles its shaders as pages need them (first use stalls a frame; Mesa's cache on C: keeps
/// them after); precache at start (`ShaderPrecacheFlags`) if the first pages stutter.
fn rendering_context(size: PhysicalSize<u32>) -> Rc<dyn swgl::PageContext> {
    #[cfg(gles)]
    if std::path::Path::new(SWGL_ONLY).exists() {
        println!("neowebe: renderer swgl (setting)");
    } else {
        // Mesa's messages on the debug log (neodrm's syslog), unless asked otherwise
        if std::env::var_os("MESA_LOG").is_none() {
            // SAFETY: the engine's start, before Servo's threads exist (the IPC thread reads no environment)
            unsafe { std::env::set_var("MESA_LOG", "syslog") };
        }
        // GL6: no Gallium driver thread (unless this file exists): GL runs on this thread only and waits for each
        // frame, so the threaded context bought no overlap, only two thread hand-offs per flush and fence wait, each
        // up to a 20 ms timeslice behind Servo's busy threads (the probe's 10-128 ms while scrolling, 2 ms idle)
        if std::env::var_os("GALLIUM_THREAD").is_none()
            && !std::path::Path::new(GALLIUM_THREAD).exists()
        {
            // SAFETY: as above
            unsafe { std::env::set_var("GALLIUM_THREAD", "false") };
        }
        let t = std::time::Instant::now();
        match gles::GlesRenderingContext::new(size) {
            Ok(c) => {
                println!(
                    "neowebe: renderer gles ({}) in {} ms, gallium thread {}, painter priority {}",
                    c.renderer(),
                    t.elapsed().as_millis(),
                    if std::env::var("GALLIUM_THREAD").as_deref() == Ok("false") {
                        "off"
                    } else {
                        "on"
                    },
                    gles::raise_priority()
                );
                // GL4: inline video on the GPU, its frames through the painter's handler for media images
                if let Some(why_not) = c.video() {
                    media_thread::set_embedder_media_handler(video::images);
                    media_neo::gpu::install(media_thread::embedder_media_id, why_not.is_empty());
                    if why_not.is_empty() {
                        println!("neowebe: video on the GPU (Venus's buffers imported)");
                    } else {
                        println!("neowebe: video on the GPU (pictures uploaded: {why_not})");
                    }
                }
                return Rc::new(c);
            }
            Err(e) => println!("neowebe: renderer gles failed: {e}; swgl"),
        }
    }
    println!("neowebe: renderer swgl");
    Rc::new(swgl::SwglRenderingContext::new(size))
}

/// Servo with our prefs, profile folder and a rendering context of `size`, woken through `waker`.
pub(crate) fn start_servo(
    size: PhysicalSize<u32>,
    waker: &Waker,
) -> (servo::Servo, Rc<dyn swgl::PageContext>) {
    // the TLS provider: only the first call installs it
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    let mut prefs = Preferences::default();
    for (name, value) in INTERPRETER_PREFS {
        prefs.set_value(name, PrefValue::Bool(*value));
    }
    #[cfg(feature = "jit")]
    if std::path::Path::new(JIT_OFF).exists() {
        println!("neowebe: jit off (setting)");
    } else {
        for (name, value) in BASELINE_PREFS {
            prefs.set_value(name, PrefValue::Bool(*value));
        }
        let ion = std::path::Path::new(ION_ON).exists();
        let wasm = std::path::Path::new(WASM_ON).exists();
        prefs.set_value("js_ion_enabled", PrefValue::Bool(ion));
        prefs.set_value("js_wasm_enabled", PrefValue::Bool(wasm));
        println!(
            "neowebe: jit on (baseline{}{})",
            if ion { "+ion" } else { "" },
            if wasm { "+wasm" } else { "" }
        );
    }
    for (name, value) in THREAD_PREFS {
        prefs.set_value(name, PrefValue::Int(*value));
    }
    file_prefs(&mut prefs);
    prefs.user_agent = MOBILE_AGENT.into();
    prefs.user_agent_overrides = AGENT_OVERRIDES.into();
    let ctx = rendering_context(size);
    let _ = ctx.make_current();
    // Servo's storage (and its caches) in the engine's private folder on C:, never a temporary folder
    let config_dir = std::path::PathBuf::from(CONFIG_DIR);
    let _ = std::fs::create_dir_all(&config_dir);
    // Servo's SQLite stores (client storage, web storage, IndexedDB) open it without the drive, "/Private/..." (the
    // fork's storage::shared::sqlite_path), which P.I.P.S. resolves on the current drive: the launch drive (Z: for
    // a ROM NEOWEBE) until this makes it C:
    let _ = std::env::set_current_dir(&config_dir);
    let mut opts = servo::Opts {
        config_dir: Some(config_dir),
        certificate_path: ROOTS
            .iter()
            .find(|p| std::path::Path::new(p).exists())
            .map(|p| (*p).to_owned()),
        // a page thread's panic crashes that page (the UI's "Page crashed"), not the whole engine
        hard_fail: false,
        ..Default::default()
    };
    // WB10f: the script thread's events through the time profile hooks, for the `neowebe: phases` line's `thread`
    // (two clock reads an event; there is no time profiler to send them to)
    opts.debug
        .toggle_option(servo::DiagnosticsLoggingOption::ProfileScriptEvents, true);
    // the media backend, before Servo is built (the fork's media-embedder feature installs none)
    media_neo::install();
    let servo = ServoBuilder::default()
        .opts(opts)
        .preferences(prefs)
        .event_loop_waker(Box::new(waker.clone()))
        .build();
    // Servo's hook reports panics to the constellation without printing them: put them in the debug log first
    let servo_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let thread = std::thread::current();
        println!("neowebe: panic in {}: {info}", thread.name().unwrap_or("?"));
        servo_hook(info);
    }));
    // which thread calls exit() (P.I.P.S. runs atexit handlers there; the engine then dies "Killed <status>")
    extern "C" fn at_exit() {
        println!(
            "neowebe: exit() on thread {}",
            std::thread::current().name().unwrap_or("?")
        );
    }
    unsafe extern "C" {
        fn atexit(f: extern "C" fn()) -> i32;
    }
    // SAFETY: registers a plain function with the C library
    unsafe { atexit(at_exit) };
    (servo, ctx)
}

fn shot(s: Shot) -> Result<String, String> {
    let waker = Waker::default();
    let started = Instant::now();
    let (servo, ctx) = start_servo(s.size, &waker);
    let state = Rc::new(State::default());
    let webview = WebViewBuilder::new(&servo, ctx.clone())
        .url(s.url.clone())
        .hidpi_scale_factor(Scale::new(s.dpr))
        .delegate(state.clone())
        .build();
    let mut frames = 0u32;
    // after the load completes, keep painting until no new frame came for a while: images, fonts and script
    // changes arrive in later frames (slowly, in an emulator)
    let mut last_frame = Instant::now();
    let mut complete_at = None;
    let mut repaints = 0;
    let image = loop {
        servo.spin_event_loop();
        if state.frame_ready.replace(false) {
            webview.paint();
            ctx.painted();
            ctx.present();
            frames += 1;
            last_frame = Instant::now();
        }
        if state.crashed.get() {
            return Err("Servo crashed".into());
        }
        if state.complete.get() && complete_at.is_none() {
            complete_at = Some(Instant::now());
        }
        // a page that never stops changing (an animation: Wikipedia's ran at 37 fps for 2 minutes) is taken a
        // while after its load
        let busy = complete_at.is_some_and(|t| t.elapsed() > s.settle * 4);
        if complete_at.is_some() && frames > 0 && (last_frame.elapsed() > s.settle || busy) {
            let image = ctx
                .read_to_image(servo::DeviceIntRect::from_size(ctx.size2d().to_i32()))
                .ok_or("no pixels")?;
            // one colour all over: the frame painted had no content yet (seen on the GPU, Wikipedia after 1 frame);
            // paint the newest display list again a few times before taking a blank page as it is
            let blank = image.pixels().all(|p| p == image.get_pixel(0, 0));
            if !blank || repaints == 3 {
                if blank {
                    println!("neowebe: shot still blank after {repaints} repaints");
                }
                break image;
            }
            repaints += 1;
            webview.paint();
            ctx.painted();
            ctx.present();
            frames += 1;
            last_frame = Instant::now();
            complete_at = Some(Instant::now());
        }
        if started.elapsed() > s.timeout {
            return Err(format!("timeout after {:?}, {frames} frames", s.timeout));
        }
        waker.wait(Duration::from_millis(20));
    };
    let ms = started.elapsed().as_millis();
    image.save(&s.out).map_err(|e| format!("{}: {e}", s.out))?;
    if s.dump {
        let png = std::fs::read(&s.out).map_err(|e| format!("{}: {e}", s.out))?;
        // the file's name tells several dumps in one log apart
        let tag = s.out.rsplit(['/', '\\']).next().unwrap_or("shot");
        // 150 characters a line: the debug port takes under 256 bytes a line
        for (n, chunk) in base64(&png).as_bytes().chunks(150).enumerate() {
            println!(
                "neowebe-png {tag} {n} {}",
                std::str::from_utf8(chunk).unwrap()
            );
        }
    }
    Ok(format!("{ms} ms, {frames} frames"))
}

/// Standard base64 with padding.
fn base64(data: &[u8]) -> String {
    const A: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for c in data.chunks(3) {
        let n = (u32::from(c[0]) << 16)
            | (u32::from(*c.get(1).unwrap_or(&0)) << 8)
            | u32::from(*c.get(2).unwrap_or(&0));
        for i in 0..4 {
            out.push(if i <= c.len() {
                A[(n >> (18 - 6 * i)) as usize & 63] as char
            } else {
                '='
            });
        }
    }
    out
}

fn main() -> i32 {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().map(String::as_str) == Some("--serve") {
        let level = match args.get(1..3) {
            Some([flag, l]) if flag == "--log" => l.parse().unwrap_or(log::LevelFilter::Warn),
            _ => log::LevelFilter::Warn,
        };
        return match serve::serve(level) {
            Ok(()) => 0,
            Err(e) => {
                println!("neowebe: serve FAILED: {e}");
                1
            }
        };
    }
    let s = match parse(&args) {
        Ok(s) => s,
        Err(e) => {
            println!("neowebe: {e}");
            return 64;
        }
    };
    let _ = log::set_logger(&DebugLog);
    log::set_max_level(s.log);
    let what = format!("{} -> {}", s.url, s.out);
    match shot(s) {
        Ok(stats) => {
            println!("neowebe: shot {what} ok: {stats}");
            0
        }
        Err(e) => {
            println!("neowebe: shot {what} FAILED: {e}");
            1
        }
    }
}
