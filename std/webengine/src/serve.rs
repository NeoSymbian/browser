// SPDX-License-Identifier: Apache-2.0
//! `neowebe --serve` (browser WB4c): the engine process behind NEOWEB. An IPC thread runs the server
//! [`neoweb_proto::SERVER_NAME`]; the main thread runs Servo, takes the commands it queues and posts events and
//! frames back (protocol: app/neoweb-proto).
//!
//! - **Threads:** Servo's WebView is `Rc` and stays on the main thread. The IPC thread owns the e32 `Server` (bound
//!   to the thread that created it); both share [`Shared`] under one mutex. A held NEXT_EVENT [`Message`] is
//!   completed by whichever thread has the next event: message handles are valid in every thread of the process.
//! - **Frames:** one global chunk, two RGBA8 buffers sized for [`MAX_W`] × [`MAX_H`]. A buffer is written only while
//!   NEOWEB doesn't hold it (between [`Event::Frame`] and [`Command::FrameShown`]), so painting never outruns showing.
//! - **Frames in the surface (WB9b):** while NEOWEB hands over its surface for the page (`SURFACE` with a negative
//!   turn), WebRender composites straight into those rows and [`Event::Frame`] names [`SURFACE_FRAME`] for buffer;
//!   the rows are written again only after its [`Command::FrameShown`], and never once `SURFACE` took them back.
//! - **Lifetime:** the server is transient: when the last session closes, the engine exits; NEOWEB starts it again.
//! - **Controls (WB5a):** keys become Servo keyboard presses; a focused field's input method, script dialogs, page
//!   unloads, `<select>` and file pickers go to NEOWEB as events with an id and wait in [`Controls`] for the answer.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use dpi::PhysicalSize;
use e32::chunk::Chunk;
use e32::server::{Message, Server, Service};
use e32::sys::TVersion;
use euclid::Scale;
use neoweb_proto::{
    Command, DialogKind, Event, FrameHeader, GL_FRAME, Load, MediaOp, NO_TAB, PLANE_FRAME,
    PageErrorKind, PressKind, Rect, SURFACE_FRAME, SelectItem, SelectOp, TouchKind, func,
};
use servo::{
    AllowOrDenyRequest, ClipboardDelegate, Code, ConsoleLogLevel, CookieSource,
    CreateNewWebViewRequest, DevicePoint, EmbedderControl, EmbedderControlId, EventLoopWaker,
    FilePicker, ImeEvent, InputEvent, InputEventId, InputEventResult, InputMethodType, JSValue,
    Key, KeyState, KeyboardEvent, LoadStatus, Location, Modifiers, MouseButton, MouseButtonAction,
    MouseButtonEvent, MouseMoveEvent, NamedKey, PrefValue, SelectElement, SelectElementOption,
    SelectElementOptionOrOptgroup, SimpleDialog, StorageType, StringRequest, TouchEvent,
    TouchEventType, TouchId, TouchPointerType, UserContentManager, UserScript, WebView,
    WebViewBuilder, WebViewDelegate, WebViewPoint, WheelDelta, WheelEvent, WheelMode,
};

use crate::Waker;
use crate::tabs::Tabs;

/// The largest page area a frame buffer holds (the Pixel 3a XL's 1080 px width, its full height).
pub const MAX_W: u32 = 1080;
pub const MAX_H: u32 = 2400;
const KERR_CANCEL: i32 = -3;
const KERR_NOT_SUPPORTED: i32 = -5;
const KERR_ARGUMENT: i32 = -6;
const KERR_IN_USE: i32 = -14;

/// NEOWEB's surface rows the page goes into (WB9b): `SURFACE` with turn −1 − `top`. The main thread holds the lock while
/// it paints, so taking the rows back waits for a frame in progress.
#[derive(Clone, Copy, PartialEq)]
struct PageSurface {
    /// the chunk's first pixel (kept mapped: [`Engine::kept`]), `stride` pixels a row
    base: usize,
    stride: usize,
    top: usize,
    rows: usize,
}

type PageRef = Arc<Mutex<Option<PageSurface>>>;

/// What the IPC thread and the main thread share.
#[derive(Default)]
struct Shared {
    cmds: VecDeque<Command>,
    /// encoded NEXT_EVENT parts (1.8)
    events: VecDeque<Vec<u8>>,
    /// The session's outstanding NEXT_EVENT.
    held: Option<Message>,
    /// Sessions open; the engine exits when the last one closes.
    sessions: u32,
    /// A new client: it holds no buffer.
    reset: bool,
    quit: bool,
    /// GL3: the GPU page path's calls, for the main thread (the GL context's), each answered when done
    gl_ops: VecDeque<(Message, GlOp)>,
}

/// GL3: a GPU page path call (protocol 1.12).
enum GlOp {
    /// `func::BUFFERS`: NEOWEB's buffer `index` of `count`, a chunk this process holds
    Import {
        index: usize,
        count: usize,
        chunk: Chunk,
        width: usize,
        skip: usize,
        top: usize,
        rows: usize,
    },
    /// `func::BUFFERS` with count 0: the path ends
    End,
    /// `func::FILL`
    Fill(usize),
    /// GL5's `func::PLANE`: NEOWEB's display-plane buffer `index` of `count`, `w` x `h` pixels, `stride` bytes a row
    Plane {
        index: usize,
        count: usize,
        chunk: Chunk,
        w: i32,
        h: i32,
        stride: i32,
    },
    /// `func::PLANE` with count 0: the page plane ends
    PlanesEnd,
}

// SAFETY: a chunk handle is the process's (EOwnerProcess), usable and closable from any of its threads
unsafe impl Send for GlOp {}

impl Shared {
    /// Deliver `e`, about `tab` (1.8), to the held NEXT_EVENT, or queue it; its later parts are queued.
    fn post(&mut self, tab: u32, e: Event) {
        let mut parts = neoweb_proto::parts(tab, &e).into_iter();
        if let Some(m) = self.held.take() {
            complete_event(m, &parts.next().unwrap_or_default());
        }
        self.events.extend(parts);
    }
}

fn complete_event(m: Message, b: &[u8]) {
    match m.write8(0, b, 0) {
        Ok(()) => m.complete(b.len() as i32),
        Err(err) => m.complete(err),
    }
}

type SharedRef = Arc<Mutex<Shared>>;

/// The server side: runs on the IPC thread.
struct Engine {
    shared: SharedRef,
    waker: Waker,
    chunk_handle: i32,
    page: PageRef,
    /// NEOWEB's surface chunk, open until the engine ends: SWGL may still point into it after the page path ends
    kept: Option<Chunk>,
    /// WebRender composites with SwCompositor: the page path is possible (set once the context is made)
    composites: Arc<AtomicBool>,
    /// GL3: the context draws on the GPU: the GPU page path is possible (set once the context is made)
    gpu: Arc<AtomicBool>,
}

impl Engine {
    /// `func::SURFACE`: starts the direct video path into NEOWEB's surface (slot 0), or ends it (a width of 0). WB9b: a
    /// negative turn starts the page path instead, at row −1 − turn, `rows` rows. Either replaces the other.
    fn surface(&mut self, m: &Message) -> i32 {
        let (w, rows, turn) = (m.int(1), m.int(2), m.int(3));
        // the page path ends first (waiting for a paint in progress); the shared lock isn't held: paints post events
        if self.page.lock().unwrap().take().is_some() {
            println!("neowebe: page surface off");
        }
        if turn < 0 && w > 0 && rows > 0 {
            if !self.composites.load(Ordering::Relaxed) {
                println!(
                    "neowebe: page surface refused: the frames are on the GPU, read back until NEOWEB hands its buffers"
                );
                return KERR_NOT_SUPPORTED;
            }
            media_neo::surface::set(None);
            let chunk = match m.open_chunk(0) {
                Ok(c) => c,
                Err(e) => {
                    println!("neowebe: page surface: open {e}");
                    return e;
                }
            };
            let top = (-1 - turn) as usize;
            *self.page.lock().unwrap() = Some(PageSurface {
                base: chunk.base() as usize,
                stride: w as usize,
                top,
                rows: rows as usize,
            });
            self.kept = Some(chunk);
            self.waker.wake();
            println!("neowebe: page surface {w}x{rows} at row {top}");
            return 0;
        }
        if w <= 0 || rows <= 0 {
            media_neo::surface::set(None);
            println!("neowebe: video surface off");
            return 0;
        }
        let chunk = match m.open_chunk(0) {
            Ok(c) => c,
            Err(e) => {
                println!("neowebe: video surface: open {e}");
                return e;
            }
        };
        let surface = media_neo::surface::Surface {
            base: chunk.base().cast(),
            stride: w as usize,
            rows: rows as usize,
            turn: if turn == 1 {
                media_neo::surface::Turn::Quarter
            } else {
                media_neo::surface::Turn::None
            },
        };
        let to = (self.shared.clone(), NO_TAB);
        let told: media_neo::surface::Told =
            Box::new(move |seq| post(&to, Event::VideoFrame { seq }));
        media_neo::surface::set(Some((surface, Box::new(SendChunk(chunk)), told)));
        // the page stops painting: wake the loop so a pending paint sees it
        self.waker.wake();
        println!("neowebe: video surface {w}x{rows} turn {turn}");
        0
    }
}

