// SPDX-License-Identifier: Apache-2.0
//! WB7c's direct path: in full screen with the controls hidden, NEOWEB hands the engine its neoui surface
//! (`neoweb_proto::func::SURFACE`) and the playing video converts each picture straight into it at the screen's size
//! and turn, skipping WebRender, SWGL and both frame copies. The engine tells NEOWEB to show each one and waits for its
//! answer before writing the surface again, so the shell never copies a half-written picture.
//!
//! A converter thread on its own A75 does the conversion (28 ms for 720p in landscape), so the video thread decodes
//! the next picture meanwhile: on one thread the two came to ~10 fps (Pixel, 2026-12-09).
//!
//! WB9d: the converter's cycle (the conversion, then the wait for NEOWEB's answer) held 720p to 23 fps (Pixel,
//! 2026-12-09). A helper on an A55 ([`crate::platform::HELPER_CPU`]) draws the bottom quarter of each picture's rows
//! meanwhile (`yuv::draw_rows`), as Files' player does.

use std::any::Any;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU32, Ordering};
use std::sync::mpsc::{Receiver, Sender, SyncSender, channel, sync_channel};
use std::sync::{Condvar, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

use neo_format_media::av::video::Frame;
use neo_format_media::av::yuv;
pub use neo_format_media::av::yuv::Turn;

/// NEOWEB's surface as mapped in this process: `rows` rows of `stride` XRGB8888 pixels.
pub struct Surface {
    pub base: *mut u32,
    pub stride: usize,
    pub rows: usize,
    pub turn: Turn,
}

// SAFETY: the pointer is into a global chunk this process holds open (`Target::keep`) for as long as it is used, and
// only `draw`, under `TARGET`'s lock, writes through it.
unsafe impl Send for Surface {}

struct Target {
    s: Surface,
    /// What keeps the chunk mapped (its handle).
    keep: Box<dyn Any + Send>,
    /// Tells NEOWEB a picture is in the surface (`Event::VideoFrame`).
    frame: Told,
    seq: u32,
    shown: u32,
    /// The picture size the bars were cleared for.
    size: (u32, u32),
}

/// Says a picture is in the surface (its number).
pub type Told = Box<dyn Fn(u32) + Send>;

static TARGET: Mutex<Option<Target>> = Mutex::new(None);
/// Whether `TARGET` is set, read without its lock: the converter holds that for a whole conversion, and the video
/// thread and the engine's loop ask every turn.
static ACTIVE: AtomicBool = AtomicBool::new(false);
static SHOWN: Condvar = Condvar::new();
/// The last conversion's time, for the video thread's verdicts.
static CONVERT_US: AtomicI64 = AtomicI64::new(0);
/// For the 10 s numbers: the longest conversion and wait for `VideoShown`, and the pictures lost to that wait's limit.
static WORST: [AtomicI64; 5] = [const { AtomicI64::new(0) }; 5];
/// [`WORST`]'s entries (µs): the whole conversion, the wait for `VideoShown`, the converter's own rows, the helper's
/// rows, and how long after the hand-over the helper started on them.
pub(crate) const CONVERT: usize = 0;
pub(crate) const WAIT: usize = 1;
pub(crate) const OWN: usize = 2;
pub(crate) const HELPER: usize = 3;
pub(crate) const LAG: usize = 4;
static LOST: AtomicU32 = AtomicU32::new(0);
/// The helper's share of a picture's rows, percent: at 30 the A55 finished 3-4 ms after the A75 (Files, Pixel).
const HELPER_SHARE: u32 = 25;
/// `CPU SHARE` (e.g. `2 30`) in this file replaces the helper's CPU and share for the phone's measurements; a share of
/// 0: no helper.
const HELPER_FILE: &str = "C:/neowebe.helper";
/// The last picture drawn here: once the path ends (the controls came back, a pause), the page shows it inline.
static LAST: Mutex<Option<Frame>> = Mutex::new(None);

/// The picture last drawn into the surface, once the direct path has ended (taken once).
pub(crate) fn left_over() -> Option<Frame> {
    if active() {
        return None;
    }
    LAST.lock().unwrap_or_else(|e| e.into_inner()).take()
}

fn target() -> MutexGuard<'static, Option<Target>> {
    TARGET.lock().unwrap_or_else(|e| e.into_inner())
}

