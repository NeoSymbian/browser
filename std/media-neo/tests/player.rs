// SPDX-License-Identifier: Apache-2.0
//! The backend end to end on the host: players made by `NeoBackend`, driven as HTMLMediaElement drives them (a fake
//! element answers NeedData, SeekData and EnoughData), pictures to a counting renderer, sound to a counting output.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use media_neo::NeoBackend;
use media_neo::audio_out::{AudioOut, NullOut};
use servo_base::generic_channel::GenericCallback;
use servo_media::{Backend, ClientContextId};
use servo_media_player::context::{GlApi, GlContext, NativeDisplay, PlayerGLContext};
use servo_media_player::video::{VideoFrame, VideoFrameRenderer};
use servo_media_player::{Player, PlayerEvent, StreamType};

fn clip(path: &str) -> Vec<u8> {
    std::fs::read(format!("{}/{path}", env!("CARGO_MANIFEST_DIR"))).unwrap()
}

fn page_clip(name: &str) -> Vec<u8> {
    clip(&format!("../webengine/pages/{name}"))
}

#[derive(Default)]
struct Seen {
    frames: AtomicUsize,
    samples: AtomicUsize,
    size: Mutex<(i32, i32)>,
}

struct Renderer(Arc<Seen>);

impl VideoFrameRenderer for Renderer {
    fn render(&mut self, f: VideoFrame) {
        assert_eq!(
            f.get_data().len(),
            (f.get_width() * f.get_height() * 4) as usize
        );
        *self.0.size.lock().unwrap() = (f.get_width(), f.get_height());
        self.0.frames.fetch_add(1, Ordering::Relaxed);
        // the page is painted at once: the next picture may go (the inline path waits for a paint)
        media_neo::painted();
    }
}

struct Sound(Arc<Seen>, NullOut);

