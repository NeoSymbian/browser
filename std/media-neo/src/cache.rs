// SPDX-License-Identifier: Apache-2.0
//! The progressive player's input: the bytes `push_data` brings, kept as a sparse cache that Files' demuxers read
//! through [`ReadAt`]. A read waits (Condvar) until its range is there; a range the running fetch won't bring soon is
//! asked for with `SeekData(offset, lock)`, which makes the element restart its fetch there (a Range request).
//!
//! The element's side (htmlmediaelement.rs): a new fetch queues its data until the player sends `NeedData`; after
//! `EnoughData` it cancels a seekable fetch, so the cache asks for the next bytes again with `SeekData` when the read
//! position gets near the end of what it holds.

use std::collections::BTreeMap;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::Duration;

use neo_format_archive::{Error, ReadAt, Result};
use servo_base::generic_channel::{self, GenericReceiver};
use servo_media_player::{PlayerEvent, SeekLock, SeekLockMsg};

use crate::Events;

/// Chunks stop growing at this size, so old ones can be dropped whole.
const CHUNK_MAX: usize = 1 << 20;
/// The most the cache holds; past it, chunks behind the read position go first.
const CACHE_MAX: usize = 32 << 20;
/// Kept behind the read position.
const BEHIND: u64 = 2 << 20;
/// This much ahead of the read position: `EnoughData` (the element stops a seekable fetch).
const AHEAD_HIGH: u64 = 12 << 20;
/// After `EnoughData`, the fetch restarts (`SeekData`) once less than this is ahead.
const AHEAD_LOW: u64 = 3 << 20;
/// A missing range this close past the fetch's position is waited for, not asked for.
const NEAR: u64 = 1 << 20;
/// KErrCancel: what a read gets when it is interrupted (a seek, the end of the player).
pub const INTERRUPTED: i32 = -3;

pub struct Cache {
    s: Mutex<State>,
    cv: Condvar,
    events: Events,
}

#[derive(Default)]
struct State {
    /// start -> bytes; never overlapping.
    chunks: BTreeMap<u64, Vec<u8>>,
    bytes: usize,
    /// Where the next `push_data` lands.
    write_pos: u64,
    /// A `SeekData` is out and not unlocked: data from the old fetch is dropped.
    discard: bool,
    /// The unlock of a `SeekData` the reader stopped waiting for: answered on the next read.
    stale_lock: Option<(u64, GenericReceiver<SeekLockMsg>)>,
    size: Option<u64>,
    /// The fetch ended at `write_pos` (`end_of_stream`).
    eos: bool,
    seekable: bool,
    /// `EnoughData` was sent; the element stopped the fetch.
    backoff: bool,
    read_pos: u64,
    /// The input size or some data has come: `size()` can answer.
    known: bool,
    interrupted: bool,
    closed: bool,
}

impl Cache {
    pub fn new(events: Events) -> Arc<Cache> {
        Arc::new(Cache {
            s: Mutex::new(State {
                seekable: true,
                ..State::default()
            }),
            cv: Condvar::new(),
            events,
        })
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.s.lock().unwrap()
    }

    pub fn push(&self, data: &[u8]) {
        let enough = {
            let mut s = self.lock();
            if s.discard || s.closed {
                return;
            }
            let at = s.write_pos;
            s.insert(at, data);
            s.write_pos += data.len() as u64;
            s.known = true;
            s.evict();
            let ahead = s.write_pos.saturating_sub(s.read_pos);
            let enough = s.seekable && !s.backoff && ahead > AHEAD_HIGH;
            s.backoff |= enough;
            enough
        };
        self.cv.notify_all();
        if enough {
            let _ = self.events.send(PlayerEvent::EnoughData);
        }
    }

    pub fn end_of_stream(&self) {
        let mut s = self.lock();
        if !s.discard {
            s.eos = true;
            s.known = true;
            if s.size.is_none() {
                s.size = Some(s.write_pos);
            }
        }
        drop(s);
        self.cv.notify_all();
    }