/// Starts the direct path (`keep` holds the surface's chunk open) or, with `None`, ends it.
pub fn set(t: Option<(Surface, Box<dyn Any + Send>, Told)>) {
    let mut g = target();
    if let Some(old) = g.take() {
        drop(old.keep);
    }
    *g = t.map(|(s, keep, frame)| Target {
        s,
        keep,
        frame,
        seq: 0,
        shown: 0,
        size: (0, 0),
    });
    ACTIVE.store(g.is_some(), Ordering::Relaxed);
    SHOWN.notify_all();
}

/// Whether pictures go to the surface (the engine then paints no page).
pub fn active() -> bool {
    ACTIVE.load(Ordering::Relaxed)
}

/// Since the last call: the longest times ([`CONVERT`]...), and the pictures dropped because NEOWEB didn't answer
/// within 100 ms.
pub(crate) fn worst() -> ([i64; 5], u32) {
    (
        std::array::from_fn(|i| WORST[i].swap(0, Ordering::Relaxed)),
        LOST.swap(0, Ordering::Relaxed),
    )
}

fn worst_at(i: usize, since: Instant) {
    WORST[i].fetch_max(since.elapsed().as_micros() as i64, Ordering::Relaxed);
}

/// NEOWEB showed picture `seq` (`Command::VideoShown`): the surface may be written again.
pub fn shown(seq: u32) {
    if let Some(t) = target().as_mut() {
        t.shown = t.shown.max(seq);
    }
    SHOWN.notify_all();
}

/// Hands `f` to the converter if the direct path is on (it waits while one picture is already queued); `Err(f)` sends it
/// the inline way. Returns the last conversion's time in µs.
// shortcut: every playing player draws here; one full-screen video at a time is what pages do.
pub(crate) fn draw(f: Frame) -> Result<i64, Frame> {
    if !active() {
        return Err(f);
    }
    static CONV: OnceLock<SyncSender<Frame>> = OnceLock::new();
    let tx = CONV.get_or_init(|| {
        let (tx, rx) = sync_channel::<Frame>(1);
        std::thread::Builder::new()
            .name("media-convert".into())
            .stack_size(64 * 1024)
            .spawn(move || {
                crate::platform::pin(crate::platform::CONVERT_CPU);
                let (cpu, share) = helper_config();
                let helper = if share > 0 {
                    Helper::start(cpu, share)
                } else {
                    None
                };
                for f in rx {
                    convert(f, helper.as_ref());
                }
            })
            .expect("media-convert thread");
        tx
    });
    let _ = tx.send(f);
    Ok(CONVERT_US.load(Ordering::Relaxed))
}

/// Writes `f` into the surface, letterboxed, once the last picture is shown; one that comes while the last one isn't
/// shown after 100 ms is dropped, not written over the one being copied.
fn convert(f: Frame, helper: Option<&Helper>) {
    let g = target();
    if g.is_none() {
        return;
    }
    let w0 = Instant::now();
    let (mut g, wait) = SHOWN
        .wait_timeout_while(g, Duration::from_millis(100), |t| {
            t.as_ref().is_some_and(|t| t.shown < t.seq)
        })
        .unwrap_or_else(|e| e.into_inner());
    let Some(t) = g.as_mut() else { return };
    if wait.timed_out() {
        LOST.fetch_add(1, Ordering::Relaxed);
        return;
    }
    worst_at(WAIT, w0);
    let t0 = Instant::now();
    let s = &t.s;
    let (x, y, w, h) = yuv::fit((f.width, f.height), s.turn, s.stride as u32, s.rows as u32);
    // SAFETY: the chunk holds `rows * stride` pixels (neoapp's surface: width x screen height) and stays mapped while
    // `t` lives; this thread holds the lock, so nothing else writes or unmaps it meanwhile.
    let all = unsafe { std::slice::from_raw_parts_mut(s.base, s.rows * s.stride) };
    if t.size != (f.width, f.height) {
        all.fill(0); // black bars
        t.size = (f.width, f.height);
    }
    let start = y as usize * s.stride + x as usize;
    draw_split(&f, s.turn, &mut all[start..], s.stride, w, h, helper);
    CONVERT_US.store(t0.elapsed().as_micros() as i64, Ordering::Relaxed);
    worst_at(CONVERT, t0);
    t.seq += 1;
    (t.frame)(t.seq);
    *LAST.lock().unwrap_or_else(|e| e.into_inner()) = Some(f);
}

