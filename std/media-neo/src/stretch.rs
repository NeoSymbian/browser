// SPDX-License-Identifier: Apache-2.0
//! Playback speed with the pitch kept (WB10l): WSOLA. The output is built from 30 ms Hann-windowed pieces of the
//! input laid every 15 ms; each piece is taken `15 ms × speed` further into the input, nudged by up to 8 ms to where it
//! best continues the piece before (cross-correlation), so the waveform joins without clicks or a pitch change.

/// Stretches interleaved 16-bit sound by `1 / speed` in time.
pub struct Stretch {
    speed: f64,
    ch: usize,
    /// The piece's half length (the output hop), in frames.
    hs: usize,
    /// How far a piece may move from its nominal place, in frames.
    delta: usize,
    /// Hann window of `2 * hs`.
    win: Vec<f32>,
    /// Input not yet used, interleaved.
    buf: Vec<f32>,
    /// The next piece's nominal place in `buf`, in frames.
    nominal: f64,
    /// Where the last piece's natural continuation starts in `buf` (`None`: no piece yet).
    natural: Option<usize>,
    /// The last piece's second half, to add to the next one's first.
    tail: Vec<f32>,
}

impl Stretch {
    pub fn new(speed: f64, rate: u32, channels: u8) -> Stretch {
        let hs = (rate as usize * 15 / 1000).max(16);
        let win = (0..2 * hs)
            .map(|i| (0.5 - 0.5 * (std::f64::consts::PI * i as f64 / hs as f64).cos()) as f32)
            .collect();
        Stretch {
            speed,
            ch: channels.max(1) as usize,
            hs,
            delta: rate as usize * 8 / 1000,
            win,
            buf: Vec::new(),
            nominal: 0.0,
            natural: None,
            tail: vec![0.0; hs * channels.max(1) as usize],
        }
    }

    pub fn speed(&self) -> f64 {
        self.speed
    }

    /// Takes `pcm` and appends what it can already give to `out`.
    // shortcut: the last ~40 ms before the end of the stream stay inside (never flushed); fine for speech and music
    pub fn push(&mut self, pcm: &[i16], out: &mut Vec<i16>) {
        let (ch, hs) = (self.ch, self.hs);
        self.buf.extend(pcm.iter().map(|&s| f32::from(s)));
        loop {
            let frames = self.buf.len() / ch;
            let nominal = self.nominal as usize;
            let (lo, hi) = match self.natural {
                None => (nominal, nominal),
                Some(_) => (nominal.saturating_sub(self.delta), nominal + self.delta),
            };
            if hi + 2 * hs > frames || self.natural.is_some_and(|n| n + hs > frames) {
                return;
            }
            let at = match self.natural {
                None => nominal,
                Some(n) => self.best(lo, hi, n),
            };
            for i in 0..2 * hs {
                let w = self.win[i];
                for c in 0..ch {
                    let v = self.buf[(at + i) * ch + c] * w;
                    if i < hs {
                        let s = self.tail[i * ch + c] + v;
                        out.push(s.clamp(-32768.0, 32767.0) as i16);
                    } else {
                        self.tail[(i - hs) * ch + c] = v;
                    }
                }
            }
            self.natural = Some(at + hs);
            self.nominal += hs as f64 * self.speed;
            // what no later piece can reach any more
            let keep = (self.nominal as usize)
                .saturating_sub(self.delta)
                .min(at + hs);
            self.buf.drain(..keep * ch);
            self.nominal -= keep as f64;
            self.natural = self.natural.map(|n| n - keep);
        }
    }

    /// The place in `lo..=hi` whose first half best matches the half at `natural` (channels summed; every 2nd
    /// place, every 4th frame: the search costs about 2 M multiply-adds a second at 48 kHz).
    fn best(&self, lo: usize, hi: usize, natural: usize) -> usize {
        let ch = self.ch;
        let mono = |f: usize| -> f32 { self.buf[f * ch..f * ch + ch].iter().sum() };
        let refs: Vec<f32> = (0..self.hs).step_by(4).map(|i| mono(natural + i)).collect();
        let mut best = (f32::MIN, lo);
        for p in (lo..=hi).step_by(2) {
            let (mut dot, mut energy) = (0.0f32, 1.0f32);
            for (k, r) in refs.iter().enumerate() {
                let x = mono(p + k * 4);
                dot += x * r;
                energy += x * x;
            }
            let score = dot / energy.sqrt();
            if score > best.0 {
                best = (score, p);
            }
        }
        best.1
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tone(secs: f64, rate: u32) -> Vec<i16> {
        (0..(secs * rate as f64) as usize)
            .flat_map(|i| {
                let v = (8000.0
                    * (2.0 * std::f64::consts::PI * 440.0 * i as f64 / rate as f64).sin())
                    as i16;
                [v, v]
            })
            .collect()
    }

    /// Length in seconds and frequency of the left channel.
    fn measure(s: &[i16], rate: u32) -> (f64, f64) {
        let left: Vec<i16> = s.iter().step_by(2).copied().collect();
        let body = &left[rate as usize / 10..left.len() - rate as usize / 10];
        let crossings = body.windows(2).filter(|w| (w[0] < 0) != (w[1] < 0)).count() as f64;
        (
            left.len() as f64 / rate as f64,
            crossings / 2.0 / (body.len() as f64 / rate as f64),
        )
    }

    #[test]
    fn keeps_the_pitch_at_every_speed() {
        for speed in [0.5, 1.25, 1.5, 2.0] {
            let mut st = Stretch::new(speed, 48_000, 2);
            let mut out = Vec::new();
            // in uneven pieces, as the decoder gives them
            for piece in tone(4.0, 48_000).chunks(2 * 1021) {
                st.push(piece, &mut out);
            }
            let (secs, hz) = measure(&out, 48_000);
            let want = 4.0 / speed;
            assert!((secs - want).abs() < 0.1, "{speed}x: {secs} s, want {want}");
            assert!((435.0..445.0).contains(&hz), "{speed}x: {hz} Hz");
            // no clicks: the joins keep the tone's level (a bad join shows as a near-zero or doubled sample run)
            let peak = out.iter().map(|&x| x.unsigned_abs()).max().unwrap();
            assert!((7000..9000).contains(&peak), "{speed}x: peak {peak}");
        }
    }
}
