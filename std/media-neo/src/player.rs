// SPDX-License-Identifier: Apache-2.0
//! The `Player`: progressive (`push_data` into [`Cache`], a demux thread into [`Queues`]) or MSE ([`Mse`]), decided by
//! the first call that only one of them gets. Either way, a video thread and an audio thread pull coded frames from
//! the [`Feed`], and a control thread sends the position, keeps the media boost and finds the end.
//!
//! - **Video:** decode, hold or drop by [`clock::verdict`], convert to BGRA, `VideoFrameRenderer::render`,
//!   `VideoFrameUpdated`. After a start or seek the first picture at the target is shown even while paused.
//! - **Audio:** decode about 200 ms ahead, write 20 ms at a time (the output blocks while its queue is full) and
//!   publish the clock from the frames the output has played. No output (no AUDIOD): the wall clock runs the video.
//! - **Seeks** bump a generation; every thread drops what belongs to an older one. `SeekDone` goes when the first
//!   picture (or sound, without video) of the new generation is ready.

use std::collections::VecDeque;
use std::ops::Range;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use neo_format_media::av::{self, Kind, Track, sound};
use servo_media::MediaInstanceError;
use servo_media_player::metadata::Metadata;
use servo_media_player::video::{Buffer, VideoFrame, VideoFrameData, VideoFrameRenderer};
use servo_media_player::{PlaybackState, Player, PlayerError, PlayerEvent};
use servo_media_streams::registry::MediaStreamId;
use servo_media_traits::MediaInstance;

use crate::Events;
use crate::audio_out::{AudioOut, OpenAudio};
use crate::cache::{Cache, INTERRUPTED, Reader};
use crate::clock::{self, Clock, Recent, Verdict};
use crate::feed::{Coded, Feed, Next, Queues, index};
use crate::gpu::Pic;
use crate::mse::Mse;
use crate::platform;
use crate::stretch::Stretch;

/// Sound decoded ahead of the output.
const AUDIO_AHEAD_US: u64 = 200_000;
/// What one write to the output holds.
const AUDIO_CHUNK_US: u64 = 20_000;
/// `PositionChanged` while playing.
const POSITION_EVERY: Duration = Duration::from_millis(250);
/// Starving this long while playing: `Buffering`.
const BUFFERING_AFTER: Duration = Duration::from_millis(200);
const STACK: usize = 1 << 20;
/// The output's count standing still this long at the end: the sound is over (Files' rule).
const DRAIN_STUCK: Duration = Duration::from_millis(500);

pub(crate) struct Ctl {
    paused: bool,
    suspended: bool,
    stopped: bool,
    /// The seek generation, and where it starts.
    epoch: u64,
    target_us: i64,
    /// `SeekDone` not sent yet for this generation.
    seek_pending: bool,
    ended: bool,
    /// Each kind has given its last frame (this generation).
    done: [bool; 2],
    /// Whether there is a track of each kind (known once the media is open).
    has: [bool; 2],
    volume: f64,
    muted: bool,
    seekable: bool,
    rate: f64,
    duration: Option<f64>,
}

impl Ctl {
    fn playing(&self) -> bool {
        !self.paused && !self.suspended && !self.ended && !self.stopped
    }

    fn volume(&self) -> f64 {
        if self.muted { 0.0 } else { self.volume }
    }
}

pub(crate) struct Shared {
    ctl: Mutex<Ctl>,
    cv: Condvar,
    events: Events,
    clock: Clock,
    renderer: Option<Arc<Mutex<dyn VideoFrameRenderer>>>,
    open_audio: OpenAudio,
    cache: Arc<Cache>,
    queues: Arc<Queues>,
    mse: Arc<Mse>,
    feed: OnceLock<Arc<dyn Feed>>,
    starving: [AtomicBool; 2],
    /// [`crate::PAINTS`] when the last inline picture went to WebRender
    handed_at: AtomicU32,
    /// GL4: the external image this player's pictures show as (from the painter, at the first picture)
    gpu_id: OnceLock<Option<u64>>,
}

impl Drop for Shared {
    fn drop(&mut self) {
        if let Some(Some(id)) = self.gpu_id.get() {
            crate::gpu::forget(*id);
        }
    }
}

impl Shared {
    fn ctl(&self) -> MutexGuard<'_, Ctl> {
        self.ctl.lock().unwrap()
    }

    fn send(&self, e: PlayerEvent) {
        let _ = self.events.send(e);
    }

    /// Sleeps up to `d`, woken by any change of the controls.
    fn wait(&self, d: Duration) {
        let c = self.ctl();
        if !c.stopped {
            let _ = self.cv.wait_timeout(c, d);
        }
    }

    fn notify(&self) {
        self.cv.notify_all();
    }

    fn set_done(&self, kind: Kind, epoch: u64) {
        let mut c = self.ctl();
        if c.epoch == epoch {
            c.done[index(kind)] = true;
        }
        drop(c);
        self.notify();
    }

    /// The first frame of generation `epoch` is ready: `SeekDone`, and the wall clock starts if playing. Video
    /// answers when there is video, else audio.
    fn ready(&self, kind: Kind, epoch: u64) {
        let mut c = self.ctl();
        if c.epoch != epoch || !c.seek_pending || (kind == Kind::Audio && c.has[0]) {
            return;
        }
        c.seek_pending = false;
        let t = c.target_us;
        if c.playing() {
            self.clock.run(true);
        }
        drop(c);
        self.send(PlayerEvent::SeekDone(t as f64 / 1e6));
    }

    fn error(&self, msg: String) {
        log::warn!("media: {msg}");
        self.send(PlayerEvent::Error(msg));
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Progressive,
    Mse,
}