/// The surface chunk's handle, kept open by media-neo while it draws there.
struct SendChunk(#[allow(dead_code)] Chunk);
// SAFETY: a chunk handle is the process's (EOwnerProcess), usable and closable from any of its threads.
unsafe impl Send for SendChunk {}

impl Service for Engine {
    type Session = ();

    fn connect(&mut self, v: TVersion) -> Result<(), i32> {
        let (major, _, _) = neoweb_proto::VERSION;
        if v.major as u8 != major {
            return Err(KERR_NOT_SUPPORTED);
        }
        let mut s = self.shared.lock().unwrap();
        s.sessions += 1;
        s.reset = true;
        Ok(())
    }

    fn message(&mut self, _: &mut (), m: Message) {
        match m.function() {
            func::COMMAND => {
                let cmd = m.read8_vec(0).ok().and_then(|b| Command::decode(&b).ok());
                match cmd {
                    // the direct video path's answer, straight to the waiting video thread
                    Some(Command::VideoShown { seq }) => {
                        media_neo::surface::shown(seq);
                        m.complete(0);
                    }
                    Some(c) => {
                        self.shared.lock().unwrap().cmds.push_back(c);
                        m.complete(0);
                        self.waker.wake();
                    }
                    None => m.complete(KERR_ARGUMENT),
                }
            }
            func::NEXT_EVENT => {
                let mut s = self.shared.lock().unwrap();
                match s.events.pop_front() {
                    Some(b) => complete_event(m, &b),
                    // shortcut: one held request for the whole engine (one NEOWEB); per-session queues if a second
                    // client ever connects
                    None if s.held.is_some() => m.complete(KERR_IN_USE),
                    None => s.held = Some(m),
                }
            }
            func::FRAMES => m.complete_with_handle(self.chunk_handle),
            func::SURFACE => {
                let r = self.surface(&m);
                m.complete(r);
            }
            // GL3: done on the main thread, which completes them
            func::BUFFERS | func::FILL | func::PLANE if !self.gpu.load(Ordering::Relaxed) => {
                m.complete(KERR_NOT_SUPPORTED)
            }
            func::BUFFERS => {
                let (index, count, skip) = neoweb_proto::buffers_parts(m.int(1));
                let op = if count == 0 {
                    GlOp::End
                } else {
                    match m.open_chunk(0) {
                        Ok(chunk) => GlOp::Import {
                            index: index.into(),
                            count: count.into(),
                            chunk,
                            width: m.int(2).max(0) as usize,
                            skip: skip.into(),
                            top: (m.int(3) & 0xffff) as usize,
                            rows: (m.int(3) >> 16 & 0xffff) as usize,
                        },
                        Err(e) => return m.complete(e),
                    }
                };
                self.shared.lock().unwrap().gl_ops.push_back((m, op));
                self.waker.wake();
            }
            func::PLANE => {
                let (index, count) = ((m.int(1) & 0xff) as usize, (m.int(1) >> 8 & 0xff) as usize);
                let op = if count == 0 {
                    GlOp::PlanesEnd
                } else {
                    match m.open_chunk(0) {
                        Ok(chunk) => GlOp::Plane {
                            index,
                            count,
                            chunk,
                            w: m.int(2) & 0xffff,
                            h: m.int(2) >> 16 & 0xffff,
                            stride: m.int(3),
                        },
                        Err(e) => return m.complete(e),
                    }
                };
                self.shared.lock().unwrap().gl_ops.push_back((m, op));
                self.waker.wake();
            }
            func::FILL => {
                let i = m.int(0).max(0) as usize;
                self.shared
                    .lock()
                    .unwrap()
                    .gl_ops
                    .push_back((m, GlOp::Fill(i)));
                self.waker.wake();
            }
            func::CANCEL => {
                if let Some(h) = self.shared.lock().unwrap().held.take() {
                    h.complete(KERR_CANCEL);
                }
                m.complete(0);
            }
            _ => m.complete(KERR_NOT_SUPPORTED),
        }
    }

    fn disconnect(&mut self, _: ()) -> std::ops::ControlFlow<()> {
        *self.page.lock().unwrap() = None; // before the shared lock: a paint holding the page's posts events
        let mut s = self.shared.lock().unwrap();
        if let Some(h) = s.held.take() {
            h.complete(KERR_CANCEL);
        }
        s.events.clear(); // a client that comes next starts afresh (and gets the frame buffers back: `reset`)
        media_neo::surface::set(None);
        s.sessions -= 1;
        if s.sessions == 0 {
            s.quit = true;
            drop(s);
            self.waker.wake();
            return std::ops::ControlFlow::Break(());
        }
        std::ops::ControlFlow::Continue(())
    }
}

/// Servo's notifications, turned into protocol events.
struct Delegate {
    shared: SharedRef,
    frame_ready: std::cell::Cell<bool>,
    controls: RefCell<Controls>,
    tabs: RefCell<Tabs>,
    downloads: RefCell<crate::downloads::Downloads>,
    /// for a page's new windows
    ctx: Rc<dyn crate::swgl::PageContext>,
    dpr: std::cell::Cell<f32>,
    /// when each page's load started, for the debug log's `neowebe: load` line (WB8d)
    load_started: RefCell<std::collections::HashMap<servo::WebViewId, std::time::Instant>>,
}

impl Delegate {
    fn post(&self, tab: u32, e: Event) {
        self.shared.lock().unwrap().post(tab, e);
    }

    /// `view`'s tab, for its events (1.8).
    fn tab(&self, view: &WebView) -> u32 {
        self.tabs.borrow_mut().of(view).map_or(NO_TAB, |t| t.id)
    }
}

/// A control NEOWEB shows for the page, until its answer comes.
enum Pending {
    Dialog(SimpleDialog),
    Unload(AllowOrDenyRequest),
    Select(SelectElement),
    Files(FilePicker),
    Clipboard(StringRequest),
    /// A sent sign-in, until Save password is answered (only the latest is kept).
    Login(neoweb_core::passwords::Login),
}

/// The controls waiting for NEOWEB, by protocol id. An unanswered one is answered by its `Drop` (Servo's default:
/// dismissed) when it is hidden or the engine ends.
#[derive(Default)]
struct Controls {
    next: u32,
    open: Vec<(u32, Option<EmbedderControlId>, Pending)>,
    /// The focused field's input method while it has the keyboard.
    ime: Option<EmbedderControlId>,
    /// An editing host (contenteditable) has the keyboard (WB9c, helper.js's `neoweb:edit`).
    editable: bool,
    /// Ctrl (0x11) came from the keyboard's edit bar: the next key goes with it.
    ctrl: bool,
}

impl Controls {
    fn add(&mut self, control: Option<EmbedderControlId>, p: Pending) -> u32 {
        self.next = self.next.wrapping_add(1);
        self.open.push((self.next, control, p));
        self.next
    }

    fn take(&mut self, id: u32) -> Option<Pending> {
        let i = self.open.iter().position(|(i, ..)| *i == id)?;
        Some(self.open.remove(i).2)
    }
}

/// The start of the console line helper.js writes for a download link.
/// GL6: a test's start page: the first page NEOWEB opens after the engine starts goes to the address in this file.
const START_URL: &str = "C:/neowebe.url";
const DOWNLOAD_MARK: &str = "neoweb:download ";
/// helper.js's line for an editing host: ` 1` tapped (it wants the keyboard), ` 0` left (WB9c).
const EDIT_MARK: &str = "neoweb:edit ";

/// Our error page's console line after the token: ` cert|net <base64 certificate or -> <reason>` (UI5).
fn page_error(view: &WebView, line: &str) -> Option<Event> {
    let mut parts = line.trim_start().splitn(3, ' ');
    let kind = match parts.next()? {
        "cert" => PageErrorKind::Cert,
        "net" => PageErrorKind::Net,
        _ => return None,
    };
    let cert = parts.next()?;
    let summary = neoweb_core::safety::base64(cert)
        .and_then(|der| neoweb_core::safety::cert_summary(&der))
        .unwrap_or_default();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64);
    let reason = neoweb_core::safety::cert_reason(
        parts.next().unwrap_or(""),
        &summary,
        &neoweb_core::safety::date_of(now),
    );
    println!("neowebe: page error {kind:?}: {reason}");
    Some(Event::PageError {
        kind,
        reason,
        host: view
            .url()
            .and_then(|u| u.host_str().map(str::to_owned))
            .unwrap_or_default(),
        issued_to: summary.issued_to,
        issued_by: summary.issued_by,
        valid_from: summary.valid_from,
        valid_until: summary.valid_until,
    })
}

/// The neoui keyboard (`KEYBOARD` mode) for a field: number and phone pads, else text.
fn keyboard_mode(t: InputMethodType) -> u8 {
    match t {
        InputMethodType::Number => 3,
        InputMethodType::Tel => 4,
        _ => 1,
    }
}

impl Delegate {
    /// A thread-safe way to post events about `tab` (downloads run on their own threads).
    fn poster(&self, tab: u32) -> crate::downloads::Post {
        let shared = self.shared.clone();
        Arc::new(move |e| shared.lock().unwrap().post(tab, e))
    }

    /// A page event of `view`: the shown tab's as is, another tab's as TabInfo (WB5c).
    fn page(&self, view: &WebView, e: Event) {
        let routed = self.tabs.borrow_mut().route(view, e);
        if let Some((tab, e)) = routed {
            self.post(tab, e);
        }
    }

    /// A navigation asked of `view` (load, reload, back, forward): its load's start for the `neowebe: load` line.
    fn load_start(&self, view: &WebView) {
        self.load_started
            .borrow_mut()
            .insert(view.id(), std::time::Instant::now());
        // WB10f: the `neowebe: phases` line counts from here
        servo::profile_traits::loadstats::reset();
    }

    fn shown(&self, view: &WebView) -> bool {
        let tabs = self.tabs.borrow();
        tabs.shown_view().is_some_and(|v| v.id() == view.id())
    }
}

impl WebViewDelegate for Delegate {
    fn notify_load_status_changed(&self, view: WebView, status: LoadStatus) {
        let load = match status {
            LoadStatus::Started => Load::Started,
            LoadStatus::HeadParsed => Load::HeadParsed,
            LoadStatus::Complete | LoadStatus::Stopped => Load::Complete,
        };
        // WB8d's measure: `neowebe: load Complete MS URL`, MS from Started (the time NEOWEB shows the page loading)
        // (WB9b) or from the command that started it: Servo doesn't always report Started; the entry goes at the end
        let mut started = self.load_started.borrow_mut();
        if matches!(status, LoadStatus::Started) {
            // a page that goes takes its editing host's focus with it (WB9c)
            self.controls.borrow_mut().editable = false;
            started.entry(view.id()).or_insert_with(|| {
                servo::profile_traits::loadstats::reset();
                std::time::Instant::now()
            });
        } else if let Some(t) = started.get(&view.id()) {
            let url = view.url().map(|u| u.to_string()).unwrap_or_default();
            let line = format!(
                "neowebe: load {status:?} {} ms {url}",
                t.elapsed().as_millis()
            );
            // the debug port takes under 256 bytes a line
            println!("{}", &line[..line.floor_char_boundary(240)]);
            if matches!(load, Load::Complete) {
                started.remove(&view.id());
                // WB10f: where the load's time went (docs apps/browser/wb10-round.md)
                let line = format!("neowebe: {}", servo::profile_traits::loadstats::summary());
                println!("{}", &line[..line.floor_char_boundary(240)]);
            }
        }
        drop(started);
        self.page(&view, Event::Load(load));
    }

    fn notify_url_changed(&self, view: WebView, url: url::Url) {
        self.page(&view, Event::Url(url.into()));
    }

    fn notify_page_title_changed(&self, view: WebView, title: Option<String>) {
        self.page(&view, Event::Title(title.unwrap_or_default()));
    }

    fn notify_history_changed(&self, view: WebView, entries: Vec<url::Url>, current: usize) {
        if let Some(t) = self.tabs.borrow_mut().of(&view) {
            t.history = entries.iter().map(|u| u.to_string()).collect();
            t.at = current;
        }
        let e = Event::History {
            back: current > 0,
            forward: current + 1 < entries.len(),
        };
        self.page(&view, e);
    }

    fn notify_new_frame_ready(&self, view: WebView) {
        if self.shown(&view) {
            self.frame_ready.set(true);
        }
    }

