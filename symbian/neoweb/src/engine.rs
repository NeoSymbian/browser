// SPDX-License-Identifier: GPL-3.0-only
//! The session and frame buffers shared with NEOWEBE.EXE.

use alloc::{rc::Rc, vec, vec::Vec};
use core::pin::pin;
use e32::chunk::Chunk;
use e32::ipc::{Session, TIpcArgs, TVersion};
use e32::process::Process;
use e32::sys::{self, TPtr8, TPtrC8, err};
use neoweb_proto::{
    Command, EVENT_MAX, Event, FrameHeader, Joiner, Route, SERVER_NAME, VERSION, func, route,
};
use slint::{Image, Rgb8Pixel, SharedPixelBuffer};

const KERR_CORRUPT: i32 = -20;
/// The engine in this build's ROM (`Z:`), when it is there.
const ROM_ENGINE: &str = "z:\\sys\\bin\\neowebe.exe";

fn connect() -> Result<Session, i32> {
    let (major, minor, build) = VERSION;
    Session::connect(
        SERVER_NAME,
        TVersion {
            major,
            minor,
            build,
        },
    )
}

async fn start_server() -> Result<Session, i32> {
    match connect() {
        Err(err::KERR_NOT_FOUND | err::KERR_SERVER_TERMINATED) => {}
        result => return result,
    }
    // the engine of this ROM first: C: is shared by both A/B slots, so a C:\sys\bin copy can belong to the other
    // slot's build (and speak another protocol); C: (drive=c builds) after it
    let process = match Process::spawn(ROM_ENGINE, "--serve") {
        Err(err::KERR_NOT_FOUND | err::KERR_PATH_NOT_FOUND) => {
            Process::spawn("neowebe.exe", "--serve")?
        }
        r => r?,
    };
    process.resume();
    for _ in 0..100 {
        e32::time::delay(100_000).await;
        if let Some((_, reason)) = process.exit_info() {
            return Err(if reason < 0 {
                reason
            } else {
                err::KERR_SERVER_TERMINATED
            });
        }
        match connect() {
            Err(err::KERR_NOT_FOUND | err::KERR_SERVER_TERMINATED) => {}
            result => return result,
        }
    }
    Err(err::KERR_TIMED_OUT)
}

/// GL3: the buffers' handles, their width in pixels and `(skip, top, rows)` (see [`Engine::buffers`]).
pub type GlTarget<'a> = (&'a [i32], i32, (i32, i32, i32));

pub struct Engine {
    session: Rc<Session>,
    chunk: Chunk,
    header: FrameHeader,
}

impl Engine {
    pub async fn start() -> Result<Self, i32> {
        let session = start_server().await?;
        let handle = session.send_receive(func::FRAMES, &TIpcArgs::new())?;
        if handle == 0 {
            return Err(KERR_CORRUPT);
        }
        let chunk = Chunk::from_handle(handle);
        // SAFETY: Exec::ChunkSize takes the open chunk handle in r0 and returns its committed byte count.
        let size =
            unsafe { sys::swi::exec4::<{ sys::execs::slow::CHUNK_SIZE }>(handle as u32, 0, 0, 0) }
                as i32;
        if chunk.base().is_null() || size < FrameHeader::SIZE as i32 {
            return Err(KERR_CORRUPT);
        }
        // SAFETY: FRAMES publishes the initialized repr(C) header at the page-aligned start of this mapping.
        let header = unsafe { chunk.base().cast::<FrameHeader>().read_volatile() };
        let [first, second] = header.offsets;
        let bytes = header
            .stride
            .checked_mul(header.height)
            .ok_or(KERR_CORRUPT)?;
        if header.magic != FrameHeader::MAGIC
            || header.width == 0
            || header.height == 0
            || header.width > header.stride / 4
            || first < FrameHeader::SIZE as u32
            || second.checked_sub(first).is_none_or(|room| room < bytes)
            || (size as u32)
                .checked_sub(second)
                .is_none_or(|room| room < bytes)
        {
            return Err(KERR_CORRUPT);
        }
        Ok(Self {
            session: Rc::new(session),
            chunk,
            header,
        })
    }