pub struct NeoPlayer {
    id: usize,
    s: Arc<Shared>,
    mode: OnceLock<Mode>,
}

impl NeoPlayer {
    pub(crate) fn new(
        id: usize,
        events: Events,
        renderer: Option<Arc<Mutex<dyn VideoFrameRenderer>>>,
        open_audio: OpenAudio,
    ) -> Self {
        let s = Arc::new(Shared {
            ctl: Mutex::new(Ctl {
                paused: true,
                suspended: false,
                stopped: false,
                epoch: 0,
                target_us: 0,
                seek_pending: false,
                ended: false,
                done: [false; 2],
                has: [true; 2],
                volume: 1.0,
                muted: false,
                seekable: true,
                rate: 1.0,
                duration: None,
            }),
            cv: Condvar::new(),
            cache: Cache::new(events.clone()),
            events,
            clock: Clock::default(),
            renderer,
            open_audio,
            queues: Arc::new(Queues::default()),
            mse: Arc::new(Mse::default()),
            feed: OnceLock::new(),
            starving: [AtomicBool::new(false), AtomicBool::new(false)],
            handed_at: AtomicU32::new(u32::MAX),
            gpu_id: OnceLock::new(),
        });
        NeoPlayer {
            id,
            s,
            mode: OnceLock::new(),
        }
    }

    /// Starts the threads the first time the mode is known; false if the player is in the other mode.
    fn start(&self, mode: Mode) -> bool {
        let m = *self.mode.get_or_init(|| {
            let feed: Arc<dyn Feed> = match mode {
                Mode::Progressive => self.s.queues.clone(),
                Mode::Mse => self.s.mse.clone(),
            };
            let _ = self.s.feed.set(feed);
            let spawn = |name: &str, f: fn(Arc<Shared>)| {
                let s = self.s.clone();
                let r = thread::Builder::new()
                    .name(name.into())
                    .stack_size(STACK)
                    .spawn(move || f(s));
                if let Err(e) = r {
                    self.s.error(format!("no thread {name}: {e}"));
                }
            };
            if mode == Mode::Progressive {
                spawn("media-demux", demux);
            }
            spawn("media-video", video_thread);
            spawn("media-audio", audio_thread);
            spawn("media-control", control);
            mode
        });
        m == mode
    }

    fn mse(&self) -> Result<&Mse, PlayerError> {
        if self.start(Mode::Mse) {
            Ok(&self.s.mse)
        } else {
            Err(PlayerError::Backend("not an MSE player".into()))
        }
    }

    fn progressive(&self) -> Result<(), PlayerError> {
        if self.start(Mode::Progressive) {
            Ok(())
        } else {
            Err(PlayerError::Backend(
                "an MSE player gets no push_data".into(),
            ))
        }
    }

    fn shutdown(&self) {
        self.s.ctl().stopped = true;
        self.s.notify();
        self.s.queues.stop();
        self.s.mse.stop();
        self.s.cache.close();
    }

    fn mse_metadata(&self) {
        let (w, h) = self.s.mse.video_size().unwrap_or((0, 0));
        let duration = self.s.ctl().duration;
        let m = Metadata {
            duration: duration
                .filter(|d| d.is_finite())
                .map(Duration::from_secs_f64),
            width: w,
            height: h,
            format: "MSE".into(),
            is_seekable: true,
            video_tracks: self.s.mse.track_names(Kind::Video),
            audio_tracks: self.s.mse.track_names(Kind::Audio),
            is_live: false,
            title: None,
        };
        self.s.send(PlayerEvent::MetadataUpdated(m));
    }
}

impl Drop for NeoPlayer {
    fn drop(&mut self) {
        self.shutdown();
    }
}

impl MediaInstance for NeoPlayer {
    fn get_id(&self) -> usize {
        self.id
    }

    fn mute(&self, val: bool) -> Result<(), MediaInstanceError> {
        self.set_mute(val).map_err(|_| MediaInstanceError)
    }

    fn suspend(&self) -> Result<(), MediaInstanceError> {
        self.s.ctl().suspended = true;
        self.s.clock.run(false);
        self.s.notify();
        Ok(())
    }

    fn resume(&self) -> Result<(), MediaInstanceError> {
        let mut c = self.s.ctl();
        c.suspended = false;
        if c.playing() && !c.seek_pending {
            self.s.clock.run(true);
        }
        drop(c);
        self.s.notify();
        Ok(())
    }
}

impl Player for NeoPlayer {
    fn play(&self) -> Result<(), PlayerError> {
        let mut c = self.s.ctl();
        c.paused = false;
        if c.playing() && !c.seek_pending {
            self.s.clock.run(true);
        }
        drop(c);
        self.s.notify();
        self.s
            .send(PlayerEvent::StateChanged(PlaybackState::Playing));
        Ok(())
    }

    fn pause(&self) -> Result<(), PlayerError> {
        self.s.ctl().paused = true;
        self.s.clock.run(false);
        self.s.notify();
        self.s
            .send(PlayerEvent::StateChanged(PlaybackState::Paused));
        Ok(())
    }

    fn paused(&self) -> bool {
        self.s.ctl().paused
    }

    fn can_resume(&self) -> bool {
        true
    }

    fn stop(&self) -> Result<(), PlayerError> {
        self.shutdown();
        Ok(())
    }

