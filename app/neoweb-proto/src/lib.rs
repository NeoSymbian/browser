// SPDX-License-Identifier: Apache-2.0
//! The protocol between NEOWEB.EXE (the browser UI) and NEOWEBE.EXE (the engine process: Servo), browser WB4c.
//!
//! - **Transport:** NEOWEBE runs the Symbian server [`SERVER_NAME`]. NEOWEB sends each [`Command`] with
//!   [`func::COMMAND`] (argument 0: the encoded command) and keeps one [`func::NEXT_EVENT`] outstanding (argument 0:
//!   a buffer of [`EVENT_MAX`] bytes); the engine completes it with the encoded [`Event`]'s length.
//! - **Frames:** an unnamed global chunk holds a [`FrameHeader`] and two buffers sized for the largest page area
//!   (RGBA8, opaque, rows top-down: what Slint's `SharedPixelBuffer<Rgba8Pixel>` takes with one copy). NEOWEB asks
//!   for it once with [`func::FRAMES`], which the engine completes with a handle to the chunk.
//!   [`Event::Frame`] names the buffer just written and the page size in it; the engine writes nothing more into
//!   that buffer until [`Command::FrameShown`] returns it (WB0's rule: never paint faster than frames are shown).
//! - **Ending:** NEOWEB sends [`func::CANCEL`] before it drops its held [`func::NEXT_EVENT`] (a pending request
//!   can't be withdrawn); when the engine dies the held request fails with `KErrServerTerminated`.
//!
//! - **Controls (1.1, WB5a):** a focused field asks for the keyboard ([`Event::Keyboard`]); script dialogs, page
//!   unloads, `<select>` and `<input type=file>` arrive as [`Event::Dialog`], [`Event::Select`] and
//!   [`Event::FilePick`] with an id, answered once with [`Command::Answer`], [`Command::Choose`] and
//!   [`Command::Files`]. The page's clipboard is the shell's: [`Event::ClipboardSet`], and [`Event::ClipboardGet`]
//!   answered with [`Command::Clipboard`].
//!
//! - **Tabs (1.2, WB5c):** each opened page is a tab with NEOWEB's id: [`Command::Open`] makes (or reloads) its page
//!   and shows it, [`Command::Activate`] shows another, [`Command::Close`] frees one (closed or evicted). Load, Url,
//!   Title and History are the shown tab's (sent again on activation); the others report [`Event::TabInfo`]. A
//!   page's own new window comes as [`Event::Created`] with an engine id (>= [`ENGINE_TABS`]).
//! - **Long-press, selection, find (1.2):** [`Command::Press`] → [`Event::Pressed`] (a link, an image, or a word
//!   selected); [`Command::Select`] and [`Command::Find`] → [`Event::Selection`] / [`Event::Found`].
//!
//! - **Downloads (1.3, WB5d):** [`Command::Download`] (the link menu) or a page's download link starts one in the
//!   engine, into `C:\Data\Downloads`; [`Event::Download`] reports it; [`Command::DownloadOp`] pauses, resumes or
//!   cancels it.
//!
//! - **Safety (1.5, UI5):** a certificate or network error shows NEOWEB's own page ([`Event::PageError`]);
//!   [`Command::AllowCert`] opens the site anyway (only when Settings allows it, B10). [`Command::SiteInfo`] asks for
//!   the site's connection and certificate ([`Event::SiteInfo`]); [`Command::ClearSite`] clears its cookies and data.
//!
//! - **Logins (1.6, WB8e):** [`Command::Prefs`] carries Settings' JavaScript switch and cookie rule (sent at start and
//!   on change; JavaScript applies from the next load). [`Event::Login`] has an id: Save password answers it with
//!   [`Command::Answer`] `ok` (the engine stores the sign-in it holds), Never and Not now with `!ok`.
//!
//! - **Media (1.6, WB7c):** the shown page's media reports [`Event::Media`] (NEOWEB keeps the screen on while it plays)
//!   and its full screen [`Event::Fullscreen`]; NEOWEB draws `br2-video`'s controls over it and answers with
//!   [`Command::MediaOp`]. A hidden NEOWEB pauses the media.
//!
//! - **The direct video path (1.7, WB7c):** in full screen with the controls hidden, NEOWEB hands the engine its neoui
//!   surface ([`func::SURFACE`]). The engine then paints no page: the playing video converts each picture straight into
//!   the surface and sends [`Event::VideoFrame`] at its time; NEOWEB shows it (neoui `DAMAGE`) and answers
//!   [`Command::VideoShown`], after which the engine may write the surface again. `SURFACE` with no handle ends it.
//!
//! - **Tabs and parts (1.8, WB9c):** every event names its tab ([`NO_TAB`] when it is about none: downloads, the
//!   engine) and goes in one or more NEXT_EVENT parts ([`parts`], joined by [`Joiner`]), so a `<select>`'s list or a
//!   long link is no longer cut at [`EVENT_MAX`]. NEOWEB takes only the events of the tab it last showed ([`route`]):
//!   a late event of another tab is dropped, its frame given back and its control answered as cancelled.
//!   [`Command::HistoryList`] asks for the shown tab's session history ([`Event::HistoryList`], the list a long-press
//!   of ← or → shows); [`Command::Go`] goes that many steps back or forward.
//!
//! - **The JIT switch (1.9, WB9b):** [`Command::Prefs`] also carries Settings' JavaScript JIT switch; the engine keeps
//!   it as a file in its private folder and applies it from its next start (Servo takes JIT prefs only when built).
//!
//! - **Heap pressure (1.10, WB10b):** past [`HEAP_PRESSURE_PERCENT`] of its heap's maximum the engine sends
//!   [`Event::HeapPressure`] (again while it stays there, at most every few seconds); NEOWEB evicts its least recently
//!   used hidden tab that isn't playing sound with [`Command::Close`], and reloads it with [`Command::Open`] when shown.
//!
//! - **Downloads folder and reading view (1.11, WB10k):** [`Command::Prefs`] also names the folder downloads go to
//!   (the phone's or the memory card's, Settings' Save downloads to); [`Command::Reader`] turns the shown page's
//!   reading view on or off (a script the engine runs in the page: the article alone, restyled in place).
//!
//! - **The GPU page path (1.12, GL3):** an engine drawing with OpenGL ES (`neowebe: renderer gles`) takes NEOWEB's
//!   neoui protocol 1.26 buffers with [`func::BUFFERS`] instead of `SURFACE`'s rows (which it refuses). Its page
//!   frames then stay in its GPU buffer: [`Event::Frame`] names [`GL_FRAME`], NEOWEB answers `FrameShown` at once, and
//!   before it presents one of its buffers it asks for the newest page with [`func::FILL`] (the GPU copies it into the
//!   buffer's rows; the call returns once it is in memory). The display scans the buffer out with no copy.
//!
//! - **Visibility (1.13, GL13):** [`Command::Visible`] tells the engine whether NEOWEB is on screen. Hidden, the
//!   engine paints nothing and its pages stop animating (they had painted 17 fps behind Files' video); shown again,
//!   it paints the page at once. An engine before 1.13 refuses the command, and NEOWEB ignores that.
//!
//! - **The page plane (1.14, GL5):** on top of the GPU page path, NEOWEB hands the engine its neoui video plane's
//!   XRGB8888 buffers ([`func::PLANE`]: neoui `VIDEO_BUFFERS`, rows 64-byte aligned, which a GPU can draw into), the
//!   page's width and its visible rows (an even count) from the page's top row: plane row `y` is page row `y`. The engine's WebRender then draws each page frame straight into a free one (no copy) and,
//!   once the GPU is done, sends [`Event::Frame`] with buffer [`PLANE_FRAME`] `| index`; NEOWEB shows it with neoui
//!   `VIDEO_SHOW` over the page rows and answers `FrameShown` when the shell gives the buffer back (`Released`), or
//!   at once when it can't show it (then a `FILL` copies that frame into its own buffer, as in 1.12). The engine
//!   paints only into planes NEOWEB doesn't hold. `FILL` and read-backs take the newest frame from wherever it is.
//!   An engine before 1.14 (or on SWGL) refuses `PLANE` with `KErrNotSupported`: the 1.12 path goes on.
//!
//! Every message is a tag byte and little-endian fields; strings are a `u32` length and UTF-8; lists a `u32` count.

