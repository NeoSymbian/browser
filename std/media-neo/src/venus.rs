// SPDX-License-Identifier: Apache-2.0
//! WB10h: hardware video decoding (docs hardware/venus.md VN6): H.264 and VP9 through NeoVideo (VENUSD.EXE on Venus).
//! [`open`] gives `None` when VENUSD isn't running or busy, or the codec isn't one Venus takes: the caller decodes in
//! software. A session failing part-way hands over to software from the next key frame. Files has the same client
//! (files symbian/app/src/venus.rs) on its own e32.
//!
//! GL4: with the engine on the GPU ([`crate::gpu::on`]) and VENUSD 1.1, pictures come by chunk handle (`SHARED`, no
//! copy) for the GPU to import; the copy (`PICTURE`) stays for VENUSD 1.0 and while the full-screen path converts on
//! the CPU.

use std::sync::{Arc, Mutex};

use e32::chunk::Chunk;
use e32::ipc::{Session, TIpcArgs, TVersion};
use e32::sys::{TPtr8, TPtrC8};
use neo_format_media::av::video::{self, Frame};
use neo_format_media::av::{Codec, Packet, Track};
use neovideo::{END, Picture, Shared, op, shared};

use crate::gpu::{self, Pic, Planes, Slot};
use crate::h264::{Decode, Soft};

const KERR_OVERFLOW: i32 = -9;
const KERR_CORRUPT: i32 = -20;

/// Venus's decoder for the track, if VENUSD takes it.
pub fn open(t: &Track) -> Option<Box<dyn Decode>> {
    match Venus::open(t) {
        Ok(v) => {
            log::warn!("media: {} on Venus", t.codec.name());
            Some(Box::new(v))
        }
        Err(-1) => None,
        Err(e) => {
            log::warn!("media: Venus said {e}: software");
            None
        }
    }
}

struct Venus {
    s: Session,
    /// VENUSD serves NeoVideo 1.1: SHARED and RELEASE
    shared: bool,
    /// the session's picture buffers met so far (by slot): imported once each
    slots: Vec<Option<Arc<Slot>>>,
    /// slots whose SHARED pictures nothing reads any more, to RELEASE (pictures are dropped on other threads)
    released: Arc<Mutex<Vec<u32>>>,
    track: Track,
    /// the planes' sizes the last picture needed
    planes: (usize, usize),
    /// after a failed session: software from here on
    soft: Option<Soft>,
    /// the planes VENUSD writes into, kept between calls (Y is handed over with each picture)
    y: Vec<u8>,
    uv: Vec<u8>,
    /// microseconds in PICTURE and in splitting CbCr, pictures
    cost: (u64, u64, u32),
}

/// NeoVideo, starting VENUSD when it isn't running (it loads and boots Venus's firmware in about 1 s); Err(-1) when
/// it doesn't come up. True with 1.1 (SHARED), false with a 1.0 server (which refuses a 1.1 client).
fn connect() -> Result<(Session, bool), i32> {
    let (major, minor, build) = neovideo::VERSION;
    let try_both = || {
        [minor, 0].into_iter().find_map(|minor| {
            let v = TVersion {
                major: major as u8,
                minor: minor as u8,
                build: build as u16,
            };
            Session::connect(neovideo::NAME, v)
                .ok()
                .map(|s| (s, minor >= 1))
        })
    };
    if let Some(s) = try_both() {
        return Ok(s);
    }
    let p = e32::process::Process::spawn("VENUSD.EXE", "").map_err(|_| -1)?;
    p.resume();
    for _ in 0..40 {
        e32::time::sleep(100_000);
        if let Some(s) = try_both() {
            return Ok(s);
        }
        if p.exit_info().is_some() {
            break;
        }
    }
    Err(-1)
}

/// A handle any thread of this process can use, to the object of this thread's handle `h` (`RHandleBase::Duplicate`
/// with EOwnerProcess): SHARED's handle is the video thread's, the GPU imports on the engine's.
fn process_handle(h: i32) -> Result<i32, i32> {
    let mut d = h;
    // SAFETY: Exec::HandleDuplicate(source thread, owner type, TInt& handle) reads the handle and writes the new one;
    // EOwnerProcess is 0
    let r = unsafe {
        e32::sys::swi::exec4::<{ e32::sys::execs::slow::HANDLE_DUPLICATE }>(
            e32::sys::KCURRENT_THREAD_HANDLE as u32,
            0,
            &mut d as *mut i32 as u32,
            0,
        )
    } as i32;
    if r < 0 { Err(r) } else { Ok(d) }
}