impl AudioOut for Sound {
    fn write(&mut self, pcm: &[i16]) -> Result<(), String> {
        self.0.samples.fetch_add(pcm.len(), Ordering::Relaxed);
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

struct NoGl;

impl PlayerGLContext for NoGl {
    fn get_gl_context(&self) -> GlContext {
        GlContext::Unknown
    }
    fn get_native_display(&self) -> NativeDisplay {
        NativeDisplay::Unknown
    }
    fn get_gl_api(&self) -> GlApi {
        GlApi::None
    }
}

struct Rig {
    player: Arc<Mutex<dyn Player>>,
    events: Receiver<PlayerEvent>,
    seen: Arc<Seen>,
    _backend: NeoBackend,
}

fn rig() -> Rig {
    let seen = Arc::new(Seen::default());
    let s2 = seen.clone();
    let backend = NeoBackend::new(Arc::new(move |rate, ch| {
        Ok(Box::new(Sound(s2.clone(), NullOut::new(rate, ch))) as Box<dyn AudioOut>)
    }));
    let (tx, events) = mpsc::channel();
    let cb = GenericCallback::new(move |e: Result<PlayerEvent, _>| {
        if let Ok(e) = e {
            let _ = tx.send(e);
        }
    })
    .unwrap();
    let player = backend.create_player(
        &ClientContextId::build(1, 1),
        StreamType::Seekable,
        cb,
        Some(Arc::new(Mutex::new(Renderer(seen.clone())))),
        None,
        Box::new(NoGl),
    );
    Rig {
        player,
        events,
        seen,
        _backend: backend,
    }
}

/// What the element got, for the checks.
#[derive(Default)]
struct Log {
    seek_data: Vec<u64>,
    seek_done: Vec<f64>,
    positions: Vec<f64>,
    size: Option<(u32, u32)>,
    duration: Option<f64>,
    ended: bool,
    errors: Vec<String>,
    inits: usize,
    appended: Vec<Result<Vec<std::ops::Range<f64>>, String>>,
}

/// HTMLMediaElement's side of a progressive load: a fetch from offset 0, pushed while the player wants data; each
/// SeekData restarts it. With `piece`, each fetch brings only that many bytes and ends (an out-of-order server).
fn element(
    r: &Rig,
    data: &[u8],
    piece: Option<usize>,
    until: impl Fn(&Log) -> bool,
    secs: u64,
) -> Log {
    let mut log = Log::default();
    let p = r.player.clone();
    {
        let p = p.lock().unwrap();
        p.set_seekable(true).unwrap();
        p.set_input_size(data.len() as u64).unwrap();
    }
    let (mut pos, mut fetch_end, mut open, mut backoff) =
        (0usize, piece.unwrap_or(data.len()), false, false);
    let mut eos_sent = false;
    let deadline = Instant::now() + Duration::from_secs(secs);
    while Instant::now() < deadline && !until(&log) {
        while let Ok(e) = r.events.try_recv() {
            match e {
                PlayerEvent::NeedData => open = true,
                PlayerEvent::EnoughData => backoff = true,
                PlayerEvent::SeekData(at, lock) => {
                    log.seek_data.push(at);
                    pos = at as usize;
                    fetch_end = piece.map_or(data.len(), |n| (pos + n).min(data.len()));
                    (open, backoff, eos_sent) = (false, false, false);
                    lock.unlock(true);
                }
                PlayerEvent::SeekDone(t) => log.seek_done.push(t),
                PlayerEvent::PositionChanged(t) => log.positions.push(t),
                PlayerEvent::MetadataUpdated(m) => log.size = Some((m.width, m.height)),
                PlayerEvent::DurationChanged(d) => log.duration = d.map(|d| d.as_secs_f64()),
                PlayerEvent::EndOfStream => log.ended = true,
                PlayerEvent::Error(e) => log.errors.push(e),
                PlayerEvent::MseInitSegment(..) => log.inits += 1,
                PlayerEvent::MseAppendDone(_, r) => log.appended.push(r),
                _ => {}
            }
        }
        if open && !backoff && pos < fetch_end {
            let n = (fetch_end - pos).min(16 * 1024);
            p.lock()
                .unwrap()
                .push_data(data[pos..pos + n].to_vec())
                .unwrap();
            pos += n;
        } else if open && pos >= fetch_end && !eos_sent {
            p.lock().unwrap().end_of_stream().unwrap();
            eos_sent = true;
        } else {
            thread::sleep(Duration::from_millis(5));
        }
    }
    log
}

fn frames(r: &Rig) -> usize {
    r.seen.frames.load(Ordering::Relaxed)
}

fn play_progressive(name: &str, data: Vec<u8>) {
    let r = rig();
    // the metadata, and the first picture shown while paused
    let log = element(&r, &data, None, |l| l.size.is_some(), 10);
    assert_eq!(log.size, Some((320, 180)), "{name}");
    assert!(
        log.duration.is_some_and(|d| (3.9..4.2).contains(&d)),
        "{name}: {:?}",
        log.duration
    );
    thread::sleep(Duration::from_millis(300));
    assert_eq!(frames(&r), 1, "{name}: the preroll picture");
    assert_eq!(*r.seen.size.lock().unwrap(), (320, 180));
    // play 1.2 s: about 30 pictures at 25 fps, and sound
    r.player.lock().unwrap().play().unwrap();
    let log = element(&r, &data, None, |_| false, 1);
    thread::sleep(Duration::from_millis(200));
    let n = frames(&r);
    assert!((20..=40).contains(&n), "{name}: {n} pictures in 1.2 s");
    assert!(
        r.seen.samples.load(Ordering::Relaxed) > 30_000,
        "{name}: no sound"
    );
    assert!(
        log.positions.windows(2).all(|w| w[0] <= w[1]),
        "{name}: {:?}",
        log.positions
    );
    assert!(
        log.positions
            .last()
            .is_some_and(|&p| (0.6..1.6).contains(&p)),
        "{name}: {:?}",
        log.positions
    );
    // seek near the end, then it ends
    r.player.lock().unwrap().seek(3.5).unwrap();
    let log = element(&r, &data, None, |l| l.ended, 5);
    assert_eq!(log.seek_done, vec![3.5], "{name}");
    assert!(log.ended, "{name}: no EndOfStream");
    assert!(log.errors.is_empty(), "{name}: {:?}", log.errors);
}

#[test]
fn progressive_mp4_h264_aac() {
    play_progressive("clip.mp4", page_clip("clip.mp4"));
}

/// WB10l: at 2× the position runs twice as fast, sound and pictures go on, and nothing goes back.
#[test]
fn plays_at_double_speed() {
    let data = page_clip("clip.webm");
    let r = rig();
    element(&r, &data, None, |l| l.size.is_some(), 10);
    {
        let p = r.player.lock().unwrap();
        p.play().unwrap();
        p.set_playback_rate(2.0).unwrap();
        assert_eq!(p.playback_rate(), 2.0);
        assert!(p.set_playback_rate(0.0).is_err());
    }
    let log = element(&r, &data, None, |_| false, 1);
    let last = *log.positions.last().unwrap();
    assert!((1.5..3.0).contains(&last), "{:?}", log.positions);
    assert!(
        log.positions.windows(2).all(|w| w[0] <= w[1]),
        "{:?}",
        log.positions
    );
    assert!(frames(&r) > 15, "{} pictures", frames(&r));
    assert!(r.seen.samples.load(Ordering::Relaxed) > 30_000, "no sound");
}

#[test]
fn progressive_webm_vp9_opus() {
    play_progressive("clip.webm", page_clip("clip.webm"));
}

/// moov at the end, served 8 KB a fetch: the reads go through SeekData, out of order.
#[test]
fn seek_data_fetches_out_of_order() {
    let data = clip("tests/data/clip-tail.mp4");
    let r = rig();
    r.player.lock().unwrap().play().unwrap();
    let log = element(&r, &data, Some(8 * 1024), |l| l.ended, 10);
    assert_eq!(log.size, Some((160, 90)));
    assert!(log.ended, "no EndOfStream");
    // the moov at the end first, then back to the samples
    assert!(log.seek_data.len() >= 3, "{:?}", log.seek_data);
    assert!(log.seek_data[0] > 20_000, "{:?}", log.seek_data);
    let n = frames(&r);
    assert!(n >= 30, "{n} pictures of 50");
    assert!(log.errors.is_empty(), "{:?}", log.errors);
}

fn mse_segments(name: &str) -> Vec<Vec<u8>> {
    let d = if name.ends_with(".webm") {
        page_clip(name)
    } else {
        clip(&format!("tests/data/{name}"))
    };
    if name.ends_with(".webm") {
        let mut cuts: Vec<usize> = d
            .windows(4)
            .enumerate()
            .filter(|(_, w)| *w == [0x1f, 0x43, 0xb6, 0x75])
            .map(|(i, _)| i)
            .collect();
        cuts.insert(0, 0);
        cuts.push(d.len());
        return cuts.windows(2).map(|w| d[w[0]..w[1]].to_vec()).collect();
    }
    // ftyp+moov, then each moof+mdat (the trailing mfra is left out)
    let mut out: Vec<Vec<u8>> = vec![Vec::new()];
    let mut i = 0;
    while i < d.len() {
        let size = u32::from_be_bytes(d[i..i + 4].try_into().unwrap()) as usize;
        match &d[i + 4..i + 8] {
            b"moof" => out.push(d[i..i + size].to_vec()),
            b"mfra" => {}
            _ => out.last_mut().unwrap().extend_from_slice(&d[i..i + size]),
        }
        i += size;
    }
    out
}

fn play_mse(name: &str, mime: &str) {
    let r = rig();
    let segs = mse_segments(name);
    {
        let p = r.player.lock().unwrap();
        p.mse_add_source_buffer(1, mime).unwrap();
        p.mse_append(1, segs[0].clone(), 0.0, 0.0..f64::INFINITY)
            .unwrap();
        p.mse_append(1, segs[1].clone(), 0.0, 0.0..f64::INFINITY)
            .unwrap();
        p.mse_set_duration(Some(4.0)).unwrap();
        p.play().unwrap();
    }
    let log = element_mse(&r, 1);
    assert_eq!(log.inits, 1, "{name}");
    assert_eq!(log.size, Some((320, 180)), "{name}");
    assert_eq!(log.appended.len(), 2, "{name}");
    let first = log.appended[1].as_ref().unwrap();
    assert_eq!(first.len(), 1, "{name}: {first:?}");
    // one segment (about 1 s) plays, then it waits for more
    let n = frames(&r);
    assert!((15..=35).contains(&n), "{name}: {n} pictures");
    // the rest, then the end of the stream: it plays to the end
    {
        let p = r.player.lock().unwrap();
        for s in &segs[2..] {
            p.mse_append(1, s.clone(), 0.0, 0.0..f64::INFINITY).unwrap();
        }
        p.mse_end_of_stream().unwrap();
        p.seek(3.2).unwrap();
    }
    let deadline = Instant::now() + Duration::from_secs(4);
    let mut log = Log::default();
    while Instant::now() < deadline && !log.ended {
        if let Ok(e) = r.events.recv_timeout(Duration::from_millis(50)) {
            match e {
                PlayerEvent::EndOfStream => log.ended = true,
                PlayerEvent::SeekDone(t) => log.seek_done.push(t),
                PlayerEvent::Error(e) => log.errors.push(e),
                _ => {}
            }
        }
    }
    assert_eq!(log.seek_done, vec![3.2], "{name}");
    assert!(log.ended, "{name}: no EndOfStream");
    assert!(log.errors.is_empty(), "{name}: {:?}", log.errors);
    let b = r.player.lock().unwrap().buffered();
    assert_eq!(b.len(), 1, "{name}: {b:?}");
}

fn element_mse(r: &Rig, secs: u64) -> Log {
    let mut log = Log::default();
    let deadline = Instant::now() + Duration::from_secs(secs);
    while Instant::now() < deadline {
        if let Ok(e) = r.events.recv_timeout(Duration::from_millis(20)) {
            match e {
                PlayerEvent::MseInitSegment(..) => log.inits += 1,
                PlayerEvent::MseAppendDone(_, r) => log.appended.push(r),
                PlayerEvent::MetadataUpdated(m) => log.size = Some((m.width, m.height)),
                PlayerEvent::Error(e) => log.errors.push(e),
                _ => {}
            }
        }
    }
    log
}

#[test]
fn mse_fmp4() {
    play_mse(
        "clip-frag.mp4",
        "video/mp4; codecs=\"avc1.4d400d, mp4a.40.2\"",
    );
}

#[test]
fn mse_webm() {
    play_mse("clip.webm", "video/webm; codecs=\"vp9, opus\"");
}

#[test]
fn can_play_type_through_the_backend() {
    let b = NeoBackend::new(media_neo::audio_out::platform());
    use servo_media::SupportsMediaType::*;
    assert_eq!(
        b.can_play_type("video/mp4; codecs=\"avc1.42E01E, mp4a.40.2\""),
        Probably
    );
    assert_eq!(b.can_play_type("video/webm; codecs=\"av01.0.05M.08\""), No);
}