    fn seek(&self, time: f64) -> Result<(), PlayerError> {
        if !time.is_finite() || time < 0.0 {
            return Err(PlayerError::SeekOutOfRange);
        }
        let t = (time * 1e6) as i64;
        let epoch = {
            let mut c = self.s.ctl();
            c.epoch += 1;
            c.target_us = t;
            c.seek_pending = true;
            c.ended = false;
            c.done = [false; 2];
            c.epoch
        };
        self.s.clock.reset(t);
        self.s
            .starving
            .iter()
            .for_each(|f| f.store(false, Ordering::Relaxed));
        // the read in progress fails first; the demux thread clears this when it takes the seek
        self.s.cache.interrupt();
        if let Some(f) = self.s.feed.get() {
            f.seek(t, epoch);
        }
        self.s.notify();
        Ok(())
    }

    fn seekable(&self) -> Vec<Range<f64>> {
        let c = self.s.ctl();
        match c.duration {
            Some(d) if c.seekable && d.is_finite() => vec![0.0..d],
            _ => Vec::new(),
        }
    }

    fn set_mute(&self, muted: bool) -> Result<(), PlayerError> {
        self.s.ctl().muted = muted;
        self.s.notify();
        Ok(())
    }

    fn muted(&self) -> bool {
        self.s.ctl().muted
    }

    fn set_volume(&self, volume: f64) -> Result<(), PlayerError> {
        self.s.ctl().volume = volume.clamp(0.0, 1.0);
        self.s.notify();
        Ok(())
    }

    fn volume(&self) -> f64 {
        self.s.ctl().volume
    }

    fn set_input_size(&self, size: u64) -> Result<(), PlayerError> {
        self.progressive()?;
        self.s.cache.set_size(size);
        Ok(())
    }

    fn set_seekable(&self, seekable: bool) -> Result<(), PlayerError> {
        self.progressive()?;
        self.s.ctl().seekable = seekable;
        self.s.cache.set_seekable(seekable);
        // a new response: its data waits in the element until asked for
        self.s.send(PlayerEvent::NeedData);
        Ok(())
    }

    fn set_download_buffering_enabled(&self, _: bool) -> Result<(), PlayerError> {
        Ok(())
    }

    fn set_playback_rate(&self, rate: f64) -> Result<(), PlayerError> {
        // WB10l: the speed menu's range, with room; 0 and negative speeds are not played
        if !(0.25..=4.0).contains(&rate) {
            return Err(PlayerError::Backend(format!(
                "playback rate {rate} not supported"
            )));
        }
        {
            let mut c = self.s.ctl();
            if (c.rate - rate).abs() < 1e-3 {
                return Ok(());
            }
            c.rate = rate;
        }
        self.s.clock.set_rate(rate);
        // the sound already decoded and queued is at the old speed: start again from here (Servo asked for no seek,
        // so it ignores the SeekDone)
        if self.s.feed.get().is_some() {
            self.seek(self.s.clock.now_us().max(0) as f64 / 1e6)?;
        }
        Ok(())
    }

    fn playback_rate(&self) -> f64 {
        self.s.ctl().rate
    }

    fn push_data(&self, data: Vec<u8>) -> Result<(), PlayerError> {
        self.progressive()?;
        self.s.cache.push(&data);
        Ok(())
    }

    fn end_of_stream(&self) -> Result<(), PlayerError> {
        self.progressive()?;
        self.s.cache.end_of_stream();
        Ok(())
    }

    fn buffered(&self) -> Vec<Range<f64>> {
        match self.mode.get() {
            Some(Mode::Mse) => self.s.mse.buffered(),
            Some(Mode::Progressive) => {
                // bytes to time, in proportion: an estimate, as the GStreamer backend's
                let (Some(size), Some(d)) = (self.s.cache.size_hint(), self.s.ctl().duration)
                else {
                    return Vec::new();
                };
                let at = |b: u64| b as f64 / size.max(1) as f64 * d;
                self.s
                    .cache
                    .ranges()
                    .into_iter()
                    .map(|(a, b)| at(a)..at(b).min(d))
                    .collect()
            }
            None => Vec::new(),
        }
    }

    fn set_stream(&self, _: &MediaStreamId, _: bool) -> Result<(), PlayerError> {
        Err(PlayerError::SetStreamFailed)
    }

    fn render_use_gl(&self) -> bool {
        false
    }

    fn set_audio_track(&self, _: i32, _: bool) -> Result<(), PlayerError> {
        Ok(())
    }

    fn set_video_track(&self, _: i32, _: bool) -> Result<(), PlayerError> {
        Ok(())
    }

    fn mse_add_source_buffer(&self, id: u32, mime: &str) -> Result<(), PlayerError> {
        log::warn!("media: MSE buffer {id}: {mime}");
        self.mse()?
            .add_buffer(id, mime)
            .map_err(PlayerError::Backend)
    }

    fn mse_remove_source_buffer(&self, id: u32) -> Result<(), PlayerError> {
        self.mse()?.remove_buffer(id);
        Ok(())
    }

    fn mse_append(
        &self,
        id: u32,
        data: Vec<u8>,
        timestamp_offset: f64,
        append_window: Range<f64>,
    ) -> Result<(), PlayerError> {
        let a = self
            .mse()?
            .append(id, &data, timestamp_offset, append_window);
        let had_init = !a.inits.is_empty();
        for t in a.inits {
            self.s.send(PlayerEvent::MseInitSegment(id, t));
        }
        if had_init {
            // script uses only the picture size from it (stream B, WB7b)
            self.s.ctl().has = [
                self.s.mse.video_size().is_some(),
                !self.s.mse.track_names(Kind::Audio).is_empty(),
            ];
            self.mse_metadata();
        }
        self.s.send(PlayerEvent::MseAppendDone(id, a.result));
        Ok(())
    }