    /// A page's new window (`target=_blank`, `window.open`): a tab of its own, shown at once (WB5c).
    fn request_create_new(&self, parent: WebView, request: CreateNewWebViewRequest) {
        let mut b = request
            .builder(self.ctx.clone())
            .hidpi_scale_factor(Scale::new(self.dpr.get()))
            .delegate(parent.delegate())
            .clipboard_delegate(parent.clipboard_delegate());
        if let Some(ucm) = parent.user_content_manager() {
            b = b.user_content_manager(ucm);
        }
        let view = b.build();
        let mut tabs = self.tabs.borrow_mut();
        let opener = tabs.of(&parent).map_or(0, |t| t.id);
        let tab = tabs.engine_id();
        tabs.add(tab, view);
        let events = tabs.show(tab);
        drop(tabs);
        self.post(tab, Event::Created { tab, opener });
        for e in events {
            self.post(tab, e);
        }
        self.frame_ready.set(true);
    }

    fn notify_input_event_handled(&self, _: WebView, id: InputEventId, result: InputEventResult) {
        if TOUCH.get().1 == Some(id) {
            // bits: 1 prevented by script, 2 consumed, 4 not dispatched
            println!(
                "neowebe: drag's first move handled, result {:#x}",
                result.bits()
            );
        }
    }

    fn notify_crashed(&self, _: WebView, reason: String, _backtrace: Option<String>) {
        println!("neowebe: crashed: {reason}");
        self.post(NO_TAB, Event::Crashed(reason));
    }

    fn show_embedder_control(&self, view: WebView, control: EmbedderControl) {
        let tab = self.tab(&view);
        let mut c = self.controls.borrow_mut();
        let ctl = control.id();
        let event = match control {
            EmbedderControl::InputMethod(im) => {
                // a field focused by script, before the user touched the page, gets no keyboard
                if !im.allow_virtual_keyboard() {
                    return;
                }
                c.ime = Some(ctl);
                // a touched field of a sign-in form gets the site's saved sign-in (B11, WB8e); not from inside
                // Servo's callback
                if let Some(script) = crate::logins::fill_script(&view) {
                    defer(move || view.evaluate_javascript(&script, |_| {}));
                }
                Event::Keyboard {
                    mode: keyboard_mode(im.input_method_type()),
                }
            }
            EmbedderControl::SimpleDialog(d) => {
                let (kind, text, value) = match &d {
                    SimpleDialog::Alert(a) => {
                        (DialogKind::Alert, a.message().to_owned(), String::new())
                    }
                    SimpleDialog::Confirm(a) => {
                        (DialogKind::Confirm, a.message().to_owned(), String::new())
                    }
                    SimpleDialog::Prompt(p) => (
                        DialogKind::Prompt,
                        p.message().to_owned(),
                        p.current_value().to_owned(),
                    ),
                };
                let id = c.add(Some(ctl), Pending::Dialog(d));
                Event::Dialog {
                    id,
                    kind,
                    text,
                    value,
                }
            }
            EmbedderControl::SelectElement(sel) => {
                let chosen = sel.selected_options();
                let item = |o: &SelectElementOption| SelectItem {
                    id: o.id as u32,
                    label: o.label.clone(),
                    disabled: o.is_disabled,
                    selected: chosen.contains(&o.id),
                };
                let mut items = Vec::new();
                for o in sel.options() {
                    match o {
                        SelectElementOptionOrOptgroup::Option(o) => items.push(item(o)),
                        SelectElementOptionOrOptgroup::Optgroup { label, options } => {
                            items.push(SelectItem {
                                id: SelectItem::GROUP,
                                label: label.clone(),
                                disabled: true,
                                selected: false,
                            });
                            items.extend(options.iter().map(item));
                        }
                    }
                }
                let multiple = sel.allow_select_multiple();
                let id = c.add(Some(ctl), Pending::Select(sel));
                Event::Select {
                    id,
                    multiple,
                    items,
                }
            }
            EmbedderControl::FilePicker(f) => {
                let accept = f
                    .filter_patterns()
                    .iter()
                    .map(|p| p.0.trim_start_matches('.'))
                    .collect::<Vec<_>>()
                    .join(",");
                let multiple = f.allow_select_multiple();
                let id = c.add(Some(ctl), Pending::Files(f));
                Event::FilePick {
                    id,
                    multiple,
                    accept,
                }
            }
            // the link menu is WB5c; a colour picker keeps its colour (both answer on drop)
            EmbedderControl::ContextMenu(_) | EmbedderControl::ColorPicker(_) => return,
        };
        drop(c);
        self.post(tab, event);
    }

    fn hide_embedder_control(&self, view: WebView, id: EmbedderControlId) {
        let mut c = self.controls.borrow_mut();
        // dropping it answers with Servo's default; a late hide can't close a newer field's keyboard (ids differ)
        c.open.retain(|(_, ctl, _)| *ctl != Some(id));
        if c.ime == Some(id) {
            c.ime = None;
            // a field left for an editing host keeps the keyboard (their events can come in either order)
            if c.editable {
                return;
            }
            drop(c);
            self.post(self.tab(&view), Event::Keyboard { mode: 0 });
        }
    }

    fn notify_fullscreen_state_changed(&self, view: WebView, on: bool) {
        println!("neowebe: full screen {on}");
        if !on {
            media_neo::surface::set(None);
        }
        self.page(&view, Event::Fullscreen { on });
    }

    fn show_console_message(&self, view: WebView, _: ConsoleLogLevel, message: String) {
        // an editing host's keyboard (WB9c): only right after a touch, as a field's needs the user's activation
        if let Some(on) = message.strip_prefix(EDIT_MARK) {
            let on = on == "1";
            if on
                && !LAST_TAP
                    .get()
                    .is_some_and(|t| t.elapsed() < Duration::from_secs(2))
            {
                return;
            }
            let mut c = self.controls.borrow_mut();
            c.editable = on;
            // leaving it for a field keeps the field's keyboard
            let post = on || c.ime.is_none();
            drop(c);
            if post {
                println!("neowebe: editing host keyboard {on}");
                self.post(self.tab(&view), Event::Keyboard { mode: on as u8 });
            }
            return;
        }
        // media.js (WB7c): the page's media for NEOWEB's controls and screen
        if let Some(rest) = message.strip_prefix(neoweb_core::media::MARK) {
            let title = view.page_title().unwrap_or_default();
            let host = view
                .url()
                .and_then(|u| u.host_str().map(str::to_owned))
                .unwrap_or_default();
            if let Some(m) = neoweb_core::media::report(rest, &title, &host) {
                self.page(&view, Event::Media(m));
            }
            return;
        }
        // our error pages (resources.rs), with this run's token: a site can't fake one
        if let Some(rest) = message
            .strip_prefix(crate::resources::ERROR_MARK)
            .and_then(|r| r.strip_prefix(crate::resources::TOKEN.as_str()))
        {
            if let Some(e) = page_error(&view, rest) {
                self.page(&view, e);
            }
            return;
        }
        // logins::script's report; a page can fake it, but all it gets is our own "Save password?" sheet, and a
        // saved sign-in is kept for the page's own host
        if let Some(rest) = message.strip_prefix(crate::logins::MARK) {
            let site = view.url().and_then(|u| u.host_str().map(str::to_owned));
            if let (Some(site), Some((user, password))) =
                (site, neoweb_core::passwords::parse_report(rest))
            {
                let mut c = self.controls.borrow_mut();
                c.open.retain(|(.., p)| !matches!(p, Pending::Login(_)));
                let login = neoweb_core::passwords::Login {
                    site,
                    user: user.clone(),
                    password,
                };
                if crate::logins::known(&login) {
                    return;
                }
                let id = c.add(None, Pending::Login(login));
                drop(c);
                self.post(self.tab(&view), Event::Login { id, user });
            }
        } else if let Some(url) = message.strip_prefix(DOWNLOAD_MARK)
            && url.starts_with("http")
            // only right after the user touched the page: a page's own console line is no download (review #7)
            && LAST_TAP.get().is_some_and(|t| t.elapsed() < Duration::from_secs(2))
        {
            self.downloads.borrow_mut().start(url, self.poster(NO_TAB));
        }
    }

    fn request_unload(&self, view: WebView, request: AllowOrDenyRequest) {
        let id = self
            .controls
            .borrow_mut()
            .add(None, Pending::Unload(request));
        self.post(
            self.tab(&view),
            Event::Dialog {
                id,
                kind: DialogKind::Unload,
                text: "Leave this page? Changes you made may not be saved.".into(),
                value: String::new(),
            },
        );
    }
}

/// The page's clipboard is the shell's (through NEOWEB).
impl ClipboardDelegate for Delegate {
    fn get_text(&self, view: WebView, request: StringRequest) {
        let id = self
            .controls
            .borrow_mut()
            .add(None, Pending::Clipboard(request));
        self.post(self.tab(&view), Event::ClipboardGet { id });
    }

    fn set_text(&self, view: WebView, text: String) {
        self.post(self.tab(&view), Event::ClipboardSet(text));
    }
}

/// NEOWEB's answer to control `id` (an unknown or late id is ignored: its control was hidden).
fn answer(d: &Delegate, cmd: Command) {
    let id = match &cmd {
        Command::Answer { id, .. }
        | Command::Choose { id, .. }
        | Command::Files { id, .. }
        | Command::Clipboard { id, .. } => *id,
        _ => return,
    };
    let Some(p) = d.controls.borrow_mut().take(id) else {
        return;
    };
    match (p, cmd) {
        (Pending::Dialog(SimpleDialog::Prompt(mut p)), Command::Answer { ok: true, text, .. }) => {
            p.set_current_value(&text);
            p.confirm();
        }
        (Pending::Dialog(dlg), Command::Answer { ok, .. }) => {
            if ok {
                dlg.confirm()
            } else {
                dlg.dismiss()
            }
        }
        (Pending::Unload(r), Command::Answer { ok, .. }) => {
            if ok {
                r.allow()
            } else {
                r.deny()
            }
        }
        (Pending::Select(mut sel), Command::Choose { cancel, picked, .. }) => {
            if !cancel {
                sel.select(picked.into_iter().map(|i| i as usize).collect());
                sel.submit();
            }
        }
        (Pending::Files(mut f), Command::Files { paths, .. }) => {
            if paths.is_empty() {
                f.dismiss();
            } else {
                f.select(&paths.into_iter().map(Into::into).collect::<Vec<_>>());
                f.submit();
            }
        }
        (Pending::Clipboard(r), Command::Clipboard { text, .. }) => r.success(text),
        (Pending::Login(login), Command::Answer { ok: true, .. }) => crate::logins::save(login),
        _ => {} // a mismatched answer: the control answers on drop
    }
}

