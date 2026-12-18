// SPDX-License-Identifier: Apache-2.0
//! GL4: inline video on the GPU. With the engine on OpenGL ES ([`install`]), a player hands Servo frames that name an
//! external image (an id from Servo's painter) instead of BGRA pixels, and leaves its newest picture here
//! ([`show`]). Before each paint the engine's GL context turns every newer picture into RGB on the GPU (webengine
//! `video.rs`), and WebRender samples that texture where the page shows the video:
//! - Venus's pictures (NeoVideo 1.1 `SHARED`) are imported where Venus wrote them: no copy at all;
//! - pictures decoded in software, and VENUSD 1.0's copies (`PICTURE`), are uploaded as their planes: no colour
//!   conversion on the CPU either way.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use neo_format_media::av::video::Frame;

/// One of Venus's picture buffers (a slot of a NeoVideo session): a process-wide handle to its chunk, which the engine
/// takes when it imports the buffer ([`Slot::take`]); else closed with the slot's last picture.
pub struct Slot(AtomicI32);

impl Slot {
    // the Venus client's (Symbian only)
    #[cfg_attr(not(target_os = "symbian"), allow(dead_code))]
    pub(crate) fn new(handle: i32) -> Self {
        Slot(AtomicI32::new(handle))
    }

    /// The chunk handle, once: whoever takes it closes it (neodrm, through the prime fd it makes of it).
    pub fn take(&self) -> Option<i32> {
        Some(self.0.swap(0, Ordering::Relaxed)).filter(|&h| h > 0)
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        #[cfg(target_os = "symbian")]
        if let Some(h) = self.take() {
            e32::sys::handle_close(h);
        }
    }
}

/// Where a picture's planes are.
pub enum Planes {
    /// Venus's NV12 as it wrote it: Y at 0 (`rows` rows of `stride` bytes), CbCr from `uv_offset` (`rows / 2` rows of
    /// the same stride); the visible picture starts at (`x`, `y`).
    Nv12 {
        slot: Arc<Slot>,
        stride: u32,
        rows: u32,
        uv_offset: u32,
        x: u32,
        y: u32,
    },
    /// 8-bit 4:2:0 planes in memory.
    I420(Frame),
}

/// A picture for the GPU, `width` × `height` visible pixels.
pub struct Picture {
    pub width: u32,
    pub height: u32,
    pub pts_us: i64,
    pub planes: Planes,
    /// Gives a Venus picture back to its decoder once nothing reads it any more.
    release: Option<Box<dyn FnOnce() + Send + Sync>>,
}

impl Picture {
    #[cfg_attr(not(target_os = "symbian"), allow(dead_code))]
    pub(crate) fn nv12(
        (width, height, pts_us): (u32, u32, i64),
        planes: Planes,
        release: Box<dyn FnOnce() + Send + Sync>,
    ) -> Self {
        HELD.fetch_add(1, Ordering::Relaxed);
        Picture {
            width,
            height,
            pts_us,
            planes,
            release: Some(release),
        }
    }

    pub(crate) fn i420(f: Frame) -> Self {
        Picture {
            width: f.width,
            height: f.height,
            pts_us: f.pts_us,
            planes: Planes::I420(f),
            release: None,
        }
    }

    /// Venus's picture where it lies (the zero-copy path), not planes in memory.
    pub fn imported(&self) -> bool {
        matches!(self.planes, Planes::Nv12 { .. })
    }
}

impl Drop for Picture {
    fn drop(&mut self) {
        if let Some(r) = self.release.take() {
            HELD.fetch_sub(1, Ordering::Relaxed);
            r();
        }
    }
}

/// A decoded picture as the video thread queues it: in memory, or (GL4) Venus's own for the GPU.
pub enum Pic {
    Cpu(Frame),
    Gpu(Arc<Picture>),
}

impl Pic {
    pub fn pts_us(&self) -> i64 {
        match self {
            Pic::Cpu(f) => f.pts_us,
            Pic::Gpu(p) => p.pts_us,
        }
    }
}

/// The painter's external image ids (Servo's `embedder_media_id`), set when the engine runs on the GPU.
static NEW_ID: OnceLock<fn() -> Option<u64>> = OnceLock::new();

/// Venus pictures a client may hold at once (queued, newest, on screen): VENUSD gives Venus that many more than its
/// minimum (neohw GL6). Holding more starves Venus, a DECODE then waits for ever, and with it the video thread, which
/// gives pictures back: the player decodes ahead only below this.
pub const HOLD: u32 = 4;
/// Venus pictures alive (not given back yet).
static HELD: AtomicU32 = AtomicU32::new(0);

