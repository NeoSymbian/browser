// SPDX-License-Identifier: Apache-2.0
//! MSE, the backend's side of the contract (wb7-media.md, "The MSE contract"): each SourceBuffer's byte stream is
//! parsed into timestamped coded frames, kept per track in decode order; playback reads them through [`Feed`].
//!
//! - **fMP4:** top-level boxes are split here; `ftyp`+`moov` go to shiguredo_mp4's `Fmp4SegmentDemuxer` (and the
//!   `moov` to its box decoder for the codecs), each `moof`+`mdat` pair to `handle_media_segment`.
//! - **WebM:** the EBML header, Segment, Info and Tracks make the init segment; Clusters are entered, and their
//!   Timecode and blocks are handed, behind that init segment, to Files' Matroska reader. So a segment split across
//!   appends is parsed block by block, and unknown-size Segments and Clusters need nothing special.
//! - Frames get `timestampOffset` added and must fit the append window (a dropped frame makes the track wait for its
//!   next key frame). New frames replace the ones they overlap, with what depends on those up to the next key frame.

use std::ops::Range;
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use neo_format_media::av::mkv::Mkv;
use neo_format_media::av::{Codec, Demux, Kind, Packet, Track};
use servo_media_player::MseTracks;
use shiguredo_mp4::boxes::{MoovBox, SampleEntry};
use shiguredo_mp4::demux::Fmp4SegmentDemuxer;
use shiguredo_mp4::{Decode, Encode};

use crate::feed::{Coded, Feed, Next, index};

/// A frame's duration when the container gives none and the track has no earlier one.
const VIDEO_DUR: i64 = 33_333;
const AUDIO_DUR: i64 = 20_000;
/// Gaps up to this merge into one buffered range (script counts a range up to 0.25 s ahead as the playhead's).
const GAP_US: i64 = 100_000;
/// Past this many bytes of coded frames, the oldest are dropped...
const STORE_MAX: usize = 64 << 20;
/// ... up to this far behind the playhead.
const KEEP_BEHIND_US: i64 = 10_000_000;

/// What an append produced: the init segments it parsed (for `MseInitSegment` and the picture size) and the buffered
/// ranges (`MseAppendDone`).
pub struct Appended {
    pub inits: Vec<MseTracks>,
    pub result: Result<Vec<Range<f64>>, String>,
}

pub struct Mse {
    s: Mutex<St>,
    cv: Condvar,
}

#[derive(Default)]
struct St {
    bufs: Vec<Buf>,
    tracks: Vec<STrack>,
    epoch: u64,
    cur: [Cursor; 2],
    ended: bool,
    stopped: bool,
}

#[derive(Clone, Copy, Default)]
struct Cursor {
    /// The next frame is the first with a later decode time.
    after: Option<i64>,
    /// A seek not placed yet: its time isn't buffered.
    target: Option<i64>,
    /// The time of the last frame given (for eviction).
    pts: Option<i64>,
}

#[derive(Default)]
struct Buf {
    id: u32,
    webm: bool,
    removed: bool,
    pending: Vec<u8>,
    /// Indexes into `St::tracks`, in the init segment's order.
    tracks: Vec<usize>,
    inited: bool,
    // fMP4
    ftyp: Vec<u8>,
    mp4: Option<Fmp4SegmentDemuxer>,
    /// Each of `tracks`' MP4 track id and timescale, and its edit list's shift in microseconds.
    ids: Vec<Mp4Id>,
    // WebM
    head: Vec<u8>,
    collecting: bool,
    /// The current Cluster's Timecode element.
    time: Vec<u8>,
    /// Its blocks not parsed yet.
    batch: Vec<u8>,
}

#[derive(Clone, Copy)]
struct Mp4Id {
    track: u32,
    scale: u32,
    /// Subtracted from its times: the edit list's start in the media (B-frame delay, AAC priming) less its empty
    /// edits.
    shift_us: i64,
}

struct STrack {
    kind: Kind,
    info: Arc<Track>,
    /// In decode order.
    frames: Vec<Coded>,
    bytes: usize,
    need_key: bool,
    last_dur: i64,
    max_dur: i64,
    removed: bool,
}

struct Ctx {
    offset: i64,
    window: (i64, i64),
}

fn us_of(s: f64) -> i64 {
    if s.is_finite() {
        (s * 1e6).round() as i64
    } else if s > 0.0 {
        i64::MAX / 2
    } else {
        i64::MIN / 2
    }
}

fn us(t: i64, scale: u32) -> i64 {
    (i128::from(t) * 1_000_000 / i128::from(scale.max(1))) as i64
}

impl Default for Mse {
    fn default() -> Self {
        Mse {
            s: Mutex::new(St::default()),
            cv: Condvar::new(),
        }
    }
}

