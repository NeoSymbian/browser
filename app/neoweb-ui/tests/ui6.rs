// SPDX-License-Identifier: GPL-3.0-only
// UI6 (docs browser/ui-screens.md, WB7c): the full-screen video's controls over the engine's frame, board br2-video
// (720 x 360 dp, landscape, no chrome).
mod common;
use common::DP;
use slint::{Image, Rgb8Pixel, SharedPixelBuffer};

const ACCENT: u32 = 0x3d8bfd;
const W_DP: u32 = 720;
const H_DP: u32 = 360;

fn at(px: &[u32], x: f32, y: f32) -> u32 {
    px[((y * DP) as u32 * W_DP * 3 + (x * DP) as u32) as usize]
}

fn accent_xs(px: &[u32], y: f32) -> Vec<u32> {
    (0..W_DP * 3)
        .filter(|&x| at(px, x as f32 / DP, y) == ACCENT)
        .collect()
}

/// The board's picture: a dusk gradient at the engine's half size (NEOWEB asks for 1080 x 540 in full screen).
fn frame() -> Image {
    let (w, h) = (1080u32, 540u32);
    let mut b = SharedPixelBuffer::<Rgb8Pixel>::new(w, h);
    for (i, p) in b.make_mut_slice().iter_mut().enumerate() {
        let t = ((i as u32 % w) + (i as u32 / w)) as f32 / (w + h) as f32;
        let mix = |a: f32, b: f32| (a + (b - a) * t) as u8;
        *p = Rgb8Pixel::new(mix(28.0, 194.0), mix(42.0, 122.0), mix(68.0, 58.0));
    }
    Image::from_rgb8(b)
}

#[test]
fn ui6_board() {
    let s = common::app();
    let st = s.state();
    st.set_page(4);
    st.set_frame(frame());
    st.set_domain("video.example.org".into());

    // full screen without media (a page's own element): no controls, no chrome, the page fills the window
    st.set_fullscreen(true);
    let px = s.draw_wh(W_DP, H_DP);
    assert_eq!(s.ui.get_page_top_px(), 0);
    assert_eq!(s.ui.get_page_height_px(), (H_DP as f32 * DP) as i32);
    assert!(
        accent_xs(&px, 328.0).is_empty(),
        "no controls without media"
    );
    assert_ne!(
        at(&px, 20.0, 20.0),
        0x000000,
        "the picture under the header's place"
    );

    // br2-video: the board's state, playing, the controls just shown
    st.set_video_media(true);
    st.set_video_title("EKA2 boots on the Pixel 3a XL".into());
    st.set_video_domain("video.example.org".into());
    st.set_video_playing(true);
    st.set_video_time(neoweb_core::media::clock(84_000).into());
    st.set_video_total(neoweb_core::media::clock(222_000).into());
    st.set_video_played(neoweb_core::media::fraction(84_000, 222_000));
    st.set_video_buffered(0.62);
    let px = s.shoot_wh("br2-video", W_DP, H_DP);
    let played = accent_xs(&px, 328.0);
    assert!(!played.is_empty(), "the played part of the seek bar");

    // the centre button pauses, the bottom row's last button exits full screen, a seek bar tap seeks
    s.take_acts();
    s.tap(360.0, 180.0);
    s.tap(W_DP as f32 - 12.0 - 22.0, 328.0);
    let start = played[0] as f32 / DP;
    s.tap(start + 1.0, 328.0);
    let acts = s.take_acts();
    assert_eq!(acts[..2], [("video".into(), 1), ("video".into(), 4)]);
    assert_eq!(acts[2].0, "video-seek");
    assert!(
        (0..20).contains(&acts[2].1),
        "near the start: {}",
        acts[2].1
    );

    // 3 s later (the harness's clock steps 1 s a draw) they are gone while it plays; a tap brings them back
    for _ in 0..3 {
        s.settle();
    }
    let px = s.draw_wh(W_DP, H_DP);
    assert!(accent_xs(&px, 328.0).is_empty(), "hidden after 3 s");
    s.tap(360.0, 100.0);
    // paused, they stay (the pause arrives within the 3 s its own tap gives)
    st.set_video_playing(false);
    let px = s.draw_wh(W_DP, H_DP);
    assert!(!accent_xs(&px, 328.0).is_empty(), "a tap shows them");
    assert!(
        s.take_acts().is_empty(),
        "the tap that shows them does nothing else"
    );

    for _ in 0..4 {
        s.settle();
    }
    let px = s.draw_wh(W_DP, H_DP);
    assert!(
        !accent_xs(&px, 328.0).is_empty(),
        "paused: the controls stay"
    );
    s.tap(W_DP as f32 - 12.0 - 44.0 - 10.0 - 22.0, 328.0);
    assert_eq!(s.take_acts(), [("video".into(), 3)]);

    // leaving full screen brings the chrome back
    st.set_fullscreen(false);
    s.draw_at(common::GESTURES);
    assert!(s.ui.get_page_top_px() > 0);
}