/// How many Venus pictures are alive.
pub fn held() -> u32 {
    HELD.load(Ordering::Relaxed)
}

/// Each player's newest picture and its number.
type Newest = HashMap<u64, (u64, Arc<Picture>)>;
static NEWEST: Mutex<Option<Newest>> = Mutex::new(None);

/// Since the engine last asked ([`take_counts`]): pictures given to Servo, pictures dropped (late, or the last one not
/// painted yet).
static HANDED: AtomicU32 = AtomicU32::new(0);
static DROPPED: AtomicU32 = AtomicU32::new(0);

/// Whether the engine imports Venus's buffers (EGL dma-buf import); else Venus's pictures come copied and are uploaded.
static IMPORTS: AtomicBool = AtomicBool::new(false);

/// The engine is on the GPU: players hand their pictures here, under ids from `new_id`; `imports`: it takes Venus's
/// buffers as they are. Call before Servo is built.
pub fn install(new_id: fn() -> Option<u64>, imports: bool) {
    IMPORTS.store(imports, Ordering::Relaxed);
    let _ = NEW_ID.set(new_id);
}

/// Venus's pictures by chunk handle ([`Planes::Nv12`]), for the engine to import.
pub fn imports() -> bool {
    on() && IMPORTS.load(Ordering::Relaxed)
}

/// The engine couldn't import a buffer: Venus's pictures come copied from now on (and are uploaded).
pub fn no_imports() {
    IMPORTS.store(false, Ordering::Relaxed);
}

/// Whether pictures go to the GPU ([`install`]).
pub fn on() -> bool {
    NEW_ID.get().is_some()
}

/// A new external image id for a player; `None` before the painter is up.
pub(crate) fn new_id() -> Option<u64> {
    NEW_ID.get().and_then(|f| f())
}

/// Player `id`'s newest picture.
pub(crate) fn show(id: u64, pic: Arc<Picture>) {
    HANDED.fetch_add(1, Ordering::Relaxed);
    let mut g = NEWEST.lock().unwrap();
    let map = g.get_or_insert_with(HashMap::new);
    let seq = map.get(&id).map_or(1, |(s, _)| s + 1);
    // the picture this replaces goes back to its decoder here, unless the engine still holds it
    map.insert(id, (seq, pic));
}

/// Player `id` is gone.
pub(crate) fn forget(id: u64) {
    if let Some(m) = NEWEST.lock().unwrap().as_mut() {
        m.remove(&id);
    }
}

pub(crate) fn dropped() {
    DROPPED.fetch_add(1, Ordering::Relaxed);
}

/// The engine, before a paint: every player's newest picture and its number.
pub fn newest() -> Vec<(u64, u64, Arc<Picture>)> {
    NEWEST
        .lock()
        .unwrap()
        .iter()
        .flatten()
        .map(|(&id, (seq, p))| (id, *seq, p.clone()))
        .collect()
}

/// Pictures handed to Servo and dropped since the last call.
pub fn take_counts() -> (u32, u32) {
    (
        HANDED.swap(0, Ordering::Relaxed),
        DROPPED.swap(0, Ordering::Relaxed),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_replaced_picture_is_released_once_unused() {
        static GONE: AtomicBool = AtomicBool::new(false);
        let slot = Arc::new(Slot::new(0));
        let base = held();
        let planes = || Planes::Nv12 {
            slot: slot.clone(),
            stride: 128,
            rows: 32,
            uv_offset: 4096,
            x: 0,
            y: 0,
        };
        let first = Arc::new(Picture::nv12(
            (100, 30, 0),
            planes(),
            Box::new(|| GONE.store(true, Ordering::Relaxed)),
        ));
        show(7, first);
        let held = newest().into_iter().find(|(id, _, _)| *id == 7).unwrap();
        assert_eq!(held.1, 1);
        show(
            7,
            Arc::new(Picture::nv12((100, 30, 1), planes(), Box::new(|| {}))),
        );
        // the engine still holds the first: not released yet
        assert!(!GONE.load(Ordering::Relaxed));
        assert_eq!(super::held(), base + 2);
        drop(held);
        assert!(GONE.load(Ordering::Relaxed));
        assert_eq!(super::held(), base + 1);
        assert_eq!(newest().iter().find(|(id, _, _)| *id == 7).unwrap().1, 2);
        forget(7);
        assert!(newest().iter().all(|(id, _, _)| *id != 7));
        assert_eq!(slot.take(), None);
    }
}