impl Mse {
    pub fn add_buffer(&self, id: u32, mime: &str) -> Result<(), String> {
        let ty = mime
            .split(';')
            .next()
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        let webm = match ty.as_str() {
            "video/webm" | "audio/webm" => true,
            "video/mp4" | "audio/mp4" => false,
            _ => return Err(format!("no MSE byte stream for {mime}")),
        };
        let mut s = self.s.lock().unwrap();
        s.bufs.retain(|b| b.id != id);
        s.bufs.push(Buf {
            id,
            webm,
            ..Buf::default()
        });
        Ok(())
    }

    pub fn remove_buffer(&self, id: u32) {
        let mut g = self.s.lock().unwrap();
        let St { bufs, tracks, .. } = &mut *g;
        for b in bufs.iter_mut().filter(|b| b.id == id) {
            b.removed = true;
            for &t in &b.tracks {
                tracks[t].removed = true;
                tracks[t].frames.clear();
                tracks[t].bytes = 0;
            }
        }
        drop(g);
        self.cv.notify_all();
    }

    pub fn reset_parser(&self, id: u32) {
        let mut s = self.s.lock().unwrap();
        if let Some(b) = s.bufs.iter_mut().find(|b| b.id == id) {
            b.pending.clear();
            b.batch.clear();
            b.collecting = false;
        }
    }

    pub fn append(&self, id: u32, data: &[u8], offset: f64, window: Range<f64>) -> Appended {
        let ctx = Ctx {
            offset: us_of(offset),
            window: (us_of(window.start), us_of(window.end)),
        };
        let mut inits = Vec::new();
        let mut g = self.s.lock().unwrap();
        // an append reopens an ended MediaSource
        g.ended = false;
        let keep_from = g
            .cur
            .iter()
            .filter_map(|c| c.pts)
            .min()
            .map(|p| p - KEEP_BEHIND_US);
        let St { bufs, tracks, .. } = &mut *g;
        let Some(b) = bufs.iter_mut().find(|b| b.id == id && !b.removed) else {
            return Appended {
                inits,
                result: Err(format!("no source buffer {id}")),
            };
        };
        let mut p = std::mem::take(&mut b.pending);
        p.extend_from_slice(data);
        let r = if b.webm {
            parse_webm(b, tracks, &mut p, &ctx, &mut inits)
        } else {
            parse_mp4(b, tracks, &mut p, &ctx, &mut inits)
        };
        let result = match r {
            Ok(()) => {
                b.pending = p;
                if let Some(k) = keep_from {
                    evict(tracks, k);
                }
                Ok(secs(&buffered_of(b, tracks)))
            }
            Err(e) => {
                b.batch.clear();
                Err(e)
            }
        };
        drop(g);
        self.cv.notify_all();
        Appended { inits, result }
    }

    pub fn remove(&self, id: u32, range: Range<f64>) -> Vec<Range<f64>> {
        let mut g = self.s.lock().unwrap();
        let St { bufs, tracks, .. } = &mut *g;
        let Some(b) = bufs.iter().find(|b| b.id == id && !b.removed) else {
            return Vec::new();
        };
        for &t in &b.tracks {
            tracks[t].cut(us_of(range.start), us_of(range.end));
        }
        secs(&buffered_of(b, tracks))
    }

    pub fn end_of_stream(&self) {
        self.s.lock().unwrap().ended = true;
        self.cv.notify_all();
    }

    /// What the MediaSource has buffered: every buffer's ranges intersected.
    pub fn buffered(&self) -> Vec<Range<f64>> {
        secs(&self.buffered_us())
    }

    fn buffered_us(&self) -> Vec<(i64, i64)> {
        let s = self.s.lock().unwrap();
        let mut out: Option<Vec<(i64, i64)>> = None;
        for b in s.bufs.iter().filter(|b| !b.removed && b.inited) {
            let r = buffered_of(b, &s.tracks);
            out = Some(match out {
                None => r,
                Some(o) => intersect(&o, &r),
            });
        }
        out.unwrap_or_default()
    }

    /// The end of the buffered data, in seconds (a duration below it is raised to it).
    pub fn buffered_end(&self) -> Option<f64> {
        let s = self.s.lock().unwrap();
        s.tracks
            .iter()
            .filter(|t| !t.removed)
            .flat_map(|t| t.frames.iter().map(|f| f.p.pts_us + f.dur))
            .max()
            .map(|e| e as f64 / 1e6)
    }

    /// The first video track's picture size.
    pub fn video_size(&self) -> Option<(u32, u32)> {
        let s = self.s.lock().unwrap();
        s.tracks
            .iter()
            .find(|t| t.kind == Kind::Video && !t.removed)
            .map(|t| (t.info.width, t.info.height))
    }

    /// The codec names of the playing tracks, for the metadata.
    pub fn track_names(&self, kind: Kind) -> Vec<String> {
        let s = self.s.lock().unwrap();
        s.tracks
            .iter()
            .filter(|t| t.kind == kind && !t.removed)
            .map(|t| t.info.codec.name().to_string())
            .collect()
    }
}

impl St {
    fn playing(&self, kind: Kind) -> Option<usize> {
        self.tracks
            .iter()
            .position(|t| t.kind == kind && !t.removed)
    }