    /// The caller keeps this watch across UI events and timers, until the engine disconnects.
    pub fn watch(&self) -> Watch {
        Watch {
            session: self.session.clone(),
            bytes: vec![0; EVENT_MAX],
            join: Joiner::default(),
        }
    }

    pub fn send(&self, command: Command) -> Result<(), i32> {
        // what NEOWEB asks of the engine, on the debug log (not the frequent ones)
        if !matches!(
            command,
            Command::Touch { .. } | Command::FrameShown { .. } | Command::Key { .. }
        ) {
            let s = alloc::format!("{:?}", command);
            e32::dprintln!("neoweb: -> {}", &s[..s.floor_char_boundary(120)]);
        }
        let bytes = command.encode();
        let descriptor = TPtrC8::new(&bytes);
        let mut args = TIpcArgs::new();
        args.desc8(0, &descriptor);
        self.session.send_receive(func::COMMAND, &args).map(|_| ())
    }

    /// WB7c's direct path ([`func::SURFACE`]): `Some((surface handle, width, rows, turn))` hands the engine NEOWEB's
    /// neoui surface for the playing video to draw into; `None` takes it back.
    pub fn surface(&self, target: Option<(i32, i32, i32, i32)>) -> Result<(), i32> {
        let mut args = TIpcArgs::new();
        if let Some((h, w, rows, turn)) = target {
            args.handle(0, h).int(1, w).int(2, rows).int(3, turn);
        } else {
            args.int(1, 0);
        }
        e32::dprintln!("neoweb: -> Surface {:?}", target.map(|t| (t.1, t.2, t.3)));
        self.session.send_receive(func::SURFACE, &args).map(|_| ())
    }

    /// GL3's GPU page path ([`func::BUFFERS`]): NEOWEB's neoui 1.26 buffers (chunk handles, `width` pixels a row) for
    /// the engine's page frames, written into buffer rows `top..top + rows` from page row `skip`; `None` ends it.
    pub fn buffers(&self, target: Option<GlTarget<'_>>) -> Result<(), i32> {
        let Some((handles, width, (skip, top, rows))) = target else {
            let mut args = TIpcArgs::new();
            args.int(0, 0).int(1, 0);
            e32::dprintln!("neoweb: -> Buffers off");
            return self.session.send_receive(func::BUFFERS, &args).map(|_| ());
        };
        e32::dprintln!(
            "neoweb: -> Buffers {} rows {}+{} skip {}",
            handles.len(),
            top,
            rows,
            skip
        );
        for (i, &h) in handles.iter().enumerate() {
            let mut args = TIpcArgs::new();
            args.handle(0, h)
                .int(
                    1,
                    neoweb_proto::buffers_arg(i as u8, handles.len() as u8, skip as u8),
                )
                .int(2, width)
                .int(3, top & 0xffff | rows << 16);
            self.session.send_receive(func::BUFFERS, &args)?;
        }
        Ok(())
    }

    /// GL5's page plane ([`func::PLANE`]): NEOWEB's neoui video-plane buffers (chunk handles), `w` x `h` pixels,
    /// `stride` bytes a row, for the engine to draw the page into; `None` ends it.
    pub fn plane(&self, target: Option<(&[i32], i32, i32, i32)>) -> Result<(), i32> {
        let Some((handles, w, h, stride)) = target else {
            let mut args = TIpcArgs::new();
            args.int(0, 0).int(1, 0);
            e32::dprintln!("neoweb: -> Plane off");
            return self.session.send_receive(func::PLANE, &args).map(|_| ());
        };
        e32::dprintln!("neoweb: -> Plane {} {}x{}", handles.len(), w, h);
        for (i, &handle) in handles.iter().enumerate() {
            let mut args = TIpcArgs::new();
            args.handle(0, handle)
                .int(1, i as i32 | (handles.len() as i32) << 8)
                .int(2, w & 0xffff | h << 16)
                .int(3, stride);
            self.session.send_receive(func::PLANE, &args)?;
        }
        Ok(())
    }

