// SPDX-License-Identifier: Apache-2.0
//! WB7d: H.264 through rust_h264's `ThreadedDecoder` (pictures decode on two threads at once, output bit-identical to
//! the serial `OrderedDecoder` that `neo-format-media` uses). It starts a thread per picture, which P.I.P.S. may make
//! dear, so it is on only while the file `C:/neowebe.h264mt` exists: the phone measures both.

use std::sync::OnceLock;

use neo_format_media::av::video::{self, Frame, VideoDecode};
use neo_format_media::av::{Codec, Packet, Track};
use rust_h264::decoder::{ChromaFormat, Frame as H264Frame};
use rust_h264::threading::ThreadedDecoder;

use crate::gpu::Pic;

/// The pictures decoding at once.
const THREADS: usize = 2;

fn threaded() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let on = cfg!(target_os = "symbian") && std::path::Path::new("C:/neowebe.h264mt").exists();
        if on {
            log::warn!("media: H.264 on {THREADS} threads");
        }
        on
    })
}

/// A track's decoder as the video thread drives it: pictures in memory, or (GL4) Venus's own for the GPU.
pub trait Decode {
    fn decode(&mut self, p: &Packet, out: &mut Vec<Pic>);
    /// The end of the stream: the pictures still held.
    fn flush(&mut self, out: &mut Vec<Pic>);
    /// A seek: everything queued is dropped.
    fn reset(&mut self);
}

/// A decoder of pictures in memory.
pub(crate) struct Soft(pub Box<dyn VideoDecode>, Vec<Frame>);

impl Soft {
    pub(crate) fn new(d: Box<dyn VideoDecode>) -> Self {
        Soft(d, Vec::new())
    }
}

impl Decode for Soft {
    fn decode(&mut self, p: &Packet, out: &mut Vec<Pic>) {
        let _ = self.0.decode(p, &mut self.1);
        out.extend(self.1.drain(..).map(Pic::Cpu));
    }

    fn flush(&mut self, out: &mut Vec<Pic>) {
        self.0.flush(&mut self.1);
        out.extend(self.1.drain(..).map(Pic::Cpu));
    }

    fn reset(&mut self) {
        self.0.reset();
    }
}

/// The track's decoder: Venus (hardware) if VENUSD takes it, threaded H.264 when switched on, else
/// `neo-format-media`'s.
pub fn decoder(t: &Track) -> neo_format_media::Result<Box<dyn Decode>> {
    // WB10h: Venus first when VENUSD serves NeoVideo
    #[cfg(target_os = "symbian")]
    if let Some(d) = crate::venus::open(t) {
        return Ok(d);
    }
    if t.codec == Codec::H264 && threaded() {
        return Ok(Box::new(Soft::new(Box::new(H264Mt::new(&t.config)?))));
    }
    Ok(Box::new(Soft::new(video::decoder(t)?)))
}

/// `neo-format-media`'s `H264` (avcC: length-prefixed NAL units, parameter sets in the config) on `ThreadedDecoder`.
struct H264Mt {
    d: ThreadedDecoder<i64>,
    config: Vec<u8>,
    len: usize,
}

impl H264Mt {
    fn new(config: &[u8]) -> neo_format_media::Result<Self> {
        let len = rust_h264::nal::parse_avcc_config(config)
            .map_err(|_| neo_format_media::Error::Corrupt)?
            .length_size;
        let mut h = Self {
            d: ThreadedDecoder::new(THREADS),
            config: config.into(),
            len,
        };
        h.reset();
        Ok(h)
    }

    fn take(f: H264Frame, pts_us: i64) -> Option<Frame> {
        if f.bit_depth != 8 || f.chroma_format != ChromaFormat::Yuv420 {
            return None;
        }
        let (y_stride, uv_stride) = (f.width as usize, f.chroma_width() as usize);
        Some(Frame {
            width: f.width,
            height: f.height,
            y: f.y,
            u: f.u,
            v: f.v,
            y_stride,
            uv_stride,
            pts_us,
        })
    }
}

impl VideoDecode for H264Mt {
    fn decode(&mut self, p: &Packet, out: &mut Vec<Frame>) -> neo_format_media::Result<()> {
        for nal in rust_h264::nal::parse_avcc(&p.data, self.len) {
            if let Ok(frames) = self.d.decode_nal_with_meta(&nal, p.pts_us) {
                out.extend(frames.into_iter().filter_map(|(f, pts)| Self::take(f, pts)));
            }
        }
        Ok(())
    }

    fn flush(&mut self, out: &mut Vec<Frame>) {
        out.extend(
            self.d
                .flush_with_meta()
                .into_iter()
                .filter_map(|(f, pts)| Self::take(f, pts)),
        );
    }

    fn reset(&mut self) {
        let c = rust_h264::nal::parse_avcc_config(&self.config).ok();
        // the stream's reorder depth (VUI), else the spec's worst case, as neo-format-media's
        let depth = c
            .as_ref()
            .and_then(|c| c.sps_nals.first())
            .and_then(|n| rust_h264::nal::parse_sps_info(n).ok())
            .and_then(|i| i.max_reorder_frames)
            .map_or(16, |r| r as usize);
        self.d = ThreadedDecoder::with_max_depth(THREADS, depth);
        if let Some(c) = c {
            for nal in c.sps_nals.iter().chain(&c.pps_nals) {
                let _ = self.d.decode_nal_with_meta(nal, 0);
            }
        }
    }
}
