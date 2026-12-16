// SPDX-License-Identifier: Apache-2.0
//! WB10h: hardware video decoding (docs hardware/venus.md VN6): H.264 and VP9 through NeoVideo (VENUSD.EXE on Venus).
//! [`open`] gives `None` when VENUSD isn't running or busy, or the codec isn't one Venus takes: the caller decodes in
//! software. A session failing part-way hands over to software from the next key frame. Files has the same client
//! (files symbian/app/src/venus.rs) on its own e32.

use e32::ipc::{Session, TIpcArgs, TVersion};
use e32::sys::{TPtr8, TPtrC8};
use neo_format_media::av::video::{self, Frame, VideoDecode};
use neo_format_media::av::{Codec, Packet, Track};
use neovideo::{END, Picture, op};

const KERR_OVERFLOW: i32 = -9;

/// Venus's decoder for the track, if VENUSD takes it.
pub fn open(t: &Track) -> Option<Box<dyn VideoDecode>> {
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
    track: Track,
    /// the planes' sizes the last picture needed
    planes: (usize, usize),
    /// after a failed session: software from here on
    soft: Option<Box<dyn VideoDecode>>,
    /// the planes VENUSD writes into, kept between calls (Y is handed over with each picture)
    y: Vec<u8>,
    uv: Vec<u8>,
    /// microseconds in PICTURE and in splitting CbCr, pictures
    cost: (u64, u64, u32),
}

/// NeoVideo, starting VENUSD when it isn't running (it loads and boots Venus's firmware in about 1 s); Err(-1) when
/// it doesn't come up.
fn connect() -> Result<Session, i32> {
    let (major, minor, build) = neovideo::VERSION;
    let v = TVersion {
        major: major as u8,
        minor: minor as u8,
        build: build as u16,
    };
    if let Ok(s) = Session::connect(neovideo::NAME, v) {
        return Ok(s);
    }
    let p = e32::process::Process::spawn("VENUSD.EXE", "").map_err(|_| -1)?;
    p.resume();
    for _ in 0..40 {
        e32::time::sleep(100_000);
        if let Ok(s) = Session::connect(neovideo::NAME, v) {
            return Ok(s);
        }
        if p.exit_info().is_some() {
            break;
        }
    }
    Err(-1)
}

impl Venus {
    fn open(t: &Track) -> Result<Self, i32> {
        let c = match t.codec {
            Codec::H264 => neovideo::codec::H264,
            Codec::Vp9 => neovideo::codec::VP9,
            _ => return Err(-1),
        };
        let s = connect()?; // no VENUSD: quietly software
        let config = TPtrC8::new(&t.config);
        let mut a = TIpcArgs::new();
        a.int(0, c)
            .int(1, (t.width.min(0xffff) | t.height.min(0xffff) << 16) as i32)
            .desc8(2, &config);
        s.send_receive(op::OPEN, &a)?;
        let stride = (t.width as usize).div_ceil(128) * 128;
        Ok(Venus {
            s,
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
        self.soft = video::decoder(&self.track).ok();
    }

    /// One PICTURE: `Ok(true)` with a picture added to `out`, `Ok(false)` without one, `Err(END)` at the end.
    fn picture(&mut self, wait: bool, out: &mut Vec<Frame>) -> Result<bool, i32> {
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
                    out.push(frame(&p, y, &self.uv[..nuv]));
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

impl VideoDecode for Venus {
    fn decode(&mut self, p: &Packet, out: &mut Vec<Frame>) -> neo_format_media::Result<()> {
        if let Some(s) = &mut self.soft {
            return s.decode(p, out);
        }
        let data = TPtrC8::new(&p.data);
        let (lo, hi) = neovideo::split_pts(p.pts_us);
        let mut a = TIpcArgs::new();
        a.desc8(0, &data).int(1, lo).int(2, hi);
        if let Err(e) = self.s.send_receive(op::DECODE, &a) {
            self.fall_back(e);
            return Ok(());
        }
        loop {
            match self.picture(false, out) {
                Ok(true) => {}
                Ok(false) | Err(END) => return Ok(()),
                Err(e) => {
                    self.fall_back(e);
                    return Ok(());
                }
            }
        }
    }

    fn flush(&mut self, out: &mut Vec<Frame>) {
        if let Some(s) = &mut self.soft {
            return s.flush(out);
        }
        if self.s.send_receive(op::DRAIN, &TIpcArgs::new()).is_err() {
            return;
        }
        while let Ok(true) = self.picture(true, out) {}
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