    fn pick(&mut self, kind: Kind) -> Option<Coded> {
        let ti = self.playing(kind)?;
        let t = &self.tracks[ti];
        let cur = &mut self.cur[index(kind)];
        if let Some(target) = cur.target {
            if !t.ranges().iter().any(|r| r.0 <= target && target < r.1) {
                return None;
            }
            let key = t
                .frames
                .iter()
                .filter(|f| f.p.key && f.p.pts_us <= target)
                .max_by_key(|f| f.p.pts_us)
                .or_else(|| t.frames.iter().find(|f| f.p.key))?;
            cur.after = Some(key.dts - 1);
            cur.target = None;
        }
        let i = t.frames.partition_point(|f| Some(f.dts) <= cur.after);
        let f = t.frames.get(i)?.clone();
        cur.after = Some(f.dts);
        cur.pts = Some(f.p.pts_us);
        Some(f)
    }

    fn done(&self, kind: Kind) -> bool {
        match self.playing(kind) {
            Some(_) => self.ended,
            None => {
                let live: Vec<_> = self.bufs.iter().filter(|b| !b.removed).collect();
                self.ended || (!live.is_empty() && live.iter().all(|b| b.inited))
            }
        }
    }
}

impl Feed for Mse {
    fn next(&self, kind: Kind, epoch: u64, wait: Duration) -> Next {
        let mut s = self.s.lock().unwrap();
        for _ in 0..2 {
            if s.stopped {
                return Next::End;
            }
            if s.epoch == epoch {
                if let Some(c) = s.pick(kind) {
                    return Next::Packet(c);
                }
                if s.done(kind) {
                    return Next::End;
                }
            }
            s = self.cv.wait_timeout(s, wait).unwrap().0;
        }
        Next::Wait
    }

    fn seek(&self, us: i64, epoch: u64) {
        let mut s = self.s.lock().unwrap();
        s.epoch = epoch;
        s.cur = [Cursor {
            after: None,
            target: Some(us),
            pts: Some(us),
        }; 2];
        drop(s);
        self.cv.notify_all();
    }

    fn stop(&self) {
        self.s.lock().unwrap().stopped = true;
        self.cv.notify_all();
    }
}

impl STrack {
    fn new(info: Track) -> Self {
        let dur = if info.kind == Kind::Video {
            VIDEO_DUR
        } else {
            AUDIO_DUR
        };
        STrack {
            kind: info.kind,
            info: Arc::new(info),
            frames: Vec::new(),
            bytes: 0,
            need_key: true,
            last_dur: dur,
            max_dur: dur,
            removed: false,
        }
    }

    /// Adds a segment's frames of this track (decode order).
    fn add(&mut self, frames: Vec<Coded>, ctx: &Ctx) {
        let mut keep = Vec::with_capacity(frames.len());
        for mut c in frames {
            c.p.pts_us = c.p.pts_us.saturating_add(ctx.offset);
            c.dts = c.dts.saturating_add(ctx.offset);
            if c.dur > 0 {
                self.last_dur = c.dur;
                self.max_dur = self.max_dur.max(c.dur);
            } else {
                c.dur = self.last_dur;
            }
            if c.p.pts_us < ctx.window.0 || c.p.pts_us.saturating_add(c.dur) > ctx.window.1 {
                self.need_key = true;
                continue;
            }
            if self.need_key {
                if !c.p.key {
                    continue;
                }
                self.need_key = false;
            }
            keep.push(c);
        }
        let (Some(lo), Some(hi)) = (
            keep.iter().map(|c| c.p.pts_us).min(),
            keep.iter().map(|c| c.p.pts_us + c.dur).max(),
        ) else {
            return;
        };
        self.cut(lo, hi);
        let sorted = match (self.frames.last(), keep.first()) {
            (Some(a), Some(b)) => a.dts < b.dts,
            _ => true,
        };
        self.bytes += keep.iter().map(|c| c.p.data.len()).sum::<usize>();
        self.frames.extend(keep);
        if !sorted {
            self.frames.sort_by_key(|c| c.dts);
        }
    }

    /// Removes the frames shown in `[start, end)` and those after that depend on them (up to the next key frame).
    fn cut(&mut self, start: i64, end: i64) {
        let next_key = self
            .frames
            .iter()
            .filter(|f| f.p.key && f.p.pts_us >= end)
            .map(|f| f.p.pts_us)
            .min()
            .unwrap_or(i64::MAX);
        let mut freed = 0;
        self.frames.retain(|f| {
            let gone = f.p.pts_us >= start && f.p.pts_us < next_key;
            if gone {
                freed += f.p.data.len();
            }
            !gone
        });
        self.bytes -= freed;
    }