#![no_std]

extern crate alloc;

use alloc::string::String;
use alloc::vec::Vec;

/// The engine's server name.
pub const SERVER_NAME: &str = "NeoWebEngine";
/// The protocol version (major, minor, build), checked at connect.
pub const VERSION: (u8, u8, u16) = (1, 14, 0);
/// Tab ids from here up are the engine's (a page's new window); below, NEOWEB's.
pub const ENGINE_TABS: u32 = 0x8000_0000;
/// Room for one NEXT_EVENT part (1.8: an event longer than that goes in parts).
pub const EVENT_MAX: usize = 4096;
/// The tab of an event about no tab (1.8): downloads, the engine.
pub const NO_TAB: u32 = u32::MAX;
/// [`Event::Frame`]'s buffer for a page frame the engine composited straight into NEOWEB's surface rows (WB9b: given
/// with `SURFACE` and a negative turn, the page's top row being −1 − turn); NEOWEB damages `dirty` there.
pub const SURFACE_FRAME: u8 = 2;
/// [`Event::Frame`]'s buffer for a page frame in the engine's GPU buffer (1.12, the GPU page path): NEOWEB answers
/// `FrameShown` at once and fills its buffers with [`func::FILL`].
pub const GL_FRAME: u8 = 3;
/// [`Event::Frame`]'s buffer for a page frame in NEOWEB's display-plane buffer `buffer & 3` of set `buffer >> 2 & 3`
/// (1.14, the page plane; the sets counted mod 4 by `func::PLANE` index-0 calls since the session began, so a frame
/// of a set NEOWEB has replaced is told apart): NEOWEB shows it with neoui `VIDEO_SHOW` and answers `FrameShown` once
/// the shell released it.
pub const PLANE_FRAME: u8 = 0x10;
/// The most page-plane buffers ([`func::PLANE`]'s count; neoui's `VIDEO_COUNT`).
pub const PLANES: usize = 3;
/// A part's head (1.8): the event's tab (`u32`), then 1 when more parts follow (`u8`).
const PART_HEAD: usize = 5;
/// The engine sends [`Event::HeapPressure`] when this share of its heap's maximum is allocated (1.10).
pub const HEAP_PRESSURE_PERCENT: u32 = 75;
/// The longest event NEOWEB joins from parts (a bad engine can't make it hold more).
pub const EVENT_TOTAL_MAX: usize = 256 * 1024;

/// Message functions.
pub mod func {
    pub const COMMAND: i32 = 1;
    pub const NEXT_EVENT: i32 = 2;
    /// Completes with a handle to the frame chunk.
    pub const FRAMES: i32 = 3;
    /// Completes the session's held NEXT_EVENT with `KErrCancel` (-3).
    pub const CANCEL: i32 = 4;
    /// The direct video path (1.7): slot 0 NEOWEB's neoui surface chunk as a handle argument (an ordinary 0 stops
    /// it), 1 the surface's width (pixels a row), 2 its rows, 3 the turn (0 none, 1 a quarter clockwise: landscape).
    pub const SURFACE: i32 = 5;
    /// The GPU page path (1.12): slot 0 one of NEOWEB's neoui 1.26 buffers as a handle argument, slot 1 its index |
    /// the count << 8 | the page's rows skipped above the first written row << 16, slot 2 the buffer's width (pixels a
    /// row), slot 3 the first buffer row the engine writes | how many << 16 (both even). Index 0 replaces the buffers
    /// the engine had; an ordinary 0 in slot 0 with count 0 ends the path. `KErrNotSupported`: no GPU page path.
    pub const BUFFERS: i32 = 6;
    /// The GPU page path (1.12): slot 0 a buffer's index; completes once the newest page frame is in its rows.
    pub const FILL: i32 = 7;
    /// The page plane (1.14): slot 0 one of NEOWEB's neoui video-plane buffers (XRGB8888) as a handle argument,
    /// slot 1 its index | the count << 8, slot 2 the width | the rows << 16 (pixels), slot 3 the bytes a row (a
    /// multiple of 64). Index 0 replaces the planes the engine had; an ordinary 0 in slot 0 with count 0 ends them.
    /// `KErrNotSupported`: no page plane (no GPU page path, or no buffer import).
    pub const PLANE: i32 = 8;
}

/// [`func::BUFFERS`]'s slot 1 (1.12).
pub fn buffers_arg(index: u8, count: u8, skip: u8) -> i32 {
    i32::from(index) | i32::from(count) << 8 | i32::from(skip) << 16
}

/// [`func::BUFFERS`]'s slot 1 back: (index, count, skip).
pub fn buffers_parts(arg: i32) -> (u8, u8, u8) {
    (arg as u8, (arg >> 8) as u8, (arg >> 16) as u8)
}

/// A rectangle in page pixels.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

/// What a touch point does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TouchKind {
    Down = 0,
    Move = 1,
    Up = 2,
    Cancel = 3,
}

/// NEOWEB → engine.
#[derive(Clone, Debug, PartialEq)]
pub enum Command {
    Load(String),
    Reload,
    Stop,
    Back,
    Forward,
    /// The page area in pixels, and the device pixel ratio × 1000.
    Resize {
        w: u32,
        h: u32,
        dpr_milli: u32,
    },
    Touch {
        kind: TouchKind,
        id: u32,
        x: i32,
        y: i32,
    },
    /// A scroll by (dx, dy) pixels at (x, y).
    Scroll {
        dx: i32,
        dy: i32,
        x: i32,
        y: i32,
    },
    /// A key from the shell for the focused page field: a Unicode scalar, Backspace 8, Enter 13, or Ctrl 0x11 before
    /// `a`, `c` or `v` (the keyboard's edit bar). The keyboard sends presses only (`down`).
    Key {
        code: u32,
        down: bool,
    },
    Text(String),
    /// NEOWEB has shown frame `seq` and gives its buffer back.
    FrameShown {
        seq: u32,
    },
    /// The user hid the keyboard the page asked for.
    ImeDismissed,
    /// The answer to [`Event::Dialog`] `id`: OK (or Leave) or Cancel, and a prompt's text.
    Answer {
        id: u32,
        ok: bool,
        text: String,
    },
    /// The answer to [`Event::Select`] `id`: the chosen [`SelectItem::id`]s, or `cancel` (keep the old choice).
    Choose {
        id: u32,
        cancel: bool,
        picked: Vec<u32>,
    },
    /// The answer to [`Event::FilePick`] `id`: files the engine can read; none = cancelled.
    Files {
        id: u32,
        paths: Vec<String>,
    },
    /// The answer to [`Event::ClipboardGet`] `id`.
    Clipboard {
        id: u32,
        text: String,
    },
    /// Show tab `tab` with `url` loaded (its page is made if it has none: a new or evicted tab).
    Open {
        tab: u32,
        url: String,
    },
    /// Show tab `tab` (it has a page).
    Activate {
        tab: u32,
    },
    /// Free tab `tab`'s page (closed, or evicted to save memory).
    Close {
        tab: u32,
    },
    /// A long-press at (x, y) page pixels: answered with [`Event::Pressed`].
    Press {
        x: i32,
        y: i32,
    },
    /// The text selection: [`SelectOp`], the point for a handle drag.
    Select {
        op: SelectOp,
        x: i32,
        y: i32,
    },
    /// Find `text` from the top (`dir` 0), the next (1) or previous (-1) match; empty `text` stops.
    Find {
        text: String,
        dir: i32,
    },
    /// The desktop site (a desktop user agent) for the pages loaded from now.
    DesktopSite(bool),
    /// Download `url` (the link menu's Download link).
    Download {
        url: String,
    },
    /// Pause, resume or cancel download `id`.
    DownloadOp {
        id: u32,
        op: DownloadOp,
    },
    /// The pages' zoom in percent (Settings' text size, 1.4).
    Zoom(u32),
    /// Clear browsing data: cookies, site storage and the cache (1.4).
    ClearData,
    /// Open the site of the shown certificate error anyway (1.5; NEOWEB sends it only when B10's switch is on).
    AllowCert,
    /// The shown page's connection and certificate: answered with [`Event::SiteInfo`] (1.5).
    SiteInfo,
    /// Clear the shown page's site: its cookies and stored data (1.5).
    ClearSite,
    /// Settings' JavaScript switch and cookie rule (1.6): `cookies` 0 allows all, 1 blocks third-party; `jit` the
    /// JavaScript JIT switch (1.9: from the engine's next start); `downloads` the folder new downloads go to (1.11,
    /// `C:/Data/Downloads` or the memory card's; empty: the engine's default).
    Prefs {
        js: bool,
        cookies: u8,
        jit: bool,
        downloads: String,
    },
    /// The shown page's media (1.6): `value` is the seek position in ms or the volume 0–100.
    MediaOp {
        op: MediaOp,
        value: u32,
    },
    /// The surface holds [`Event::VideoFrame`] `seq`'s picture on screen: the engine may write the next (1.7).
    VideoShown {
        seq: u32,
    },
    /// The shown tab's session history: answered with [`Event::HistoryList`] (1.8).
    HistoryList,
    /// Go this many steps back (negative) or forward in the shown tab's history (1.8).
    Go(i32),
    /// The shown page's reading view on, or off again (1.11).
    Reader,
    /// NEOWEB on screen or not (1.13).
    Visible(bool),
}

