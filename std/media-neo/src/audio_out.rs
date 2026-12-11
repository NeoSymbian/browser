// SPDX-License-Identifier: Apache-2.0
//! Sound output behind a trait: NeoAudio (AUDIOD) on the phone, a real-time null device on the host and in tests.
//! An output belongs to the thread that opened it (a NeoAudio session is thread-bound), so it is opened there.

use std::sync::Arc;
use std::time::{Duration, Instant};

pub trait AudioOut {
    /// Queues interleaved signed 16-bit frames; blocks while the output's queue is full (the flow control).
    fn write(&mut self, pcm: &[i16]) -> Result<(), String>;
    /// Frames the output has consumed since it opened; never goes back.
    fn played(&mut self) -> u64;
    fn pause(&mut self, paused: bool);
    /// Drops what is queued and not played yet.
    fn flush(&mut self);
    /// 0.0 ..= 1.0
    fn set_volume(&mut self, volume: f64);
    /// How long after being consumed a frame is heard.
    fn latency_us(&self) -> i64 {
        0
    }
}

/// Opens an output for `rate` Hz and `channels` (1 or 2), on the calling thread.
pub type OpenAudio = Arc<dyn Fn(u32, u8) -> Result<Box<dyn AudioOut>, String> + Send + Sync>;

/// The platform's output: NeoAudio on NeoSymbian, [`NullOut`] elsewhere.
pub fn platform() -> OpenAudio {
    #[cfg(target_os = "symbian")]
    return Arc::new(|rate, channels| {
        neo::NeoAudioOut::open(rate, channels).map(|o| Box::new(o) as Box<dyn AudioOut>)
    });
    #[cfg(not(target_os = "symbian"))]
    Arc::new(|rate, channels| Ok(Box::new(NullOut::new(rate, channels)) as Box<dyn AudioOut>))
}

/// A device that consumes frames in real time and throws them away, with NeoAudio's 250 ms queue.
pub struct NullOut {
    rate: u32,
    channels: u8,
    written: u64,
    /// Frames played when `since` was taken; `since` is `None` while paused.
    base: u64,
    since: Option<Instant>,
}

impl NullOut {
    pub fn new(rate: u32, channels: u8) -> Self {
        NullOut {
            rate: rate.max(1),
            channels: channels.max(1),
            written: 0,
            base: 0,
            since: Some(Instant::now()),
        }
    }
}

impl AudioOut for NullOut {
    fn write(&mut self, pcm: &[i16]) -> Result<(), String> {
        self.played();
        self.written += (pcm.len() / self.channels as usize) as u64;
        let queue = u64::from(self.rate) / 4;
        while self.since.is_some() && self.written - self.played() > queue {
            std::thread::sleep(Duration::from_millis(5));
        }
        Ok(())
    }

    fn played(&mut self) -> u64 {
        let Some(since) = self.since else {
            return self.base;
        };
        let p = self.base + (since.elapsed().as_secs_f64() * f64::from(self.rate)) as u64;
        if p >= self.written {
            // ran dry: playing restarts when frames come
            self.base = self.written;
            self.since = Some(Instant::now());
            return self.written;
        }
        p
    }

    fn pause(&mut self, paused: bool) {
        if paused {
            self.base = self.played();
            self.since = None;
        } else if self.since.is_none() {
            self.since = Some(Instant::now());
        }
    }

    fn flush(&mut self) {
        self.written = self.played();
    }

    fn set_volume(&mut self, _: f64) {}
}

#[cfg(target_os = "symbian")]
mod neo {
    use super::AudioOut;
    use e32::ipc::{Session, TIpcArgs, TVersion};
    use e32::sys::{TPtr8, TPtrC8};
    use neoaudio::{Info, op};

    /// A 1.0/1.1 AUDIOD's count has no time: Files' guess of what follows it (video-sync.md).
    const LATENCY_US: i64 = 160_000;