    /// Its buffered ranges in microseconds; gaps under [`GAP_US`] (or two frames) are bridged.
    fn ranges(&self) -> Vec<(i64, i64)> {
        let mut v: Vec<(i64, i64)> = self
            .frames
            .iter()
            .map(|f| (f.p.pts_us, f.p.pts_us + f.dur.max(1)))
            .collect();
        v.sort_unstable();
        let gap = GAP_US.max(2 * self.max_dur);
        let mut out: Vec<(i64, i64)> = Vec::new();
        for (a, b) in v {
            match out.last_mut() {
                Some(l) if a <= l.1 + gap => l.1 = l.1.max(b),
                _ => out.push((a, b)),
            }
        }
        out
    }
}

/// Drops whole GOPs behind `keep_from` while the store is over [`STORE_MAX`].
fn evict(tracks: &mut [STrack], keep_from: i64) {
    if tracks.iter().map(|t| t.bytes).sum::<usize>() <= STORE_MAX {
        return;
    }
    for t in tracks.iter_mut() {
        // the last key frame at or before keep_from stays, with what follows it
        if let Some(k) = t
            .frames
            .iter()
            .filter(|f| f.p.key && f.p.pts_us <= keep_from)
            .map(|f| f.p.pts_us)
            .max()
        {
            t.cut(i64::MIN, k);
        }
    }
}

fn intersect(a: &[(i64, i64)], b: &[(i64, i64)]) -> Vec<(i64, i64)> {
    let mut out = Vec::new();
    let (mut i, mut j) = (0, 0);
    while i < a.len() && j < b.len() {
        let (lo, hi) = (a[i].0.max(b[j].0), a[i].1.min(b[j].1));
        if lo < hi {
            out.push((lo, hi));
        }
        if a[i].1 < b[j].1 {
            i += 1;
        } else {
            j += 1;
        }
    }
    out
}

fn buffered_of(b: &Buf, tracks: &[STrack]) -> Vec<(i64, i64)> {
    let mut out: Option<Vec<(i64, i64)>> = None;
    for &t in &b.tracks {
        let r = tracks[t].ranges();
        out = Some(match out {
            None => r,
            Some(o) => intersect(&o, &r),
        });
    }
    out.unwrap_or_default()
}

fn secs(r: &[(i64, i64)]) -> Vec<Range<f64>> {
    r.iter()
        .map(|&(a, b)| a as f64 / 1e6..b as f64 / 1e6)
        .collect()
}

/// An init segment's tracks: the first makes the buffer's tracks; a later one must have the same kinds in the same
/// order (a quality switch) and may change their codec config.
fn attach(b: &mut Buf, tracks: &mut Vec<STrack>, new: Vec<Track>) -> Result<(), String> {
    if !b.inited {
        for t in new {
            tracks.push(STrack::new(t));
            b.tracks.push(tracks.len() - 1);
        }
        b.inited = true;
        return Ok(());
    }
    let same = new.len() == b.tracks.len()
        && new
            .iter()
            .zip(&b.tracks)
            .all(|(n, &t)| tracks[t].kind == n.kind);
    if !same {
        return Err("an init segment changed the tracks".into());
    }
    for (n, &t) in new.into_iter().zip(&b.tracks) {
        if *tracks[t].info != n {
            tracks[t].info = Arc::new(n);
        }
    }
    Ok(())
}

fn tracks_info(new: &[Track], duration_us: u64) -> MseTracks {
    MseTracks {
        audio: new.iter().filter(|t| t.kind == Kind::Audio).count() as u32,
        video: new.iter().filter(|t| t.kind == Kind::Video).count() as u32,
        duration: (duration_us > 0).then(|| duration_us as f64 / 1e6),
    }
}

// --- fMP4 ---

/// A box header: (type, size); `None` until 16 bytes are there.
fn box_at(b: &[u8]) -> Result<Option<([u8; 4], usize)>, String> {
    if b.len() < 8 {
        return Ok(None);
    }
    let ty = [b[4], b[5], b[6], b[7]];
    let size = match u32::from_be_bytes([b[0], b[1], b[2], b[3]]) {
        0 => return Err("an MP4 box of size 0 in an append".into()),
        1 => match b.get(8..16) {
            None => return Ok(None),
            Some(l) => u64::from_be_bytes(l.try_into().unwrap()),
        },
        s => u64::from(s),
    };
    if size < 8 {
        return Err("a broken MP4 box".into());
    }
    let size = usize::try_from(size).map_err(|_| "an MP4 box too big".to_string())?;
    Ok(Some((ty, size)))
}

fn parse_mp4(
    b: &mut Buf,
    tracks: &mut Vec<STrack>,
    p: &mut Vec<u8>,
    ctx: &Ctx,
    inits: &mut Vec<MseTracks>,
) -> Result<(), String> {
    let mut i = 0;
    while let Some((ty, size)) = box_at(&p[i..])? {
        let rest = &p[i..];
        if rest.len() < size {
            break;
        }
        match &ty {
            b"ftyp" => b.ftyp = rest[..size].to_vec(),
            b"moov" => {
                let moov = rest[..size].to_vec();
                init_mp4(b, tracks, &moov, inits)?;
            }
            b"moof" => {
                // the segment runs to the end of the mdat after it
                let mut j = size;
                let mut end = None;
                while let Some((t2, s2)) = box_at(&rest[j..])? {
                    if rest.len() - j < s2 {
                        break;
                    }
                    match &t2 {
                        b"mdat" => {
                            end = Some(j + s2);
                            break;
                        }
                        b"moof" => return Err("a moof without its mdat".into()),
                        _ => j += s2,
                    }
                }
                let Some(end) = end else { break };
                let seg = rest[..end].to_vec();
                media_mp4(b, tracks, &seg, ctx)?;
                i += end;
                continue;
            }
            _ => {} // styp, sidx, emsg, free, prft, mfra...
        }
        i += size;
    }
    p.drain(..i);
    Ok(())
}