/// What [`Command::MediaOp`] does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MediaOp {
    Play = 0,
    Pause = 1,
    Seek = 2,
    Volume = 3,
    ExitFullscreen = 4,
}

/// The shown page's media element (the full-screen one, else the one playing or last played), [`Event::Media`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Media {
    /// the page's title and site
    pub title: String,
    pub domain: String,
    pub pos_ms: u32,
    /// 0 = live or not known yet
    pub dur_ms: u32,
    /// the end of the buffered range
    pub buffered_ms: u32,
    pub playing: bool,
    /// 0–100 (0 when muted)
    pub volume: u8,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DownloadOp {
    Pause = 0,
    Resume = 1,
    Cancel = 2,
}

/// Where a download is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DownloadState {
    Downloading = 0,
    Paused = 1,
    Done = 2,
    Failed = 3,
    Cancelled = 4,
}

/// What [`Command::Select`] does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SelectOp {
    /// Copy the selection (to the clipboard: [`Event::ClipboardSet`]).
    Copy = 0,
    SelectAll = 1,
    Clear = 2,
    /// Move the selection's start, or end, to the point.
    DragStart = 3,
    DragEnd = 4,
}

/// What a long-press hit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PressKind {
    Nothing = 0,
    Link = 1,
    Image = 2,
    /// A word is selected now ([`Event::Selection`] follows).
    Text = 3,
}

/// What a script dialog is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DialogKind {
    Alert = 0,
    Confirm = 1,
    Prompt = 2,
    /// "Leave this page?" (`beforeunload`): OK leaves.
    Unload = 3,
}

/// One row of a `<select>`'s picker: an option, or a group's label ([`SelectItem::GROUP`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SelectItem {
    pub id: u32,
    pub label: String,
    pub disabled: bool,
    pub selected: bool,
}

impl SelectItem {
    /// The id of a group label row (not selectable).
    pub const GROUP: u32 = u32::MAX;
}

/// Page load progress.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Load {
    Started = 0,
    HeadParsed = 1,
    Complete = 2,
}

/// Engine → NEOWEB.
#[derive(Clone, Debug, PartialEq)]
pub enum Event {
    Load(Load),
    /// Frame `seq` is in buffer `buffer` (0 or 1, or [`SURFACE_FRAME`] or [`GL_FRAME`]), `width` × `height` pixels (rows [`FrameHeader::stride`] apart);
    /// `dirty` changed since the previous frame.
    Frame {
        seq: u32,
        buffer: u8,
        width: u32,
        height: u32,
        dirty: Rect,
    },
    Url(String),
    Title(String),
    History {
        back: bool,
        forward: bool,
    },
    /// The page (or the engine) failed; NEOWEB shows "page crashed" with Reload.
    Crashed(String),
    /// The keyboard the focused field wants: a neoui `KEYBOARD` mode (0 = none, 1 text, 3 number, 4 phone).
    Keyboard {
        mode: u8,
    },
    /// A script dialog or a page unload to confirm; `value` is a prompt's default text.
    Dialog {
        id: u32,
        kind: DialogKind,
        text: String,
        value: String,
    },
    /// A `<select>` was tapped: its rows (cut at [`SELECT_MAX`] bytes; in parts past one event, 1.8).
    Select {
        id: u32,
        multiple: bool,
        items: Vec<SelectItem>,
    },
    /// An `<input type=file>` was tapped; `accept` lists the extensions it takes (comma-separated, empty = any).
    FilePick {
        id: u32,
        multiple: bool,
        accept: String,
    },
    /// The page copied text.
    ClipboardSet(String),
    /// The page wants the clipboard's text: answer with [`Command::Clipboard`].
    ClipboardGet {
        id: u32,
    },
    /// A form with a password was sent: NEOWEB offers Save password (br2-login-save) for the page's site and answers
    /// `id` with [`Command::Answer`] (1.6: `ok` saves it).
    Login {
        id: u32,
        user: String,
    },
    /// A tab that isn't shown changed its address or title.
    TabInfo {
        tab: u32,
        url: String,
        title: String,
    },
    /// A page opened a new window (`target=_blank`, `window.open`): tab `tab` (an engine id), shown now.
    Created {
        tab: u32,
        opener: u32,
    },
    /// What a long-press hit; `y` is the bottom of the link or image (page px) for the menu.
    Pressed {
        kind: PressKind,
        title: String,
        url: String,
        y: i32,
    },
    /// The selection's ends (page px): the start's left and top, the end's right and top, the line height; empty
    /// = nothing selected.
    Selection {
        ends: Vec<i32>,
    },
    /// Find's current match (1-based, 0 = none) of `count`.
    Found {
        index: u32,
        count: u32,
    },
    /// Download `id`: its file `name` at `path` (on C:), `received` of `total` bytes (0 = unknown), its state.
    Download {
        id: u32,
        name: String,
        /// where it comes from (for a retry)
        url: String,
        path: String,
        received: u64,
        total: u64,
        state: DownloadState,
    },
    /// The page didn't load: NEOWEB shows its certificate error or No connection page (1.5). `reason` is the
    /// engine's; the certificate fields are empty for a network error.
    PageError {
        kind: PageErrorKind,
        reason: String,
        host: String,
        issued_to: String,
        issued_by: String,
        valid_from: String,
        valid_until: String,
    },
    /// The answer to [`Command::SiteInfo`]: the TLS version ("TLS 1.3"), the certificate, the site's cookie count;
    /// `error` is set (and the rest empty) when the connection failed or the page isn't https.
    SiteInfo {
        /// the site asked about (an answer for another page is stale)
        host: String,
        tls: String,
        issued_to: String,
        issued_by: String,
        valid_until: String,
        cookies: u32,
        error: String,
    },
    /// The page went full screen or left it (1.6).
    Fullscreen {
        on: bool,
    },
    /// The page's media changed (1.6): sent on play, pause, seek, volume, and about once a second while it plays.
    Media(Media),
    /// A picture is in NEOWEB's surface (1.7, [`func::SURFACE`]): show the whole surface, then [`Command::VideoShown`].
    VideoFrame {
        seq: u32,
    },
    /// The answer to [`Command::HistoryList`] (1.8): the tab's session history, oldest first, and the shown entry's
    /// index (at most [`HISTORY_LIST_MAX`] entries, addresses cut at 1 KiB: the list is for showing, [`Command::Go`]
    /// counts steps).
    HistoryList {
        current: u32,
        urls: Vec<String>,
    },
    /// The engine's heap is past [`HEAP_PRESSURE_PERCENT`] of its maximum (1.10): `used_mb` allocated of `max_mb`.
    /// NEOWEB frees a hidden tab's page.
    HeapPressure {
        used_mb: u32,
        max_mb: u32,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PageErrorKind {
    /// The site's certificate failed verification.
    Cert = 0,
    /// The connection failed (no network, no such host, refused, timed out…).
    Net = 1,
}

/// The start of the frame chunk.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FrameHeader {
    /// [`FrameHeader::MAGIC`] once the engine has set the chunk up.
    pub magic: u32,
    /// The largest frame the buffers hold.
    pub width: u32,
    pub height: u32,
    /// Bytes per row (RGBA8, 4 bytes a pixel).
    pub stride: u32,
    /// Offsets of the two buffers from the chunk's base.
    pub offsets: [u32; 2],
}

impl FrameHeader {
    pub const MAGIC: u32 = u32::from_le_bytes(*b"NWF1");
    /// The header's room at the chunk's start (the buffers start page-aligned after it).
    pub const SIZE: usize = 4096;