    fn mse_reset_parser(&self, id: u32) -> Result<(), PlayerError> {
        self.mse()?.reset_parser(id);
        Ok(())
    }

    fn mse_remove(&self, id: u32, range: Range<f64>) -> Result<(), PlayerError> {
        let r = self.mse()?.remove(id, range);
        self.s.send(PlayerEvent::MseRemoveDone(id, r));
        Ok(())
    }

    fn mse_set_duration(&self, duration: Option<f64>) -> Result<(), PlayerError> {
        let end = self.mse()?.buffered_end().unwrap_or(0.0);
        // below the buffered end: raised to it (script doesn't throw)
        let d = duration.map(|d| d.max(end));
        self.s.ctl().duration = Some(d.unwrap_or(f64::INFINITY));
        self.s.send(PlayerEvent::DurationChanged(
            d.filter(|d| d.is_finite()).map(Duration::from_secs_f64),
        ));
        Ok(())
    }

    fn mse_end_of_stream(&self) -> Result<(), PlayerError> {
        self.mse()?.end_of_stream();
        self.s.notify();
        Ok(())
    }
}

/// The progressive player's demux thread: opens the container from the cache, then reads packets into the queues.
fn demux(s: Arc<Shared>) {
    platform::pin(platform::DEMUX_CPU);
    let mut d = loop {
        if s.ctl().stopped {
            return;
        }
        match av::open(Reader(s.cache.clone())) {
            Ok(d) => break d,
            Err(neo_format_media::Error::Io(INTERRUPTED)) => s.cache.clear_interrupt(),
            Err(e) => return s.error(format!("can't read the media: {e:?}")),
        }
    };
    let tracks = d.tracks().to_vec();
    let (v, a) = av::pick(&tracks);
    let v = v.filter(|&i| tracks[i].codec.played());
    let a = a.filter(|&i| tracks[i].codec.played());
    if v.is_none() && a.is_none() {
        let names: Vec<_> = tracks.iter().map(|t| t.codec.name()).collect();
        return s.error(format!("no codec to play: {}", names.join(", ")));
    }
    let arc = |i: Option<usize>| i.map(|i| Arc::new(tracks[i].clone()));
    let (vt, at) = (arc(v), arc(a));
    let dur = d.duration_us();
    let duration = (dur > 0).then(|| Duration::from_micros(dur));
    let meta = {
        let mut c = s.ctl();
        c.has = [v.is_some(), a.is_some()];
        c.duration = duration.map(|d| d.as_secs_f64());
        Metadata {
            duration,
            width: vt.as_ref().map_or(0, |t| t.width),
            height: vt.as_ref().map_or(0, |t| t.height),
            format: tracks
                .iter()
                .map(|t| t.codec.name())
                .collect::<Vec<_>>()
                .join("+"),
            is_seekable: c.seekable,
            video_tracks: vt.iter().map(|t| t.codec.name().to_string()).collect(),
            audio_tracks: at.iter().map(|t| t.codec.name().to_string()).collect(),
            is_live: false,
            title: None,
        }
    };
    s.send(PlayerEvent::DurationChanged(duration));
    s.send(PlayerEvent::MetadataUpdated(meta));
    if s.ctl().paused {
        // the element moves to HAVE_ENOUGH_DATA on a state after the metadata (as GStreamer's preroll)
        s.send(PlayerEvent::StateChanged(PlaybackState::Paused));
    }
    let end_absent = |epoch| {
        if v.is_none() {
            s.queues.push(Kind::Video, None, epoch);
        }
        if a.is_none() {
            s.queues.push(Kind::Audio, None, epoch);
        }
    };
    let mut epoch = s.queues.epoch();
    end_absent(epoch);
    let (mut at_end, mut interrupted) = (false, false);
    loop {
        if s.queues.stopped() {
            return;
        }
        let wait = if at_end {
            Duration::from_millis(100)
        } else if interrupted {
            // its seek is on the way
            Duration::from_millis(20)
        } else {
            Duration::ZERO
        };
        interrupted = false;
        if let Some((t, g)) = s.queues.take_seek(wait) {
            s.cache.clear_interrupt();
            epoch = g;
            at_end = false;
            match d.seek(t.max(0) as u64) {
                Ok(_) => end_absent(epoch),
                Err(neo_format_media::Error::Io(INTERRUPTED)) => {} // another seek came
                Err(e) => {
                    s.error(format!("can't seek: {e:?}"));
                    at_end = true;
                }
            }
            continue;
        }
        if at_end {
            continue;
        }
        match d.next() {
            Ok(Some(p)) => {
                let (kind, track) = if Some(p.track) == v {
                    (Kind::Video, &vt)
                } else if Some(p.track) == a {
                    (Kind::Audio, &at)
                } else {
                    continue;
                };
                let c = Coded {
                    dts: p.pts_us,
                    dur: 0,
                    track: track.clone().unwrap(),
                    p,
                };
                s.queues.push(kind, Some(c), epoch);
            }
            Ok(None) => {
                s.queues.push(Kind::Video, None, epoch);
                s.queues.push(Kind::Audio, None, epoch);
                at_end = true;
            }
            Err(neo_format_media::Error::Io(INTERRUPTED)) => interrupted = true, // a seek, or the end
            Err(e) => {
                // broken data mid-file: play what came before it
                log::warn!("media: demux stopped: {e:?}");
                s.queues.push(Kind::Video, None, epoch);
                s.queues.push(Kind::Audio, None, epoch);
                at_end = true;
            }
        }
    }
}