/// A key from the shell's keyboard (presses only) as a Servo press and release.
fn key(webview: &WebView, controls: &RefCell<Controls>, code: u32) {
    let mut c = controls.borrow_mut();
    if code == 0x11 {
        c.ctrl = true;
        return;
    }
    let modifiers = if std::mem::take(&mut c.ctrl) {
        Modifiers::CONTROL
    } else {
        Modifiers::empty()
    };
    drop(c);
    let key = match code {
        8 => Key::Named(NamedKey::Backspace),
        9 => Key::Named(NamedKey::Tab),
        13 => Key::Named(NamedKey::Enter),
        27 => Key::Named(NamedKey::Escape),
        0xF807 => Key::Named(NamedKey::ArrowLeft),
        0xF808 => Key::Named(NamedKey::ArrowRight),
        0xF809 => Key::Named(NamedKey::ArrowUp),
        0xF80A => Key::Named(NamedKey::ArrowDown),
        _ => match char::from_u32(code) {
            Some(ch) if !ch.is_control() => Key::Character(ch.to_string()),
            _ => return,
        },
    };
    for state in [KeyState::Down, KeyState::Up] {
        let event = KeyboardEvent::new_without_event(
            state,
            key.clone(),
            Code::Unidentified,
            Location::Standard,
            modifiers,
            false,
            false,
        );
        webview.notify_input_event(InputEvent::Keyboard(event));
    }
}

/// Frame timing on the debug log, every 2 s while frames are made.
#[derive(Default)]
struct Stats {
    frames: u32,
    /// of them composited into NEOWEB's surface (WB9b)
    direct: u32,
    /// of them read back from the GPU into a frame buffer (GL8: no page path from NEOWEB)
    read: u32,
    /// GL13: of those, the one each gap between NEOWEB's buffers lets through (the rows resized)
    read_gap: u32,
    paint: Duration,
    copy: Duration,
    /// GL9: the main thread's waits: for NEOWEB (a GPU page frame not filled yet), for Servo (no new frame), other
    idle: [Duration; 3],
    /// GL5: of the frames, those drawn straight into the page plane
    planes: u32,
    /// GL9: GPU page frames filled, and their time from posted to NEOWEB's FILL
    filled: u32,
    fill_after: Duration,
    since: Option<std::time::Instant>,
    /// the last direct frame: its dirty rectangle and a sample of the rows (NEOWEB logs the same sample of its own)
    last: Option<(Rect, u32)>,
}

/// GL9: what the main thread waited for ([`Stats::idle`]).
#[derive(Clone, Copy)]
enum Idle {
    Neoweb,
    Servo,
    Other,
}

/// GL9: the longest a GPU page frame NEOWEB doesn't fill holds the next paint back.
const GL_UNFILLED: Duration = Duration::from_millis(100);

/// GL13: the longest the page waits for NEOWEB's buffers again after its GPU page path ended (the toolbar showing or
/// hiding resizes the rows: NEOWEB gives the new rows' buffers once they held still, its SETTLE_MS later). One frame
/// is read back for NEOWEB to show meanwhile; more cost this thread 100-160 ms each on the Pixel (3-7 per fling).
const GL_REGAP: Duration = Duration::from_millis(1000);

impl Stats {
    fn idle(&mut self, d: Duration, why: Idle) {
        if self.since.is_some() {
            self.idle[why as usize] += d;
        }
    }

    fn add(&mut self, paint: Duration, copy: Duration, direct: bool) {
        self.since.get_or_insert_with(std::time::Instant::now);
        self.frames += 1;
        self.direct += u32::from(direct);
        self.read += u32::from(!copy.is_zero());
        self.paint += paint;
        self.copy += copy;
    }

    fn report(&mut self) {
        if let Some(t) = self.since
            && t.elapsed() >= Duration::from_secs(2)
        {
            let n = self.frames.max(1);
            println!(
                "neowebe: {} frames/{} ms: paint avg {} ms, copy avg {} ms, {} direct, {} into the page plane{}",
                self.frames,
                t.elapsed().as_millis(),
                self.paint.as_millis() / n as u128,
                self.copy.as_millis() / n as u128,
                self.direct,
                self.planes,
                if self.read > 0 {
                    format!(
                        ", {} read back ({} between buffers): NEOWEB gave no page path (its \"neoweb: gpu page path\" line says why)",
                        self.read, self.read_gap
                    )
                } else {
                    String::new()
                }
            );
            let ms = |d: Duration| d.as_millis();
            println!(
                "neowebe: main thread idle {} ms for NEOWEB, {} ms for Servo, {} ms other; {} filled, posted to FILL avg {:.1} ms",
                ms(self.idle[Idle::Neoweb as usize]),
                ms(self.idle[Idle::Servo as usize]),
                ms(self.idle[Idle::Other as usize]),
                self.filled,
                self.fill_after.as_secs_f64() * 1000.0 / self.filled.max(1) as f64
            );
            if let Some((d, sum)) = self.last {
                println!(
                    "neowebe: direct dirty {},{} {}x{}, rows sample {sum:08x}",
                    d.x, d.y, d.w, d.h
                );
            }
            *self = Self::default();
        }
    }
}

/// WB9b's check that NEOWEB sees what was composited: every 61st pixel of `h` rows `w` wide (`stride` apart), summed.
/// NEOWEB's `rows_sample` is the same.
fn rows_sample(px: &[u32], stride: usize, w: usize, h: usize) -> u32 {
    (0..w * h)
        .step_by(61)
        .fold(0u32, |a, i| a.wrapping_add(px[i / w * stride + i % w]))
}

/// The two frame buffers and NEOWEB's surface (WB9b): which frame (if any) NEOWEB still holds in each.
#[derive(Default)]
struct Buffers {
    held: [Option<u32>; 2],
    surface: Option<u32>,
    /// GL5: the page plane's buffers (frames drawn into them, until NEOWEB's FrameShown), and which set they are
    /// (`func::PLANE` index-0 calls since the client came: its frames name it, mod 4)
    plane: [Option<u32>; neoweb_proto::PLANES],
    plane_set: u8,
    seq: u32,
}

impl Buffers {
    fn free(&self) -> Option<usize> {
        self.held.iter().position(Option::is_none)
    }

    fn shown(&mut self, seq: u32) {
        for h in self
            .held
            .iter_mut()
            .chain([&mut self.surface])
            .chain(&mut self.plane)
        {
            if *h == Some(seq) {
                *h = None;
            }
        }
    }
}

fn input(webview: &WebView, d: &Delegate, cmd: Command) {
    match cmd {
        Command::Touch { kind, id, x, y } => {
            if kind == TouchKind::Up {
                LAST_TAP.set(Some(std::time::Instant::now()));
            }
            let (moves, watched) = TOUCH.get();
            TOUCH.set(match kind {
                TouchKind::Down => (0, None),
                TouchKind::Move => (moves + 1, watched),
                _ => (moves, watched),
            });
            if kind == TouchKind::Up {
                println!("neowebe: touch up at {x},{y} after {moves} moves");
            }
            let first_move = kind == TouchKind::Move && moves == 0;
            let kind = match kind {
                TouchKind::Down => TouchEventType::Down,
                TouchKind::Move => TouchEventType::Move,
                TouchKind::Up => TouchEventType::Up,
                TouchKind::Cancel => TouchEventType::Cancel,
            };
            let point = WebViewPoint::Device(DevicePoint::new(x as f32, y as f32));
            let event = TouchEvent::new(kind, TouchId(id as i32), point, TouchPointerType::Touch);
            let sent = webview.notify_input_event(InputEvent::Touch(event));
            // the first move decides whether a drag scrolls (script may prevent it): its result goes on the log
            if first_move {
                TOUCH.set((1, Some(sent)));
            }
        }
        Command::Scroll { dx, dy, x, y } => {
            // WheelDelta's y > 0 scrolls up: a positive dy (reveal more below) is a negative wheel y
            let delta = WheelDelta {
                x: -(dx as f64),
                y: -(dy as f64),
                z: 0.0,
                mode: WheelMode::DeltaPixel,
            };
            let point = WebViewPoint::Device(DevicePoint::new(x as f32, y as f32));
            webview.notify_input_event(InputEvent::Wheel(WheelEvent::new(delta, point)));
        }
        Command::Key { code, down: true } => key(webview, &d.controls, code),
        Command::Text(t) => t
            .chars()
            .for_each(|ch| key(webview, &d.controls, ch.into())),
        Command::ImeDismissed => {
            let mut c = d.controls.borrow_mut();
            (c.ime, c.editable) = (None, false);
            drop(c);
            webview.notify_input_event(InputEvent::Ime(ImeEvent::Dismissed));
        }
        other => answer(d, other),
    }
}

/// Run the engine server until the last client goes. Returns the exit reason.
/// The calling thread's death ends the process: if Servo's main thread dies, the IPC thread would otherwise keep the
/// server alive and NEOWEB would wait on a page that never comes. Critical alone ends it only on a panic; permanent
/// (what a main thread starts with, and what this used to clear) on any exit, so the engine's own return ends it too
/// and Servo's threads can't keep it alive (WB7e: the engine lingered after "last client gone").
fn process_critical() {
    const CURRENT_THREAD: u32 = 0xFFFF_8001; // KCurrentThreadHandle
    const CRITICAL_FLAGS: u32 = 0xF; // system/process permanent/critical (u32std.h)
    const PROCESS_CRITICAL: u32 = 0x1 | 0x2; // KThreadFlagProcessCritical | KThreadFlagProcessPermanent
    // SAFETY: ThreadSetFlags(handle, clear, set) on the current thread, as euser's User::SetCritical calls it
    unsafe {
        e32::sys::swi::exec4::<{ e32::sys::execs::slow::THREAD_SET_FLAGS }>(
            CURRENT_THREAD,
            CRITICAL_FLAGS,
            PROCESS_CRITICAL,
            0,
        );
    }
}