    /// The layout for a `width` × `height` page: the chunk size it needs and the header.
    pub fn layout(width: u32, height: u32) -> (usize, FrameHeader) {
        let stride = width * 4;
        let buffer = (stride as usize * height as usize).next_multiple_of(4096);
        let h = FrameHeader {
            magic: Self::MAGIC,
            width,
            height,
            stride,
            offsets: [Self::SIZE as u32, (Self::SIZE + buffer) as u32],
        };
        (Self::SIZE + 2 * buffer, h)
    }
}

/// A malformed message.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BadMessage;

struct W(Vec<u8>);

impl W {
    fn u8(mut self, v: u8) -> Self {
        self.0.push(v);
        self
    }
    fn u32(mut self, v: u32) -> Self {
        self.0.extend_from_slice(&v.to_le_bytes());
        self
    }
    fn i32(self, v: i32) -> Self {
        self.u32(v as u32)
    }
    fn u64(mut self, v: u64) -> Self {
        self.0.extend_from_slice(&v.to_le_bytes());
        self
    }
    /// At most `max` bytes of `s`, cut at a character boundary.
    fn str(self, s: &str, max: usize) -> Self {
        let mut end = s.len().min(max);
        while !s.is_char_boundary(end) {
            end -= 1;
        }
        let mut w = self.u32(end as u32);
        w.0.extend_from_slice(&s.as_bytes()[..end]);
        w
    }
}

struct R<'a>(&'a [u8]);

impl R<'_> {
    fn u8(&mut self) -> Result<u8, BadMessage> {
        let (&v, rest) = self.0.split_first().ok_or(BadMessage)?;
        self.0 = rest;
        Ok(v)
    }
    fn u32(&mut self) -> Result<u32, BadMessage> {
        let (v, rest) = self.0.split_first_chunk::<4>().ok_or(BadMessage)?;
        self.0 = rest;
        Ok(u32::from_le_bytes(*v))
    }
    fn i32(&mut self) -> Result<i32, BadMessage> {
        self.u32().map(|v| v as i32)
    }
    fn u64(&mut self) -> Result<u64, BadMessage> {
        let (v, rest) = self.0.split_first_chunk::<8>().ok_or(BadMessage)?;
        self.0 = rest;
        Ok(u64::from_le_bytes(*v))
    }
    fn bool(&mut self) -> Result<bool, BadMessage> {
        self.u8().map(|v| v != 0)
    }
    fn str(&mut self) -> Result<String, BadMessage> {
        let n = self.u32()? as usize;
        if n > self.0.len() {
            return Err(BadMessage);
        }
        let (s, rest) = self.0.split_at(n);
        self.0 = rest;
        core::str::from_utf8(s)
            .map(String::from)
            .map_err(|_| BadMessage)
    }
    /// A `u32` count, then that many items (the count can't promise more bytes than are left).
    fn list<T>(
        &mut self,
        mut item: impl FnMut(&mut Self) -> Result<T, BadMessage>,
    ) -> Result<Vec<T>, BadMessage> {
        let n = self.u32()? as usize;
        if n > self.0.len() {
            return Err(BadMessage);
        }
        (0..n).map(|_| item(self)).collect()
    }
    /// The whole message was read.
    fn end<T>(self, v: T) -> Result<T, BadMessage> {
        if self.0.is_empty() {
            Ok(v)
        } else {
            Err(BadMessage)
        }
    }
}

/// Strings in commands are URLs and typed text: 64 KiB is plenty.
const COMMAND_STR_MAX: usize = 65536;
/// Strings in events must leave room for the tag and length in [`EVENT_MAX`].
const EVENT_STR_MAX: usize = EVENT_MAX - 8;
/// Addresses in events (1.8: in parts past one event), as long as a command's.
const EVENT_URL_MAX: usize = COMMAND_STR_MAX;
/// A `<select>`'s rows in one event (1.8: in parts).
pub const SELECT_MAX: usize = 64 * 1024;
/// The entries of [`Event::HistoryList`].
pub const HISTORY_LIST_MAX: usize = 100;

impl Command {
    pub fn encode(&self) -> Vec<u8> {
        let w = W(Vec::new());
        match self {
            Command::Load(url) => w.u8(0).str(url, COMMAND_STR_MAX),
            Command::Reload => w.u8(1),
            Command::Stop => w.u8(2),
            Command::Back => w.u8(3),
            Command::Forward => w.u8(4),
            Command::Resize {
                w: width,
                h,
                dpr_milli,
            } => w.u8(5).u32(*width).u32(*h).u32(*dpr_milli),
            Command::Touch { kind, id, x, y } => w.u8(6).u8(*kind as u8).u32(*id).i32(*x).i32(*y),
            Command::Scroll { dx, dy, x, y } => w.u8(7).i32(*dx).i32(*dy).i32(*x).i32(*y),
            Command::Key { code, down } => w.u8(8).u32(*code).u8(*down as u8),
            Command::Text(t) => w.u8(9).str(t, COMMAND_STR_MAX),
            Command::FrameShown { seq } => w.u8(10).u32(*seq),
            Command::ImeDismissed => w.u8(11),
            Command::Answer { id, ok, text } => {
                w.u8(12).u32(*id).u8(*ok as u8).str(text, COMMAND_STR_MAX)
            }
            Command::Choose { id, cancel, picked } => {
                let mut w = w.u8(13).u32(*id).u8(*cancel as u8).u32(picked.len() as u32);
                for p in picked {
                    w = w.u32(*p);
                }
                w
            }
            Command::Files { id, paths } => {
                let mut w = w.u8(14).u32(*id).u32(paths.len() as u32);
                for p in paths {
                    w = w.str(p, COMMAND_STR_MAX);
                }
                w
            }
            Command::Clipboard { id, text } => w.u8(15).u32(*id).str(text, COMMAND_STR_MAX),
            Command::Open { tab, url } => w.u8(16).u32(*tab).str(url, COMMAND_STR_MAX),
            Command::Activate { tab } => w.u8(17).u32(*tab),
            Command::Close { tab } => w.u8(18).u32(*tab),
            Command::Press { x, y } => w.u8(19).i32(*x).i32(*y),
            Command::Select { op, x, y } => w.u8(20).u8(*op as u8).i32(*x).i32(*y),
            Command::Find { text, dir } => w.u8(21).str(text, 1024).i32(*dir),
            Command::DesktopSite(on) => w.u8(22).u8(*on as u8),
            Command::Download { url } => w.u8(23).str(url, COMMAND_STR_MAX),
            Command::DownloadOp { id, op } => w.u8(24).u32(*id).u8(*op as u8),
            Command::Zoom(p) => w.u8(25).u32(*p),
            Command::ClearData => w.u8(26),
            Command::AllowCert => w.u8(27),
            Command::SiteInfo => w.u8(28),
            Command::ClearSite => w.u8(29),
            Command::MediaOp { op, value } => w.u8(30).u8(*op as u8).u32(*value),
            Command::Prefs {
                js,
                cookies,
                jit,
                downloads,
            } => w
                .u8(31)
                .u8(*js as u8)
                .u8(*cookies)
                .u8(*jit as u8)
                .str(downloads, 1024),
            Command::VideoShown { seq } => w.u8(32).u32(*seq),
            Command::HistoryList => w.u8(33),
            Command::Go(n) => w.u8(34).i32(*n),
            Command::Reader => w.u8(35),
            Command::Visible(on) => w.u8(36).u8(*on as u8),
        }
        .0
    }