impl Venus {
    fn open(t: &Track) -> Result<Self, i32> {
        let c = match t.codec {
            Codec::H264 => neovideo::codec::H264,
            Codec::Vp9 => neovideo::codec::VP9,
            _ => return Err(-1),
        };
        let (s, shared) = connect()?; // no VENUSD: quietly software
        let config = TPtrC8::new(&t.config);
        let mut a = TIpcArgs::new();
        a.int(0, c)
            .int(1, (t.width.min(0xffff) | t.height.min(0xffff) << 16) as i32)
            .desc8(2, &config);
        s.send_receive(op::OPEN, &a)?;
        let stride = (t.width as usize).div_ceil(128) * 128;
        if !shared {
            log::warn!("media: VENUSD 1.0: pictures by copy");
        } else if gpu::on() && !gpu::imports() {
            log::warn!(
                "media: VENUSD 1.1, but the engine can't import its buffers: pictures by copy"
            );
        }
        Ok(Venus {
            s,
            shared,
            slots: Vec::new(),
            released: Arc::default(),
            track: t.clone(),
            planes: (
                stride * t.height as usize,
                stride * (t.height as usize).div_ceil(2),
            ),
            soft: None,
            y: Vec::new(),
            uv: Vec::new(),
            cost: (0, 0, 0),
        })
    }

    /// Venus failed part-way: the software decoder carries on (from the next key frame).
    fn fall_back(&mut self, why: i32) {
        log::warn!("media: Venus failed ({why}): software from here");
        self.soft = video::decoder(&self.track).ok().map(Soft::new);
    }

    /// The pictures nothing reads any more, back to Venus.
    fn release_held(&mut self) {
        let slots = std::mem::take(&mut *self.released.lock().unwrap());
        for slot in slots {
            let mut a = TIpcArgs::new();
            a.int(0, slot as i32);
            let _ = self.s.send_receive(op::RELEASE, &a);
        }
    }

    /// A picture as the GPU takes it (SHARED), or copied for the CPU (PICTURE: VENUSD 1.0, the software paths, the
    /// full-screen path's converter).
    fn next(&mut self, wait: bool, out: &mut Vec<Pic>) -> Result<bool, i32> {
        self.release_held();
        // shortcut: full-screen video takes the copying PICTURE even on the GPU engine; import there too once planes show it
        if self.shared && gpu::imports() && !crate::surface::active() {
            self.shared_picture(wait, out)
        } else {
            self.picture(wait, out)
        }
    }

    /// One SHARED: `Ok(true)` with a picture added to `out`, `Ok(false)` without one, `Err(END)` at the end.
    fn shared_picture(&mut self, wait: bool, out: &mut Vec<Pic>) -> Result<bool, i32> {
        let mut h = [0u8; Shared::SIZE];
        let mut hd = TPtr8::new(&mut h);
        let mut a = TIpcArgs::new();
        a.des8(0, &mut hd)
            .int(3, if wait { shared::WAIT } else { 0 });
        let r = self.s.send_receive(op::SHARED, &a)?;
        if r == 0 {
            return Ok(false);
        }
        if r == END {
            return Err(END);
        }
        let chunk = Chunk::from_handle(r); // this thread's handle: closed here
        let p = Shared::from_bytes(&h).ok_or(KERR_CORRUPT)?;
        let i = p.slot as usize;
        if self.slots.len() <= i {
            self.slots.resize_with(i + 1, || None);
        }
        if self.slots[i].is_none() {
            self.slots[i] = Some(Arc::new(Slot::new(process_handle(chunk.handle())?)));
        }
        let (slot, released) = (p.slot, self.released.clone());
        let planes = Planes::Nv12 {
            slot: self.slots[i].clone().unwrap(),
            stride: p.picture.stride,
            rows: p.uv_offset / p.picture.stride.max(1),
            uv_offset: p.uv_offset,
            x: p.x,
            y: p.y,
        };
        let pic = gpu::Picture::nv12(
            (p.picture.width, p.picture.height, p.picture.pts_us),
            planes,
            Box::new(move || released.lock().unwrap().push(slot)),
        );
        out.push(Pic::Gpu(Arc::new(pic)));
        Ok(true)
    }

