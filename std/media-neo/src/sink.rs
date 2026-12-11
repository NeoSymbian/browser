// SPDX-License-Identifier: Apache-2.0
//! WebAudio: the render thread's sink over the same [`AudioOut`] as the players (stereo 16-bit), and
//! `decodeAudioData` over Files' containers and decoders.

use std::collections::VecDeque;
use std::sync::mpsc::Sender;
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::Duration;

use neo_format_media::av::{self, sound};
use servo_media_audio::block::{Chunk, FRAMES_PER_BLOCK_USIZE};
use servo_media_audio::decoder::{
    AudioDecoder, AudioDecoderCallbacks, AudioDecoderError, AudioDecoderOptions,
};
use servo_media_audio::render_thread::{AudioRenderThreadMsg, SinkEosCallback};
use servo_media_audio::sink::{AudioSink, AudioSinkError};
use servo_media_streams::MediaSocket;

use crate::audio_out::{AudioOut, NullOut, OpenAudio};

/// Render quanta (128 frames) queued in the sink, on top of the output's own queue.
const BLOCKS_MAX: usize = 16;
/// Written to the output at once.
const BLOCKS_PER_WRITE: usize = 8;

#[derive(Default)]
struct Q {
    pcm: VecDeque<Vec<i16>>,
    rate: u32,
    render: Option<Sender<AudioRenderThreadMsg>>,
    playing: bool,
    stop: bool,
    started: bool,
}

struct Shared {
    q: Mutex<Q>,
    cv: Condvar,
    open: OpenAudio,
}

pub struct NeoSink {
    s: Arc<Shared>,
}

impl NeoSink {
    pub fn new(open: OpenAudio) -> Self {
        NeoSink {
            s: Arc::new(Shared {
                q: Mutex::new(Q::default()),
                cv: Condvar::new(),
                open,
            }),
        }
    }
}

impl Drop for NeoSink {
    fn drop(&mut self) {
        self.s.q.lock().unwrap().stop = true;
        self.s.cv.notify_all();
    }
}

impl AudioSink for NeoSink {
    fn init(&self, rate: f32, render: Sender<AudioRenderThreadMsg>) -> Result<(), AudioSinkError> {
        let mut q = self.s.q.lock().unwrap();
        q.rate = rate as u32;
        q.render = Some(render);
        if !q.started {
            q.started = true;
            let s = self.s.clone();
            thread::Builder::new()
                .name("webaudio-out".into())
                .spawn(move || output(s))
                .map_err(|e| AudioSinkError::Backend(e.to_string()))?;
        }
        Ok(())
    }

    fn init_stream(&self, _: u8, _: f32, _: Box<dyn MediaSocket>) -> Result<(), AudioSinkError> {
        Err(AudioSinkError::Backend("no MediaStream output".into()))
    }

    fn play(&self) -> Result<(), AudioSinkError> {
        self.s.q.lock().unwrap().playing = true;
        self.s.cv.notify_all();
        Ok(())
    }

    fn stop(&self) -> Result<(), AudioSinkError> {
        self.s.q.lock().unwrap().playing = false;
        self.s.cv.notify_all();
        Ok(())
    }

    fn has_enough_data(&self) -> bool {
        self.s.q.lock().unwrap().pcm.len() >= BLOCKS_MAX
    }

    fn push_data(&self, chunk: Chunk) -> Result<(), AudioSinkError> {
        let mut pcm = Vec::with_capacity(FRAMES_PER_BLOCK_USIZE * 2);
        match chunk.blocks.first() {
            Some(b) if !b.is_silence() => {
                let right = if b.chan_count() > 1 { 1 } else { 0 };
                for f in 0..FRAMES_PER_BLOCK_USIZE {
                    pcm.push(sample(b.data_chan_frame(f, 0)));
                    pcm.push(sample(b.data_chan_frame(f, right)));
                }
            }
            _ => pcm.resize(FRAMES_PER_BLOCK_USIZE * 2, 0),
        }
        self.s.q.lock().unwrap().pcm.push_back(pcm);
        self.s.cv.notify_all();
        Ok(())
    }

    fn set_eos_callback(&self, _: SinkEosCallback) {}
}

fn sample(v: f32) -> i16 {
    (v * 32767.0).clamp(-32768.0, 32767.0) as i16
}

fn output(s: Arc<Shared>) {
    let mut out: Option<Box<dyn AudioOut>> = None;
    let mut paused = false;
    loop {
        let (pcm, render, rate) = {
            let mut q = s.q.lock().unwrap();
            loop {
                if q.stop {
                    return;
                }
                if q.playing && !q.pcm.is_empty() {
                    break;
                }
                if !q.playing && !paused {
                    break;
                }
                q = s.cv.wait_timeout(q, Duration::from_millis(50)).unwrap().0;
            }
            let n = q.pcm.len().min(BLOCKS_PER_WRITE);
            let pcm: Vec<i16> = q.pcm.drain(..n).flatten().collect();
            (pcm, q.render.clone(), q.rate)
        };
        let o = out.get_or_insert_with(|| {
            (s.open)(rate, 2).unwrap_or_else(|e| {
                log::warn!("webaudio: {e}; playing silently");
                Box::new(NullOut::new(rate, 2))
            })
        });
        let playing = s.q.lock().unwrap().playing;
        if playing == paused {
            o.pause(!playing);
            paused = !playing;
        }
        if !pcm.is_empty() {
            let _ = o.write(&pcm);
        }
        if let Some(r) = render {
            let _ = r.send(AudioRenderThreadMsg::SinkNeedData);
        }
    }
}