pub fn serve(log: log::LevelFilter) -> Result<(), String> {
    process_critical();
    let _ = log::set_logger(&crate::DebugLog);
    log::set_max_level(log);
    let (chunk_size, header) = FrameHeader::layout(MAX_W, MAX_H);
    let chunk =
        Chunk::create_global(chunk_size).map_err(|e| format!("frame chunk {chunk_size} B: {e}"))?;
    // SAFETY: the chunk is ours, committed and at least FrameHeader::SIZE long; NEOWEB only reads it
    unsafe { (chunk.base() as *mut FrameHeader).write(header) };

    let shared: SharedRef = Arc::default();
    let page: PageRef = Arc::default();
    let (composites, gpu) = (
        Arc::new(AtomicBool::new(false)),
        Arc::new(AtomicBool::new(false)),
    );
    let waker = Waker::default();
    let (ready_tx, ready_rx) = std::sync::mpsc::channel();
    {
        let (shared, waker, chunk_handle, page) =
            (shared.clone(), waker.clone(), chunk.handle(), page.clone());
        let (composites, gpu) = (composites.clone(), gpu.clone());
        std::thread::Builder::new()
            .name("neoweb-ipc".into())
            .stack_size(64 * 1024)
            .spawn(move || {
                // GL12: each NEOWEB request (FILL, FrameShown, the next event) wakes this thread; at Servo's priority
                // it waited for a 20 ms timeslice of Servo's busy threads to end (EKA2 round-robin), now it is the
                // painter's
                #[cfg(gles)]
                crate::gles::raise_priority();
                let server = match Server::create(neoweb_proto::SERVER_NAME) {
                    Ok(s) => s,
                    Err(e) => {
                        let _ = ready_tx.send(Err(e));
                        return;
                    }
                };
                let _ = ready_tx.send(Ok(()));
                e32::process::rendezvous(0); // NEOWEB, waiting to connect, may go on
                let mut engine = Engine {
                    shared: shared.clone(),
                    waker: waker.clone(),
                    chunk_handle,
                    page,
                    kept: None,
                    composites,
                    gpu,
                };
                let r = e32::rt::block_on(e32::server::serve(&server, &mut engine));
                println!("neowebe: server ended: {r:?}");
                shared.lock().unwrap().quit = true;
                waker.wake();
            })
            .map_err(|e| format!("IPC thread: {e}"))?;
    }
    ready_rx
        .recv()
        .map_err(|_| "IPC thread died")?
        .map_err(|e| format!("server {}: {e}", neoweb_proto::SERVER_NAME))?;

    let mut size = PhysicalSize::new(MAX_W, 2037);
    let (servo, ctx) = crate::start_servo(size, &waker);
    composites.store(ctx.composites(), Ordering::Relaxed);
    #[cfg(gles)]
    gpu.store(ctx.gpu().is_some(), Ordering::Relaxed);
    // GL3: NEOWEB's buffers are in: page frames stay on the GPU until a FILL copies them
    let mut gl_page = false;
    let delegate = Rc::new(Delegate {
        shared: shared.clone(),
        frame_ready: Default::default(),
        controls: Default::default(),
        tabs: Default::default(),
        downloads: Default::default(),
        ctx: ctx.clone(),
        dpr: std::cell::Cell::new(2.75),
        load_started: Default::default(),
    });
    let user_content = Rc::new(UserContentManager::new(&servo));
    user_content.add_script(Rc::new(UserScript::new(crate::logins::script(), None)));
    user_content.add_script(Rc::new(UserScript::new(HELPER_SCRIPT.into(), None)));
    user_content.add_script(Rc::new(UserScript::new(MEDIA_SCRIPT.into(), None)));
    let mobile_agent = servo::pref!(user_agent);
    // Settings' text size, for every page (new ones too)
    let zoom = std::cell::Cell::new(1.0f32);
    // After a resize while a field has the keyboard, the field is scrolled into view once the page has the new size.
    let mut reveal_at: Option<std::time::Instant> = None;
    let mut buffers = Buffers::default();
    let mut pending = false;
    // WB7c: the direct path just ended: the page paints again, over the video left in NEOWEB's surface
    let mut was_direct = false;
    let mut drained = std::time::Instant::now();
    // WB9b: the surface rows the last frame went into (a change paints a whole frame there)
    let mut last_page: Option<PageSurface> = None;
    let mut stats = Stats::default();
    // GL9: the GPU page frame posted and not yet filled by NEOWEB, and when it was posted
    let mut gl_posted: Option<std::time::Instant> = None;
    // GL5: the page plane's set now (`Buffers::plane_set`), for the fill thread's posts
    let plane_set = Arc::new(std::sync::atomic::AtomicU32::new(0));
    // GL13: the GPU page path ended this long ago, and whether a frame was read back since
    let mut gl_gap: Option<(std::time::Instant, bool)> = None;
    // GL13: NEOWEB on screen (1.13): hidden, nothing is painted
    let mut visible = true;
    // Debug aid: with the file C:/neowebe.check present, the whole heap is checked after every step (a corrupt
    // heap panics there, just after the line naming the step) and every 500 ms when idle.
    let check_heap = std::path::Path::new("C:/neowebe.check").exists();
    let mut last_check = std::time::Instant::now();
    let check = |what: &dyn std::fmt::Display| {
        if check_heap {
            println!("neowebe: hc {what}");
            unsafe { crate::cxxrt_heap_check() };
        }
    };
    if check_heap {
        println!("neowebe: heap checks on");
    }
    // WB10b: the heap looked at every HEAP_CHECK, its line every HEAP_LINE
    let (mut heap_at, mut line_at) = (std::time::Instant::now(), std::time::Instant::now());
    // Show tab `tab`, made with `url` if it has no page (a WebView is made with its URL: a load sent before the
    // constellation has made its browsing context is dropped).
    let open = |tab: u32, url: Option<url::Url>, size: PhysicalSize<u32>| {
        let exists = delegate.tabs.borrow().get(tab).is_some();
        match (exists, url) {
            (true, Some(u)) => {
                let view = delegate.tabs.borrow().get(tab).unwrap().view.clone();
                delegate.load_start(&view);
                view.load(u);
            }
            (true, None) => {}
            (false, Some(u)) => {
                ctx.resize(size);
                let view = WebViewBuilder::new(&servo, ctx.clone())
                    .url(u)
                    .hidpi_scale_factor(Scale::new(delegate.dpr.get()))
                    .delegate(delegate.clone())
                    .clipboard_delegate(delegate.clone())
                    .user_content_manager(user_content.clone())
                    .build();
                view.set_page_zoom(zoom.get());
                delegate.load_start(&view);
                delegate.tabs.borrow_mut().add(tab, view);
            }
            (false, None) => return,
        }
        delegate.controls.borrow_mut().editable = false;
        let events = delegate.tabs.borrow_mut().show(tab);
        for e in events {
            delegate.post(tab, e);
        }
    };
    // a test's page without typing it (monitor taps mangle addresses): the first page opened goes there instead
    let mut start = std::fs::read_to_string(START_URL)
        .ok()
        .map(|u| u.trim().to_owned())
        .filter(|u| !u.is_empty());
    println!("neowebe: serving");
    loop {
        let cmds: Vec<Command> = {
            let mut s = shared.lock().unwrap();
            if s.quit {
                break;
            }
            if std::mem::take(&mut s.reset) {
                buffers.held = [None, None];
                buffers.surface = None;
                buffers.plane = Default::default();
                buffers.plane_set = 0;
                pending = true; // the new client sees the current page at once
                #[cfg(gles)]
                if let Some(g) = ctx.gpu() {
                    g.end();
                }
                gl_page = false;
            }
            let ops: Vec<_> = s.gl_ops.drain(..).collect();
            drop(s);
            let was_gl = gl_page;
            for (m, op) in ops {
                // GL5: a new set of planes (or none) holds no frame; frames of the old set still on their way are
                // dropped (`plane_frame`)
                if let GlOp::Plane { index: 0, .. } | GlOp::PlanesEnd = op {
                    buffers.plane = Default::default();
                    buffers.plane_set = buffers
                        .plane_set
                        .wrapping_add(u8::from(matches!(op, GlOp::Plane { .. })));
                    plane_set.store(buffers.plane_set.into(), Ordering::Relaxed);
                    pending = true;
                }
                if gl_op(&*ctx, m, op, &mut gl_page, &mut pending)
                    && let Some(at) = gl_posted.take()
                {
                    stats.fill_after += at.elapsed();
                    stats.filled += 1;
                }
            }
            if !gl_page {
                gl_posted = None;
            }
            if was_gl && !gl_page {
                gl_gap = Some((std::time::Instant::now(), false));
            } else if gl_page {
                gl_gap = None;
            }
            shared.lock().unwrap().cmds.drain(..).collect()
        };
        // GL16: gl14 read the FBO here, as the buffers went and before the Resize; on the Pixel Main then died in
        // Mesa's hash_table_search on a freed table (address-bar tap while inline video played). The read is the
        // paint's again, as in gl13; GL15's NEOWEB keeps the GPU path through toolbar changes, so it is rare.
        for cmd in cmds {
            let name = format!("{cmd:?}");
            // never slice inside a character (a command can carry any text)
            check(&format_args!(
                "before {}",
                &name[..name.floor_char_boundary(80)]
            ));
            let shown = delegate.tabs.borrow().shown;
            let cmd = match cmd {
                Command::Open { tab, url } if start.is_some() => {
                    let to = start.take().unwrap();
                    println!("neowebe: {url} -> {to} ({START_URL})");
                    Command::Open { tab, url: to }
                }
                c => c,
            };
            match cmd {
                // 1.1's single page: tab 0 (a 1.2 NEOWEB opens tabs)
                Command::Load(u) | Command::Open { url: u, .. } if url::Url::parse(&u).is_err() => {
                    delegate.post(NO_TAB, Event::Crashed(format!("{u}: not an address")));
                }
                Command::Load(u) => open(shown.unwrap_or(0), url::Url::parse(&u).ok(), size),
                Command::Open { tab, url } => {
                    open(tab, url::Url::parse(&url).ok(), size);
                    pending = true;
                }
                Command::Activate { tab } => {
                    open(tab, None, size);
                    pending = true;
                }
                Command::Close { tab } => delegate.tabs.borrow_mut().close(tab),
                Command::Download { url } => delegate
                    .downloads
                    .borrow_mut()
                    .start(&url, delegate.poster(NO_TAB)),
                Command::Zoom(p) => {
                    zoom.set(p.clamp(50, 300) as f32 / 100.0);
                    for t in &delegate.tabs.borrow().list {
                        t.view.set_page_zoom(zoom.get());
                    }
                }
                Command::ClearData => {
                    let data = servo.site_data_manager();
                    data.clear_cookies(None);
                    // an empty site list clears nothing: name every site that has data
                    let sites: Vec<String> = data
                        .site_data(StorageType::all())
                        .iter()
                        .map(|s| s.name().to_owned())
                        .collect();
                    let sites: Vec<&str> = sites.iter().map(String::as_str).collect();
                    data.clear_site_data(&sites, StorageType::all());
                    servo.network_manager().clear_cache();
                }
                Command::DownloadOp { id, op } => {
                    delegate
                        .downloads
                        .borrow_mut()
                        .op(id, op, delegate.poster(NO_TAB))
                }
                // Settings' JavaScript switch (from the next load) and cookie rule (at once), 1.6; the JIT switch from
                // the engine's next start, 1.9 (its prefs are set in Servo's builder); the downloads folder, 1.11
                Command::Prefs {
                    js,
                    cookies,
                    jit,
                    downloads,
                } => {
                    delegate.downloads.borrow_mut().dir = downloads;
                    servo.set_preference("dom_scripting_enabled", PrefValue::Bool(js));
                    servo.set_preference(
                        "network_cookies_block_third_party",
                        PrefValue::Bool(cookies != 0),
                    );
                    let off = std::path::Path::new(crate::JIT_OFF);
                    let kept = match (jit, off.exists()) {
                        (false, false) => std::fs::write(off, b""),
                        (true, true) => std::fs::remove_file(off),
                        _ => Ok(()),
                    };
                    if let Err(e) = kept {
                        println!("neowebe: jit switch: {e}");
                    }
                }
                Command::DesktopSite(on) => {
                    let agent = if on {
                        DESKTOP_AGENT.into()
                    } else {
                        mobile_agent.clone()
                    };
                    servo.set_preference("user_agent", PrefValue::Str(agent));
                }
                Command::Resize { w, h, dpr_milli } => {
                    let new = PhysicalSize::new(w.clamp(1, MAX_W), h.clamp(1, MAX_H));
                    if dpr_milli > 0 {
                        delegate.dpr.set(dpr_milli as f32 / 1000.0);
                    }
                    // the rendering context is shared: every page gets the size
                    for t in &delegate.tabs.borrow().list {
                        if new != size {
                            t.view.resize(new);
                        }
                        t.view
                            .set_hidpi_scale_factor(Scale::new(delegate.dpr.get()));
                    }
                    println!(
                        "neowebe: resize {}x{} dpr {}",
                        new.width,
                        new.height,
                        delegate.dpr.get()
                    );
                    if new != size && delegate.controls.borrow().ime.is_some() {
                        // shortcut: a fixed delay for the page's relayout; an engine hook if fields land off screen
                        reveal_at = Some(std::time::Instant::now() + Duration::from_millis(150));
                    }
                    size = new;
                    pending = true;
                }
                Command::FrameShown { seq } => buffers.shown(seq),
                Command::VideoShown { seq } => media_neo::surface::shown(seq),
                // the page's own controls, answered whichever tab is shown
                c @ (Command::Answer { .. }
                | Command::Choose { .. }
                | Command::Files { .. }
                | Command::Clipboard { .. }) => answer(&delegate, c),
                // GL13: Servo's hidden webviews tick no animations (Wikipedia's asked 17 scenes a second behind Files)
                Command::Visible(v) => {
                    println!("neowebe: {}", if v { "shown" } else { "hidden: no paints" });
                    visible = v;
                    for t in &delegate.tabs.borrow().list {
                        if v { t.view.show() } else { t.view.hide() }
                    }
                    pending |= v;
                }
                cmd => {
                    let tabs = delegate.tabs.borrow();
                    let Some(view) = tabs.shown_view().cloned() else {
                        continue; // nothing to act on before the first page
                    };
                    drop(tabs);
                    // the answers name the tab asked (1.8)
                    let to = (shared.clone(), shown.unwrap_or(NO_TAB));
                    match cmd {
                        Command::Reload => {
                            // Servo doesn't always report Started for a reload: the error page ends here (review)
                            if let Some(t) = delegate.tabs.borrow_mut().of(&view) {
                                t.error = None;
                            }
                            delegate.load_start(&view);
                            view.reload()
                        }
                        Command::Stop => view.evaluate_javascript("window.stop()", |_| {}),
                        Command::Back => {
                            delegate.load_start(&view);
                            view.go_back(1);
                        }
                        Command::Forward => {
                            delegate.load_start(&view);
                            view.go_forward(1);
                        }
                        // the list a long-press of ← or → shows, and a step through it (1.8)
                        Command::HistoryList => {
                            let e = delegate.tabs.borrow().get(to.1).map(|t| Event::HistoryList {
                                current: t.at as u32,
                                urls: t.history.clone(),
                            });
                            if let Some(e) = e {
                                post(&to, e);
                            }
                        }
                        Command::Go(n) if n < 0 => {
                            delegate.load_start(&view);
                            view.go_back(n.unsigned_abs() as usize);
                        }
                        Command::Go(n) if n > 0 => {
                            delegate.load_start(&view);
                            view.go_forward(n as usize);
                        }
                        Command::Go(_) => {}
                        Command::Press { x, y } => press(&view, &to, x, y),
                        Command::Select { op, x, y } => select(&view, &to, op, x, y),
                        Command::Find { text, dir } => find(&view, &to, &text, dir),
                        // only our certificate page defines it (resources.rs); NEOWEB sends it only with B10 on
                        Command::AllowCert => {
                            if let Some(t) = delegate.tabs.borrow_mut().of(&view) {
                                t.error = None;
                            }
                            view.evaluate_javascript(
                                "typeof __neoweb_allow == 'function' && __neoweb_allow()",
                                |_| {},
                            )
                        }
                        Command::SiteInfo => {
                            if let Some(url) = view.url() {
                                let cookies = servo
                                    .site_data_manager()
                                    .cookies_for_url(url.clone(), CookieSource::HTTP)
                                    .len() as u32;
                                crate::siteinfo::site_info(&url, cookies, delegate.poster(to.1));
                            }
                        }
                        Command::ClearSite => {
                            if let Some(host) = view.url().and_then(|u| u.host_str().map(str::to_owned)) {
                                let data = servo.site_data_manager();
                                // Servo keys a site by its registered domain: every listed one that `host` is in
                                let sites: Vec<String> = data
                                    .site_data(StorageType::all())
                                    .iter()
                                    .map(|s| s.name().to_owned())
                                    .filter(|n| host == *n || host.ends_with(&format!(".{n}")))
                                    .collect();
                                let sites: Vec<&str> = sites.iter().map(String::as_str).collect();
                                data.clear_site_data(&sites, StorageType::all());
                            }
                        }
                        // reader.js (WB10k): run on demand, it toggles the page's reading view
                        Command::Reader => view.evaluate_javascript(READER_SCRIPT, |_| {}),
                        Command::MediaOp { op: MediaOp::ExitFullscreen, .. } => view.exit_fullscreen(),
                        Command::MediaOp { op, value } => view.evaluate_javascript(
                            format!(
                                "typeof __neoweb_media == 'function' && __neoweb_media({}, {value})",
                                op as u8
                            ),
                            |_| {},
                        ),
                        other => input(&view, &delegate, other),
                    }
                }
            }
        }
        if let Some(t) = reveal_at
            && std::time::Instant::now() >= t
        {
            reveal_at = None;
            if let Some(w) = delegate.tabs.borrow().shown_view() {
                w.evaluate_javascript(
                    "document.activeElement && document.activeElement.scrollIntoView({block:'nearest'})",
                    |_| {},
                );
            }
        }
        servo.spin_event_loop();
        run_deferred();
        if check_heap && last_check.elapsed() >= Duration::from_millis(500) {
            last_check = std::time::Instant::now();
            unsafe { crate::cxxrt_heap_check() };
        }
        if heap_at.elapsed() >= HEAP_CHECK {
            heap_at = std::time::Instant::now();
            let line = line_at.elapsed() >= HEAP_LINE;
            if line {
                line_at = heap_at;
            }
            if let Some((used_mb, max_mb)) = heap(line) {
                println!("neowebe: heap pressure {used_mb}/{max_mb} MB");
                delegate.post(NO_TAB, Event::HeapPressure { used_mb, max_mb });
            }
        }
        if delegate.frame_ready.replace(false) {
            pending = true;
        }
        let view = delegate.tabs.borrow().shown_view().cloned();
        // WB7c's direct path: the video draws into NEOWEB's surface, the page waits
        let direct = media_neo::surface::active();
        pending |= was_direct && !direct;
        was_direct = direct;
        // WB9b: the page into NEOWEB's surface rows, held through the paint (SURFACE waits for it to take them back)
        let page_rows = page.lock().unwrap();
        let into = *page_rows;
        if into != last_page {
            last_page = into;
            pending = true; // a whole frame into the new rows (set_target asks WebRender for one)
            // now, not at the next paint: Servo composites nowhere else than the rows NEOWEB holds now
            ctx.set_target(into.map(|p| crate::swgl::Target {
                buf: (p.base + p.top * p.stride * 4) as *mut u8,
                stride: p.stride * 4,
                rows: p.rows as u32,
            }));
        }
        // GL5: the page plane's buffers when NEOWEB gave them (the GPU page path on): a frame into each one NEOWEB
        // doesn't hold, so paints follow the display (the shell lets one go as the next is scanned out)
        let planes = if gl_page && into.is_none() {
            plane_count(&*ctx)
        } else {
            0
        };
        let free = match into {
            _ if planes > 0 => buffers.plane[..planes].iter().position(Option::is_none),
            // GL3's frames are in the GPU buffer. GL9: paced by NEOWEB's FILL, not its FrameShown: that comes before
            // its FILL, which then waited behind the next paint while NEOWEB, blocked in it, took no frame (16 fps);
            // a frame NEOWEB doesn't fill (the rows covered) holds the next one back GL_UNFILLED at most
            _ if gl_page => gl_posted
                .is_none_or(|at| at.elapsed() >= GL_UNFILLED)
                .then_some(0),
            Some(_) => buffers.surface.is_none().then_some(0),
            None if gl_gap.is_some_and(|(at, read)| read && at.elapsed() < GL_REGAP) => None,
            None => buffers.free(),
        };
        if pending
            && visible
            && !direct
            && let Some(webview) = &view
            && let Some(i) = free
        {
            pending = false;
            check(&"before paint");
            let _ = ctx.dirty(); // only this paint's composite counts
            draw_into(&*ctx, (planes > 0).then_some(i));
            let t0 = std::time::Instant::now();
            webview.paint();
            ctx.painted();
            draw_into(&*ctx, None); // any other paint goes into the FBO, never into a plane NEOWEB holds
            media_neo::painted();
            let t1 = std::time::Instant::now();
            check(&"after paint");
            // GL3: the frame is in the GPU buffer; NEOWEB fills its own from it
            if planes > 0 {
                if let Some(d) = ctx.dirty() {
                    stats.add(t1 - t0, Duration::ZERO, true);
                    stats.planes += 1;
                    buffers.seq = buffers.seq.wrapping_add(1);
                    buffers.plane[i] = Some(buffers.seq);
                    plane_frame(
                        &*ctx,
                        &shared,
                        &plane_set,
                        delegate.tabs.borrow().shown.unwrap_or(NO_TAB),
                        Event::Frame {
                            seq: buffers.seq,
                            buffer: PLANE_FRAME | (buffers.plane_set & 3) << 2 | i as u8,
                            width: d.width() as u32,
                            height: d.height() as u32,
                            dirty: Rect {
                                x: 0,
                                y: 0,
                                w: d.width(),
                                h: d.height(),
                            },
                        },
                    );
                }
                drop(page_rows);
                stats.report();
                gl_report(&*ctx);
                let t = std::time::Instant::now();
                waker.wait(Duration::from_millis(20));
                stats.idle(t.elapsed(), Idle::Neoweb);
                continue;
            }
            if gl_page && into.is_none() {
                if let Some(d) = ctx.dirty() {
                    stats.add(t1 - t0, Duration::ZERO, true);
                    buffers.seq = buffers.seq.wrapping_add(1);
                    buffers.surface = Some(buffers.seq);
                    gl_posted = Some(std::time::Instant::now());
                    delegate.post(
                        delegate.tabs.borrow().shown.unwrap_or(NO_TAB),
                        Event::Frame {
                            seq: buffers.seq,
                            buffer: GL_FRAME,
                            width: d.width() as u32,
                            height: d.height() as u32,
                            dirty: Rect {
                                x: 0,
                                y: 0,
                                w: d.width(),
                                h: d.height(),
                            },
                        },
                    );
                }
                drop(page_rows);
                stats.report();
                gl_report(&*ctx);
                let t = std::time::Instant::now();
                waker.wait(Duration::from_millis(20));
                stats.idle(t.elapsed(), Idle::Neoweb);
                continue;
            }
            // what was composited into the rows goes to NEOWEB; nothing composited or nothing changed: no frame
            let shown_rect = into.and_then(|p| {
                let (w, h) = (
                    size.width.min(p.stride as u32),
                    size.height.min(p.rows as u32),
                );
                let full = servo::DeviceIntRect::from_size(
                    webrender::api::units::DeviceIntSize::new(w as i32, h as i32),
                );
                ctx.dirty()
                    .and_then(|d| d.intersection(&full))
                    .map(|d| (p, w, h, d))
            });
            if into.is_some() {
                stats.add(t1 - t0, Duration::ZERO, shown_rect.is_some());
            }
            if let Some((p, w, h, d)) = shown_rect {
                let dirty = Rect {
                    x: d.min.x,
                    y: d.min.y,
                    w: d.width(),
                    h: d.height(),
                };
                // SAFETY: the rows are mapped (kept) and held (the page lock) while the page path is on
                let rows = unsafe {
                    std::slice::from_raw_parts(
                        (p.base + p.top * p.stride * 4) as *const u32,
                        p.stride * h as usize,
                    )
                };
                stats.last = Some((dirty, rows_sample(rows, p.stride, w as usize, h as usize)));
                buffers.seq = buffers.seq.wrapping_add(1);
                buffers.surface = Some(buffers.seq);
                delegate.post(
                    delegate.tabs.borrow().shown.unwrap_or(NO_TAB),
                    Event::Frame {
                        seq: buffers.seq,
                        buffer: SURFACE_FRAME,
                        width: w,
                        height: h,
                        dirty,
                    },
                );
            }
            // SAFETY: buffer i is inside the chunk (FrameHeader::layout), MAX_H rows of `stride` bytes, not held
            let dst = unsafe { chunk.base().add(header.offsets[i] as usize) };
            if into.is_none()
                && let Some((w, h)) = ctx.copy_frame(dst, header.stride as usize, MAX_W, MAX_H)
            {
                stats.add(t1 - t0, t1.elapsed(), false);
                if let Some((_, read)) = &mut gl_gap {
                    stats.read_gap += u32::from(!*read);
                    *read = true;
                }
                check(&"after copy");
                buffers.seq = buffers.seq.wrapping_add(1);
                buffers.held[i] = Some(buffers.seq);
                delegate.post(
                    delegate.tabs.borrow().shown.unwrap_or(NO_TAB),
                    copied(buffers.seq, i, w, h),
                );
            }
        }
        // WB10g: while the video draws directly the page isn't painted, but WebRender keeps building its frames and
        // their results queue until a render takes them (YouTube full screen, whose controls change every frame, grew
        // the heap 150 MB a minute on the Pixel): render once a second, shown to no one
        if pending
            && direct
            && drained.elapsed() >= Duration::from_secs(1)
            && let Some(webview) = &view
        {
            pending = false;
            drained = std::time::Instant::now();
            webview.paint();
            ctx.painted();
            media_neo::painted();
            let _ = ctx.dirty();
        }
        drop(page_rows);
        stats.report();
        gl_report(&*ctx);
        // GL9: what the main thread waits for when it doesn't paint
        let why = if gl_page && (gl_posted.is_some() || planes > 0 && free.is_none()) {
            Idle::Neoweb
        } else if !pending {
            Idle::Servo
        } else {
            Idle::Other
        };
        let t = std::time::Instant::now();
        waker.wait(Duration::from_millis(20));
        stats.idle(t.elapsed(), why);
    }
    println!("neowebe: last client gone, exiting");
    // Shut Servo down before the process ends, so its storage threads close the SQLite files. The WebViews hold Servo
    // and our delegate holds them (a cycle): Servo's drop (the constellation's Exit, then waiting for its
    // ShutdownComplete) only runs once the tabs are gone. A shutdown that hangs still ends the process.
    std::thread::spawn(|| {
        std::thread::sleep(Duration::from_secs(5));
        println!("neowebe: Servo's shutdown took over 5 s: exiting anyway");
        std::process::exit(0);
    });
    let t0 = std::time::Instant::now();
    delegate.tabs.borrow_mut().list.clear();
    drop(user_content);
    drop(delegate);
    drop(servo);
    println!(
        "neowebe: Servo shut down in {} ms",
        t0.elapsed().as_millis()
    );
    Ok(())
}