    /// One PICTURE: `Ok(true)` with a picture added to `out`, `Ok(false)` without one, `Err(END)` at the end.
    fn picture(&mut self, wait: bool, out: &mut Vec<Pic>) -> Result<bool, i32> {
        loop {
            let mut h = [0u8; Picture::SIZE];
            self.y.resize(self.planes.0, 0);
            self.uv.resize(self.planes.1, 0);
            let (mut hd, mut yd, mut uvd) = (
                TPtr8::new(&mut h),
                TPtr8::new(&mut self.y),
                TPtr8::new(&mut self.uv),
            );
            let mut a = TIpcArgs::new();
            a.des8(0, &mut hd)
                .des8(1, &mut yd)
                .des8(2, &mut uvd)
                .int(3, wait as i32);
            let t0 = std::time::Instant::now();
            let r = self.s.send_receive(op::PICTURE, &a);
            let ipc = t0.elapsed();
            let (ny, nuv) = (yd.len(), uvd.len());
            let p = Picture::from_bytes(&h);
            match (r, p) {
                (Err(KERR_OVERFLOW), Some(p)) => self.planes = p.planes(), // grow and ask again
                (Ok(1), Some(p)) => {
                    let mut y = core::mem::take(&mut self.y);
                    y.truncate(ny);
                    out.push(Pic::Cpu(frame(&p, y, &self.uv[..nuv])));
                    // the cost of a picture here, per 60 (WB10h: 1080p must leave room for 30 fps)
                    self.cost.0 += ipc.as_micros() as u64;
                    self.cost.1 += (t0.elapsed() - ipc).as_micros() as u64;
                    self.cost.2 += 1;
                    if self.cost.2 == 60 {
                        log::warn!(
                            "media: Venus picture: ipc {} us, split {} us",
                            self.cost.0 / 60,
                            self.cost.1 / 60
                        );
                        self.cost = (0, 0, 0);
                    }
                    return Ok(true);
                }
                (Ok(END), _) => return Err(END),
                (Ok(_), _) => return Ok(false),
                (Err(e), _) => return Err(e),
            }
        }
    }
}

/// NV12 to the planar picture `neo-format-media` draws: Y as it came, CbCr split.
fn frame(p: &Picture, y: Vec<u8>, uv: &[u8]) -> Frame {
    let (cw, ch, stride) = (
        p.width.div_ceil(2) as usize,
        p.height.div_ceil(2) as usize,
        p.stride as usize,
    );
    let (mut u, mut v) = (vec![0u8; cw * ch], vec![0u8; cw * ch]);
    for r in 0..ch {
        let row = &uv[r * stride..r * stride + cw * 2];
        for (c, pair) in row.as_chunks::<2>().0.iter().enumerate() {
            u[r * cw + c] = pair[0];
            v[r * cw + c] = pair[1];
        }
    }
    Frame {
        width: p.width,
        height: p.height,
        y,
        u,
        v,
        y_stride: stride,
        uv_stride: cw,
        pts_us: p.pts_us,
    }
}

impl Decode for Venus {
    fn decode(&mut self, p: &Packet, out: &mut Vec<Pic>) {
        if let Some(s) = &mut self.soft {
            return s.decode(p, out);
        }
        self.release_held(); // before DECODE waits for an input buffer
        let data = TPtrC8::new(&p.data);
        let (lo, hi) = neovideo::split_pts(p.pts_us);
        let mut a = TIpcArgs::new();
        a.desc8(0, &data).int(1, lo).int(2, hi);
        if let Err(e) = self.s.send_receive(op::DECODE, &a) {
            self.fall_back(e);
            return;
        }
        loop {
            match self.next(false, out) {
                Ok(true) => {}
                Ok(false) | Err(END) => return,
                Err(e) => {
                    self.fall_back(e);
                    return;
                }
            }
        }
    }

    fn flush(&mut self, out: &mut Vec<Pic>) {
        if let Some(s) = &mut self.soft {
            return s.flush(out);
        }
        if self.s.send_receive(op::DRAIN, &TIpcArgs::new()).is_err() {
            return;
        }
        while let Ok(true) = self.next(true, out) {}
    }

    fn reset(&mut self) {
        if let Some(s) = &mut self.soft {
            return s.reset();
        }
        if let Err(e) = self.s.send_receive(op::FLUSH, &TIpcArgs::new()) {
            self.fall_back(e);
        }
    }
}