/// `decodeAudioData`: the first sound track of an MP4 or WebM, at the context's rate, one buffer per channel.
pub struct NeoDecoder;

impl AudioDecoder for NeoDecoder {
    fn decode(
        &self,
        data: Vec<u8>,
        callbacks: AudioDecoderCallbacks,
        options: Option<AudioDecoderOptions>,
    ) {
        let rate = options.map_or(44_100.0, |o| o.sample_rate);
        let _ = thread::Builder::new()
            .name("webaudio-decode".into())
            .stack_size(1 << 20)
            .spawn(move || match decode_all(&data, f64::from(rate)) {
                Ok(channels) => {
                    callbacks.ready(channels.len() as u32);
                    for (i, c) in channels.into_iter().enumerate() {
                        callbacks.progress(Box::new(c), i as u32);
                    }
                    callbacks.eos();
                }
                Err(e) => callbacks.error(AudioDecoderError::Backend(e)),
            });
    }
}

/// shortcut: MP4/WebM sound only (Files' containers); WAV, MP3 and Ogg files are refused.
pub fn decode_all(data: &[u8], out_rate: f64) -> Result<Vec<Vec<f32>>, String> {
    let mut d = av::open(data).map_err(|e| format!("not a sound we read: {e:?}"))?;
    let a = av::pick(d.tracks()).1.ok_or("no sound track")?;
    let mut dec = sound::decoder(&d.tracks()[a]).map_err(|e| format!("{e:?}"))?;
    let mut pcm = Vec::new();
    while let Some(p) = d.next().map_err(|e| format!("{e:?}"))? {
        if p.track == a {
            let _ = dec.decode(&p, &mut pcm);
        }
    }
    let ch = dec.channels().max(1) as usize;
    let step = f64::from(dec.rate()) / out_rate;
    let frames = pcm.len() / ch;
    let n = (frames as f64 / step) as usize;
    // a linear resampler, as NeoAudio's
    Ok((0..ch)
        .map(|c| {
            let at = |i: usize| f32::from(pcm[i.min(frames - 1) * ch + c]) / 32768.0;
            (0..n)
                .map(|i| {
                    let x = i as f64 * step;
                    let (i0, fr) = (x as usize, (x - x.floor()) as f32);
                    at(i0) * (1.0 - fr) + at(i0 + 1) * fr
                })
                .collect()
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use servo_media_audio::block::Block;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct Count(Arc<AtomicUsize>, NullOut);

    impl AudioOut for Count {
        fn write(&mut self, pcm: &[i16]) -> Result<(), String> {
            self.0.fetch_add(pcm.len(), Ordering::Relaxed);
            self.1.write(pcm)
        }
        fn played(&mut self) -> u64 {
            self.1.played()
        }
        fn pause(&mut self, p: bool) {
            self.1.pause(p)
        }
        fn flush(&mut self) {
            self.1.flush()
        }
        fn set_volume(&mut self, _: f64) {}
    }

    #[test]
    fn the_sink_writes_blocks_and_asks_for_more() {
        let n = Arc::new(AtomicUsize::new(0));
        let n2 = n.clone();
        let sink = NeoSink::new(Arc::new(move |rate, ch| {
            Ok(Box::new(Count(n2.clone(), NullOut::new(rate, ch))) as Box<dyn AudioOut>)
        }));
        let (tx, rx) = std::sync::mpsc::channel();
        sink.init(48_000.0, tx).unwrap();
        sink.play().unwrap();
        let mut b = Block::for_channels_explicit(2);
        b.data_chan_mut(0).fill(0.5);
        for _ in 0..4 {
            sink.push_data(Chunk::new(b.clone())).unwrap();
        }
        assert!(matches!(
            rx.recv_timeout(Duration::from_secs(2)),
            Ok(AudioRenderThreadMsg::SinkNeedData)
        ));
        let want = 4 * FRAMES_PER_BLOCK_USIZE * 2;
        for _ in 0..100 {
            if n.load(Ordering::Relaxed) == want {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(n.load(Ordering::Relaxed), want);
        assert!(!sink.has_enough_data());
    }

    #[test]
    fn decode_audio_data_of_both_containers() {
        for (name, ch) in [("clip.mp4", 2), ("clip.webm", 2)] {
            let d = std::fs::read(format!(
                "{}/../webengine/pages/{name}",
                env!("CARGO_MANIFEST_DIR")
            ))
            .unwrap();
            let c = decode_all(&d, 44_100.0).unwrap();
            assert_eq!(c.len(), ch, "{name}");
            // 4 s at 44.1 kHz, give or take the codec's padding
            assert!(
                (170_000..185_000).contains(&c[0].len()),
                "{name}: {}",
                c[0].len()
            );
            assert!(c[0].iter().any(|s| s.abs() > 0.05), "{name}: silent");
        }
        assert!(decode_all(b"not media", 44_100.0).is_err());
    }
}