    pub fn set_size(&self, size: u64) {
        let mut s = self.lock();
        s.size = Some(size);
        s.known = true;
        drop(s);
        self.cv.notify_all();
    }

    pub fn set_seekable(&self, seekable: bool) {
        let mut s = self.lock();
        s.seekable = seekable;
        if !seekable {
            // a response that ignored the Range header: the whole resource comes again from the start
            s.write_pos = 0;
        }
    }

    /// Wakes a waiting read with an error: a seek is coming.
    pub fn interrupt(&self) {
        self.lock().interrupted = true;
        self.cv.notify_all();
    }

    pub fn clear_interrupt(&self) {
        self.lock().interrupted = false;
    }

    pub fn close(&self) {
        let lock = {
            let mut s = self.lock();
            s.closed = true;
            s.stale_lock.take()
        };
        self.cv.notify_all();
        // the element will still unlock a SeekData it got (and panic on a closed channel): answer it from a thread
        if let Some((_, rx)) = lock {
            let _ = std::thread::Builder::new()
                .name("media-unlock".into())
                .spawn(move || {
                    if let Ok((_, ack)) = rx.try_recv_timeout(Duration::from_secs(30)) {
                        let _ = ack.send(());
                    }
                });
        }
    }

    /// Buffered ranges in bytes.
    pub fn ranges(&self) -> Vec<(u64, u64)> {
        let s = self.lock();
        let mut out: Vec<(u64, u64)> = Vec::new();
        for (&a, c) in &s.chunks {
            let b = a + c.len() as u64;
            match out.last_mut() {
                Some(l) if l.1 == a => l.1 = b,
                _ => out.push((a, b)),
            }
        }
        out
    }

    pub fn size_hint(&self) -> Option<u64> {
        self.lock().size
    }

    /// Blocks until `[pos, pos + buf.len())` (cut at the end) is there; asks for it when the fetch won't bring it.
    fn read(&self, pos: u64, buf: &mut [u8]) -> Result<usize> {
        let mut s = self.lock();
        loop {
            if s.closed || s.interrupted {
                return Err(Error::Io(INTERRUPTED));
            }
            if let Some((at, rx)) = s.stale_lock.take() {
                drop(s);
                self.finish_seek(at, rx)?;
                s = self.lock();
                continue;
            }
            let want = match s.size {
                Some(size) => buf.len().min(size.saturating_sub(pos) as usize),
                None => buf.len(),
            };
            s.read_pos = pos;
            let got = s.copy(pos, &mut buf[..want]);
            if got == want {
                let refill = s.backoff
                    && s.seekable
                    && !s.discard
                    && !s.eos
                    && s.write_pos.saturating_sub(pos) < AHEAD_LOW
                    && s.write_pos >= pos;
                if refill {
                    // the element stopped the fetch: start it again at the end of what is here
                    let at = s.write_pos;
                    drop(s);
                    self.request(at)?;
                }
                return Ok(got);
            }
            let miss = pos + got as u64;
            let coming = s.discard
                || (!s.backoff && !s.eos && miss >= s.write_pos && miss < s.write_pos + NEAR)
                || !s.seekable;
            if coming {
                s = self
                    .cv
                    .wait_timeout(s, Duration::from_millis(100))
                    .unwrap()
                    .0;
                continue;
            }
            drop(s);
            self.request(miss)?;
            s = self.lock();
        }
    }

    /// `SeekData(at)`: blocks until the element has restarted its fetch there.
    fn request(&self, at: u64) -> Result<()> {
        let Some((tx, rx)) = generic_channel::channel::<SeekLockMsg>() else {
            return Err(Error::Io(-1));
        };
        {
            let mut s = self.lock();
            s.discard = true;
            s.backoff = false;
        }
        log::debug!("media: SeekData({at})");
        let _ = self
            .events
            .send(PlayerEvent::SeekData(at, SeekLock { lock_channel: tx }));
        self.finish_seek(at, rx)
    }