    pub fn decode(b: &[u8]) -> Result<Command, BadMessage> {
        let mut r = R(b);
        let c = match r.u8()? {
            0 => Command::Load(r.str()?),
            1 => Command::Reload,
            2 => Command::Stop,
            3 => Command::Back,
            4 => Command::Forward,
            5 => Command::Resize {
                w: r.u32()?,
                h: r.u32()?,
                dpr_milli: r.u32()?,
            },
            6 => Command::Touch {
                kind: match r.u8()? {
                    0 => TouchKind::Down,
                    1 => TouchKind::Move,
                    2 => TouchKind::Up,
                    3 => TouchKind::Cancel,
                    _ => return Err(BadMessage),
                },
                id: r.u32()?,
                x: r.i32()?,
                y: r.i32()?,
            },
            7 => Command::Scroll {
                dx: r.i32()?,
                dy: r.i32()?,
                x: r.i32()?,
                y: r.i32()?,
            },
            8 => Command::Key {
                code: r.u32()?,
                down: r.bool()?,
            },
            9 => Command::Text(r.str()?),
            10 => Command::FrameShown { seq: r.u32()? },
            11 => Command::ImeDismissed,
            12 => Command::Answer {
                id: r.u32()?,
                ok: r.bool()?,
                text: r.str()?,
            },
            13 => Command::Choose {
                id: r.u32()?,
                cancel: r.bool()?,
                picked: r.list(|r| r.u32())?,
            },
            14 => Command::Files {
                id: r.u32()?,
                paths: r.list(|r| r.str())?,
            },
            15 => Command::Clipboard {
                id: r.u32()?,
                text: r.str()?,
            },
            16 => Command::Open {
                tab: r.u32()?,
                url: r.str()?,
            },
            17 => Command::Activate { tab: r.u32()? },
            18 => Command::Close { tab: r.u32()? },
            19 => Command::Press {
                x: r.i32()?,
                y: r.i32()?,
            },
            20 => Command::Select {
                op: match r.u8()? {
                    0 => SelectOp::Copy,
                    1 => SelectOp::SelectAll,
                    2 => SelectOp::Clear,
                    3 => SelectOp::DragStart,
                    4 => SelectOp::DragEnd,
                    _ => return Err(BadMessage),
                },
                x: r.i32()?,
                y: r.i32()?,
            },
            21 => Command::Find {
                text: r.str()?,
                dir: r.i32()?,
            },
            22 => Command::DesktopSite(r.bool()?),
            23 => Command::Download { url: r.str()? },
            25 => Command::Zoom(r.u32()?),
            26 => Command::ClearData,
            27 => Command::AllowCert,
            28 => Command::SiteInfo,
            29 => Command::ClearSite,
            30 => Command::MediaOp {
                op: match r.u8()? {
                    0 => MediaOp::Play,
                    1 => MediaOp::Pause,
                    2 => MediaOp::Seek,
                    3 => MediaOp::Volume,
                    4 => MediaOp::ExitFullscreen,
                    _ => return Err(BadMessage),
                },
                value: r.u32()?,
            },
            31 => Command::Prefs {
                js: r.bool()?,
                cookies: r.u8()?,
                jit: r.bool()?,
                downloads: r.str()?,
            },
            32 => Command::VideoShown { seq: r.u32()? },
            33 => Command::HistoryList,
            34 => Command::Go(r.i32()?),
            35 => Command::Reader,
            36 => Command::Visible(r.bool()?),
            24 => Command::DownloadOp {
                id: r.u32()?,
                op: match r.u8()? {
                    0 => DownloadOp::Pause,
                    1 => DownloadOp::Resume,
                    2 => DownloadOp::Cancel,
                    _ => return Err(BadMessage),
                },
            },
            _ => return Err(BadMessage),
        };
        r.end(c)
    }
}

impl Event {
    /// The event's bytes: at most [`EVENT_TOTAL_MAX`], sent in [`parts`] (1.8).
    pub fn encode(&self) -> Vec<u8> {
        let w = W(Vec::new());
        match self {
            Event::Load(l) => w.u8(0).u8(*l as u8),
            Event::Frame {
                seq,
                buffer,
                width,
                height,
                dirty,
            } => w
                .u8(1)
                .u32(*seq)
                .u8(*buffer)
                .u32(*width)
                .u32(*height)
                .i32(dirty.x)
                .i32(dirty.y)
                .i32(dirty.w)
                .i32(dirty.h),
            Event::Url(u) => w.u8(2).str(u, EVENT_URL_MAX),
            Event::Title(t) => w.u8(3).str(t, EVENT_STR_MAX),
            Event::History { back, forward } => w.u8(4).u8(*back as u8).u8(*forward as u8),
            Event::Crashed(why) => w.u8(5).str(why, EVENT_STR_MAX),
            Event::Keyboard { mode } => w.u8(6).u8(*mode),
            Event::Dialog {
                id,
                kind,
                text,
                value,
            } => {
                // the text first: a prompt's default value takes what is left
                let w = w
                    .u8(7)
                    .u32(*id)
                    .u8(*kind as u8)
                    .str(text, EVENT_STR_MAX / 2);
                let left = EVENT_MAX - w.0.len() - 4;
                w.str(value, left)
            }
            Event::Select {
                id,
                multiple,
                items,
            } => {
                let head = w.u8(8).u32(*id).u8(*multiple as u8);
                let mut rows = Vec::new();
                let mut n = 0u32;
                for it in items {
                    let row = W(Vec::new())
                        .u32(it.id)
                        .u8(it.disabled as u8)
                        .u8(it.selected as u8)
                        .str(&it.label, 256)
                        .0;
                    // shortcut: a list past SELECT_MAX is cut (about 2000 rows); none seen that long
                    if rows.len() + row.len() > SELECT_MAX {
                        break;
                    }
                    rows.extend_from_slice(&row);
                    n += 1;
                }
                let mut w = head.u32(n);
                w.0.extend_from_slice(&rows);
                w
            }
            Event::FilePick {
                id,
                multiple,
                accept,
            } => w.u8(9).u32(*id).u8(*multiple as u8).str(accept, 1024),
            Event::ClipboardSet(t) => w.u8(10).str(t, EVENT_STR_MAX),
            Event::ClipboardGet { id } => w.u8(11).u32(*id),
            Event::Login { id, user } => w.u8(12).u32(*id).str(user, 256),
            Event::TabInfo { tab, url, title } => {
                w.u8(13).u32(*tab).str(url, EVENT_URL_MAX).str(title, 512)
            }
            Event::Created { tab, opener } => w.u8(14).u32(*tab).u32(*opener),
            Event::Pressed {
                kind,
                title,
                url,
                y,
            } => w
                .u8(15)
                .u8(*kind as u8)
                .str(title, 256)
                .str(url, EVENT_URL_MAX)
                .i32(*y),
            Event::Selection { ends } => {
                let mut w = w.u8(16).u32(ends.len().min(8) as u32);
                for e in ends.iter().take(8) {
                    w = w.i32(*e);
                }
                w
            }
            Event::Found { index, count } => w.u8(17).u32(*index).u32(*count),
            Event::Download {
                id,
                name,
                url,
                path,
                received,
                total,
                state,
            } => w
                .u8(18)
                .u32(*id)
                .str(name, 512)
                .str(url, 2048)
                .str(path, 1024)
                .u64(*received)
                .u64(*total)
                .u8(*state as u8),
            Event::PageError {
                kind,
                reason,
                host,
                issued_to,
                issued_by,
                valid_from,
                valid_until,
            } => w
                .u8(19)
                .u8(*kind as u8)
                .str(reason, 1024)
                .str(host, 256)
                .str(issued_to, 512)
                .str(issued_by, 512)
                .str(valid_from, 64)
                .str(valid_until, 64),
            Event::SiteInfo {
                host,
                tls,
                issued_to,
                issued_by,
                valid_until,
                cookies,
                error,
            } => w
                .u8(20)
                .str(host, 256)
                .str(tls, 64)
                .str(issued_to, 512)
                .str(issued_by, 512)
                .str(valid_until, 64)
                .u32(*cookies)
                .str(error, 512),
            Event::Fullscreen { on } => w.u8(21).u8(*on as u8),
            Event::Media(m) => w
                .u8(22)
                .str(&m.title, 512)
                .str(&m.domain, 256)
                .u32(m.pos_ms)
                .u32(m.dur_ms)
                .u32(m.buffered_ms)
                .u8(m.playing as u8)
                .u8(m.volume),
            Event::VideoFrame { seq } => w.u8(23).u32(*seq),
            Event::HistoryList { current, urls } => {
                let n = urls.len().min(HISTORY_LIST_MAX);
                let mut w = w.u8(24).u32(*current).u32(n as u32);
                for u in &urls[..n] {
                    w = w.str(u, 1024);
                }
                w
            }
            Event::HeapPressure { used_mb, max_mb } => w.u8(25).u32(*used_mb).u32(*max_mb),
        }
        .0
    }