    /// GL3: the engine's session, for neoapp's fill callback ([`fill`]).
    pub fn session(&self) -> Rc<Session> {
        self.session.clone()
    }

    /// Copy a published frame while its buffer is held. The caller returns it with FrameShown after installing the image.
    pub fn frame(&self, buffer: u8, width: u32, height: u32) -> Result<Image, i32> {
        let &offset = self
            .header
            .offsets
            .get(usize::from(buffer))
            .ok_or(KERR_CORRUPT)?;
        if width == 0 || height == 0 || width > self.header.width || height > self.header.height {
            return Err(KERR_CORRUPT);
        }
        let stride = self.header.stride as usize;
        let row_bytes = width as usize * 4;
        // SAFETY: start checked both buffer extents against the committed mapping. Only this published buffer is
        // borrowed: the engine cannot write to it again until the caller sends FrameShown.
        let source = unsafe {
            core::slice::from_raw_parts(
                self.chunk.base().add(offset as usize),
                stride * height as usize,
            )
        };
        // An opaque RGB image (WB5b): Slint's software renderer copies it, where an RGBA one is blended per pixel
        // (measured on the Pixel: 41-56 ms a frame to draw the RGBA page). shortcut: still one copy per frame.
        let mut pixels = SharedPixelBuffer::<Rgb8Pixel>::new(width, height);
        let w = width as usize;
        for (dst, src) in pixels
            .make_mut_bytes()
            .chunks_exact_mut(w * 3)
            .zip(source.chunks_exact(stride))
        {
            for (d, s) in dst
                .as_chunks_mut::<3>()
                .0
                .iter_mut()
                .zip(src[..row_bytes].as_chunks::<4>().0)
            {
                *d = [s[0], s[1], s[2]];
            }
        }
        Ok(Image::from_rgb8(pixels))
    }
}

pub struct Watch {
    session: Rc<Session>,
    bytes: Vec<u8>,
    /// an event's parts so far (1.8)
    join: Joiner,
}

// Dropping a pending e32 SendFuture waits for completion. Cancel on its session before dropping the future/descriptor.
struct Cancel<'a>(&'a Session, bool);

impl Drop for Cancel<'_> {
    fn drop(&mut self) {
        if !self.1 {
            let _ = self.0.send_receive(func::CANCEL, &TIpcArgs::new());
        }
    }
}

impl Watch {
    /// The next event and its tab (1.8: joined from its parts).
    pub async fn next(mut self) -> (Self, Result<TabEvent, i32>) {
        loop {
            match self.part().await {
                Ok(None) => {}
                Ok(Some(e)) => return (self, Ok(e)),
                Err(e) => return (self, Err(e)),
            }
        }
    }

    async fn part(&mut self) -> Result<Option<(u32, Event)>, i32> {
        let mut descriptor = TPtr8::new(&mut self.bytes);
        let result = {
            let mut args = TIpcArgs::new();
            args.des8(0, &mut descriptor);
            let future = pin!(self.session.send(func::NEXT_EVENT, &args));
            let mut cancel = Cancel(&self.session, false);
            let result = future.await;
            cancel.1 = true;
            result
        };
        let event = result.and_then(|n| {
            if n as usize != descriptor.len() {
                return Err(KERR_CORRUPT);
            }
            let bytes = self.bytes.get(..n as usize).ok_or(KERR_CORRUPT)?;
            self.join.push(bytes).map_err(|_| KERR_CORRUPT)
        });
        if let Ok(Some((tab, e))) = &event
            && !matches!(e, Event::Frame { .. } | Event::Download { .. })
        {
            let s = alloc::format!("{:?}", e);
            e32::dprintln!("neoweb: <- {} {}", tab, &s[..s.floor_char_boundary(120)]);
        }
        event
    }
}

/// An event and its tab (1.8).
type TabEvent = (u32, Event);

type Request<T> = core::pin::Pin<alloc::boxed::Box<dyn core::future::Future<Output = T>>>;