fn init_mp4(
    b: &mut Buf,
    tracks: &mut Vec<STrack>,
    moov: &[u8],
    inits: &mut Vec<MseTracks>,
) -> Result<(), String> {
    let mut seg = b.ftyp.clone();
    seg.extend_from_slice(moov);
    let mut d = Fmp4SegmentDemuxer::new();
    d.handle_init_segment(&seg)
        .map_err(|e| format!("init segment: {e:?}"))?;
    let (m, _) = MoovBox::decode(moov).map_err(|e| format!("moov: {e:?}"))?;
    let (mut new, mut ids) = (Vec::new(), Vec::new());
    for trak in &m.trak_boxes {
        let kind = match &trak.mdia_box.hdlr_box.handler_type {
            b"vide" => Kind::Video,
            b"soun" => Kind::Audio,
            _ => continue,
        };
        let Some(entry) = trak.mdia_box.minf_box.stbl_box.stsd_box.entries.first() else {
            continue;
        };
        let (track, scale) = (
            trak.tkhd_box.track_id,
            trak.mdia_box.mdhd_box.timescale.get(),
        );
        // the edit list as Files' MP4 reader applies it
        let mut shift_us = 0;
        let info = d
            .tracks()
            .ok()
            .and_then(|t| t.iter().find(|t| t.track_id == track));
        for e in info
            .and_then(|i| i.edit_list.as_ref())
            .iter()
            .flat_map(|l| &l.entries)
        {
            if e.media_time < 0 {
                shift_us -= us(e.edit_duration as i64, m.mvhd_box.timescale.get());
            } else {
                shift_us += us(e.media_time, scale);
                break;
            }
        }
        new.push(track_of(kind, entry));
        ids.push(Mp4Id {
            track,
            scale,
            shift_us,
        });
    }
    if new.is_empty() {
        return Err("an init segment without audio or video".into());
    }
    let scale = m.mvhd_box.timescale.get();
    let duration = m
        .mvex_box
        .as_ref()
        .and_then(|x| x.mehd_box.as_ref())
        .map_or(m.mvhd_box.duration, |h| h.fragment_duration);
    inits.push(tracks_info(&new, us(duration as i64, scale).max(0) as u64));
    attach(b, tracks, new)?;
    b.mp4 = Some(d);
    b.ids = ids;
    Ok(())
}

fn media_mp4(b: &mut Buf, tracks: &mut [STrack], seg: &[u8], ctx: &Ctx) -> Result<(), String> {
    let d = b
        .mp4
        .as_mut()
        .ok_or("a media segment before the init segment")?;
    let samples = d
        .handle_media_segment(seg)
        .map_err(|e| format!("media segment: {e:?}"))?;
    let mut per: Vec<Vec<Coded>> = vec![Vec::new(); b.tracks.len()];
    for s in &samples {
        let Some(k) = b.ids.iter().position(|id| id.track == s.track.track_id) else {
            continue;
        };
        let Mp4Id {
            scale, shift_us, ..
        } = b.ids[k];
        let at = s.data_offset as usize;
        let data = seg
            .get(at..at + s.data_size)
            .ok_or("a sample outside its segment")?
            .to_vec();
        let ts = s.timestamp as i64;
        per[k].push(Coded {
            p: Packet {
                track: k,
                pts_us: us(ts + s.composition_time_offset.unwrap_or(0), scale) - shift_us,
                key: s.keyframe,
                data,
            },
            dts: us(ts, scale) - shift_us,
            dur: us(i64::from(s.duration), scale),
            track: tracks[b.tracks[k]].info.clone(),
        });
    }
    for (k, frames) in per.into_iter().enumerate() {
        tracks[b.tracks[k]].add(frames, ctx);
    }
    Ok(())
}