    pub fn decode(b: &[u8]) -> Result<Event, BadMessage> {
        let mut r = R(b);
        let e = match r.u8()? {
            0 => Event::Load(match r.u8()? {
                0 => Load::Started,
                1 => Load::HeadParsed,
                2 => Load::Complete,
                _ => return Err(BadMessage),
            }),
            1 => Event::Frame {
                seq: r.u32()?,
                buffer: match r.u8()? {
                    b @ (0 | 1 | SURFACE_FRAME | GL_FRAME) => b,
                    b if b & 0xf0 == PLANE_FRAME => b,
                    _ => return Err(BadMessage),
                },
                width: r.u32()?,
                height: r.u32()?,
                dirty: Rect {
                    x: r.i32()?,
                    y: r.i32()?,
                    w: r.i32()?,
                    h: r.i32()?,
                },
            },
            2 => Event::Url(r.str()?),
            3 => Event::Title(r.str()?),
            4 => Event::History {
                back: r.bool()?,
                forward: r.bool()?,
            },
            5 => Event::Crashed(r.str()?),
            6 => Event::Keyboard { mode: r.u8()? },
            7 => Event::Dialog {
                id: r.u32()?,
                kind: match r.u8()? {
                    0 => DialogKind::Alert,
                    1 => DialogKind::Confirm,
                    2 => DialogKind::Prompt,
                    3 => DialogKind::Unload,
                    _ => return Err(BadMessage),
                },
                text: r.str()?,
                value: r.str()?,
            },
            8 => Event::Select {
                id: r.u32()?,
                multiple: r.bool()?,
                items: r.list(|r| {
                    Ok(SelectItem {
                        id: r.u32()?,
                        disabled: r.bool()?,
                        selected: r.bool()?,
                        label: r.str()?,
                    })
                })?,
            },
            9 => Event::FilePick {
                id: r.u32()?,
                multiple: r.bool()?,
                accept: r.str()?,
            },
            10 => Event::ClipboardSet(r.str()?),
            11 => Event::ClipboardGet { id: r.u32()? },
            12 => Event::Login {
                id: r.u32()?,
                user: r.str()?,
            },
            13 => Event::TabInfo {
                tab: r.u32()?,
                url: r.str()?,
                title: r.str()?,
            },
            14 => Event::Created {
                tab: r.u32()?,
                opener: r.u32()?,
            },
            15 => Event::Pressed {
                kind: match r.u8()? {
                    0 => PressKind::Nothing,
                    1 => PressKind::Link,
                    2 => PressKind::Image,
                    3 => PressKind::Text,
                    _ => return Err(BadMessage),
                },
                title: r.str()?,
                url: r.str()?,
                y: r.i32()?,
            },
            16 => Event::Selection {
                ends: r.list(|r| r.i32())?,
            },
            17 => Event::Found {
                index: r.u32()?,
                count: r.u32()?,
            },
            18 => Event::Download {
                id: r.u32()?,
                name: r.str()?,
                url: r.str()?,
                path: r.str()?,
                received: r.u64()?,
                total: r.u64()?,
                state: match r.u8()? {
                    0 => DownloadState::Downloading,
                    1 => DownloadState::Paused,
                    2 => DownloadState::Done,
                    3 => DownloadState::Failed,
                    4 => DownloadState::Cancelled,
                    _ => return Err(BadMessage),
                },
            },
            19 => Event::PageError {
                kind: match r.u8()? {
                    0 => PageErrorKind::Cert,
                    1 => PageErrorKind::Net,
                    _ => return Err(BadMessage),
                },
                reason: r.str()?,
                host: r.str()?,
                issued_to: r.str()?,
                issued_by: r.str()?,
                valid_from: r.str()?,
                valid_until: r.str()?,
            },
            20 => Event::SiteInfo {
                host: r.str()?,
                tls: r.str()?,
                issued_to: r.str()?,
                issued_by: r.str()?,
                valid_until: r.str()?,
                cookies: r.u32()?,
                error: r.str()?,
            },
            21 => Event::Fullscreen { on: r.bool()? },
            22 => Event::Media(Media {
                title: r.str()?,
                domain: r.str()?,
                pos_ms: r.u32()?,
                dur_ms: r.u32()?,
                buffered_ms: r.u32()?,
                playing: r.bool()?,
                volume: r.u8()?,
            }),
            23 => Event::VideoFrame { seq: r.u32()? },
            24 => Event::HistoryList {
                current: r.u32()?,
                urls: r.list(|r| r.str())?,
            },
            25 => Event::HeapPressure {
                used_mb: r.u32()?,
                max_mb: r.u32()?,
            },
            _ => return Err(BadMessage),
        };
        r.end(e)
    }
}

/// `e`, about tab `tab` ([`NO_TAB`]: none), as NEXT_EVENT parts of at most [`EVENT_MAX`] bytes each (1.8).
pub fn parts(tab: u32, e: &Event) -> Vec<Vec<u8>> {
    let body = e.encode();
    let room = EVENT_MAX - PART_HEAD;
    let n = body.len().div_ceil(room).max(1);
    (0..n)
        .map(|i| {
            let piece = &body[(i * room).min(body.len())..((i + 1) * room).min(body.len())];
            let mut w = W(Vec::with_capacity(PART_HEAD + piece.len()))
                .u32(tab)
                .u8((i + 1 < n) as u8);
            w.0.extend_from_slice(piece);
            w.0
        })
        .collect()
}

/// Joins an event's NEXT_EVENT parts (1.8).
#[derive(Debug, Default)]
pub struct Joiner {
    tab: u32,
    body: Vec<u8>,
}

impl Joiner {
    /// Takes one part: the event and its tab once its last part is in. A part of another tab before the last, or an
    /// event past [`EVENT_TOTAL_MAX`], is malformed (and starts the next event afresh).
    pub fn push(&mut self, part: &[u8]) -> Result<Option<(u32, Event)>, BadMessage> {
        let mut r = R(part);
        let (tab, more) = (r.u32()?, r.bool()?);
        let first = self.body.is_empty();
        if (!first && tab != self.tab) || self.body.len() + r.0.len() > EVENT_TOTAL_MAX {
            self.body.clear();
            return Err(BadMessage);
        }
        self.tab = tab;
        self.body.extend_from_slice(r.0);
        if more {
            return Ok(None);
        }
        let body = core::mem::take(&mut self.body);
        Event::decode(&body).map(|e| Some((tab, e)))
    }
}

/// What NEOWEB does with an event about `tab` while `shown` is the tab it last showed ([`route`], 1.8).
#[derive(Clone, Debug, PartialEq)]
pub enum Route {
    Take,
    /// a late event of another tab
    Drop,
    /// another tab's frame given back, or its control answered as cancelled
    Answer(Command),
}