/// GL3: one GPU page path call on the main thread; its answer to NEOWEB.
/// A GL3 op, its message completed (GL7: a FILL's once the copy is in memory, on the fill thread). GL9: true for a
/// FILL whose copy is on its way.
/// A whole frame NEOWEB reads from frame buffer `i`.
fn copied(seq: u32, i: usize, w: u32, h: u32) -> Event {
    Event::Frame {
        seq,
        buffer: i as u8,
        width: w,
        height: h,
        dirty: Rect {
            x: 0,
            y: 0,
            w: w as i32,
            h: h as i32,
        },
    }
}

fn gl_op(
    ctx: &dyn crate::swgl::PageContext,
    m: Message,
    op: GlOp,
    on: &mut bool,
    pending: &mut bool,
) -> bool {
    #[cfg(gles)]
    if let Some(g) = ctx.gpu() {
        let (r, m) = match op {
            GlOp::Import {
                index,
                count,
                chunk,
                width,
                skip,
                top,
                rows,
            } => {
                let h = chunk.handle();
                std::mem::forget(chunk); // neodrm takes the handle over
                let r = g.import(index, count, h, width, (skip, top, rows));
                if r.is_ok() && g.has_page() && !*on {
                    println!("neowebe: gpu page path on: rows {top}+{rows}, {count} buffers");
                    *on = true;
                    *pending = true; // a frame for the buffers at once
                }
                (r, m)
            }
            GlOp::End => {
                g.end();
                g.end_planes();
                if std::mem::take(on) {
                    println!("neowebe: gpu page path off");
                    *pending = true; // the page goes back to frames
                }
                (Ok(()), m)
            }
            GlOp::Fill(i) => match g.fill(i, m) {
                Ok(()) => return true,
                Err((e, m)) => (Err(e), m),
            },
            GlOp::Plane {
                index,
                count,
                chunk,
                w,
                h,
                stride,
            } => {
                let r = if count > neoweb_proto::PLANES {
                    Err(format!("{count} planes"))
                } else {
                    let handle = chunk.handle();
                    std::mem::forget(chunk); // the GL context takes the handle over
                    g.plane(index, count, handle, (w, h, stride))
                };
                if r.is_ok() && g.planes() > 0 {
                    println!(
                        "neowebe: page plane on: {count} buffers {w}x{h}, {stride} bytes a row"
                    );
                }
                // the page plane only: the 1.12 path (FILL) goes on without it
                if let Err(e) = r {
                    println!("neowebe: page plane: {e}");
                    g.end_planes();
                    m.complete(KERR_NOT_SUPPORTED);
                } else {
                    m.complete(0);
                }
                return false;
            }
            GlOp::PlanesEnd => {
                if g.planes() > 0 {
                    println!("neowebe: page plane off");
                }
                g.end_planes();
                (Ok(()), m)
            }
        };
        match r {
            Ok(()) => m.complete(0),
            Err(e) => {
                println!("neowebe: gpu page path: {e}");
                *on = false;
                g.end();
                g.end_planes();
                m.complete(KERR_NOT_SUPPORTED);
            }
        }
        return false;
    }
    let _ = (ctx, op, on, pending);
    m.complete(KERR_NOT_SUPPORTED);
    false
}

