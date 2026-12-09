// SPDX-License-Identifier: Apache-2.0
//! WB7c's direct path: in full screen with the controls hidden, NEOWEB hands the engine its neoui surface
//! (`neoweb_proto::func::SURFACE`) and the playing video converts each picture straight into it at the screen's size
//! and turn, skipping WebRender, SWGL and both frame copies. The engine tells NEOWEB to show each one and waits for its
//! answer before writing the surface again, so the shell never copies a half-written picture.
//!
//! A converter thread on its own A75 does the conversion (28 ms for 720p in landscape), so the video thread decodes
//! the next picture meanwhile: on one thread the two came to ~10 fps (Pixel, 2026-12-09).

use std::any::Any;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::mpsc::{SyncSender, sync_channel};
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
static SHOWN: Condvar = Condvar::new();
/// The last conversion's time, for the video thread's verdicts.
static CONVERT_US: AtomicI64 = AtomicI64::new(0);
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
    SHOWN.notify_all();
}

/// Whether pictures go to the surface (the engine then paints no page).
pub fn active() -> bool {
    target().is_some()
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
                for f in rx {
                    convert(f);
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
fn convert(f: Frame) {
    let g = target();
    if g.is_none() {
        return;
    }
    let (mut g, wait) = SHOWN
        .wait_timeout_while(g, Duration::from_millis(100), |t| {
            t.as_ref().is_some_and(|t| t.shown < t.seq)
        })
        .unwrap_or_else(|e| e.into_inner());
    let Some(t) = g.as_mut() else { return };
    if wait.timed_out() {
        return;
    }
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
    yuv::draw(&f, s.turn, &mut all[start..], s.stride, w, h);
    CONVERT_US.store(t0.elapsed().as_micros() as i64, Ordering::Relaxed);
    t.seq += 1;
    (t.frame)(t.seq);
    *LAST.lock().unwrap_or_else(|e| e.into_inner()) = Some(f);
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
        convert(grey(8, 4));
        assert_eq!(told.load(Ordering::Relaxed), 1);
        // 8x4 in 8x16: rows 6..10 hold the picture, the rest is black
        assert_eq!(px[0], 0);
        assert_ne!(px[7 * 8], 0);
        // not shown yet: the next picture is dropped after the wait
        convert(grey(8, 4));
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
}
