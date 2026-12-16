// SPDX-License-Identifier: Apache-2.0
//! The playback clock and the picture rules of video-sync.md, written fresh (Files' player is GPL and UI-bound).
//!
//! - **Audio master:** the audio thread publishes the position it computes from the output's played frames; between
//!   reports the clock runs on `Instant`, at most [`INTERPOLATE_MAX_US`] past the last report, so a stalled output
//!   stops it. Without sound (or once the sound has ended) the clock is the wall clock.
//! - It never goes backwards, except through [`Clock::reset`] (a seek).

use std::sync::Mutex;
use std::time::Instant;

/// How far past the audio thread's last report the clock runs on its own.
pub const INTERPOLATE_MAX_US: i64 = 100_000;

pub struct Clock {
    s: Mutex<State>,
}

struct State {
    /// The position at `at`.
    pos_us: i64,
    at: Instant,
    running: bool,
    /// Reports come from the audio thread: interpolation is capped.
    audio: bool,
    /// The last answer (it never goes back).
    floor_us: i64,
    /// The playback speed: media time per wall time.
    rate: f64,
}

impl Default for Clock {
    fn default() -> Self {
        Clock {
            s: Mutex::new(State {
                pos_us: 0,
                at: Instant::now(),
                running: false,
                audio: false,
                floor_us: i64::MIN,
                rate: 1.0,
            }),
        }
    }
}

impl Clock {
    pub fn now_us(&self) -> i64 {
        let mut s = self.s.lock().unwrap();
        let mut p = s.pos_us;
        if s.running {
            let e = (s.at.elapsed().as_micros() as f64 * s.rate) as i64;
            p += if s.audio {
                e.min(INTERPOLATE_MAX_US)
            } else {
                e
            };
        }
        p = p.max(s.floor_us);
        s.floor_us = p;
        p
    }

    /// The master's position now; `running` while it advances.
    pub fn set(&self, pos_us: i64, running: bool) {
        let mut s = self.s.lock().unwrap();
        s.pos_us = pos_us;
        s.at = Instant::now();
        s.running = running;
    }

    /// Starts or stops the clock where it is now.
    pub fn run(&self, running: bool) {
        let p = self.now_us();
        self.set(p, running);
    }

    /// Whether the audio thread drives it.
    pub fn set_audio_master(&self, audio: bool) {
        let p = self.now_us();
        let mut s = self.s.lock().unwrap();
        s.audio = audio;
        s.pos_us = p;
        s.at = Instant::now();
    }

    /// The playback speed (set before the seek that applies it).
    pub fn set_rate(&self, rate: f64) {
        let p = self.now_us();
        let mut s = self.s.lock().unwrap();
        s.pos_us = p;
        s.at = Instant::now();
        s.rate = rate;
    }

    /// A seek: the clock jumps to `pos_us`, stopped.
    pub fn reset(&self, pos_us: i64) {
        let mut s = self.s.lock().unwrap();
        s.pos_us = pos_us;
        s.at = Instant::now();
        s.running = false;
        s.floor_us = i64::MIN;
    }
}

/// What to do with the next decoded picture (video-sync.md section 2, ExoPlayer's thresholds).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verdict {
    /// Too early: wait this long and ask again.
    Hold(i64),
    Show,
    /// Late: not converted.
    Drop,
    /// Hopelessly late: drop it and every picture up to the next key frame.
    SkipToKey,
}

/// Shown up to this early (the conversion takes about that long; no timed display to hand it to).
pub const HOLD_US: i64 = 10_000;
/// A picture later than this is dropped...
pub const LATE_US: i64 = 30_000;
/// ... unless nothing was shown for this long (a freeze is worse than a late picture).
pub const FREEZE_US: i64 = 100_000;
/// Later than this: skip to the next key frame.
pub const VERY_LATE_US: i64 = 500_000;

/// `early_us`: the picture's time minus the clock (negative = late). `convert_us`: the recent worst conversion time.
/// `since_shown_us`: since the last picture went out (`None`: none since the start or seek).
pub fn verdict(early_us: i64, convert_us: i64, since_shown_us: Option<i64>) -> Verdict {
    let early = early_us - convert_us;
    if early > HOLD_US {
        return Verdict::Hold(early - HOLD_US);
    }
    let frozen = since_shown_us.is_none_or(|s| s >= FREEZE_US);
    if early < -VERY_LATE_US && !frozen {
        Verdict::SkipToKey
    } else if early < -LATE_US && !frozen {
        Verdict::Drop
    } else {
        Verdict::Show
    }
}

/// The highest of the last five conversion times (VLC's and ffplay's estimate).
#[derive(Default)]
pub struct Recent {
    v: [i64; 5],
    i: usize,
}

impl Recent {
    pub fn add(&mut self, us: i64) {
        self.v[self.i % 5] = us;
        self.i += 1;
    }

    pub fn high(&self) -> i64 {
        self.v.iter().copied().max().unwrap_or(0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::thread::sleep;
    use std::time::Duration;

    #[test]
    fn verdicts() {
        assert_eq!(verdict(80_000, 0, Some(0)), Verdict::Hold(70_000));
        assert_eq!(verdict(80_000, 20_000, Some(0)), Verdict::Hold(50_000));
        assert_eq!(verdict(5_000, 0, Some(0)), Verdict::Show);
        assert_eq!(verdict(-20_000, 0, Some(10_000)), Verdict::Show);
        assert_eq!(verdict(-40_000, 0, Some(10_000)), Verdict::Drop);
        // the conversion would make it late
        assert_eq!(verdict(-15_000, 20_000, Some(10_000)), Verdict::Drop);
        assert_eq!(verdict(-600_000, 0, Some(10_000)), Verdict::SkipToKey);
        // nothing shown for 100 ms (or since the seek): shown anyway
        assert_eq!(verdict(-600_000, 0, Some(150_000)), Verdict::Show);
        assert_eq!(verdict(-40_000, 0, None), Verdict::Show);
    }

    #[test]
    fn recent_keeps_the_high_of_five() {
        let mut r = Recent::default();
        for v in [5, 30, 7, 8, 9] {
            r.add(v);
        }
        assert_eq!(r.high(), 30);
        r.add(1);
        r.add(2); // 30 falls out
        assert_eq!(r.high(), 9);
    }

    #[test]
    fn runs_at_the_rate() {
        let c = Clock::default();
        c.reset(0);
        c.set_rate(2.0);
        c.run(true);
        sleep(Duration::from_millis(20));
        let t = c.now_us();
        assert!((40_000..300_000).contains(&t), "{t}");
    }

    #[test]
    fn wall_clock_runs_and_stops() {
        let c = Clock::default();
        c.reset(1_000_000);
        assert_eq!(c.now_us(), 1_000_000);
        c.run(true);
        sleep(Duration::from_millis(20));
        let t = c.now_us();
        assert!((1_020_000..1_200_000).contains(&t), "{t}");
        c.run(false);
        let held = c.now_us();
        sleep(Duration::from_millis(10));
        assert_eq!(c.now_us(), held);
    }

    #[test]
    fn audio_clock_is_capped_and_never_goes_back() {
        let c = Clock::default();
        c.reset(0);
        c.set_audio_master(true);
        c.set(500_000, true);
        sleep(Duration::from_millis(150));
        // no report for 150 ms: it stops 100 ms past the last one
        let t = c.now_us();
        assert!((600_000..610_000).contains(&t), "{t}");
        // a report behind what was answered doesn't move it back
        c.set(550_000, true);
        assert!(c.now_us() >= t);
        // a seek may
        c.reset(100_000);
        assert_eq!(c.now_us(), 100_000);
    }
}