/// A sample entry as Files' MP4 reader describes it (H.264 avcC, AAC AudioSpecificConfig, OpusHead).
fn track_of(kind: Kind, e: &SampleEntry) -> Track {
    let mut t = Track {
        kind,
        codec: Codec::Other("an unknown codec"),
        width: 0,
        height: 0,
        rate: 0,
        channels: 0,
        config: Vec::new(),
    };
    match e {
        SampleEntry::Avc1(b) => {
            t.codec = Codec::H264;
            (t.width, t.height) = (b.visual.width.into(), b.visual.height.into());
            // the avcC box without its 8-byte header is the record
            t.config = b
                .avcc_box
                .encode_to_vec()
                .ok()
                .and_then(|v| v.get(8..).map(<[u8]>::to_vec))
                .unwrap_or_default();
        }
        SampleEntry::Vp08(b) => {
            t.codec = Codec::Vp8;
            (t.width, t.height) = (b.visual.width.into(), b.visual.height.into());
        }
        SampleEntry::Vp09(b) => {
            t.codec = Codec::Vp9;
            (t.width, t.height) = (b.visual.width.into(), b.visual.height.into());
        }
        SampleEntry::Mp4a(b) => {
            let dc = &b.esds_box.es.dec_config_descr;
            t.codec = match dc.object_type_indication {
                0x40 | 0x66..=0x68 => Codec::Aac,
                _ => Codec::Other("MP3"),
            };
            t.config = dc
                .dec_specific_info
                .as_ref()
                .map(|i| i.payload.clone())
                .unwrap_or_default();
            (t.rate, t.channels) = (
                b.audio.samplerate.integer.into(),
                b.audio.channelcount as u8,
            );
        }
        SampleEntry::Opus(b) => {
            let o = &b.dops_box;
            t.codec = Codec::Opus;
            (t.rate, t.channels) = (48_000, o.output_channel_count);
            // the OpusHead Ogg and Matroska carry (mapping family 0)
            let mut h = b"OpusHead".to_vec();
            h.extend_from_slice(&[1, o.output_channel_count]);
            h.extend_from_slice(&o.pre_skip.to_le_bytes());
            h.extend_from_slice(&o.input_sample_rate.to_le_bytes());
            h.extend_from_slice(&[0, 0, 0]);
            t.config = h;
        }
        _ => {}
    }
    t
}

// --- WebM ---

const EBML_HEAD: u32 = 0x1a45_dfa3;
const SEGMENT: u32 = 0x1853_8067;
const INFO: u32 = 0x1549_a966;
const TRACKS: u32 = 0x1654_ae6b;
const CLUSTER: u32 = 0x1f43_b675;
const TIMECODE: u32 = 0xe7;
const SIMPLE_BLOCK: u32 = 0xa3;
const BLOCK_GROUP: u32 = 0xa0;
/// An element of unknown size: what the Segment and Cluster are rewritten to.
const UNKNOWN: [u8; 8] = [0x01, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff];

/// An element header: (id, header length, size; `None` = unknown); `None` until it is all there.
fn ebml(b: &[u8]) -> Result<Option<(u32, usize, Option<u64>)>, String> {
    let Some(&f) = b.first() else { return Ok(None) };
    let il = f.leading_zeros() as usize + 1;
    if il > 4 {
        return Err("a broken WebM element id".into());
    }
    let Some(&s0) = b.get(il) else {
        return Ok(None);
    };
    let sl = s0.leading_zeros() as usize + 1;
    if sl > 8 {
        return Err("a broken WebM element size".into());
    }
    if b.len() < il + sl {
        return Ok(None);
    }
    let id = b[..il].iter().fold(0u32, |a, &x| a << 8 | u32::from(x));
    let size = b[il + 1..il + sl]
        .iter()
        .fold(u64::from(s0) & (0xff >> sl), |a, &x| a << 8 | u64::from(x));
    let unknown = size == (1u64 << (7 * sl)) - 1;
    Ok(Some((id, il + sl, (!unknown).then_some(size))))
}

fn parse_webm(
    b: &mut Buf,
    tracks: &mut Vec<STrack>,
    p: &mut Vec<u8>,
    ctx: &Ctx,
    inits: &mut Vec<MseTracks>,
) -> Result<(), String> {
    let mut i = 0;
    while let Some((id, hl, size)) = ebml(&p[i..])? {
        match id {
            SEGMENT => {
                if b.collecting {
                    b.head.extend_from_slice(&[0x18, 0x53, 0x80, 0x67]);
                    b.head.extend_from_slice(&UNKNOWN);
                }
                i += hl;
                continue;
            }
            CLUSTER => {
                flush(b, tracks, ctx)?;
                b.time.clear();
                i += hl;
                continue;
            }
            _ => {}
        }
        let size = size.ok_or_else(|| format!("WebM element {id:x} of unknown size"))?;
        let end = usize::try_from(size)
            .ok()
            .and_then(|s| s.checked_add(hl))
            .ok_or("a WebM element too big")?;
        if p.len() - i < end {
            break;
        }
        let el = &p[i..i + end];
        match id {
            EBML_HEAD => {
                b.head = el.to_vec();
                b.collecting = true;
            }
            INFO if b.collecting => b.head.extend_from_slice(el),
            TRACKS if b.collecting => {
                b.head.extend_from_slice(el);
                b.collecting = false;
                let m = Mkv::open(&b.head[..]).map_err(|e| format!("WebM init segment: {e:?}"))?;
                let new = m.tracks().to_vec();
                inits.push(tracks_info(&new, m.duration_us()));
                attach(b, tracks, new)?;
            }
            TIMECODE => {
                flush(b, tracks, ctx)?;
                b.time = el.to_vec();
            }
            SIMPLE_BLOCK | BLOCK_GROUP => b.batch.extend_from_slice(el),
            _ => {} // SeekHead, Cues, Tags, Void, ...
        }
        i += end;
    }
    p.drain(..i);
    flush(b, tracks, ctx)
}

