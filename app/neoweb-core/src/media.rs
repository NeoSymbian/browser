// SPDX-License-Identifier: Apache-2.0
//! The full-screen video controls' numbers (`br2-video`, WB7c), and the engine's reading of its media script's line.

use alloc::format;
use alloc::string::String;
use neoweb_proto::Media;

/// The console line NEOWEBE's media script writes: `MARK playing pos_ms dur_ms buffered_ms volume`.
pub const MARK: &str = "neoweb:media ";

/// A time as the controls show it: `1:24`, `1:02:03`.
pub fn clock(ms: u32) -> String {
    let s = ms / 1000;
    if s >= 3600 {
        format!("{}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60)
    } else {
        format!("{}:{:02}", s / 60, s % 60)
    }
}

/// How far `ms` is into `dur_ms`, 0–1 (0 for a live stream).
pub fn fraction(ms: u32, dur_ms: u32) -> f32 {
    if dur_ms == 0 {
        0.0
    } else {
        (ms as f32 / dur_ms as f32).clamp(0.0, 1.0)
    }
}

/// The seek bar's touch, in thousandths of its width, as a position in `dur_ms`.
pub fn seek_ms(permille: i32, dur_ms: u32) -> u32 {
    (u64::from(dur_ms) * permille.clamp(0, 1000) as u64 / 1000) as u32
}

/// The video stopped by itself (it ended, or the page paused it) after `was_playing`: the full-screen controls come
/// back, as after their own Pause, so an ended video isn't left as a still picture with nothing to tap (WB9d).
pub fn stopped(was_playing: bool, now: Option<&Media>) -> bool {
    was_playing && !now.is_some_and(|m| m.playing)
}

/// The media script's line after [`MARK`], with the page's title and site; `None` if it is malformed.
pub fn report(line: &str, title: &str, domain: &str) -> Option<Media> {
    let mut n = line.split(' ').map(|v| v.parse::<u32>().ok());
    let mut next = || n.next().flatten();
    let m = Media {
        title: title.into(),
        domain: domain.into(),
        playing: next()? != 0,
        pos_ms: next()?,
        dur_ms: next()?,
        buffered_ms: next()?,
        volume: next()?.min(100) as u8,
    };
    n.next().is_none().then_some(m)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clocks() {
        assert_eq!(clock(0), "0:00");
        assert_eq!(clock(84_999), "1:24");
        assert_eq!(clock(222_000), "3:42");
        assert_eq!(clock(3_723_000), "1:02:03");
    }

    #[test]
    fn seek_bar() {
        assert_eq!(fraction(84_000, 222_000), 84.0 / 222.0);
        assert_eq!(fraction(5_000, 0), 0.0, "live");
        assert_eq!(fraction(300_000, 222_000), 1.0);
        assert_eq!(seek_ms(500, 222_000), 111_000);
        assert_eq!(seek_ms(-20, 222_000), 0);
        assert_eq!(seek_ms(1200, 222_000), 222_000);
        // a 10-hour stream doesn't overflow
        assert_eq!(seek_ms(1000, 36_000_000), 36_000_000);
    }

    #[test]
    fn reports() {
        let m = report(
            "1 84000 222000 137640 80",
            "Big Buck Bunny",
            "m.youtube.com",
        )
        .unwrap();
        assert!(m.playing);
        assert_eq!(
            (m.pos_ms, m.dur_ms, m.buffered_ms, m.volume),
            (84_000, 222_000, 137_640, 80)
        );
        assert_eq!(m.title, "Big Buck Bunny");
        assert_eq!(report("0 1 2 3 400", "", "").unwrap().volume, 100);
        assert!(report("1 2 3", "", "").is_none());
        assert!(report("1 2 3 4 5 6", "", "").is_none());
        assert!(report("1 -2 3 4 5", "", "").is_none());
    }

    #[test]
    fn an_end_brings_the_controls_back() {
        let playing = report("1 19000 20000 20000 100", "", "").unwrap();
        // media.js's line once the video ended (paused or ended: not playing), at its end
        let ended = report("0 20000 20000 20000 100", "", "").unwrap();
        assert!(stopped(playing.playing, Some(&ended)));
        assert!(stopped(true, None), "the media went away");
        assert!(!stopped(true, Some(&playing)), "still playing");
        assert!(
            !stopped(false, Some(&ended)),
            "a paused video's next report"
        );
        assert!(!stopped(false, Some(&playing)), "a replay");
    }
}