/// Pictures decoded ahead of the shown one at most.
const LOOKAHEAD: usize = 4;

fn video_thread(s: Arc<Shared>) {
    platform::pin(platform::VIDEO_CPU);
    let feed = s.feed.get().unwrap().clone();
    let mut epoch = u64::MAX;
    let mut target = 0;
    let mut dec: Option<(Arc<Track>, Box<dyn crate::h264::Decode>)> = None;
    let mut frames: VecDeque<Pic> = VecDeque::new();
    let mut out = Vec::new();
    let mut convert = Recent::default();
    let (mut preroll, mut ended, mut skip_to_key) = (true, false, false);
    let mut shown: Option<Instant> = None;
    let mut dropped = 0u32;
    // WB7d: while pictures come late, H.264 pictures nothing refers to aren't decoded (video-sync.md step 3)
    let mut late = false;
    // GL11: since when a due picture waits for the last one to be painted
    let mut waiting: Option<Instant> = None;
    let mut stats = SyncStats::default();
    loop {
        let (g, t, playing) = {
            let c = s.ctl();
            if c.stopped {
                return;
            }
            (c.epoch, c.target_us, c.playing())
        };
        // WB7c: the direct path ended (the controls came back, a pause): the page shows its last picture
        if let Some(f) = crate::surface::left_over() {
            inline(&s, Pic::Cpu(f), true);
        }
        if g != epoch {
            (epoch, target) = (g, t);
            frames.clear();
            if let Some(d) = &mut dec {
                d.1.reset();
            }
            (preroll, ended, skip_to_key, shown) = (true, false, false, None);
        }
        // one step of the feed: a packet decoded (or skipped), the end, or nothing within `wait` (false)
        macro_rules! feed_one {
            ($wait:expr) => {
                match feed.next(Kind::Video, epoch, $wait) {
                    Next::Packet(c) => 'arm: {
                        s.starving[0].store(false, Ordering::Relaxed);
                        if skip_to_key && !c.p.key {
                            break 'arm true;
                        }
                        skip_to_key = false;
                        if late && c.track.codec == av::Codec::H264 && disposable(&c.p.data) {
                            stats.skipped += 1;
                            break 'arm true;
                        }
                        if dec.as_ref().is_none_or(|d| !Arc::ptr_eq(&d.0, &c.track)) {
                            match crate::h264::decoder(&c.track) {
                                Ok(d) => dec = Some((c.track.clone(), d)),
                                Err(e) => {
                                    s.error(format!(
                                        "can't decode {}: {e:?}",
                                        c.track.codec.name()
                                    ));
                                    ended = true;
                                    s.set_done(Kind::Video, epoch);
                                    break 'arm true;
                                }
                            }
                        }
                        let d = &mut dec.as_mut().unwrap().1;
                        d.decode(&c.p, &mut out);
                        frames.extend(out.drain(..));
                        true
                    }
                    Next::End => {
                        if let Some(d) = &mut dec {
                            d.1.flush(&mut out);
                            frames.extend(out.drain(..));
                        }
                        ended = true;
                        s.starving[0].store(false, Ordering::Relaxed);
                        if frames.is_empty() {
                            s.set_done(Kind::Video, epoch);
                        }
                        true
                    }
                    Next::Wait => {
                        s.starving[0].store(playing && frames.is_empty(), Ordering::Relaxed);
                        false
                    }
                }
            };
        }
        let Some(f) = frames.front() else {
            if ended {
                s.wait(Duration::from_millis(50));
                continue;
            }
            feed_one!(Duration::from_millis(20));
            continue;
        };
        // decoded on the way from the key frame to a seek's target: never shown (bar the very last picture)
        if f.pts_us() < target - 1000 && !(ended && frames.len() == 1) {
            frames.pop_front();
            continue;
        }
        if preroll {
            present(&s, frames.pop_front().unwrap(), &mut convert, true);
            (preroll, shown) = (false, Some(Instant::now()));
            s.ready(Kind::Video, epoch);
        } else if !playing {
            s.wait(Duration::from_millis(50));
            continue;
        } else {
            let early = f.pts_us() - s.clock.now_us();
            let since = shown.map(|t| t.elapsed().as_micros() as i64);
            match clock::verdict(early, convert.high(), since) {
                Verdict::Hold(us) => {
                    // decode ahead while a picture waits for its time: a hardware decoder (Venus, WB10h) gives a
                    // picture several packets after its own, and fed only when nothing waits it fell behind
                    if !ended
                        && frames.len() < LOOKAHEAD
                        && crate::gpu::held() < crate::gpu::HOLD
                        && feed_one!(Duration::ZERO)
                    {
                        continue;
                    }
                    s.wait(Duration::from_micros(us.clamp(1_000, 20_000) as u64));
                    continue;
                }
                Verdict::Show => {
                    // GL11: the last picture isn't painted yet: this one waits for that paint (up to WAIT_PAINT),
                    // not dropped at once, which tied the shown rate to every second picture (15 fps)
                    if inline_busy(&s)
                        && waiting.get_or_insert_with(Instant::now).elapsed() < WAIT_PAINT
                    {
                        s.wait(Duration::from_millis(2));
                        continue;
                    }
                    waiting = None;
                    if present(&s, frames.pop_front().unwrap(), &mut convert, false) {
                        stats.shown(early);
                    } else {
                        dropped += 1;
                        stats.drop1();
                    }
                    shown = Some(Instant::now());
                    late = false;
                }
                Verdict::Drop => {
                    frames.pop_front();
                    dropped += 1;
                    late = true;
                    stats.drop1();
                }
                Verdict::SkipToKey => {
                    frames.clear();
                    skip_to_key = true;
                    dropped += 1;
                    late = true;
                    stats.drop1();
                    log::debug!(
                        "media: video {} ms late, skipping to a key frame",
                        -early / 1000
                    );
                }
            }
            if dropped > 0 && dropped.is_multiple_of(30) {
                log::debug!("media: {dropped} pictures dropped");
            }
            stats.report();
        }
        if ended && frames.is_empty() {
            s.set_done(Kind::Video, epoch);
        }
    }
}