/// The blocks gathered so far, parsed behind the init segment as one unknown-size Cluster.
fn flush(b: &mut Buf, tracks: &mut [STrack], ctx: &Ctx) -> Result<(), String> {
    if b.batch.is_empty() {
        return Ok(());
    }
    if !b.inited {
        b.batch.clear();
        return Err("a media segment before the init segment".into());
    }
    let mut bytes = b.head.clone();
    bytes.extend_from_slice(&[0x1f, 0x43, 0xb6, 0x75]);
    bytes.extend_from_slice(&UNKNOWN);
    bytes.extend_from_slice(&b.time);
    bytes.append(&mut b.batch);
    let mut m = Mkv::open(&bytes[..]).map_err(|e| format!("WebM cluster: {e:?}"))?;
    let mut per: Vec<Vec<Packet>> = vec![Vec::new(); b.tracks.len()];
    while let Some(p) = m.next().map_err(|e| format!("WebM block: {e:?}"))? {
        if let Some(v) = per.get_mut(p.track) {
            v.push(p);
        }
    }
    for (k, ps) in per.into_iter().enumerate() {
        let t = &mut tracks[b.tracks[k]];
        let info = t.info.clone();
        // WebM blocks carry no duration: the next block's time tells it
        let durs: Vec<i64> = (0..ps.len())
            .map(|i| {
                ps.get(i + 1)
                    .map_or(0, |n| (n.pts_us - ps[i].pts_us).max(0))
            })
            .collect();
        let frames = ps
            .into_iter()
            .zip(durs)
            .map(|(p, dur)| Coded {
                dts: p.pts_us,
                dur,
                track: info.clone(),
                p,
            })
            .collect();
        t.add(frames, ctx);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    pub(crate) fn clip(name: &str) -> Vec<u8> {
        std::fs::read(format!(
            "{}/../webengine/pages/{name}",
            env!("CARGO_MANIFEST_DIR")
        ))
        .unwrap()
    }

    /// The fMP4 clip split as an app would append it: ftyp+moov, then each moof+mdat.
    pub(crate) fn fmp4_segments() -> Vec<Vec<u8>> {
        let d = std::fs::read(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/data/clip-frag.mp4"
        ))
        .unwrap();
        let mut out: Vec<Vec<u8>> = Vec::new();
        let mut i = 0;
        while i < d.len() {
            let (ty, size) = box_at(&d[i..]).unwrap().unwrap();
            let start_new = matches!(&ty, b"moof" | b"mfra") || out.is_empty();
            if start_new {
                out.push(Vec::new());
            }
            out.last_mut().unwrap().extend_from_slice(&d[i..i + size]);
            i += size;
        }
        out.pop(); // mfra
        out
    }

    /// The WebM clip split at its Clusters: the init segment, then one media segment each.
    pub(crate) fn webm_segments() -> Vec<Vec<u8>> {
        let d = clip("clip.webm");
        let mut cuts: Vec<usize> = d
            .windows(4)
            .enumerate()
            .filter(|(_, w)| *w == [0x1f, 0x43, 0xb6, 0x75])
            .map(|(i, _)| i)
            .collect();
        cuts.insert(0, 0);
        cuts.push(d.len());
        cuts.windows(2).map(|w| d[w[0]..w[1]].to_vec()).collect()
    }

    fn all() -> Range<f64> {
        0.0..f64::INFINITY
    }

    #[test]
    fn fmp4_init_then_fragments_give_buffered_ranges() {
        let m = Mse::default();
        m.add_buffer(1, "video/mp4; codecs=\"avc1.4d400d, mp4a.40.2\"")
            .unwrap();
        let segs = fmp4_segments();
        assert_eq!(segs.len(), 5);
        let a = m.append(1, &segs[0], 0.0, all());
        assert_eq!(a.inits.len(), 1);
        assert_eq!((a.inits[0].video, a.inits[0].audio), (1, 1));
        assert_eq!(a.result.unwrap(), vec![]);
        assert_eq!(m.video_size(), Some((320, 180)));
        let mut last_end = 0.0;
        for s in &segs[1..] {
            let r = m.append(1, s, 0.0, all()).result.unwrap();
            assert_eq!(r.len(), 1, "{r:?}");
            assert!(r[0].start < 0.1 && r[0].end > last_end, "{r:?}");
            last_end = r[0].end;
        }
        assert!((3.9..4.2).contains(&last_end), "{last_end}");
        assert_eq!(m.buffered().len(), 1);
    }

    #[test]
    fn appends_split_anywhere_parse_the_same() {
        let whole: Vec<u8> = fmp4_segments().concat();
        let m = Mse::default();
        m.add_buffer(7, "video/mp4").unwrap();
        let mut r = None;
        for piece in whole.chunks(1000) {
            r = Some(m.append(7, piece, 0.0, all()).result.unwrap());
        }
        let r = r.unwrap();
        assert_eq!(r.len(), 1);
        assert!(r[0].end > 3.9, "{r:?}");
    }

    #[test]
    fn timestamp_offset_window_and_remove() {
        let segs = fmp4_segments();
        let m = Mse::default();
        m.add_buffer(1, "video/mp4").unwrap();
        m.append(1, &segs[0], 0.0, all());
        // a 10 s offset moves everything
        let r = m.append(1, &segs[1], 10.0, all()).result.unwrap();
        assert!(r[0].start >= 10.0 && r[0].start < 10.1, "{r:?}");
        // a window ending before the segment drops it all
        let r2 = m.append(1, &segs[2], 10.0, 0.0..5.0).result.unwrap();
        assert_eq!(r2, r);
        // remove everything: nothing buffered
        assert_eq!(m.remove(1, 0.0..100.0), vec![]);
    }

    #[test]
    fn a_gap_makes_two_ranges_and_remove_cuts_one() {
        let segs = fmp4_segments();
        let m = Mse::default();
        m.add_buffer(1, "video/mp4").unwrap();
        m.append(1, &segs[0], 0.0, all());
        m.append(1, &segs[1], 0.0, all());
        let r = m.append(1, &segs[3], 0.0, all()).result.unwrap();
        assert_eq!(r.len(), 2, "{r:?}");
        let r = m.remove(1, r[1].start..r[1].end);
        assert_eq!(r.len(), 1, "{r:?}");
    }

    #[test]
    fn webm_init_and_clusters() {
        let segs = webm_segments();
        assert!(segs.len() >= 4);
        let m = Mse::default();
        m.add_buffer(2, "video/webm; codecs=\"vp9, opus\"").unwrap();
        let a = m.append(2, &segs[0], 0.0, all());
        assert_eq!(a.inits.len(), 1);
        assert_eq!((a.inits[0].video, a.inits[0].audio), (1, 1));
        let mut end = 0.0;
        for s in &segs[1..] {
            let r = m.append(2, s, 0.0, all()).result.unwrap();
            assert_eq!(r.len(), 1, "{r:?}");
            end = r[0].end;
        }
        assert!((3.8..4.2).contains(&end), "{end}");
        // a cluster cut in two appends: the same frames
        let m2 = Mse::default();
        m2.add_buffer(2, "video/webm").unwrap();
        m2.append(2, &segs[0], 0.0, all());
        let half = segs[1].len() / 2;
        m2.append(2, &segs[1][..half], 0.0, all());
        let r = m2.append(2, &segs[1][half..], 0.0, all()).result.unwrap();
        let r1 = m.remove(2, 1.0..100.0);
        assert_eq!(r.len(), 1);
        assert!((r[0].end - r1[0].end).abs() < 0.05, "{r:?} {r1:?}");
    }

    #[test]
    fn errors_and_reopening() {
        let m = Mse::default();
        assert!(m.add_buffer(1, "video/ogg").is_err());
        m.add_buffer(1, "video/mp4").unwrap();
        // a fragment before the init segment
        let segs = fmp4_segments();
        assert!(m.append(1, &segs[1], 0.0, all()).result.is_err());
        assert!(m.append(9, &segs[0], 0.0, all()).result.is_err());
        m.end_of_stream();
        m.append(1, &segs[0], 0.0, all()).result.unwrap();
        assert!(!m.s.lock().unwrap().ended);
    }

    #[test]
    fn the_feed_waits_for_a_seek_target_to_be_appended() {
        let segs = fmp4_segments();
        let m = Mse::default();
        m.add_buffer(1, "video/mp4").unwrap();
        m.append(1, &segs[0], 0.0, all());
        m.append(1, &segs[1], 0.0, all());
        let w = Duration::from_millis(1);
        // from the start: the first frame is a key frame
        match m.next(Kind::Video, 0, w) {
            Next::Packet(c) => assert!(c.p.key && c.p.pts_us < 100_000),
            _ => panic!("no first frame"),
        }
        // a seek past what is buffered waits...
        m.seek(2_500_000, 1);
        assert!(matches!(m.next(Kind::Video, 1, w), Next::Wait));
        m.append(1, &segs[3], 0.0, all());
        // ... and starts at the key frame before it once it is there
        match m.next(Kind::Video, 1, w) {
            Next::Packet(c) => {
                assert!(c.p.key && c.p.pts_us <= 2_500_000 && c.p.pts_us > 1_500_000)
            }
            _ => panic!("no frame after the append"),
        }
        // a stale generation gets nothing
        assert!(matches!(m.next(Kind::Video, 0, w), Next::Wait));
        m.end_of_stream();
        while let Next::Packet(_) = m.next(Kind::Audio, 1, w) {}
        assert!(matches!(m.next(Kind::Audio, 1, w), Next::End));
    }
}