/// The helper's rows of one picture: `px` (`len` pixels) starts at the rectangle's row `rows.start`.
struct Part {
    f: *const Frame,
    px: *mut u32,
    len: usize,
    stride: usize,
    w: u32,
    h: u32,
    turn: Turn,
    rows: std::ops::Range<u32>,
    sent: Instant,
}

// SAFETY: `draw_split` hands a Part over and waits for the helper's answer before the frame or the rows can go away
// or be written by anyone else.
unsafe impl Send for Part {}

/// A second converter thread on a small core, drawing the bottom rows of each picture.
struct Helper {
    tx: Sender<Part>,
    done: Receiver<()>,
    /// Its share of the rows, percent.
    share: u32,
}

/// The helper's CPU and share: [`HELPER_FILE`]'s, else the defaults.
fn helper_config() -> (usize, u32) {
    let file = if cfg!(target_os = "symbian") {
        std::fs::read_to_string(HELPER_FILE).ok()
    } else {
        None
    };
    let mut n = file
        .iter()
        .flat_map(|s| s.split_whitespace())
        .map(str::parse::<u32>);
    match (n.next(), n.next()) {
        (Some(Ok(cpu)), Some(Ok(share))) if cpu < 8 && share < 100 => (cpu as usize, share),
        _ => (crate::platform::HELPER_CPU, HELPER_SHARE),
    }
}

impl Helper {
    /// `None` if its thread can't start: the converter then draws whole pictures.
    fn start(cpu: usize, share: u32) -> Option<Helper> {
        let (tx, rx) = channel::<Part>();
        let (done_tx, done) = channel();
        let r = std::thread::Builder::new()
            .name("media-convert2".into())
            .stack_size(64 * 1024)
            .spawn(move || {
                crate::platform::pin(cpu);
                for p in rx {
                    worst_at(LAG, p.sent);
                    let t0 = Instant::now();
                    // SAFETY: see `Part`; these rows are this thread's alone until it answers.
                    let (f, px) = unsafe { (&*p.f, std::slice::from_raw_parts_mut(p.px, p.len)) };
                    yuv::draw_rows(f, p.turn, px, p.stride, p.w, p.h, p.rows);
                    worst_at(HELPER, t0);
                    if done_tx.send(()).is_err() {
                        return;
                    }
                }
            });
        match r {
            Ok(_) => {
                log::warn!("media: converter helper on CPU {cpu}, {share}% of the rows");
                Some(Helper { tx, done, share })
            }
            Err(e) => {
                log::warn!("media: no converter helper ({e}), the converter draws alone");
                None
            }
        }
    }
}