/// GL5: how many page-plane buffers the GPU context has (0: none, or no GPU).
fn plane_count(ctx: &dyn crate::swgl::PageContext) -> usize {
    #[cfg(gles)]
    if let Some(g) = ctx.gpu() {
        return g.planes();
    }
    let _ = ctx;
    0
}

/// GL5: the next paint draws into page-plane buffer `i` (`None`: the GPU context's own FBO).
fn draw_into(ctx: &dyn crate::swgl::PageContext, i: Option<usize>) {
    #[cfg(gles)]
    if let Some(g) = ctx.gpu() {
        g.draw_into(i);
    }
    let _ = (ctx, i);
}

/// GL5: post `frame` (drawn into a page-plane buffer) to NEOWEB once the GPU has drawn it, from the fill thread. A
/// frame of a set NEOWEB has let go since is dropped (its FrameShown then never comes, and is not needed: a new set
/// holds nothing); one the GPU failed goes as a GL3 frame (NEOWEB fills its buffers from it).
fn plane_frame(
    ctx: &dyn crate::swgl::PageContext,
    shared: &SharedRef,
    set: &Arc<std::sync::atomic::AtomicU32>,
    tab: u32,
    frame: Event,
) {
    #[cfg(gles)]
    if let Some(g) = ctx.gpu() {
        let (shared, set, now) = (shared.clone(), set.clone(), set.load(Ordering::Relaxed));
        g.plane_done(Box::new(move |ok| {
            let mut s = shared.lock().unwrap();
            if set.load(Ordering::Relaxed) != now {
                return;
            }
            let frame = match frame {
                Event::Frame {
                    seq,
                    width,
                    height,
                    dirty,
                    ..
                } if !ok => Event::Frame {
                    seq,
                    buffer: GL_FRAME,
                    width,
                    height,
                    dirty,
                },
                f => f,
            };
            s.post(tab, frame);
        }));
        return;
    }
    let _ = (ctx, set);
    shared.lock().unwrap().post(tab, frame);
}

/// GL3's timing line (paint GPU time, fills, reads), every 2 s.
fn gl_report(ctx: &dyn crate::swgl::PageContext) {
    #[cfg(gles)]
    if let Some(g) = ctx.gpu() {
        g.report();
    }
    let _ = ctx;
}

/// How often the main loop looks at the heap (WB10b), and how often it prints its line.
const HEAP_CHECK: Duration = Duration::from_secs(5);
const HEAP_LINE: Duration = Duration::from_secs(30);