/// Whether an H.264 sample (length-prefixed NAL units, 4-byte lengths as every avcC we meet) holds only slices no
/// other picture refers to (`nal_ref_idc` 0, not IDR): skipping its decode loses nothing but the picture itself.
// shortcut: assumes 4-byte NAL lengths (avcC's lengthSizeMinusOne 3); a 1- or 2-byte stream just never skips
fn disposable(data: &[u8]) -> bool {
    let mut at = 0;
    let mut slices = 0;
    while at + 5 <= data.len() {
        let n = u32::from_be_bytes([data[at], data[at + 1], data[at + 2], data[at + 3]]) as usize;
        let h = data[at + 4];
        match h & 0x1f {
            1 if h & 0x60 == 0 => slices += 1,
            1 | 5 => return false,
            _ => {}
        }
        at += 4 + n;
    }
    slices > 0 && at == data.len()
}

/// WB7d's numbers (video-sync.md step 5), logged every 10 s while playing: |A−V| p95 of the pictures shown, and the
/// pictures dropped late or not decoded.
#[derive(Default)]
struct SyncStats {
    av_us: Vec<i64>,
    dropped: u32,
    skipped: u32,
    since: Option<Instant>,
}

impl SyncStats {
    fn shown(&mut self, early_us: i64) {
        self.av_us.push(early_us.abs());
    }

    fn drop1(&mut self) {
        self.dropped += 1;
        crate::gpu::dropped();
    }

    fn report(&mut self) {
        let since = *self.since.get_or_insert_with(Instant::now);
        if since.elapsed() < Duration::from_secs(10) {
            return;
        }
        self.av_us.sort_unstable();
        let n = self.av_us.len();
        let p95 = if n == 0 {
            0
        } else {
            self.av_us[(n * 95 / 100).min(n - 1)] / 1000
        };
        // WB9d: the direct path's converter, whose cycle (conversion + NEOWEB's answer) bounds the frame rate
        use crate::surface::{CONVERT, HELPER, LAG, OWN, WAIT};
        let (w, lost) = crate::surface::worst();
        log::warn!(
            "media: 10 s: {n} shown, |A-V| p95 {p95} ms, {} dropped late, {} not decoded; direct: convert max {} ms \
             (own {}, helper {}, helper start {}), shown wait max {} ms, {lost} lost",
            self.dropped,
            self.skipped,
            w[CONVERT] / 1000,
            w[OWN] / 1000,
            w[HELPER] / 1000,
            w[LAG] / 1000,
            w[WAIT] / 1000
        );
        *self = SyncStats::default();
    }
}

/// The picture into NEOWEB's surface (WB7c's direct path, full screen: the converter's time counts), else to Servo's
/// renderer (inline video); false when it wasn't shown.
fn present(s: &Shared, p: Pic, convert: &mut Recent, force: bool) -> bool {
    let t0 = Instant::now();
    let p = match p {
        Pic::Cpu(f) => match crate::surface::draw(f) {
            Ok(us) => {
                convert.add(us);
                return true;
            }
            Err(f) => Pic::Cpu(f),
        },
        // GL4: Venus's pictures for the GPU (taken while the direct path is off) only show inline
        p => p,
    };
    let handed = inline(s, p, force);
    convert.add(t0.elapsed().as_micros() as i64);
    handed
}

/// GL11: the longest a due picture waits for the last one's paint before it is dropped.
const WAIT_PAINT: Duration = Duration::from_millis(50);

/// GL11: inline video whose last picture isn't painted yet ([`inline`] would refuse the next).
fn inline_busy(s: &Shared) -> bool {
    s.renderer.is_some()
        && !crate::surface::active()
        && s.handed_at.load(Ordering::Relaxed) == crate::PAINTS.load(Ordering::Relaxed)
}

/// The picture to Servo's renderer (WebRender paints it in the page), unless the last one isn't painted yet (`force`:
/// the first after a start or seek). Each is a copy WebRender keeps until a paint uploads it: software VP8 at 50 fps
/// inline, painted twice a second, grew the heap 50 MB a second on the Pixel (WB10g). GL4: on the GPU the picture
/// itself goes to the engine, which converts it before the paint.
fn inline(s: &Shared, p: Pic, force: bool) -> bool {
    let Some(r) = &s.renderer else { return false };
    let paints = crate::PAINTS.load(Ordering::Relaxed);
    if !force && s.handed_at.load(Ordering::Relaxed) == paints {
        return false;
    }
    let gpu = s
        .gpu_id
        .get_or_init(|| crate::gpu::on().then(crate::gpu::new_id).flatten());
    let v = match (gpu, p) {
        (Some(id), p) => {
            let pic = match p {
                Pic::Gpu(g) => g,
                Pic::Cpu(f) => Arc::new(crate::gpu::Picture::i420(f)),
            };
            let (w, h) = (pic.width as i32, pic.height as i32);
            crate::gpu::show(*id, pic);
            VideoFrame::new(w, h, Arc::new(Named(*id as u32)))
        }
        (None, Pic::Cpu(f)) => crate::frame::bgra(&f),
        (None, Pic::Gpu(_)) => None,
    };
    let Some(v) = v else { return false };
    s.handed_at.store(paints, Ordering::Relaxed);
    r.lock().unwrap().render(v);
    s.send(PlayerEvent::VideoFrameUpdated);
    true
}

