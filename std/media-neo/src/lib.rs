// SPDX-License-Identifier: Apache-2.0
//! NEOWEBE's servo-media backend (docs apps/browser/wb7-media.md, WB7a): `<video>` and `<audio>` from a progressive
//! download or MSE, decoded by Files' `neo-format-media` (H.264, VP8, VP9; AAC, Vorbis, Opus), sound through NeoAudio,
//! pictures as BGRA frames to Servo's renderer; WebAudio's sink over the same output.
//!
//! The Servo fork's `media-embedder` feature leaves the backend to the embedder: [`install`] before Servo is built.
//! WebRTC, media streams and capture devices are Servo's dummy ones.

pub mod audio_out;
mod cache;
pub mod clock;
mod feed;
mod frame;
pub mod gpu;
mod h264;
mod mse;
mod platform;
mod player;
mod sink;
mod stretch;
pub mod surface;
mod types;
#[cfg(target_os = "symbian")]
mod venus;

use std::collections::HashMap;
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, Weak, mpsc};

use servo_base::generic_channel::GenericCallback;
use servo_media::{Backend, BackendInit, ServoMedia, SupportsMediaType};
use servo_media_audio::context::{AudioContext, AudioContextOptions};
use servo_media_audio::decoder::AudioDecoder;
use servo_media_audio::sink::AudioSinkError;
use servo_media_audio::{AudioBackend, AudioStreamReader};
use servo_media_dummy::DummyBackend;
use servo_media_player::audio::AudioRenderer;
use servo_media_player::context::PlayerGLContext;
use servo_media_player::video::VideoFrameRenderer;
use servo_media_player::{Player, PlayerEvent, StreamType};
use servo_media_streams::capture::MediaTrackConstraintSet;
use servo_media_streams::device_monitor::MediaDeviceMonitor;

/// The engine's paints so far: inline video hands WebRender a picture only once the last one was painted.
pub(crate) static PAINTS: AtomicU32 = AtomicU32::new(0);

/// The engine painted the page (after each `WebView::paint`).
pub fn painted() {
    PAINTS.fetch_add(1, Ordering::Relaxed);
}
use servo_media_streams::registry::MediaStreamId;
use servo_media_streams::{MediaOutput, MediaSocket, MediaStreamType};
use servo_media_traits::{ClientContextId, MediaInstance};
use servo_media_webrtc::{WebRtcController, WebRtcSignaller};

pub use audio_out::{AudioOut, OpenAudio};
pub use player::NeoPlayer;
pub use types::can_play_type;

pub(crate) type Events = GenericCallback<PlayerEvent>;

/// Makes this the media backend; call before Servo is built.
pub fn install() {
    ServoMedia::init_with_backend(<NeoBackend as BackendInit>::init);
}

pub struct NeoBackend {
    open_audio: OpenAudio,
    next_id: AtomicUsize,
    /// The players of each page, for mute, suspend and resume.
    players: Mutex<HashMap<ClientContextId, Vec<Weak<Mutex<NeoPlayer>>>>>,
}

impl NeoBackend {
    /// A backend whose players and sinks play through `open_audio`.
    pub fn new(open_audio: OpenAudio) -> Self {
        NeoBackend {
            open_audio,
            next_id: AtomicUsize::new(1),
            players: Mutex::new(HashMap::new()),
        }
    }

    fn each(&self, id: &ClientContextId, f: impl Fn(&NeoPlayer)) {
        let players: Vec<_> = self
            .players
            .lock()
            .unwrap()
            .get(id)
            .map(|v| v.iter().filter_map(Weak::upgrade).collect())
            .unwrap_or_default();
        for p in players {
            f(&p.lock().unwrap());
        }
    }
}

impl BackendInit for NeoBackend {
    fn init() -> Box<dyn Backend> {
        Box::new(NeoBackend::new(audio_out::platform()))
    }
}

impl Backend for NeoBackend {
    fn create_player(
        &self,
        id: &ClientContextId,
        _: StreamType,
        sender: GenericCallback<PlayerEvent>,
        video_renderer: Option<Arc<Mutex<dyn VideoFrameRenderer>>>,
        _: Option<Arc<Mutex<dyn AudioRenderer>>>,
        _: Box<dyn PlayerGLContext>,
    ) -> Arc<Mutex<dyn Player>> {
        let n = self.next_id.fetch_add(1, Ordering::Relaxed);
        log::warn!("media: player {n} created");
        let p = Arc::new(Mutex::new(NeoPlayer::new(
            n,
            sender,
            video_renderer,
            self.open_audio.clone(),
        )));
        let mut players = self.players.lock().unwrap();
        let list = players.entry(*id).or_default();
        list.retain(|w| w.strong_count() > 0);
        list.push(Arc::downgrade(&p));
        p
    }

    fn create_audiostream(&self) -> MediaStreamId {
        DummyBackend.create_audiostream()
    }

    fn create_videostream(&self) -> MediaStreamId {
        DummyBackend.create_videostream()
    }

    fn create_stream_output(&self) -> Box<dyn MediaOutput> {
        DummyBackend.create_stream_output()
    }

    fn create_stream_and_socket(
        &self,
        ty: MediaStreamType,
    ) -> (Box<dyn MediaSocket>, MediaStreamId) {
        DummyBackend.create_stream_and_socket(ty)
    }

    fn create_audioinput_stream(&self, set: MediaTrackConstraintSet) -> Option<MediaStreamId> {
        DummyBackend.create_audioinput_stream(set)
    }

    fn create_videoinput_stream(&self, set: MediaTrackConstraintSet) -> Option<MediaStreamId> {
        DummyBackend.create_videoinput_stream(set)
    }

    fn create_audio_context(
        &self,
        id: &ClientContextId,
        options: AudioContextOptions,
    ) -> Result<Arc<Mutex<AudioContext>>, AudioSinkError> {
        let n = self.next_id.fetch_add(1, Ordering::Relaxed);
        // nobody listens for the contexts' Shutdown messages: its send fails and the context goes on
        let (chan, _) = mpsc::channel();
        Ok(Arc::new(Mutex::new(AudioContext::new::<Self>(
            n,
            id,
            Arc::new(Mutex::new(chan)),
            options,
        )?)))
    }

    fn create_webrtc(&self, signaller: Box<dyn WebRtcSignaller>) -> WebRtcController {
        DummyBackend.create_webrtc(signaller)
    }

    fn can_play_type(&self, media_type: &str) -> SupportsMediaType {
        types::can_play_type(media_type)
    }

    fn mute(&self, id: &ClientContextId, val: bool) {
        self.each(id, |p| {
            let _ = MediaInstance::mute(p, val);
        });
    }

    fn suspend(&self, id: &ClientContextId) {
        self.each(id, |p| {
            let _ = p.suspend();
        });
    }

    fn resume(&self, id: &ClientContextId) {
        self.each(id, |p| {
            let _ = p.resume();
        });
    }

    fn get_device_monitor(&self) -> Box<dyn MediaDeviceMonitor> {
        DummyBackend.get_device_monitor()
    }
}

impl AudioBackend for NeoBackend {
    type Sink = sink::NeoSink;

    fn make_decoder() -> Box<dyn AudioDecoder> {
        Box::new(sink::NeoDecoder)
    }

    fn make_sink() -> Result<Self::Sink, AudioSinkError> {
        Ok(sink::NeoSink::new(audio_out::platform()))
    }

    fn make_streamreader(
        id: MediaStreamId,
        sample_rate: f32,
    ) -> Result<Box<dyn AudioStreamReader + Send>, AudioSinkError> {
        DummyBackend::make_streamreader(id, sample_rate)
    }
}