    /// One NeoAudio stream (neohw `neoaudio`: OPEN, WRITE, PAUSE, STOP, VOLUME, INFO).
    pub struct NeoAudioOut {
        s: Session,
        bytes: Vec<u8>,
        rate: u32,
        /// The last INFO (1.2: `dsp_frames` not heard yet when the count was taken at fast counter `at`).
        info: Option<Info>,
    }

    impl NeoAudioOut {
        pub fn open(rate: u32, channels: u8) -> Result<Self, String> {
            let (major, minor, build) = neoaudio::VERSION;
            let version = TVersion {
                major: major as u8,
                minor: minor as u8,
                build: build as u16,
            };
            let s = Session::connect(neoaudio::NAME, version)
                .map_err(|e| format!("NeoAudio connect {e}"))?;
            let mut a = TIpcArgs::new();
            a.int(0, rate as i32).int(1, i32::from(channels)).int(2, 0);
            s.send_receive(op::OPEN, &a)
                .map_err(|e| format!("NeoAudio OPEN {rate} Hz x{channels}: {e}"))?;
            Ok(NeoAudioOut {
                s,
                bytes: Vec::new(),
                rate: rate.max(1),
                info: None,
            })
        }

        fn call(&self, o: i32, v: i32) {
            let mut a = TIpcArgs::new();
            a.int(0, v);
            let _ = self.s.send_receive(o, &a);
        }
    }

    impl AudioOut for NeoAudioOut {
        fn write(&mut self, pcm: &[i16]) -> Result<(), String> {
            self.bytes.clear();
            self.bytes.extend(pcm.iter().flat_map(|s| s.to_le_bytes()));
            let des = TPtrC8::new(&self.bytes);
            let mut a = TIpcArgs::new();
            a.desc8(0, &des);
            match self.s.send_receive(op::WRITE, &a) {
                Ok(_) | Err(neoaudio::err::CANCEL) => Ok(()),
                Err(e) => Err(format!("NeoAudio WRITE {e}")),
            }
        }

        fn played(&mut self) -> u64 {
            let mut b = [0u8; Info::SIZE];
            let mut des = TPtr8::new(&mut b);
            let mut a = TIpcArgs::new();
            a.des8(0, &mut des);
            self.info = match self.s.send_receive(op::INFO, &a) {
                Ok(_) => Info::from_bytes(&b),
                Err(_) => None,
            };
            self.info.map_or(0, |i| i.frames)
        }

        fn pause(&mut self, paused: bool) {
            self.call(op::PAUSE, i32::from(paused));
        }

        fn flush(&mut self) {
            self.call(op::STOP, 0);
        }

        fn set_volume(&mut self, volume: f64) {
            self.call(op::VOLUME, (volume.clamp(0.0, 1.0) * 100.0).round() as i32);
        }

        /// WB7d: the ADSP's frames not heard yet at the count, less the time since it (NeoAudio 1.2); Files' guess
        /// for an older AUDIOD (`at` 0).
        fn latency_us(&self) -> i64 {
            let hz = e32::time::fast_counter_hz();
            match self.info {
                Some(i) if i.at != 0 && hz != 0 => {
                    let since =
                        e32::time::fast_counter().wrapping_sub(i.at) as i64 * 1_000_000 / hz as i64;
                    (i64::from(i.dsp_frames) * 1_000_000 / i64::from(self.rate) - since).max(0)
                }
                _ => LATENCY_US,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn null_out_plays_in_real_time_and_pauses() {
        let mut o = NullOut::new(1000, 1);
        o.write(&[0; 100]).unwrap();
        std::thread::sleep(Duration::from_millis(30));
        let p = o.played();
        assert!((20..=100).contains(&p), "{p}");
        o.pause(true);
        let held = o.played();
        std::thread::sleep(Duration::from_millis(20));
        assert_eq!(o.played(), held);
        o.flush();
        o.pause(false);
        std::thread::sleep(Duration::from_millis(20));
        // flushed: nothing left to play
        assert_eq!(o.played(), held);
    }
}
