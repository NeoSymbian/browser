// SPDX-License-Identifier: Apache-2.0
//! Where the decoder threads get their coded frames: [`Queues`] filled by the progressive player's demux thread, or
//! the MSE store ([`crate::mse::Mse`]). Every request carries the player's seek generation; a stale one gets nothing.

use std::collections::VecDeque;
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use neo_format_media::av::{Kind, Packet, Track};

/// One coded frame with its decode time, duration and track (the decoder is made from the track's config, and made
/// again when an MSE init segment changes it).
#[derive(Clone, Debug)]
pub struct Coded {
    pub p: Packet,
    pub dts: i64,
    pub dur: i64,
    pub track: Arc<Track>,
}

pub enum Next {
    Packet(Coded),
    /// This kind has no more frames (or none at all).
    End,
    /// Nothing yet: ask again.
    Wait,
}

pub trait Feed: Send + Sync {
    /// The next frame of `kind` for seek generation `epoch`, waiting up to `wait`.
    fn next(&self, kind: Kind, epoch: u64, wait: Duration) -> Next;
    /// Playback goes on from `us` (generation `epoch`).
    fn seek(&self, us: i64, epoch: u64);
    fn stop(&self);
}

pub fn index(kind: Kind) -> usize {
    match kind {
        Kind::Video => 0,
        Kind::Audio => 1,
    }
}

/// How far ahead the demux thread reads, per kind.
const QUEUE_US: i64 = 2_000_000;
const QUEUE_MAX: usize = 400;

enum Item {
    P(Coded),
    End,
}

#[derive(Default)]
struct QState {
    q: [VecDeque<Item>; 2],
    epoch: u64,
    /// A seek for the demux thread: (time, generation).
    seek: Option<(i64, u64)>,
    stopped: bool,
}

/// The progressive player's packet queues, between its demux thread and the decoder threads.
#[derive(Default)]
pub struct Queues {
    s: Mutex<QState>,
    cv: Condvar,
}

impl Queues {
    fn full(q: &VecDeque<Item>) -> bool {
        let pts = |i: &Item| match i {
            Item::P(c) => Some(c.p.pts_us),
            Item::End => None,
        };
        let span = match (q.front().and_then(pts), q.back().and_then(pts)) {
            (Some(a), Some(b)) => b - a,
            _ => 0,
        };
        q.len() >= QUEUE_MAX || span > QUEUE_US
    }

    /// Queues a frame (or the end, `c = None`) of generation `epoch`; waits while that queue is full. False when the
    /// generation is over (a seek) or the player stopped.
    pub fn push(&self, kind: Kind, c: Option<Coded>, epoch: u64) -> bool {
        let mut s = self.s.lock().unwrap();
        loop {
            if s.stopped || s.epoch != epoch {
                return false;
            }
            if c.is_none() || !Self::full(&s.q[index(kind)]) {
                break;
            }
            s = self
                .cv
                .wait_timeout(s, Duration::from_millis(100))
                .unwrap()
                .0;
        }
        s.q[index(kind)].push_back(c.map_or(Item::End, Item::P));
        drop(s);
        self.cv.notify_all();
        true
    }

    /// The seek the demux thread must do, if any; waits up to `wait` for one.
    pub fn take_seek(&self, wait: Duration) -> Option<(i64, u64)> {
        let mut s = self.s.lock().unwrap();
        if s.seek.is_none() && !s.stopped && !wait.is_zero() {
            s = self.cv.wait_timeout(s, wait).unwrap().0;
        }
        s.seek.take()
    }

    pub fn stopped(&self) -> bool {
        self.s.lock().unwrap().stopped
    }

    pub fn epoch(&self) -> u64 {
        self.s.lock().unwrap().epoch
    }
}

impl Feed for Queues {
    fn next(&self, kind: Kind, epoch: u64, wait: Duration) -> Next {
        let mut s = self.s.lock().unwrap();
        for _ in 0..2 {
            if s.epoch == epoch
                && let Some(i) = s.q[index(kind)].pop_front()
            {
                drop(s);
                self.cv.notify_all();
                return match i {
                    Item::P(c) => Next::Packet(c),
                    Item::End => Next::End,
                };
            }
            if s.stopped {
                return Next::End;
            }
            s = self.cv.wait_timeout(s, wait).unwrap().0;
        }
        Next::Wait
    }

    fn seek(&self, us: i64, epoch: u64) {
        let mut s = self.s.lock().unwrap();
        s.epoch = epoch;
        s.q.iter_mut().for_each(VecDeque::clear);
        s.seek = Some((us, epoch));
        drop(s);
        self.cv.notify_all();
    }

    fn stop(&self) {
        self.s.lock().unwrap().stopped = true;
        self.cv.notify_all();
    }
}