/// 1.8's rule: NEOWEB takes the events of the tab it showed last (`shown`; None: before the first), of no tab, and
/// those about tabs by name (TabInfo, Created); a keyboard is always hidden. Another tab's frame goes back, its
/// controls are cancelled (their pages wait for an answer), the rest is dropped.
pub fn route(shown: Option<u32>, tab: u32, e: &Event) -> Route {
    if tab == NO_TAB
        || shown.is_none_or(|s| s == tab)
        || matches!(
            e,
            Event::TabInfo { .. }
                | Event::Created { .. }
                | Event::Download { .. }
                | Event::Crashed(_)
                | Event::Keyboard { mode: 0 }
        )
    {
        return Route::Take;
    }
    let none = String::new;
    Route::Answer(match *e {
        Event::Frame { seq, .. } => Command::FrameShown { seq },
        Event::VideoFrame { seq } => Command::VideoShown { seq },
        Event::Dialog { id, .. } | Event::Login { id, .. } => Command::Answer {
            id,
            ok: false,
            text: none(),
        },
        Event::Select { id, .. } => Command::Choose {
            id,
            cancel: true,
            picked: Vec::new(),
        },
        Event::FilePick { id, .. } => Command::Files {
            id,
            paths: Vec::new(),
        },
        Event::ClipboardGet { id } => Command::Clipboard { id, text: none() },
        _ => return Route::Drop,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::string::ToString;
    use alloc::vec;

    #[test]
    fn buffers_arg_round_trip() {
        for (i, n, skip) in [(0, 3, 0), (2, 3, 1), (1, 2, 0)] {
            assert_eq!(buffers_parts(buffers_arg(i, n, skip)), (i, n, skip));
        }
    }

    #[test]
    fn commands_round_trip() {
        let all = vec![
            Command::Load("https://en.wikipedia.org/wiki/Яблоко".to_string()),
            Command::Reload,
            Command::Stop,
            Command::Back,
            Command::Forward,
            Command::Resize {
                w: 1080,
                h: 2037,
                dpr_milli: 2750,
            },
            Command::Touch {
                kind: TouchKind::Move,
                id: 3,
                x: -5,
                y: 2000,
            },
            Command::Scroll {
                dx: 0,
                dy: -120,
                x: 540,
                y: 900,
            },
            Command::Key {
                code: 0x0d,
                down: true,
            },
            Command::Text("Բարեւ".to_string()),
            Command::FrameShown { seq: 7 },
            Command::ImeDismissed,
            Command::Answer {
                id: 4,
                ok: true,
                text: "Ереван".to_string(),
            },
            Command::Choose {
                id: 5,
                cancel: false,
                picked: vec![0, 3],
            },
            Command::Files {
                id: 6,
                paths: vec!["C:/Private/e0007008/upload/a.jpg".to_string()],
            },
            Command::Clipboard {
                id: 1,
                text: "copied".to_string(),
            },
            Command::Open {
                tab: 3,
                url: "https://github.com/NeoSymbian".to_string(),
            },
            Command::Activate { tab: 2 },
            Command::Close { tab: 1 },
            Command::Press { x: 500, y: 900 },
            Command::Select {
                op: SelectOp::DragEnd,
                x: 10,
                y: -4,
            },
            Command::Find {
                text: "Symbian".to_string(),
                dir: -1,
            },
            Command::DesktopSite(true),
            Command::Download {
                url: "https://example.org/a.pdf".to_string(),
            },
            Command::DownloadOp {
                id: 3,
                op: DownloadOp::Resume,
            },
            Command::Zoom(115),
            Command::ClearData,
            Command::AllowCert,
            Command::SiteInfo,
            Command::ClearSite,
            Command::Prefs {
                js: false,
                cookies: 1,
                jit: false,
                downloads: String::new(),
            },
            Command::Prefs {
                js: true,
                cookies: 0,
                jit: true,
                downloads: "E:/Downloads".to_string(),
            },
            Command::MediaOp {
                op: MediaOp::Seek,
                value: 84_000,
            },
            Command::VideoShown { seq: 9 },
            Command::HistoryList,
            Command::Go(-3),
            Command::Reader,
            Command::Visible(false),
            Command::MediaOp {
                op: MediaOp::ExitFullscreen,
                value: 0,
            },
        ];
        for c in all {
            assert_eq!(Command::decode(&c.encode()), Ok(c));
        }
    }

    #[test]
    fn events_round_trip() {
        let all = vec![
            Event::Load(Load::HeadParsed),
            Event::Frame {
                seq: 9,
                buffer: 1,
                width: 1080,
                height: 2037,
                dirty: Rect {
                    x: 0,
                    y: 10,
                    w: 1080,
                    h: 200,
                },
            },
            Event::Frame {
                seq: 10,
                buffer: SURFACE_FRAME,
                width: 1080,
                height: 1749,
                dirty: Rect {
                    x: 0,
                    y: 0,
                    w: 1080,
                    h: 1749,
                },
            },
            Event::Frame {
                seq: 11,
                buffer: GL_FRAME,
                width: 1080,
                height: 1748,
                dirty: Rect {
                    x: 0,
                    y: 0,
                    w: 1080,
                    h: 1748,
                },
            },
            Event::Frame {
                seq: 12,
                buffer: PLANE_FRAME | 1 << 2 | 2,
                width: 1080,
                height: 1748,
                dirty: Rect {
                    x: 0,
                    y: 0,
                    w: 1080,
                    h: 1748,
                },
            },
            Event::Url("file:///c:/pages/a.html".to_string()),
            Event::Title("Test".to_string()),
            Event::History {
                back: true,
                forward: false,
            },
            Event::Crashed("out of memory".to_string()),
            Event::Keyboard { mode: 3 },
            Event::Dialog {
                id: 2,
                kind: DialogKind::Prompt,
                text: "Your name?".to_string(),
                value: "Anna".to_string(),
            },
            Event::Select {
                id: 3,
                multiple: false,
                items: vec![
                    SelectItem {
                        id: SelectItem::GROUP,
                        label: "Fruit".to_string(),
                        disabled: false,
                        selected: false,
                    },
                    SelectItem {
                        id: 0,
                        label: "Apricot".to_string(),
                        disabled: false,
                        selected: true,
                    },
                ],
            },
            Event::FilePick {
                id: 4,
                multiple: true,
                accept: "jpg,png".to_string(),
            },
            Event::ClipboardSet("text".to_string()),
            Event::ClipboardGet { id: 9 },
            Event::Login {
                id: 3,
                user: "ava@example.org".to_string(),
            },
            Event::TabInfo {
                tab: 2,
                url: "https://slint.dev/docs".to_string(),
                title: "Slint docs".to_string(),
            },
            Event::Created {
                tab: ENGINE_TABS + 1,
                opener: 2,
            },
            Event::Pressed {
                kind: PressKind::Link,
                title: "Eclipse Public License".to_string(),
                url: "https://en.wikipedia.org/wiki/Eclipse_Public_License".to_string(),
                y: 960,
            },
            Event::Selection {
                ends: vec![30, 600, 900, 660, 51],
            },
            Event::Selection { ends: vec![] },
            Event::Found { index: 2, count: 7 },
            Event::Download {
                id: 1,
                name: "symbian3-dev-guide.pdf".to_string(),
                url: "https://example.org/symbian3-dev-guide.pdf".to_string(),
                path: "C:/Data/Downloads/symbian3-dev-guide.pdf".to_string(),
                received: 3_355_443,
                total: 8_808_038,
                state: DownloadState::Downloading,
            },
            Event::PageError {
                kind: PageErrorKind::Cert,
                reason: "invalid peer certificate: Expired".to_string(),
                host: "expired.badssl.com".to_string(),
                issued_to: "*.badssl.com".to_string(),
                issued_by: "COMODO RSA Domain Validation Secure Server CA".to_string(),
                valid_from: "2015-04-09".to_string(),
                valid_until: "2015-04-12".to_string(),
            },
            Event::SiteInfo {
                host: "en.wikipedia.org".to_string(),
                tls: "TLS 1.3".to_string(),
                issued_to: "*.wikipedia.org".to_string(),
                issued_by: "DigiCert TLS Hybrid ECC SHA384 2020 CA1".to_string(),
                valid_until: "2027-01-15".to_string(),
                cookies: 3,
                error: String::new(),
            },
            Event::Fullscreen { on: true },
            Event::VideoFrame { seq: 5 },
            Event::HeapPressure {
                used_mb: 433,
                max_mb: 576,
            },
            Event::HistoryList {
                current: 1,
                urls: vec![
                    "https://en.wikipedia.org/wiki/Symbian".to_string(),
                    "https://en.wikipedia.org/wiki/Nokia_N8".to_string(),
                ],
            },
            Event::Media(Media {
                title: "EKA2 boots on the Pixel 3a XL".to_string(),
                domain: "video.example.org".to_string(),
                pos_ms: 84_000,
                dur_ms: 222_000,
                buffered_ms: 137_640,
                playing: true,
                volume: 80,
            }),
        ];
        for e in all {
            assert_eq!(Event::decode(&e.encode()), Ok(e));
        }
    }

    #[test]
    fn long_event_strings_are_cut_to_fit_at_a_char_boundary() {
        let title = "ж".repeat(EVENT_MAX); // 2 bytes a character
        let b = Event::Title(title).encode();
        assert!(b.len() <= EVENT_MAX);
        let Ok(Event::Title(t)) = Event::decode(&b) else {
            panic!()
        };
        assert!(t.len() <= EVENT_STR_MAX && t.chars().all(|c| c == 'ж'));
    }

    /// Every part of `e` fits one NEXT_EVENT, and the joiner gives back the event and its tab.
    fn through_parts(tab: u32, e: &Event) -> (usize, u32, Event) {
        let parts = parts(tab, e);
        let mut j = Joiner::default();
        let mut out = None;
        for (i, p) in parts.iter().enumerate() {
            assert!(p.len() <= EVENT_MAX);
            let r = j.push(p).unwrap();
            assert_eq!(r.is_some(), i + 1 == parts.len());
            out = r;
        }
        let (t, e) = out.unwrap();
        (parts.len(), t, e)
    }

    #[test]
    fn events_carry_their_tab_through_parts() {
        let e = Event::Title("Test".to_string());
        assert_eq!(through_parts(7, &e), (1, 7, e.clone()));
        assert_eq!(through_parts(NO_TAB, &e), (1, NO_TAB, e));
    }

    #[test]
    fn long_selects_and_links_go_in_parts() {
        let items: Vec<SelectItem> = (0..500)
            .map(|i| SelectItem {
                id: i,
                label: alloc::format!("Option number {i}"),
                disabled: false,
                selected: i == 0,
            })
            .collect();
        let e = Event::Select {
            id: 1,
            multiple: false,
            items: items.clone(),
        };
        let (n, tab, back) = through_parts(3, &e);
        assert!(n > 1);
        assert_eq!((tab, back), (3, e));
        let url = alloc::format!("https://example.org/?q={}", "ab".repeat(5000));
        let e = Event::Pressed {
            kind: PressKind::Link,
            title: "a link".to_string(),
            url: url.clone(),
            y: 10,
        };
        let (n, _, back) = through_parts(ENGINE_TABS + 1, &e);
        assert!(n > 2);
        assert_eq!(back, e);
        // a list past SELECT_MAX is cut, still whole rows
        let many = (0..10_000)
            .map(|i| SelectItem {
                id: i,
                label: alloc::format!("Option {i}"),
                ..items[1].clone()
            })
            .collect();
        let b = Event::Select {
            id: 1,
            multiple: true,
            items: many,
        }
        .encode();
        assert!(b.len() <= SELECT_MAX + 64);
        let Ok(Event::Select { items, .. }) = Event::decode(&b) else {
            panic!()
        };
        assert!(items.len() > 1000 && items.iter().enumerate().all(|(i, it)| it.id == i as u32));
        // a long session history is cut to fit what NEOWEB joins
        let e = Event::HistoryList {
            current: 0,
            urls: vec![url; 500],
        };
        let (_, _, back) = through_parts(3, &e);
        let Event::HistoryList { urls, .. } = back else {
            panic!()
        };
        assert!(urls.len() == HISTORY_LIST_MAX && urls[0].len() == 1024);
        // a dialog still fits one event
        let b = Event::Dialog {
            id: 1,
            kind: DialogKind::Prompt,
            text: "a".repeat(EVENT_MAX),
            value: "b".repeat(EVENT_MAX),
        }
        .encode();
        assert!(b.len() <= EVENT_MAX);
        assert!(Event::decode(&b).is_ok());
    }

    #[test]
    fn bad_parts_are_rejected_and_the_next_event_starts_afresh() {
        let long = Event::Url(alloc::format!("https://a.org/{}", "x".repeat(9000)));
        let p = parts(2, &long);
        let mut j = Joiner::default();
        assert_eq!(j.push(&p[0]), Ok(None));
        // a part of another tab in the middle
        let other = parts(3, &long);
        assert_eq!(j.push(&other[1]), Err(BadMessage));
        assert_eq!(
            j.push(&parts(4, &Event::Load(Load::Started))[0]),
            Ok(Some((4, Event::Load(Load::Started))))
        );
        assert_eq!(j.push(&[1, 0, 0]), Err(BadMessage)); // a short head
        // more than EVENT_TOTAL_MAX
        let mut piece = vec![0u8; EVENT_MAX];
        piece[4] = 1;
        let mut r = Ok(None);
        for _ in 0..=EVENT_TOTAL_MAX / (EVENT_MAX - PART_HEAD) {
            r = j.push(&piece);
            if r.is_err() {
                break;
            }
        }
        assert_eq!(r, Err(BadMessage));
    }

    #[test]
    fn neoweb_takes_only_the_shown_tabs_events() {
        let title = Event::Title("T".to_string());
        assert_eq!(route(None, 5, &title), Route::Take);
        assert_eq!(route(Some(5), 5, &title), Route::Take);
        assert_eq!(route(Some(5), NO_TAB, &title), Route::Take);
        assert_eq!(route(Some(5), 4, &title), Route::Drop);
        assert_eq!(route(Some(5), 4, &Event::Load(Load::Started)), Route::Drop);
        assert_eq!(route(Some(5), 4, &Event::Keyboard { mode: 1 }), Route::Drop);
        assert_eq!(route(Some(5), 4, &Event::Keyboard { mode: 0 }), Route::Take);
        let created = Event::Created {
            tab: ENGINE_TABS + 1,
            opener: 4,
        };
        assert_eq!(route(Some(5), ENGINE_TABS + 1, &created), Route::Take);
        let frame = Event::Frame {
            seq: 8,
            buffer: 0,
            width: 1,
            height: 1,
            dirty: Rect::default(),
        };
        assert_eq!(
            route(Some(5), 4, &frame),
            Route::Answer(Command::FrameShown { seq: 8 })
        );
        let select = Event::Select {
            id: 2,
            multiple: false,
            items: vec![],
        };
        assert_eq!(
            route(Some(5), 4, &select),
            Route::Answer(Command::Choose {
                id: 2,
                cancel: true,
                picked: vec![]
            })
        );
        let dialog = Event::Dialog {
            id: 3,
            kind: DialogKind::Alert,
            text: "hi".to_string(),
            value: String::new(),
        };
        assert_eq!(
            route(Some(5), 4, &dialog),
            Route::Answer(Command::Answer {
                id: 3,
                ok: false,
                text: String::new()
            })
        );
        assert_eq!(
            route(Some(5), 4, &Event::ClipboardGet { id: 6 }),
            Route::Answer(Command::Clipboard {
                id: 6,
                text: String::new()
            })
        );
    }

    #[test]
    fn malformed_messages_are_rejected() {
        assert_eq!(Command::decode(&[]), Err(BadMessage));
        assert_eq!(Command::decode(&[99]), Err(BadMessage));
        assert_eq!(Command::decode(&[0, 200, 0, 0, 0, b'a']), Err(BadMessage)); // length past the end
        assert_eq!(Command::decode(&[1, 0]), Err(BadMessage)); // trailing byte
        assert_eq!(
            Event::decode(&[1, 0, 0, 0, 0, 2, 0, 0, 0, 0]),
            Err(BadMessage)
        ); // buffer 2
        // not UTF-8
        assert_eq!(Event::decode(&[3, 2, 0, 0, 0, 0xff, 0xfe]), Err(BadMessage));
        // MediaOp 5
        assert_eq!(Command::decode(&[30, 5, 0, 0, 0, 0]), Err(BadMessage));
        // a huge count
        assert_eq!(
            Command::decode(&[13, 0, 0, 0, 0, 0, 0xff, 0xff, 0xff, 0xff]),
            Err(BadMessage)
        );
    }

    #[test]
    fn frame_layout_has_two_aligned_buffers_after_the_header() {
        let (size, h) = FrameHeader::layout(1080, 2037);
        assert_eq!(h.stride, 4320);
        assert_eq!(h.offsets[0] as usize, FrameHeader::SIZE);
        assert_eq!(h.offsets[0] % 4096, 0);
        assert_eq!(h.offsets[1] % 4096, 0);
        assert!(h.offsets[1] as usize >= h.offsets[0] as usize + 4320 * 2037);
        assert!(size >= h.offsets[1] as usize + 4320 * 2037);
    }
}