/// GL4: a frame that names its external image (the engine's texture of the player's newest picture).
// shortcut: such a frame has no pixels, so a canvas drawImage of the video draws nothing; read the texture back if pages need it
struct Named(u32);

impl Buffer for Named {
    fn to_vec(&self) -> Option<VideoFrameData> {
        Some(VideoFrameData::Texture(self.0))
    }
}

/// The audio output and what has been written to it.
struct Out {
    o: Box<dyn AudioOut>,
    rate: u32,
    channels: u8,
    /// Frames written since it opened (less what flushes dropped).
    written: u64,
    paused: bool,
    volume: f64,
}

fn audio_thread(s: Arc<Shared>) {
    platform::pin(platform::AUDIO_CPU);
    let feed = s.feed.get().unwrap().clone();
    let mut epoch = u64::MAX;
    let mut target = 0;
    let mut dec: Option<(Arc<Track>, Box<dyn sound::SoundDecode>)> = None;
    let mut out: Option<Out> = None;
    let mut no_out = false;
    let mut pending: VecDeque<i16> = VecDeque::new();
    let mut pcm = Vec::new();
    // WB10l: another speed than 1, set at each seek (a speed change is one)
    let mut stretch: Option<Stretch> = None;
    // (frames written when the anchor's first sample is played, its time)
    let mut anchor: Option<(u64, i64)> = None;
    let mut ended = false;
    // the output's count and when it last moved, at the end
    let mut stuck: Option<(u64, Instant)> = None;
    loop {
        let (g, t, playing, volume, speed) = {
            let c = s.ctl();
            if c.stopped {
                return;
            }
            (c.epoch, c.target_us, c.playing(), c.volume(), c.rate)
        };
        if g != epoch {
            (epoch, target) = (g, t);
            pending.clear();
            stretch = None;
            if let Some(d) = &mut dec {
                d.1.reset();
            }
            if let Some(o) = &mut out {
                o.o.flush();
                o.written = o.o.played();
            }
            (anchor, ended, stuck) = (None, false, None);
        }
        if let Some(o) = &mut out {
            if o.paused == playing {
                o.o.pause(!playing);
                o.paused = !playing;
            }
            if o.volume != volume {
                o.o.set_volume(volume);
                o.volume = volume;
            }
        }
        let (rate, ch) = dec
            .as_ref()
            .map_or((48_000, 2), |d| (d.1.rate(), d.1.channels().max(1)));
        let per_us = |us: u64| (u64::from(rate) * us / 1_000_000) as usize * ch as usize;
        // decode ahead, playing or not (a paused seek without video still answers)
        if !ended && pending.len() < per_us(AUDIO_AHEAD_US) {
            let wait = if playing && !pending.is_empty() {
                1
            } else {
                20
            };
            match feed.next(Kind::Audio, epoch, Duration::from_millis(wait)) {
                Next::Packet(c) => {
                    s.starving[1].store(false, Ordering::Relaxed);
                    if dec.as_ref().is_none_or(|d| !Arc::ptr_eq(&d.0, &c.track)) {
                        match sound::decoder(&c.track) {
                            Ok(d) => dec = Some((c.track.clone(), d)),
                            Err(e) => {
                                s.error(format!("can't decode {}: {e:?}", c.track.codec.name()));
                                ended = true;
                                continue;
                            }
                        }
                    }
                    let d = &mut dec.as_mut().unwrap().1;
                    pcm.clear();
                    let _ = d.decode(&c.p, &mut pcm);
                    let (rate, ch) = (d.rate(), d.channels().max(1));
                    if !no_out
                        && out
                            .as_ref()
                            .is_none_or(|o| (o.rate, o.channels) != (rate, ch))
                    {
                        out = match (s.open_audio)(rate, ch) {
                            Ok(o) => Some(Out {
                                o,
                                rate,
                                channels: ch,
                                written: 0,
                                paused: false,
                                volume: 1.0,
                            }),
                            Err(e) => {
                                // the video plays on the wall clock
                                log::warn!("media: no sound output: {e}");
                                no_out = true;
                                None
                            }
                        };
                        if let Some(o) = &mut out {
                            o.written = o.o.played();
                        }
                        pending.clear();
                        anchor = None;
                    }
                    // the samples before a seek's target are not played
                    let skip = if c.p.pts_us < target {
                        ((target - c.p.pts_us) as u64 * u64::from(rate) / 1_000_000) as usize
                            * ch as usize
                    } else {
                        0
                    };
                    if skip >= pcm.len() {
                        continue;
                    }
                    if anchor.is_none() {
                        let queued = (pending.len() / ch as usize) as u64;
                        let w = out.as_ref().map_or(0, |o| o.written) + queued;
                        anchor = Some((w, c.p.pts_us.max(target)));
                        s.ready(Kind::Audio, epoch);
                    }
                    if speed == 1.0 {
                        pending.extend(&pcm[skip..]);
                    } else {
                        let st = stretch.get_or_insert_with(|| Stretch::new(speed, rate, ch));
                        let mut slow = Vec::new();
                        st.push(&pcm[skip..], &mut slow);
                        pending.extend(slow);
                    }
                }
                Next::End => {
                    ended = true;
                    s.starving[1].store(false, Ordering::Relaxed);
                }
                Next::Wait => s.starving[1].store(playing && pending.is_empty(), Ordering::Relaxed),
            }
        }
        if !playing {
            if ended || pending.len() >= per_us(AUDIO_AHEAD_US) {
                s.wait(Duration::from_millis(50));
            }
            continue;
        }
        let Some(o) = &mut out else {
            // no output: the sound is dropped as it comes, the clock is the wall clock
            pending.clear();
            if ended {
                s.set_done(Kind::Audio, epoch);
                s.wait(Duration::from_millis(50));
            }
            continue;
        };
        if !pending.is_empty() {
            let n = per_us(AUDIO_CHUNK_US).clamp(o.channels as usize, pending.len());
            let chunk: Vec<i16> = pending.drain(..n).collect();
            if let Err(e) = o.o.write(&chunk) {
                log::warn!("media: {e}");
            }
            o.written += (n / o.channels as usize) as u64;
        }
        let played = o.o.played();
        if let Some((w0, p0)) = anchor {
            // the output's frames are media time divided by the speed
            let us = ((played as i64 - w0 as i64) * 1_000_000 / i64::from(o.rate)
                - o.o.latency_us()) as f64;
            let us = (us * stretch.as_ref().map_or(1.0, Stretch::speed)) as i64;
            s.clock.set_audio_master(true);
            s.clock.set(p0 + us.max(0), true);
        }
        if ended && pending.is_empty() {
            let still = match stuck {
                Some((p, t)) if p == played => t.elapsed() >= DRAIN_STUCK,
                _ => {
                    stuck = Some((played, Instant::now()));
                    false
                }
            };
            if played >= o.written || still {
                // the sound is over; any video left runs on the wall clock
                s.clock.set_audio_master(false);
                s.set_done(Kind::Audio, epoch);
                anchor = None;
            }
            s.wait(Duration::from_millis(20));
        }
    }
}

