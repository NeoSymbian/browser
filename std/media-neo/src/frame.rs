// SPDX-License-Identifier: Apache-2.0
//! Decoded pictures (8-bit 4:2:0) to the BGRA8 `VideoFrame`s Servo's media frame renderer takes (inline video, through
//! WebRender). Files' `yuv::draw` converts; alpha is set to opaque (the renderer's image isn't flagged opaque).

use std::sync::Arc;

use neo_format_media::av::video::Frame;
use neo_format_media::av::yuv::{self, Turn};
use servo_media_player::video::{Buffer, VideoFrame, VideoFrameData};

struct Bgra(Arc<Vec<u8>>);

impl Buffer for Bgra {
    fn to_vec(&self) -> Option<VideoFrameData> {
        Some(VideoFrameData::Raw(self.0.clone()))
    }
}

/// A BGRA8 pixel, opaque: `yuv::draw` writes the frame's bytes in one pass.
#[derive(Clone, Copy)]
#[repr(transparent)]
struct Px4([u8; 4]);

impl yuv::Px for Px4 {
    #[inline(always)]
    fn from_xrgb(v: u32) -> Self {
        // XRGB as a little-endian u32 is B, G, R, X in memory: BGRA once X is 0xff
        Px4((v | 0xff00_0000).to_le_bytes())
    }
}

/// The picture at its own size.
pub fn bgra(f: &Frame) -> Option<VideoFrame> {
    let (w, h) = (f.width, f.height);
    if w == 0 || h == 0 {
        return None;
    }
    let mut px = vec![Px4([0; 4]); w as usize * h as usize];
    yuv::draw(f, Turn::None, &mut px, w as usize, w, h);
    let mut px = std::mem::ManuallyDrop::new(px);
    // SAFETY: `Px4` is four `u8`s (`repr(transparent)`, align 1), so the allocation is a valid `Vec<u8>` of four
    // times the length and capacity, freed with the same layout.
    let bytes = unsafe {
        Vec::from_raw_parts(
            px.as_mut_ptr().cast::<u8>(),
            px.len() * 4,
            px.capacity() * 4,
        )
    };
    VideoFrame::new(w as i32, h as i32, Arc::new(Bgra(Arc::new(bytes))))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn white_is_opaque_white_bgra() {
        let f = Frame {
            width: 2,
            height: 2,
            y: vec![235; 4],
            u: vec![128],
            v: vec![128],
            y_stride: 2,
            uv_stride: 1,
            pts_us: 0,
        };
        let v = bgra(&f).unwrap();
        assert_eq!((v.get_width(), v.get_height()), (2, 2));
        assert_eq!(*v.get_data(), vec![255u8; 16]);
    }
}