/// Own the pinned operation between calls to select, including while a fresh engine is starting.
pub enum Connection {
    Starting(Request<Result<Engine, i32>>),
    Online {
        engine: Engine,
        next: Request<(Watch, Result<TabEvent, i32>)>,
        /// the tab last opened or activated (1.8: only its events are taken)
        shown: Option<u32>,
    },
    Offline,
}

pub enum Update {
    Connected,
    Event(Event),
}

impl Connection {
    pub fn start() -> Self {
        Self::Starting(alloc::boxed::Box::pin(Engine::start()))
    }

    pub async fn next(&mut self) -> Result<Update, i32> {
        match self {
            Self::Starting(start) => {
                let engine = start.await?;
                let next = alloc::boxed::Box::pin(engine.watch().next());
                *self = Self::Online {
                    engine,
                    next,
                    shown: None,
                };
                Ok(Update::Connected)
            }
            Self::Online {
                engine,
                next,
                shown,
            } => loop {
                let (watch, event) = next.as_mut().await;
                *next = alloc::boxed::Box::pin(watch.next());
                let (tab, event) = event?;
                match route(*shown, tab, &event) {
                    Route::Take => {
                        if let Event::Created { tab, .. } = event {
                            *shown = Some(tab); // the engine shows a page's new window at once
                        }
                        return Ok(Update::Event(event));
                    }
                    other => {
                        let s = alloc::format!("{:?}", event);
                        e32::dprintln!(
                            "neoweb: drop tab {} (shown {:?}) {}",
                            tab,
                            shown,
                            &s[..s.floor_char_boundary(80)]
                        );
                        if let Route::Answer(c) = other {
                            engine.send(c)?;
                        }
                    }
                }
            },
            Self::Offline => core::future::pending().await,
        }
    }

    pub fn send(&mut self, command: Command) -> Result<(), i32> {
        match self {
            Self::Online { engine, shown, .. } => {
                if let Command::Open { tab, .. } | Command::Activate { tab } = command {
                    *shown = Some(tab);
                }
                engine.send(command)
            }
            // a page to show: start the engine again (Connected reopens the current tab)
            Self::Offline
                if matches!(
                    command,
                    Command::Load(_)
                        | Command::Open { .. }
                        | Command::Reload
                        | Command::Activate { .. }
                ) =>
            {
                *self = Self::start();
                Ok(())
            }
            // Connected sends the latest viewport and requested URL, including edits made during launch.
            Self::Offline | Self::Starting(_) => Ok(()),
        }
    }

    pub fn surface(&self, target: Option<(i32, i32, i32, i32)>) -> Result<(), i32> {
        match self {
            Self::Online { engine, .. } => engine.surface(target),
            _ => Err(err::KERR_SERVER_TERMINATED),
        }
    }

    pub fn frame(&self, buffer: u8, width: u32, height: u32) -> Result<Image, i32> {
        match self {
            Self::Online { engine, .. } => engine.frame(buffer, width, height),
            _ => Err(err::KERR_SERVER_TERMINATED),
        }
    }

    pub fn buffers(&self, target: Option<GlTarget<'_>>) -> Result<(), i32> {
        match self {
            Self::Online { engine, .. } => engine.buffers(target),
            _ => Err(err::KERR_SERVER_TERMINATED),
        }
    }

    pub fn plane(&self, target: Option<(&[i32], i32, i32, i32)>) -> Result<(), i32> {
        match self {
            Self::Online { engine, .. } => engine.plane(target),
            _ => Err(err::KERR_SERVER_TERMINATED),
        }
    }

    pub fn session(&self) -> Option<Rc<Session>> {
        match self {
            Self::Online { engine, .. } => Some(engine.session()),
            _ => None,
        }
    }
}

/// GL3: the newest page frame into NEOWEB's buffer `index` ([`func::FILL`]), in memory when this returns.
pub fn fill(session: &Session, index: usize) -> Result<(), i32> {
    let mut args = TIpcArgs::new();
    args.int(0, index as i32);
    session.send_receive(func::FILL, &args).map(|_| ())
}