/// The position reported at the end of the stream: the duration when it is known (finite), never before the clock.
fn end_position(clock: f64, duration: Option<f64>) -> f64 {
    duration
        .filter(|d| d.is_finite())
        .map_or(clock, |d| d.max(clock))
}

/// Position reports, the media boost, buffering and the end.
fn control(s: Arc<Shared>) {
    let mut last_pos = Instant::now();
    let mut last_boost: Option<Instant> = None;
    let mut starved_since: Option<Instant> = None;
    let mut buffering = false;
    loop {
        let (playing, end, duration) = {
            let mut c = s.ctl();
            if c.stopped {
                return;
            }
            let end = !c.ended && c.done == [true; 2] && !c.seek_pending;
            if end {
                c.ended = true;
            }
            (c.playing(), end, c.duration)
        };
        if end {
            s.clock.run(false);
            // the clock stops at the last picture (19.967 s of 20): Servo's "ended playback" wants position >= duration
            let at = s.clock.now_us() as f64 / 1e6;
            s.send(PlayerEvent::PositionChanged(end_position(at, duration)));
            s.send(PlayerEvent::EndOfStream);
        }
        if playing {
            if last_boost.is_none_or(|t| t.elapsed() >= Duration::from_secs(1)) {
                platform::boost(platform::BOOST_MS);
                last_boost = Some(Instant::now());
            }
            if last_pos.elapsed() >= POSITION_EVERY {
                s.send(PlayerEvent::PositionChanged(s.clock.now_us() as f64 / 1e6));
                last_pos = Instant::now();
            }
        }
        let starving = playing && s.starving.iter().any(|f| f.load(Ordering::Relaxed));
        if starving {
            let since = *starved_since.get_or_insert_with(Instant::now);
            if !buffering && since.elapsed() >= BUFFERING_AFTER {
                buffering = true;
                s.send(PlayerEvent::StateChanged(PlaybackState::Buffering));
            }
        } else {
            starved_since = None;
            if buffering {
                buffering = false;
                if playing {
                    s.send(PlayerEvent::StateChanged(PlaybackState::Playing));
                }
            }
        }
        s.wait(Duration::from_millis(50));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_end_is_reported_at_the_duration() {
        assert_eq!(end_position(19.967, Some(20.0)), 20.0);
        assert_eq!(end_position(20.1, Some(20.0)), 20.1);
        assert_eq!(end_position(19.967, Some(f64::INFINITY)), 19.967); // MSE without a duration
        assert_eq!(end_position(19.967, None), 19.967);
    }

    #[test]
    fn disposable_is_non_reference_slices_only() {
        let nal = |h: u8| [&[0u8, 0, 0, 2][..], &[h, 0x88]].concat();
        assert!(disposable(&nal(0x01))); // non-IDR slice, nal_ref_idc 0
        assert!(!disposable(&nal(0x21))); // a reference slice
        assert!(!disposable(&nal(0x65))); // IDR
        assert!(!disposable(&nal(0x06))); // SEI only: no slice
        assert!(disposable(&[nal(0x06), nal(0x01)].concat()));
        assert!(!disposable(&[0, 0, 0, 9, 1])); // cut short
    }
}