/// The heap's line when `line`, and its pressure (1.10): (used MB, max MB) once past
/// `neoweb_proto::HEAP_PRESSURE_PERCENT` of its maximum. The committed size and the maximum are cheap; the allocated
/// bytes take a walk of the heap under its lock, done only for the line or once the committed part is past the mark.
fn heap(line: bool) -> Option<(u32, u32)> {
    let (mut committed, mut max) = (0i32, 0i32);
    // SAFETY: cxxrt writes the two ints
    unsafe { crate::cxxrt_heap_size(&mut committed, &mut max) };
    let mark = max as u64 * neoweb_proto::HEAP_PRESSURE_PERCENT as u64 / 100;
    if !line && (committed as u64) < mark {
        return None;
    }
    // SAFETY: a plain call; the heap locks itself
    let used = unsafe { crate::cxxrt_heap_used() };
    let mb = |b: i32| (b as u32) >> 20;
    if line {
        println!(
            "neowebe: heap {} MB used, {} MB committed (max {} MB)",
            mb(used),
            mb(committed),
            mb(max)
        );
        println!("neowebe: {}", crate::neodiag::line());
    }
    (used as u64 >= mark).then(|| (mb(used), mb(max)))
}

/// The page helper (helper.js): long-press, selection, find (WB5c).
const HELPER_SCRIPT: &str = include_str!("helper.js");

/// The media reporter (media.js): the page's media for full screen and the screen (WB7c).
const MEDIA_SCRIPT: &str = include_str!("media.js");

/// The reading view (reader.js, WB10k): not a user script, so pages that never use it don't pay for it.
const READER_SCRIPT: &str = include_str!("reader.js");

/// The user agent for Desktop site: a desktop Firefox's form, with Servo named.
const DESKTOP_AGENT: &str = "Mozilla/5.0 (X11; Linux x86_64; rv:140.0) Servo/0.8.0 Firefox/140.0";

/// `s` as a JavaScript string literal.
pub(crate) fn js_str(s: &str) -> String {
    let mut o = String::from('"');
    for c in s.chars() {
        match c {
            '"' => o.push_str("\\\""),
            '\\' => o.push_str("\\\\"),
            '\n' => o.push_str("\\n"),
            '\r' => o.push_str("\\r"),
            c if (c as u32) < 0x20 || c == '\u{2028}' || c == '\u{2029}' => {
                o.push_str(&format!("\\u{:04x}", c as u32))
            }
            c => o.push(c),
        }
    }
    o.push('"');
    o
}

/// A helper result as numbers and strings.
fn items(v: &Result<JSValue, servo::JavaScriptEvaluationError>) -> Vec<JSValue> {
    match v {
        Ok(JSValue::Array(a)) => a.clone(),
        Ok(other) => vec![other.clone()],
        Err(e) => {
            println!("neowebe: helper failed: {e:?}");
            Vec::new()
        }
    }
}

fn num(v: Option<&JSValue>) -> i32 {
    match v {
        Some(JSValue::Number(n)) => n.round() as i32,
        _ => 0,
    }
}

fn text(v: Option<&JSValue>) -> String {
    match v {
        Some(JSValue::String(s)) => s.clone(),
        _ => String::new(),
    }
}

/// Where a page's answer goes: the shared queue and the tab asked (1.8).
type To = (SharedRef, u32);

fn post(to: &To, e: Event) {
    to.0.lock().unwrap().post(to.1, e);
}

/// The text selection's ends as points (page px): Servo 0.8's Range rectangles cover a whole text node (and, in one
/// node, everything after it), so the engine keeps the points it selected with and reports those.
#[derive(Clone, Copy, Default)]
pub struct SelEnds {
    a: (i32, i32),
    b: (i32, i32),
    line: i32,
}

thread_local!(static SEL: std::cell::Cell<Option<SelEnds>> = const { std::cell::Cell::new(None) });

// When the user last lifted a finger from the page (a download a page asks for must follow one).
thread_local!(static LAST_TAP: std::cell::Cell<Option<std::time::Instant>> = const { std::cell::Cell::new(None) });

// WB9b: the page drag going on: its moves so far, and its first move's event (Servo says how it was handled).
thread_local!(static TOUCH: std::cell::Cell<(u32, Option<InputEventId>)> = const { std::cell::Cell::new((0, None)) });

type Deferred = Box<dyn FnOnce()>;

// Work a script result asks for (more input, more script): Servo runs those callbacks while its evaluator is
// borrowed, so calling back into the WebView from one panics ("RefCell already borrowed"). The main loop runs them
// after spin_event_loop.
thread_local!(static DEFER: RefCell<Vec<(std::time::Instant, Deferred)>> = RefCell::new(Vec::new()));

fn defer(f: impl FnOnce() + 'static) {
    defer_ms(0, f);
}

/// Run `f` from the main loop `ms` from now.
fn defer_ms(ms: u64, f: impl FnOnce() + 'static) {
    let at = std::time::Instant::now() + Duration::from_millis(ms);
    DEFER.with_borrow_mut(|d| d.push((at, Box::new(f))));
}

fn run_deferred() {
    let now = std::time::Instant::now();
    let due: Vec<Deferred> = DEFER.with_borrow_mut(|d| {
        let (due, later): (Vec<_>, Vec<_>) = std::mem::take(d)
            .into_iter()
            .partition(|(at, _)| *at <= now);
        *d = later;
        due.into_iter().map(|(_, f)| f).collect()
    });
    for f in due {
        f();
    }
}

fn sel_event(e: Option<SelEnds>) -> Event {
    Event::Selection {
        ends: e.map_or(Vec::new(), |e| {
            vec![e.a.0, e.a.1 - e.line / 2, e.b.0, e.b.1 - e.line / 2, e.line]
        }),
    }
}

fn mouse(view: &WebView, action: Option<MouseButtonAction>, x: i32, y: i32) {
    let point = WebViewPoint::Device(DevicePoint::new(x as f32, y as f32));
    let e = match action {
        Some(a) => InputEvent::MouseButton(MouseButtonEvent::new(a, MouseButton::Primary, point)),
        None => InputEvent::MouseMove(MouseMoveEvent::new(point)),
    };
    view.notify_input_event(e);
}

/// Select from `anchor` to `to` the way a mouse drag does (Servo's document selection).
fn drag_select(view: &WebView, anchor: (i32, i32), to: (i32, i32)) {
    mouse(view, Some(MouseButtonAction::Down), anchor.0, anchor.1);
    mouse(view, None, to.0, to.1);
    mouse(view, Some(MouseButtonAction::Up), to.0, to.1);
}

/// A long-press: a link or image for the menu, or the word under it selected (a double click).
fn press(view: &WebView, shared: &To, x: i32, y: i32) {
    let shared = shared.clone();
    let v2 = view.clone();
    view.evaluate_javascript(&format!("__neoweb.press({x},{y})"), move |r| {
        let v = items(&r);
        let code = num(v.first());
        let kind = match code {
            1 => PressKind::Link,
            2 => PressKind::Image,
            _ => PressKind::Nothing,
        };
        if code == 0 {
            defer(move || select_word(&v2, shared, x, y));
            return;
        }

        post(
            &shared,
            Event::Pressed {
                kind,
                title: text(v.get(1)),
                url: text(v.get(2)),
                y: num(v.get(3)),
            },
        );
    });
}

/// Select the word at (x, y) with a double click (Servo's word segmentation), then report the selection.
fn select_word(view: &WebView, shared: To, x: i32, y: i32) {
    for _ in 0..2 {
        mouse(view, Some(MouseButtonAction::Down), x, y);
        mouse(view, Some(MouseButtonAction::Up), x, y);
    }
    // input goes through the paint thread's hit test before it reaches script, script evaluation goes straight
    // there: ask for the selection once the clicks have arrived
    let view = view.clone();
    defer_ms(200, move || select_word_done(&view, shared, x, y));
}

fn select_word_done(view: &WebView, shared: To, x: i32, y: i32) {
    view.evaluate_javascript(
        "[getSelection().toString().length, devicePixelRatio]",
        move |r| {
            let v = items(&r);
            if num(v.first()) == 0 {
                return post(&shared, sel_event(None));
            }
            // shortcut: the word's real ends need text geometry Servo doesn't give script; the handles sit a
            // word's width around the press
            let dpr = num(v.get(1)).max(1);
            let half = 30 * dpr;
            let e = SelEnds {
                a: (x - half, y),
                b: (x + half, y),
                line: 20 * dpr,
            };
            SEL.set(Some(e));
            post(&shared, sel_event(Some(e)));
            post(
                &shared,
                Event::Pressed {
                    kind: PressKind::Text,
                    title: String::new(),
                    url: String::new(),
                    y: 0,
                },
            );
        },
    );
}

fn select(view: &WebView, shared: &To, op: SelectOp, x: i32, y: i32) {
    let shared = shared.clone();
    if op == SelectOp::Copy {
        view.evaluate_javascript("__neoweb.text()", move |r| {
            post(&shared, Event::ClipboardSet(text(items(&r).first())));
        });
        return;
    }
    match (op, SEL.get()) {
        // a handle dragged: select from the other end to the finger, as a mouse would
        (SelectOp::DragEnd, Some(mut e)) => {
            e.b = (x, y + e.line / 2);
            drag_select(view, e.a, e.b);
            SEL.set(Some(e));
            post(&shared, sel_event(Some(e)));
        }
        (SelectOp::DragStart, Some(mut e)) => {
            e.a = (x, y + e.line / 2);
            drag_select(view, e.b, e.a);
            SEL.set(Some(e));
            post(&shared, sel_event(Some(e)));
        }
        (SelectOp::SelectAll, _) => {
            view.evaluate_javascript(
                "__neoweb.selectAll(); [innerWidth * devicePixelRatio, innerHeight * devicePixelRatio, devicePixelRatio]",
                move |r| {
                    let v = items(&r);
                    let (w, h, dpr) = (num(v.first()), num(v.get(1)), num(v.get(2)).max(1));
                    let e = SelEnds {
                        a: (16 * dpr, 40 * dpr),
                        b: (w - 16 * dpr, h - 60 * dpr),
                        line: 20 * dpr,
                    };
                    SEL.set(Some(e));
                    post(&shared, sel_event(Some(e)));
                },
            );
        }
        _ => {
            SEL.set(None);
            view.evaluate_javascript("__neoweb.clear()", move |_| post(&shared, sel_event(None)));
        }
    }
}

fn find(view: &WebView, shared: &To, q: &str, dir: i32) {
    let shared = shared.clone();
    view.evaluate_javascript(&format!("__neoweb.find({},{dir})", js_str(q)), move |r| {
        let v = items(&r);
        post(
            &shared,
            Event::Found {
                index: num(v.first()).max(0) as u32,
                count: num(v.get(1)).max(0) as u32,
            },
        );
    });
}