    fn finish_seek(&self, at: u64, rx: GenericReceiver<SeekLockMsg>) -> Result<()> {
        loop {
            match rx.try_recv_timeout(Duration::from_millis(100)) {
                Ok((ok, ack)) => {
                    {
                        let mut s = self.lock();
                        s.discard = false;
                        if ok {
                            s.write_pos = at;
                            s.eos = false;
                        }
                    }
                    let _ = ack.send(());
                    if !ok {
                        return Err(Error::Io(-1));
                    }
                    // the new fetch's data waits in the element until we ask
                    let _ = self.events.send(PlayerEvent::NeedData);
                    return Ok(());
                }
                Err(generic_channel::TryReceiveError::Empty) => {
                    let mut s = self.lock();
                    if s.closed || s.interrupted {
                        s.stale_lock = Some((at, rx));
                        return Err(Error::Io(INTERRUPTED));
                    }
                }
                Err(_) => {
                    self.lock().discard = false;
                    return Err(Error::Io(-1));
                }
            }
        }
    }

    /// Waits until `size()` can answer.
    fn size(&self) -> u64 {
        let mut s = self.lock();
        while !s.known && !s.closed && !s.interrupted {
            s = self
                .cv
                .wait_timeout(s, Duration::from_millis(100))
                .unwrap()
                .0;
        }
        // shortcut: without Content-Length and before the end, the size is unknown: "very far"
        s.size.unwrap_or(u64::MAX / 4)
    }
}

impl State {
    fn insert(&mut self, mut at: u64, mut data: &[u8]) {
        // the part already held by an earlier chunk is the same bytes: skip it
        if let Some((&a, c)) = self.chunks.range(..=at).next_back() {
            let end = a + c.len() as u64;
            if end > at {
                let skip = ((end - at) as usize).min(data.len());
                data = &data[skip..];
                at += skip as u64;
            }
        }
        while !data.is_empty() {
            // up to the next chunk
            let next = self.chunks.range(at..).next().map(|(&a, _)| a);
            let room = next.map_or(data.len(), |n| ((n - at) as usize).min(data.len()));
            if room == 0 {
                let n = next.unwrap();
                let skip = (self.chunks[&n].len()).min(data.len());
                data = &data[skip..];
                at += skip as u64;
                continue;
            }
            let (part, rest) = data.split_at(room);
            // grow the chunk that ends here, or start one
            let prev = self
                .chunks
                .range(..at)
                .next_back()
                .filter(|(a, c)| *a + c.len() as u64 == at && c.len() < CHUNK_MAX)
                .map(|(&a, _)| a);
            let take = match prev {
                Some(p) => {
                    let c = self.chunks.get_mut(&p).unwrap();
                    let take = part.len().min(CHUNK_MAX - c.len());
                    c.extend_from_slice(&part[..take]);
                    take
                }
                None => {
                    let take = part.len().min(CHUNK_MAX);
                    self.chunks.insert(at, part[..take].to_vec());
                    take
                }
            };
            self.bytes += take;
            at += take as u64;
            data = &data[take..];
            let _ = rest;
        }
    }

    /// Copies the bytes at `pos` it has, contiguous; returns how many.
    fn copy(&self, pos: u64, buf: &mut [u8]) -> usize {
        let mut got = 0;
        while got < buf.len() {
            let at = pos + got as u64;
            let Some((&a, c)) = self.chunks.range(..=at).next_back() else {
                break;
            };
            let off = (at - a) as usize;
            if off >= c.len() {
                break;
            }
            let n = (c.len() - off).min(buf.len() - got);
            buf[got..got + n].copy_from_slice(&c[off..off + n]);
            got += n;
        }
        got
    }

    fn evict(&mut self) {
        while self.bytes > CACHE_MAX {
            let keep_from = self.read_pos.saturating_sub(BEHIND);
            let Some((&a, c)) = self.chunks.iter().next() else {
                return;
            };
            if a + c.len() as u64 > keep_from {
                // shortcut: nothing behind to drop; the ahead part is bounded by EnoughData only for seekable input
                return;
            }
            let c = self.chunks.remove(&a).unwrap();
            self.bytes -= c.len();
        }
    }
}

/// The demuxers' view of a [`Cache`].
pub struct Reader(pub Arc<Cache>);