/// `yuv::draw`, the bottom rows (the helper's share) drawn by `helper` at the same time: the same pixels.
fn draw_split(
    f: &Frame,
    turn: Turn,
    dst: &mut [u32],
    stride: usize,
    w: u32,
    h: u32,
    helper: Option<&Helper>,
) {
    if let Some(hp) = helper
        && let k = h * (100 - hp.share) / 100
        && k > 0
        && k < h
    {
        let (mine, theirs) = dst.split_at_mut(k as usize * stride);
        let part = Part {
            f,
            px: theirs.as_mut_ptr(),
            len: theirs.len(),
            stride,
            w,
            h,
            turn,
            rows: k..h,
            sent: Instant::now(),
        };
        if hp.tx.send(part).is_ok() {
            let t0 = Instant::now();
            yuv::draw_rows(f, turn, mine, stride, w, h, 0..k);
            worst_at(OWN, t0);
            // no time limit: the helper reads `f` and writes `theirs` until it answers (a panic ends it, which drops
            // its sender and fails the receive)
            if hp.done.recv().is_err() {
                yuv::draw_rows(f, turn, theirs, stride, w, h, k..h);
            }
            return;
        }
    }
    yuv::draw(f, turn, dst, stride, w, h);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU32, Ordering};

    fn grey(w: u32, h: u32) -> Frame {
        Frame {
            width: w,
            height: h,
            y: vec![128; (w * h) as usize],
            u: vec![128; (w * h / 4) as usize],
            v: vec![128; (w * h / 4) as usize],
            y_stride: w as usize,
            uv_stride: (w / 2) as usize,
            pts_us: 0,
        }
    }

    #[test]
    fn draws_letterboxed_and_waits_for_shown() {
        let mut px = vec![0xdead_beefu32; 8 * 16];
        let told = Arc::new(AtomicU32::new(0));
        let t2 = told.clone();
        set(Some((
            Surface {
                base: px.as_mut_ptr(),
                stride: 8,
                rows: 16,
                turn: Turn::None,
            },
            Box::new(()),
            Box::new(move |seq| t2.store(seq, Ordering::Relaxed)),
        )));
        assert!(active());
        convert(grey(8, 4), None);
        assert_eq!(told.load(Ordering::Relaxed), 1);
        // 8x4 in 8x16: rows 6..10 hold the picture, the rest is black
        assert_eq!(px[0], 0);
        assert_ne!(px[7 * 8], 0);
        // not shown yet: the next picture is dropped after the wait
        convert(grey(8, 4), None);
        assert_eq!(told.load(Ordering::Relaxed), 1);
        shown(1);
        assert!(draw(grey(8, 4)).is_ok()); // through the converter thread
        let t0 = Instant::now();
        while told.load(Ordering::Relaxed) != 2 && t0.elapsed() < Duration::from_secs(5) {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(told.load(Ordering::Relaxed), 2);
        set(None);
        assert!(!active());
        assert!(left_over().is_some()); // the page shows it once the path ends
        assert!(left_over().is_none());
        assert!(draw(grey(8, 4)).is_err());
    }

    /// A picture whose every pixel differs: a gradient in luma and both chroma planes.
    fn ramp(w: u32, h: u32) -> Frame {
        let (cw, ch) = (w / 2, h / 2);
        Frame {
            width: w,
            height: h,
            y: (0..w * h).map(|i| (i * 7 % 251) as u8).collect(),
            u: (0..cw * ch).map(|i| (i * 13 % 241) as u8).collect(),
            v: (0..cw * ch).map(|i| (255 - i * 5 % 233) as u8).collect(),
            y_stride: w as usize,
            uv_stride: cw as usize,
            pts_us: 0,
        }
    }

    #[test]
    fn split_draws_the_same_pixels_as_one_draw() {
        let helper = Helper::start(3, HELPER_SHARE).expect("helper thread");
        let f = ramp(64, 36);
        for turn in [Turn::None, Turn::Quarter] {
            for (sw, sh) in [(120, 80), (80, 120), (97, 53)] {
                let (x, y, w, h) = yuv::fit((f.width, f.height), turn, sw, sh);
                let start = (y * sw + x) as usize;
                let mut one = vec![0u32; (sw * sh) as usize];
                let mut two = vec![0u32; (sw * sh) as usize];
                yuv::draw(&f, turn, &mut one[start..], sw as usize, w, h);
                draw_split(
                    &f,
                    turn,
                    &mut two[start..],
                    sw as usize,
                    w,
                    h,
                    Some(&helper),
                );
                assert!(one.iter().any(|&p| p != 0));
                assert!(one == two, "{turn:?} {sw}x{sh}");
            }
        }
        // a dead helper: the converter draws its rows itself
        let (tx, rx) = channel::<Part>();
        let (dtx, done) = channel();
        drop((rx, dtx));
        let dead = Helper {
            tx,
            done,
            share: 25,
        };
        let mut one = vec![0u32; 64 * 36];
        let mut two = vec![0u32; 64 * 36];
        yuv::draw(&f, Turn::None, &mut one, 64, 64, 36);
        draw_split(&f, Turn::None, &mut two, 64, 64, 36, Some(&dead));
        assert!(one == two);
    }
}