impl ReadAt for Reader {
    fn read_at(&self, pos: u64, buf: &mut [u8]) -> Result<usize> {
        self.0.read(pos, buf)
    }

    fn size(&self) -> u64 {
        self.0.size()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use servo_base::generic_channel::GenericCallback;
    use std::sync::mpsc;

    fn events() -> (Events, mpsc::Receiver<PlayerEvent>) {
        let (tx, rx) = mpsc::channel();
        let cb = GenericCallback::new(move |e: std::result::Result<PlayerEvent, _>| {
            if let Ok(e) = e {
                let _ = tx.send(e);
            }
        })
        .unwrap();
        (cb, rx)
    }

    #[test]
    fn chunks_merge_and_overlaps_are_skipped() {
        let mut s = State::default();
        s.insert(0, &[1, 2, 3]);
        s.insert(3, &[4, 5]);
        s.insert(10, &[10, 11]);
        s.insert(4, &[9, 6, 7, 8, 9, 10, 11, 12]);
        assert_eq!(s.bytes, 12);
        let mut b = [0u8; 13];
        assert_eq!(s.copy(0, &mut b), 12);
        assert_eq!(b[..12], [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 10, 11]);
        let mut b = [0u8; 4];
        assert_eq!(s.copy(20, &mut b), 0);
    }

    #[test]
    fn a_read_waits_for_its_bytes() {
        let (ev, _rx) = events();
        let c = Cache::new(ev);
        c.set_size(8);
        let r = Reader(c.clone());
        let t = std::thread::spawn(move || {
            let mut b = [0u8; 6];
            let n = r.read_at(2, &mut b).unwrap();
            (n, b)
        });
        std::thread::sleep(Duration::from_millis(30));
        c.push(&[0, 1, 2, 3]);
        std::thread::sleep(Duration::from_millis(30));
        c.push(&[4, 5, 6, 7]);
        assert_eq!(t.join().unwrap(), (6, [2, 3, 4, 5, 6, 7]));
        // past the end: fewer bytes
        let mut b = [0u8; 4];
        assert_eq!(Reader(c.clone()).read_at(6, &mut b).unwrap(), 2);
    }

    /// Data out of order: the element answers each SeekData with a fetch from that offset.
    #[test]
    fn seek_data_restarts_the_fetch_where_the_read_is() {
        let file: Vec<u8> = (0..4u32 << 20).map(|i| (i % 251) as u8).collect();
        let (ev, rx) = events();
        let c = Cache::new(ev);
        c.set_size(file.len() as u64);
        c.push(&file[..1000]);
        let element = {
            let (c, file) = (c.clone(), file.clone());
            std::thread::spawn(move || {
                let mut seeks = Vec::new();
                while let Ok(e) = rx.recv_timeout(Duration::from_secs(2)) {
                    if let PlayerEvent::SeekData(at, lock) = e {
                        seeks.push(at);
                        lock.unlock(true);
                        c.push(&file[at as usize..at as usize + 64 * 1024]);
                    }
                }
                seeks
            })
        };
        let r = Reader(c.clone());
        let mut b = vec![0u8; 5000];
        let far = 3 << 20;
        assert_eq!(r.read_at(far, &mut b).unwrap(), 5000);
        assert_eq!(b, file[far as usize..far as usize + 5000]);
        // the start is still there; a read there needs no new fetch
        assert_eq!(r.read_at(0, &mut b[..1000]).unwrap(), 1000);
        assert_eq!(&b[..1000], &file[..1000]);
        drop(r);
        c.close();
        assert_eq!(element.join().unwrap(), vec![far]);
    }

    #[test]
    fn an_interrupt_ends_a_waiting_read() {
        let (ev, _rx) = events();
        let c = Cache::new(ev);
        c.set_size(100);
        let r = Reader(c.clone());
        let t = std::thread::spawn(move || r.read_at(0, &mut [0u8; 10]));
        std::thread::sleep(Duration::from_millis(20));
        c.interrupt();
        assert_eq!(t.join().unwrap(), Err(Error::Io(INTERRUPTED)));
    }
}
