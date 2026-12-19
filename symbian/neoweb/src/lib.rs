// SPDX-License-Identifier: GPL-3.0-only
//! NEOWEB.EXE owns the browser chrome and displays frames from NEOWEBE.EXE.
#![no_std]

extern crate alloc;

mod engine;
mod library;
mod owner;

use alloc::boxed::Box;
use alloc::collections::VecDeque;
use alloc::rc::Rc;
use alloc::string::String;
use alloc::vec::Vec;
use core::cell::RefCell;
use core::future::pending;
use core::pin::pin;
use e32::dprintln;
use e32::ipc::TIpcArgs;
use e32::rt::{self, Either};
use e32::sys::TPtr8;
use engine::{Connection, Update};
use neoapp::{App, AppEvent, Foreign, Page, Query};
use neoui_proto::{Fingers, InputEvent, TouchPhase, ipc};
use neoweb_core::chrome::ChromeScroll;
use neoweb_core::controls::{self, BackStep};
use neoweb_core::input::{self, Suggestion};
use neoweb_core::tabs::{Change, Tabs};
use neoweb_core::{
    Header, LiveTab, START, Security, count_label, media, safety, site, site_letter, start,
};
use neoweb_proto::{
    Command, DialogKind, Event, GL_FRAME, MediaOp, PLANE_FRAME, PLANES, PageErrorKind, PressKind,
    SURFACE_FRAME, SelectItem, SelectOp, TouchKind,
};
use neoweb_ui::{
    BrowserApp, BrowserState, KeyboardFocus, Kit, RecentFile, SelectRow, ShortcutTile, Spot,
    Suggest, TabCard, Theme,
};
use slint::{
    ComponentHandle, Model as _, ModelRc, Rgb8Pixel, SharedPixelBuffer, SharedString, VecModel,
};

e32::main!(main);

/// The pages other apps open NEOWEB on (the shell's `OPEN`): the Downloads view (a download's shade entry) and a
/// Wi-Fi login page (neoui wifi.rs, UI5; the argument is `<url>\n<network name>`), and the browser's Settings (Settings →
/// Apps → Browser → Open app settings, neoui apps.rs; WB8e).
const PAGE_DOWNLOADS: u16 = 3;
const PAGE_SETTINGS: u16 = 4;
const PAGE_PORTAL: u16 = 5;

fn main() -> i32 {
    match run() {
        Ok(()) => 0,
        Err(e) => {
            dprintln!("neoweb: failed {}", e);
            e
        }
    }
}

/// A control of the page waiting for the user's answer (WB5a): what to answer with its id.
#[derive(Default)]
enum Control {
    #[default]
    None,
    Prompt(u32),
    Select {
        id: u32,
        multiple: bool,
        items: Vec<SelectItem>,
    },
    Upload {
        id: u32,
        accept: String,
    },
    /// a library prompt (new or renamed folder, renamed bookmark), or a bookmark's Move choice (UI4)
    Rename(library::Rename),
    Move(usize),
    /// the tab's history list (WB9c): each row's steps from the shown page
    Go(Vec<i32>),
}

/// A finger held still on the page: a long-press after [`PRESS_MS`] (WB5c).
#[derive(Clone, Copy)]
struct Press {
    id: u8,
    x: i32,
    y: i32,
    at: u64,
}

const PRESS_MS: u64 = 500;
/// WB9b: how long the page's surface rows hold still before the engine gets them (Slint's animations over the page,
/// the header's 150 ms and the sheets', are done by then).
const SETTLE_MS: u64 = 300;
/// The NOTE of a page made again after its eviction, and its "Why?" (ui.md, br2-evicted; QUERY ≤ 160 B).
const EVICTED: &str = "Page reloaded to save memory";
const WHY: &str = "Up to 6 pages stay loaded, so the phone keeps memory free. An older page is unloaded and loads \
                   again when you open it: what you typed in it is lost.";

/// The opened pages (UI2), the shown tab's page, the pages visited (title, address; oldest first), the chrome.
/// GL5: the page plane's buffers (neoui `VIDEO_BUFFERS`, kept open while the engine draws into them).
struct PagePlane {
    _chunks: Vec<e32::chunk::Chunk>,
    /// the page rows (top, count) it was made for, and its own height (the count made even)
    rows: (i32, i32),
    h: i32,
    /// its number (mod 4), as the engine's frames name it
    set: u8,
    /// the engine's frame in each buffer the shell holds, answered with FrameShown once it is released
    held: [Option<u32>; PLANES],
    /// the last frame shown on the plane, until neoapp's own buffers have it too (ms)
    shown_at: Option<u64>,
}

#[derive(Default)]
struct Model {
    tabs: Tabs,
    /// small copies of tabs' last frames (Opened pages), and the frame shown now
    thumbs: Vec<(u32, slint::Image)>,
    frame: Option<slint::Image>,
    live: LiveTab,
    showing_web: bool,
    visited: Vec<(String, String)>,
    editing: bool,
    suggestions: Vec<Suggestion>,
    /// the suggestion and recently-visited rows on the UI, kept across `show`s (`keep`)
    suggest_rows: Rc<VecModel<Suggest>>,
    recent_rows: Rc<VecModel<SharedString>>,
    shortcut_rows: Rc<VecModel<ShortcutTile>>,
    /// the clipboard's text when the address bar opened: Paste and go, the first suggestion
    clip: Option<String>,
    /// WB7c's direct path: the engine holds NEOWEB's surface and draws the playing video into it
    surface: bool,
    fingers: Fingers,
    /// B02 (WB9b): the chrome hides while reading, driven by the page drags of `page_drag` (finger, its last surface y)
    chrome: ChromeScroll,
    page_drag: Option<(u8, i32)>,
    /// WB9b's drag log: the moves given to the engine since the last press, and its surface y
    drag_log: (u32, i32),
    /// when the direct path's rows are next sampled for the log (ms)
    sample_at: u64,
    /// WB9b: the surface rows (top, count) the engine composites the page into; the rows wanted and since when (ms);
    /// the engine can't (KErrNotSupported: its GL-drawing switch)
    page_rows: Option<(i32, i32)>,
    page_want: Option<((i32, i32), u64)>,
    page_refused: bool,
    /// GL3: `page_rows` are the engine's GPU page path (its frames copied on the GPU into neoapp's 1.26 buffers, which
    /// the display scans out), not the surface's; the engine has no such path (it draws with SWGL)
    page_gl: bool,
    gl_refused: bool,
    /// GL5: the page plane over `page_rows` (the engine draws the page into neoui video-plane buffers, which the
    /// display scans out: no copy); the engine or the shell has none; `func::PLANE` sets sent since the engine came
    plane: Option<PagePlane>,
    plane_refused: bool,
    plane_sets: u8,
    /// GL8: the last logged reason the GPU page path isn't wanted (`None`: wanted)
    page_why: Option<&'static str>,
    /// the keyboard last asked of the UI server: (open, KeyboardFocus.seq, mode)
    keyboard: (bool, i32, i32),
    /// the keyboard the focused page field wants (a neoui KEYBOARD mode, 0 = none; WB5a)
    page_keys: u8,
    /// the open sheet's control, the shell's QUERY's dialog, and a file pick waiting for Files
    control: Control,
    query: Option<u32>,
    picking: Option<u32>,
    /// the site a Save password offer names, and the engine's id for it (answered once, 1.6)
    offer_site: String,
    offer_id: Option<u32>,
    /// uploads picked (each in its own folder: two files of one name stay apart)
    picks: u32,
    /// sites the user said Never to (Save password)
    never_save: Vec<String>,
    /// the page size last sent to the engine
    sent: Option<Command>,
    /// commands for the engine, sent after each event (WB5c)
    out: Vec<Command>,
    /// a NOTE to show after this event
    note: Option<&'static str>,
    /// a long-press in the making; a finger the page doesn't get (long-pressed, or dragging a selection end)
    press: Option<Press>,
    taken: Option<u8>,
    /// the selection end being dragged; the selection's ends (page px, Event::Selection)
    drag: Option<SelectOp>,
    selection: Vec<i32>,
    finding: bool,
    /// the next copied text is a search (the selection bar's Search), not for the clipboard
    search_copy: bool,
    /// bookmarks, history, downloads, settings (UI4)
    lib: library::Library,
    /// the shell's QUERY is "Clear browsing data?"
    clear_query: bool,
    /// the tab Wi-Fi opened for its login, and the network's name (br2-captive's banner)
    captive: Option<(u32, String)>,
    /// sites opened anyway past a certificate error (B10): their header says Not secure for this run
    unsafe_hosts: Vec<String>,
    /// Settings' measure and clear of the browser's data (D4)
    owner: owner::Owner,
    /// the volume the video's sound-on button gives back (br2-video; 0 = never muted here)
    unmute: u8,
}

impl Model {
    fn url(&self) -> &str {
        if self.showing_web {
            &self.live.url
        } else {
            START
        }
    }

    fn go(&mut self, ui: &BrowserApp, url: String) -> Option<Command> {
        self.end_edit(ui);
        self.showing_web = url != START;
        if !self.showing_web {
            return None;
        }
        self.live.url = url.clone();
        self.live.title.clear();
        self.live.crashed = false;
        let Some(tab) = self.tabs.current else {
            self.switch(ui, |t| t.open(&url));
            return None;
        };
        self.tabs.info(tab, &url, "");
        Some(Command::Open { tab, url })
    }

    /// Change the tabs with `f`: keep the shown page's thumbnail, free evicted or closed pages, show the new
    /// current tab (its page made again with its address when it has none).
    fn switch(&mut self, ui: &BrowserApp, f: impl FnOnce(&mut Tabs) -> Option<Change>) {
        self.keep_thumb();
        let old = self.tabs.current;
        match f(&mut self.tabs) {
            Some(c) => {
                // the engine still shows the old tab: pause it when it closes, or when it is left and background
                // play is off (the servo fork stops a closed page's players too)
                let closing = old.is_some_and(|o| c.free.contains(&o));
                let leaving = old.is_some() && c.show.as_ref().map(|(t, _)| *t) != old;
                if self.showing_web && (closing || leaving && !self.lib.settings.background_media) {
                    self.out.push(Command::MediaOp {
                        op: MediaOp::Pause,
                        value: 0,
                    });
                    if let Some(o) = old {
                        self.tabs.set_audio(o, false);
                    }
                }
                self.apply_change(ui, c)
            }
            None => self.note = Some("30 pages are open: close one first"),
        }
    }

    /// The shown tab's last frame becomes its thumbnail. None while the engine draws the page into the surface: the
    /// frame is older than the page then (Espoo's picture on Nokia after ←, 2026-12-10). Whether it plays sound is
    /// kept too (heap pressure spares it).
    fn keep_thumb(&mut self) {
        let Some(cur) = self.tabs.current else { return };
        self.tabs.set_audio(cur, self.playing());
        self.thumbs.retain(|(t, _)| *t != cur);
        if let Some(img) = self.frame.take()
            && self.page_rows.is_none()
        {
            self.thumbs.push((cur, thumb(&img)));
        }
    }

    fn apply_change(&mut self, ui: &BrowserApp, c: Change) {
        for tab in c.free {
            self.out.push(Command::Close { tab });
        }
        self.thumbs.retain(|(t, _)| self.tabs.get(*t).is_some());
        let Some((tab, reload)) = c.show else {
            if self.tabs.current.is_none()
                && let Some(c) = self.tabs.open(START)
            {
                // the last tab closed: a new one with the start page
                self.apply_change(ui, c);
            }
            return;
        };
        let t = self.tabs.get(tab).cloned().unwrap_or_default();
        self.live = LiveTab::of(&t.url, &t.title);
        self.showing_web = !t.url.is_empty() && t.url != START;
        self.chrome.show(0.0);
        self.selection.clear();
        self.finding = false;
        self.end_edit(ui);
        ui.global::<BrowserState>()
            .set_frame(slint::Image::default());
        match reload {
            Some(url) if self.showing_web => {
                if self.thumbs.iter().any(|(id, _)| *id == tab) {
                    self.note = Some(EVICTED);
                }
                self.out.push(Command::Open { tab, url });
            }
            Some(_) => {} // the start page has no engine page
            None => self.out.push(Command::Activate { tab }),
        }
    }

    /// The link (or the page) to share: on the clipboard, and Messages opened to write (it takes no text yet).
    fn share(&mut self, app: &App, url: &str) {
        if app.set_clipboard(url) {
            let _ = app.open("messages", 3, ""); // phone-core page::messages::NEW
            self.note = Some("Link copied: paste it in the message");
        }
    }

    fn copy_link(&mut self, app: &App, url: &str) {
        self.note = Some(if app.set_clipboard(url) {
            "Link copied"
        } else {
            "The link is too long to copy"
        });
    }

    /// UI2's actions (WB5c): tabs, Options, the link menu, the selection, find. True when `action` was one.
    fn act2(&mut self, app: &App, ui: &BrowserApp, action: &str, i: i32) -> bool {
        let s = ui.global::<BrowserState>();
        let nth = |m: &Self| m.tabs.list.get(i as usize).map(|t| t.id);
        match action {
            "tabs" => {
                self.show_tabs(ui);
                s.set_tabs_open(true);
            }
            "tab" => {
                if let Some(id) = nth(self) {
                    self.switch(ui, |t| Some(t.show(id)));
                }
            }
            "tab-close" => {
                if let Some(id) = nth(self) {
                    self.switch(ui, |t| Some(t.close(id)));
                    self.show_tabs(ui);
                }
            }
            "new-tab" => self.switch(ui, |t| t.open(START)),
            "tabs-options" | "options" => ui.invoke_show_sheet(6),
            // read the clipboard for Paste and go, then the address bar opens (act)
            "address" | "search" => {
                self.clip = (app.clipboard_kind() == ipc::CLIP_TEXT)
                    .then(|| app.clipboard())
                    .flatten()
                    .and_then(|t| {
                        t.lines()
                            .map(str::trim)
                            .find(|l| !l.is_empty())
                            .map(String::from)
                    });
                return false;
            }
            // br2-offline: Settings › Wi-Fi, a screen of the shell
            "check-wifi" => {
                if let Err(e) = app.open("settings", 0, "wifi") {
                    dprintln!("neoweb: open Settings › Wi-Fi {}", e);
                }
            }
            // br2-siteinfo: the sheet at once, its rows when the engine answers
            "site-info" if self.showing_web => {
                s.set_site_title(self.live.title.as_str().into());
                let initial = Header::of(&self.live.url)
                    .domain
                    .trim_start_matches("www.")
                    .chars()
                    .next();
                s.set_site_initial(
                    initial
                        .map(|c| c.to_uppercase().collect::<String>())
                        .unwrap_or_default()
                        .as_str()
                        .into(),
                );
                s.set_site_cookies("".into());
                ui.invoke_show_sheet(7);
                // an error page has no connection to ask about: the sheet says why instead
                if self.live.error.is_some() {
                    let why = alloc::format!("{} ({})", s.get_error_title(), s.get_error_code());
                    s.set_site_error(why.as_str().into());
                    s.set_site_checked(true);
                } else {
                    s.set_site_error("".into());
                    s.set_site_checked(false);
                    self.out.push(Command::SiteInfo);
                }
            }
            "site-clear" => {
                ui.invoke_show_sheet(0);
                self.out.push(Command::ClearSite);
                self.note = Some("Site data cleared");
            }
            "captive-dismiss" => self.captive = None,
            "tabs-back" => {}
            "option" => match i {
                0 => self.switch(ui, |t| t.open(START)),
                1 if self.showing_web => {
                    self.finding = true;
                    s.set_find_text("".into());
                    s.set_find_count("".into());
                }
                2 if self.showing_web => self.share(app, &self.live.url.clone()),
                3 if self.showing_web => self.copy_link(app, &self.live.url.clone()),
                9 if self.showing_web => {
                    let (title, url) = (self.live.title.clone(), self.live.url.clone());
                    self.note = Some(self.lib.toggle_shortcut(&title, &url));
                }
                // WB10k: the engine's reader script toggles the page's reading view
                10 if self.showing_web => self.out.push(Command::Reader),
                // the same setting as Settings' switch: saved, the Settings row follows
                4 => {
                    let on = !self.lib.settings.desktop_site;
                    return self.act2(app, ui, "set-desktop", i32::from(on));
                }
                5..=8 => {
                    ui.invoke_show_library(i - 4);
                    self.lib.show(ui);
                }
                _ => {}
            },
            "bookmark" if self.showing_web => {
                let on = self
                    .lib
                    .toggle_bookmark(&self.live.title.clone(), &self.live.url.clone());
                self.note = Some(if on {
                    "Added to bookmarks"
                } else {
                    "Bookmark removed"
                });
            }
            a if a.starts_with("bm-")
                || a.starts_with("hist-")
                || a.starts_with("dl-")
                || a.starts_with("set-")
                || a.starts_with("library-") =>
            {
                let mut out = Vec::new();
                let then = self.lib.act(app, ui, a, i, &mut out);
                self.out.extend(out);
                // the engine applies these from the next load: the shown page loads again
                if matches!(a, "set-desktop" | "set-js") {
                    if self.showing_web {
                        self.out.push(Command::Reload);
                    }
                    // the Options tile changes it too: the Settings row follows
                    self.lib.show(ui);
                }
                match then {
                    library::Then::Nothing => {}
                    library::Then::Go(url) => {
                        ui.invoke_show_library(0);
                        if let Some(c) = self.go(ui, url) {
                            self.out.push(c);
                        }
                    }
                    library::Then::AskClear => {
                        let q = Query {
                            text: "Clear browsing data?\nHistory, cookies and cached files on this phone are deleted."
                                .into(),
                            buttons: alloc::vec!["Clear".into(), "Cancel".into()],
                            destructive: true,
                        };
                        self.clear_query = app.query(&q).is_ok();
                    }
                    library::Then::Prompt(what, question, value) => {
                        s.set_sheet_site("Browser".into());
                        s.set_sheet_text(question.into());
                        s.set_sheet_value(value.as_str().into());
                        self.control = Control::Rename(what);
                        ui.invoke_show_sheet(1);
                    }
                    library::Then::Move(b) => {
                        let items: Vec<SelectItem> = self
                            .lib
                            .folder_names()
                            .into_iter()
                            .enumerate()
                            .map(|(n, label)| SelectItem {
                                id: n as u32,
                                label,
                                disabled: false,
                                selected: false,
                            })
                            .collect();
                        s.set_select_rows(select_rows(&items));
                        s.set_select_multiple(false);
                        self.control = Control::Move(b);
                        ui.invoke_show_sheet(2);
                    }
                }
                self.lib.show(ui);
            }
            "link" => {
                let url: String = s.get_link_url().into();
                match i {
                    0 => self.switch(ui, |t| t.open(&url)),
                    1 => self.copy_link(app, &url),
                    2 => {
                        self.out.push(Command::Download { url });
                        self.note = Some("Downloading…");
                    }
                    3 => self.share(app, &url),
                    _ => {}
                }
            }
            "link-cancel" => {}
            "selection" => {
                self.search_copy = i == 2;
                let op = if i == 1 {
                    SelectOp::SelectAll
                } else {
                    SelectOp::Copy
                };
                self.out.push(Command::Select { op, x: 0, y: 0 });
                if i != 1 {
                    self.out.push(Command::Select {
                        op: SelectOp::Clear,
                        x: 0,
                        y: 0,
                    });
                }
            }
            "find-edited" | "find-next" | "find-prev" => {
                let dir = match action {
                    "find-next" => 1,
                    "find-prev" => -1,
                    _ => 0,
                };
                self.out.push(Command::Find {
                    text: s.get_find_text().into(),
                    dir,
                });
            }
            "find-close" => self.end_find(ui),
            _ => return false,
        }
        true
    }

    fn end_find(&mut self, ui: &BrowserApp) {
        if self.finding {
            self.finding = false;
            ui.global::<KeyboardFocus>().invoke_close();
            self.out.push(Command::Find {
                text: String::new(),
                dir: 0,
            });
        }
    }

    /// Opened pages: a card per tab, the current one with its live frame.
    fn show_tabs(&self, ui: &BrowserApp) {
        let cards: Vec<TabCard> = self
            .tabs
            .list
            .iter()
            .map(|t| {
                let current = self.tabs.current == Some(t.id);
                let domain = Header::of(&t.url).domain;
                let title = if !t.title.is_empty() {
                    t.title.as_str()
                } else if t.url == START || t.url.is_empty() {
                    "New tab"
                } else {
                    domain.as_str()
                };
                // the current tab's own frame only: a thumbnail kept from before is of a page it has left
                let thumb = if current {
                    self.frame.as_ref().map(thumb).unwrap_or_default()
                } else {
                    self.thumbs
                        .iter()
                        .find(|(id, _)| *id == t.id)
                        .map(|(_, i)| i.clone())
                        .unwrap_or_default()
                };
                TabCard {
                    title: title.into(),
                    letter: site_letter(&t.url).unwrap_or("+".into()).as_str().into(),
                    color: slint::Color::from_argb_encoded(badge(&site(&t.url))),
                    thumb,
                    current,
                }
            })
            .collect();
        ui.global::<BrowserState>().set_tabs(model(cards));
    }

    /// The selection's ends from the engine: the handles and the bar (above the start, or under the end).
    fn selection(&mut self, app: &App, ui: &BrowserApp, ends: Vec<i32>) {
        let s = ui.global::<BrowserState>();
        self.selection = ends;
        let [ax, ay, bx, by, line] = self.selection[..] else {
            s.set_selection_shown(false);
            return;
        };
        let top = ui.get_page_top_px();
        let dp = app.dp;
        s.set_handle_a(Spot {
            x: ax as f32,
            y: (ay + top) as f32,
        });
        s.set_handle_b(Spot {
            x: bx as f32,
            y: (by + top) as f32,
        });
        let bar_h = 40.0 * dp;
        let above = (ay + top) as f32 - bar_h - 12.0 * dp;
        s.set_selection_y(if above > top as f32 {
            above
        } else {
            (by + top + line) as f32 + 40.0 * dp
        });
        s.set_selection_x(ax as f32 - 60.0 * dp);
        s.set_selection_shown(true);
    }

    fn end_edit(&mut self, ui: &BrowserApp) {
        self.editing = false;
        ui.global::<KeyboardFocus>().invoke_close();
    }

    fn act(&mut self, ui: &BrowserApp, action: &str, i: i32) -> Option<Command> {
        let s = ui.global::<BrowserState>();
        match action {
            "shortcut" => {
                if let Some(t) = self.lib.shortcuts.0.get(i as usize) {
                    return self.go(ui, t.url.clone());
                }
            }
            "shortcut-remove" => self.lib.remove_shortcut(i as usize),
            "edit-shortcuts" => s.set_shortcuts_editing(!s.get_shortcuts_editing()),
            "back" if s.get_shortcuts_editing() => s.set_shortcuts_editing(false),
            "recent" => {
                let urls = self.visited.iter().map(|(_, u)| u.as_str());
                if let Some(r) = start::recent_urls(urls).get(i as usize) {
                    return self.go(ui, String::from(*r));
                }
            }
            "address" | "search" => {
                let url = self.url();
                s.set_edit_text(if url == START { "".into() } else { url.into() });
                self.editing = true;
                self.suggest(&s.get_edit_text());
            }
            "edited" => {
                // typing: the suggestions are for the typed text now
                self.clip = None;
                self.suggest(&s.get_edit_text());
            }
            "go" => {
                let text = s.get_edit_text();
                if !text.trim().is_empty() {
                    let url = self.typed(&text);
                    return self.go(ui, url);
                }
            }
            // Paste and go comes first when the clipboard has text
            "suggestion" if i == 0 && self.clip.is_some() => {
                let url = self.typed(&self.clip.clone().unwrap_or_default());
                return self.go(ui, url);
            }
            "suggestion" => {
                let i = i - i32::from(self.clip.is_some());
                let url = match self.suggestions.get(i as usize) {
                    Some(Suggestion::History(_, u) | Suggestion::Bookmark(_, u)) => u.clone(),
                    Some(Suggestion::Search(t)) => self.lib.search(t),
                    None => return None,
                };
                return self.go(ui, url);
            }
            "cancel-edit" => self.end_edit(ui),
            "back" if self.finding => self.end_find(ui),
            "back" if !self.selection.is_empty() => {
                return Some(Command::Select {
                    op: SelectOp::Clear,
                    x: 0,
                    y: 0,
                });
            }
            "back" => match controls::back_step(self.editing, self.showing_web, self.live.back) {
                BackStep::EndEdit => self.end_edit(ui),
                BackStep::History => return Some(Command::Back),
                BackStep::StartPage | BackStep::Shell => {
                    // a page's new window goes back to the page that opened it
                    let opener = self.tabs.current().and_then(|t| t.opener);
                    match (opener, self.tabs.current) {
                        (Some(o), Some(cur)) if self.tabs.get(o).is_some() => {
                            self.switch(ui, |t| {
                                let mut c = t.close(cur);
                                let s = t.show(o);
                                c.show = s.show;
                                c.free.extend(s.free);
                                Some(c)
                            });
                        }
                        _ => self.showing_web = false,
                    }
                }
            },
            "forward" if !self.showing_web => self.showing_web = !self.live.url.is_empty(),
            "forward" if self.live.forward => return Some(Command::Forward),
            // a long-press of ← or → (WB9c): the engine answers with the tab's history list
            "history-list" if self.showing_web => return Some(Command::HistoryList),
            "reload" | "retry" if self.live.crashed => return self.go(ui, self.live.url.clone()),
            "retry" => {
                // Servo doesn't always report Started for a reload: the error page ends here (review)
                self.live.error = None;
                return Some(Command::Reload);
            }
            // br2-cert-error: back where the user was, else the start page
            "safety" if self.live.back => return Some(Command::Back),
            "safety" => {
                self.live.error = None;
                self.showing_web = false;
            }
            // B10: only with Settings' switch on; the engine's page does the override
            "cert-allow" if self.lib.settings.allow_unsafe_certs => {
                let host = Header::of(&self.live.url).domain;
                if !self.unsafe_hosts.contains(&host) {
                    self.unsafe_hosts.push(host);
                }
                self.live.error = None;
                return Some(Command::AllowCert);
            }
            "reload" if self.showing_web => {
                self.live.error = None;
                return Some(Command::Reload);
            }
            "stop" => {
                self.live.loading.stop();
                return Some(Command::Stop);
            }
            "prompt" => match core::mem::take(&mut self.control) {
                Control::Prompt(id) => {
                    return Some(Command::Answer {
                        id,
                        ok: i == 1,
                        text: s.get_sheet_value().into(),
                    });
                }
                Control::Rename(r) if i == 1 => {
                    self.lib.renamed(r, &s.get_sheet_value());
                    self.lib.show(ui);
                }
                _ => {}
            },
            "select" if matches!(self.control, Control::Go(_)) => {
                if let Control::Go(steps) = core::mem::take(&mut self.control)
                    && let Some(&n) = steps.get(i as usize)
                    && n != 0
                {
                    return Some(Command::Go(n));
                }
            }
            "select" if matches!(self.control, Control::Move(_)) => {
                if let Control::Move(b) = core::mem::take(&mut self.control) {
                    self.lib.moved(b, i.max(0) as usize);
                    self.lib.show(ui);
                }
            }
            "select" => {
                if let Control::Select {
                    id,
                    multiple,
                    items,
                } = &mut self.control
                    && let Some(it) = items.get_mut(i as usize)
                {
                    if !*multiple {
                        let picked = alloc::vec![it.id];
                        let id = *id;
                        self.control = Control::None;
                        return Some(Command::Choose {
                            id,
                            cancel: false,
                            picked,
                        });
                    }
                    it.selected = !it.selected;
                    s.set_select_rows(select_rows(items));
                }
            }
            "select-done" | "select-cancel" => {
                if let Control::Select { id, items, .. } = core::mem::take(&mut self.control) {
                    return Some(Command::Choose {
                        id,
                        cancel: action == "select-cancel",
                        picked: items
                            .iter()
                            .filter(|it| it.selected && it.id != SelectItem::GROUP)
                            .map(|it| it.id)
                            .collect(),
                    });
                }
            }
            // 0 Never, 1 Not now, 2 Save (B11: only with the store enabled); the engine drops the password unless saved
            "login" => {
                let site = core::mem::take(&mut self.offer_site);
                if i == 0 && !self.never_save.contains(&site) {
                    self.never_save.push(site);
                }
                if let Some(id) = self.offer_id.take() {
                    return Some(Command::Answer {
                        id,
                        ok: i == 2 && neoweb_core::passwords::PASSWORDS_ENABLED,
                        text: String::new(),
                    });
                }
            }
            "upload-cancel" => {
                if let Control::Upload { id, .. } = core::mem::take(&mut self.control) {
                    return Some(Command::Files {
                        id,
                        paths: Vec::new(),
                    });
                }
            }
            // br2-video's controls (WB7c): neoweb-proto's MediaOp numbers; volume mutes or gives the sound back
            "video" => {
                let volume = self.live.media.as_ref().map_or(100, |m| m.volume);
                let (op, value) = match i {
                    0 => (MediaOp::Play, 0),
                    1 => (MediaOp::Pause, 0),
                    3 if volume > 0 => {
                        self.unmute = volume;
                        (MediaOp::Volume, 0)
                    }
                    3 if self.unmute > 0 => (MediaOp::Volume, u32::from(self.unmute)),
                    3 => (MediaOp::Volume, 100),
                    _ => (MediaOp::ExitFullscreen, 0),
                };
                return Some(Command::MediaOp { op, value });
            }
            "video-seek" => {
                let dur = self.live.media.as_ref().map_or(0, |m| m.dur_ms);
                return Some(Command::MediaOp {
                    op: MediaOp::Seek,
                    value: media::seek_ms(i, dur),
                });
            }
            // "upload" opens Files (App needed: run's loop); "login" waits for WB6's store
            // tabs, Options, bookmarks, site info, edit shortcuts: UI2–UI5
            _ => {}
        }
        None
    }

    /// The page's controls (WB5a): a field's keyboard, a dialog, a select, a file pick, the clipboard. Returns an
    /// answer to send at once.
    fn control(&mut self, app: &App, ui: &BrowserApp, event: Event) -> Option<Command> {
        let s = ui.global::<BrowserState>();
        // a dialog names its site; a page on the phone itself has none
        let site = match Header::of(&self.live.url).domain {
            d if d.is_empty() || d.contains('/') => String::from("This page"),
            d => d,
        };
        match event {
            Event::Keyboard { mode } => self.page_keys = mode,
            Event::Dialog {
                id,
                kind: DialogKind::Prompt,
                text,
                value,
            } => {
                s.set_sheet_site(site.as_str().into());
                s.set_sheet_text(text.as_str().into());
                s.set_sheet_value(value.as_str().into());
                self.control = Control::Prompt(id);
                ui.invoke_show_sheet(1);
            }
            // one shell QUERY at a time: "Clear browsing data?" is open, so the page's dialog is cancelled (review #2)
            Event::Dialog { id, .. } if self.clear_query => {
                return Some(Command::Answer {
                    id,
                    ok: false,
                    text: String::new(),
                });
            }
            Event::Dialog { id, kind, text, .. } => {
                let (text, buttons) = controls::query(&site, kind, &text);
                let q = Query {
                    text,
                    buttons,
                    destructive: false,
                };
                if app.query(&q).is_err() {
                    return Some(Command::Answer {
                        id,
                        ok: false,
                        text: String::new(),
                    });
                }
                // shortcut: one QUERY at a time; a dialog arriving while one is open answers the older as Cancel
                let older = self.query.replace(id);
                return older.map(|id| Command::Answer {
                    id,
                    ok: false,
                    text: String::new(),
                });
            }
            Event::Select {
                id,
                multiple,
                items,
            } => {
                s.set_select_rows(select_rows(&items));
                s.set_select_multiple(multiple);
                self.control = Control::Select {
                    id,
                    multiple,
                    items,
                };
                ui.invoke_show_sheet(2);
            }
            Event::HistoryList { current, urls } => {
                let rows = controls::history_list(current, &urls, |u| {
                    let visit = self.lib.history.list.iter().rev().find(|v| v.url == u);
                    visit.map(|v| v.title.clone())
                });
                let items: Vec<SelectItem> = rows
                    .iter()
                    .enumerate()
                    .map(|(n, (label, shown, _))| SelectItem {
                        id: n as u32,
                        label: label.clone(),
                        disabled: false,
                        selected: *shown,
                    })
                    .collect();
                s.set_select_rows(select_rows(&items));
                s.set_select_multiple(false);
                self.control = Control::Go(rows.into_iter().map(|(.., n)| n).collect());
                ui.invoke_show_sheet(2);
            }
            Event::FilePick { id, accept, .. } => {
                // shortcut: every recent file, whatever the page accepts; filter by `accept` if it confuses
                let rows: Vec<RecentFile> =
                    self.lib.uploads.iter().map(|p| recent_file(p)).collect();
                s.set_recent_files(model(rows));
                self.control = Control::Upload { id, accept };
                ui.invoke_show_sheet(3);
            }
            Event::Pressed {
                kind: PressKind::Link | PressKind::Image,
                title,
                url,
                y,
            } => {
                s.set_link_title(title.as_str().into());
                s.set_link_url(url.as_str().into());
                s.set_link_y((y + ui.get_page_top_px()) as f32);
                ui.invoke_show_sheet(5);
            }
            Event::Pressed { .. } => {}
            Event::Selection { ends } => self.selection(app, ui, ends),
            Event::Found { index, count } => {
                s.set_find_count(alloc::format!("{index}/{count}").as_str().into());
            }
            Event::TabInfo { tab, url, title } => self.tabs.info(tab, &url, &title),
            e @ Event::Download { .. } => {
                self.lib.download(app, e);
                if ui.global::<BrowserState>().get_library() == 3 {
                    self.lib.show(ui);
                }
            }
            // WB10b: free a hidden tab's page; it keeps its card and address and reloads when shown
            Event::HeapPressure { used_mb, max_mb } => match self.tabs.evict() {
                Some(tab) => {
                    dprintln!(
                        "neoweb: heap {}/{} MB: evicting tab {}",
                        used_mb,
                        max_mb,
                        tab
                    );
                    self.out.push(Command::Close { tab });
                }
                None => dprintln!("neoweb: heap {}/{} MB: no tab to evict", used_mb, max_mb),
            },
            Event::Created { tab, opener } => {
                self.keep_thumb();
                let c = self.tabs.created(tab, opener);
                for tab in c.free {
                    self.out.push(Command::Close { tab });
                }
                self.live = LiveTab::default();
                self.showing_web = true;
                self.selection.clear();
            }
            Event::ClipboardSet(text) if core::mem::take(&mut self.search_copy) => {
                let url = input::search(text.trim());
                self.switch(ui, |t| t.open(&url));
            }
            Event::ClipboardSet(text) => {
                // over the shell's 2048 bytes the copy is refused, never cut (browser/ui.md)
                if !app.set_clipboard(&text) {
                    let _ = app.note("Too long to copy", "");
                }
            }
            Event::Login { id, user } => {
                // B11: Save only once the store is enabled (passwords::PASSWORDS_ENABLED); Never is remembered for
                // this run. Not over another sheet, whose request would lose its answer (review #5); Never takes the
                // site shown (#12). An offer not shown is never answered: the engine keeps only the latest one.
                if !self.never_save.contains(&site) && !ui.get_sheet_open() {
                    self.offer_site = site.clone();
                    self.offer_id = Some(id);
                    s.set_sheet_site(site.as_str().into());
                    s.set_sheet_text(user.as_str().into());
                    ui.invoke_show_sheet(4);
                }
            }
            // an answer for a page no longer shown is stale (review)
            Event::SiteInfo { host, .. } if host != Header::of(&self.live.url).domain => {}
            Event::SiteInfo {
                tls,
                issued_by,
                valid_until,
                cookies,
                error,
                ..
            } => {
                s.set_site_checked(true);
                s.set_site_tls(tls.as_str().into());
                s.set_site_by(issued_by.as_str().into());
                s.set_site_until(safety::pretty_date(&valid_until).as_str().into());
                s.set_site_error(error.as_str().into());
                let n = match cookies {
                    0 => String::from("No cookies"),
                    1 => String::from("1 cookie"),
                    n => alloc::format!("{n} cookies"),
                };
                s.set_site_cookies(n.as_str().into());
            }
            Event::ClipboardGet { id } => {
                return Some(Command::Clipboard {
                    id,
                    text: app.clipboard().unwrap_or_default(),
                });
            }
            _ => {}
        }
        None
    }

    /// Open Files to pick the file a page asked for (br2-upload's choice `i`: 0 Photos, 1 Files, 2 Memory card), or
    /// send recent file `i - 10`.
    fn pick(&mut self, app: &App, i: i32) -> Option<Command> {
        let Control::Upload { id, accept } = core::mem::take(&mut self.control) else {
            return None;
        };
        if i >= 10 {
            let path = self
                .lib
                .uploads
                .get(i as usize - 10)
                .cloned()
                .unwrap_or_default();
            self.picks += 1;
            let paths = match copy_path_for_engine(&path, self.picks) {
                Ok(p) => {
                    self.lib.uploaded(&path);
                    alloc::vec![p]
                }
                Err(e) => {
                    dprintln!("neoweb: upload copy {}", e);
                    let _ = app.note("Can't read that file", "");
                    Vec::new()
                }
            };
            return Some(Command::Files { id, paths });
        }
        let mut filter = controls::picker_filter(&accept, i == 0);
        // WB10k: Files starts in the downloads folder, Memory card at the card's root (Photos where Files likes)
        let start = if i == 0 {
            String::new()
        } else {
            self.lib.upload_start(i == 2)
        };
        // the shell's OPEN takes 256 bytes of argument: a longer filter would cancel the picker (review #11)
        if filter.len() + 1 + start.len() > ipc::ARG_MAX {
            filter.clear();
        }
        if !start.is_empty() {
            filter = alloc::format!("{filter}\n{start}");
        }
        let files = neoui_proto::open::files::KEY;
        match app.open(files, neoui_proto::open::files::PICK, &filter) {
            Ok(()) => {
                self.picking = Some(id);
                None
            }
            Err(e) => {
                dprintln!("neoweb: Files picker {}", e);
                Some(Command::Files {
                    id,
                    paths: Vec::new(),
                })
            }
        }
    }

    /// Back from Files: copy the picked file where the engine can read it and answer the file pick.
    fn picked(&mut self, app: &App) -> Option<Command> {
        let id = self.picking.take()?;
        self.picks += 1;
        let pick = self.picks;
        let copied = app.result_file().map(|f| {
            let file = f.file();
            copy_for_engine(&file, pick).map(|path| (path, file.full_name()))
        });
        let paths = match copied {
            Some(Ok((path, name))) => {
                if let Ok(name) = name {
                    self.lib.uploaded(&name);
                }
                alloc::vec![path]
            }
            Some(Err(e)) => {
                dprintln!("neoweb: upload copy {}", e);
                let _ = app.note("Can't read that file", "");
                Vec::new()
            }
            None => Vec::new(),
        };
        Some(Command::Files { id, paths })
    }

    /// The address typed (or pasted): an address, else a search with the engine Settings chose.
    fn typed(&self, text: &str) -> String {
        let url = input::parse(text);
        if url == input::search(text) {
            self.lib.search(text)
        } else {
            url
        }
    }

    fn suggest(&mut self, text: &str) {
        self.suggestions =
            input::suggest(text, &self.lib.history.pairs(), &self.lib.bookmarks.list);
    }

    fn crash(&mut self, ui: &BrowserApp, reason: String) {
        // the engine's connection ends here too ("engine IPC <error>"): say why (debug lines stay under 256 bytes)
        dprintln!(
            "neoweb: crash: {}",
            &reason[..reason.floor_char_boundary(160)]
        );
        self.page_rows = None; // the engine's hold on the surface ended with it
        self.live.apply(Event::Crashed(reason));
        self.fingers.take();
        ui.global::<BrowserState>()
            .set_frame(slint::Image::default());
        self.show(ui);
    }

    fn apply(&mut self, event: Event) {
        let visit = matches!(event, Event::Url(_) | Event::Title(_));
        if matches!(event, Event::Load(neoweb_proto::Load::Started)) {
            self.chrome.show(0.0);
        }
        self.live.apply(event);
        if visit && let Some(tab) = self.tabs.current {
            self.tabs.info(tab, &self.live.url, &self.live.title);
        }
        if visit {
            self.lib.visited(&self.live.title, &self.live.url);
        }
        if visit && !self.live.url.is_empty() {
            match self.visited.last_mut() {
                Some((title, url)) if *url == self.live.url => title.clone_from(&self.live.title),
                _ => self
                    .visited
                    .push((self.live.title.clone(), self.live.url.clone())),
            }
        }
    }

    /// The long-press timer ran out: the page's touch is cancelled and the engine says what was pressed.
    fn long_press(&mut self) {
        let Some(p) = self.press.take() else { return };
        self.taken = Some(p.id);
        self.out.push(Command::Touch {
            kind: TouchKind::Cancel,
            id: p.id.into(),
            x: p.x,
            y: p.y,
        });
        self.out.push(Command::Press { x: p.x, y: p.y });
    }

    /// Capture a finger at press time so a drag across the toolbar still ends in the page.
    fn touch(&mut self, ui: &BrowserApp, input: InputEvent) -> Option<Command> {
        let InputEvent::Touch { id, x, y, phase } = input else {
            return None;
        };
        let surface_y = y;
        // full screen (WB7c): the video's controls take every touch; another element gets them turned back from
        // landscape (neoapp's dispatch_touch) and at the engine's half size (resize)
        let (x, y) = if self.showing_web && self.live.fullscreen {
            if self.live.media.is_some() {
                return None;
            }
            (y / 2, (ui.get_page_height_px() - 1 - x) / 2)
        } else {
            (x, y - ui.get_page_top_px())
        };
        // an open sheet, Opened pages or a library view takes the touches (Codex review #1), and so does the
        // selection bar's band (its y is in surface px; `y` here is the page's)
        let st = ui.global::<BrowserState>();
        let bar_y = st.get_selection_y() as i32;
        let bar = (40.0 * ui.global::<Theme>().get_dp()) as i32;
        let on_bar =
            st.get_selection_shown() && (bar_y..bar_y + bar).contains(&(y + ui.get_page_top_px()));
        let covered = ui.get_sheet_open() || st.get_tabs_open() || st.get_library() != 0 || on_bar;
        let in_page = self.showing_web
            && !self.live.crashed
            // the certificate and No connection pages are NEOWEB's own (UI5): their buttons take the touches
            && self.live.error.is_none()
            && !self.editing
            && !covered
            && (0..ui.get_page_width_px()).contains(&x)
            && (0..ui.get_page_height_px()).contains(&y);
        // a finger taken from the page: dragging a selection end, or after a long-press
        if self.taken == Some(id) {
            match (phase, self.drag) {
                (TouchPhase::Move, Some(op)) => self.out.push(Command::Select { op, x, y }),
                (TouchPhase::Up, _) => (self.taken, self.drag) = (None, None),
                _ => {}
            }
            return None;
        }
        if in_page && phase == TouchPhase::Down {
            // a selection end's knob (26 dp under the line's top) takes the finger
            let grab = (28.0 * ui.global::<Theme>().get_dp()) as i32;
            let near = |px: i32, py: i32| (x - px).abs() < grab && (y - (py + grab)).abs() < grab;
            if let [ax, ay, bx, by, _] = self.selection[..] {
                let op = if near(ax, ay) {
                    Some(SelectOp::DragStart)
                } else if near(bx, by) {
                    Some(SelectOp::DragEnd)
                } else {
                    None
                };
                if op.is_some() {
                    (self.taken, self.drag) = (Some(id), op);
                    return None;
                }
                // a tap elsewhere ends the selection (and goes to the page)
                self.out.push(Command::Select {
                    op: SelectOp::Clear,
                    x: 0,
                    y: 0,
                });
            }
            self.press = Some(Press {
                id,
                x,
                y,
                at: e32::time::millis(),
            });
        }
        if let Some(p) = self.press
            && p.id == id
        {
            let slop = (10.0 * ui.global::<Theme>().get_dp()) as i32;
            if phase == TouchPhase::Up || (p.x - x).abs() > slop || (p.y - y).abs() > slop {
                self.press = None;
            }
        }
        let to_page = self.fingers.route(id, phase, in_page);
        if to_page && !self.live.fullscreen {
            self.dragged(ui, id, phase, surface_y);
        }
        // what a drag gave the engine (Touch isn't on the command log), at its lift
        match phase {
            TouchPhase::Down => self.drag_log = (0, surface_y),
            TouchPhase::Move if to_page => self.drag_log.0 += 1,
            TouchPhase::Up => dprintln!(
                "neoweb: touch up {} px from its press, {} moves to the page (up: {}), chrome {}, direct {}",
                surface_y - self.drag_log.1,
                self.drag_log.0,
                to_page,
                self.chrome.shown(),
                self.page_rows.is_some()
            ),
            _ => {}
        }
        to_page.then(|| Command::Touch {
            kind: match phase {
                TouchPhase::Down => TouchKind::Down,
                TouchPhase::Move => TouchKind::Move,
                TouchPhase::Up => TouchKind::Up,
            },
            id: id.into(),
            x,
            y,
        })
    }

    /// One finger dragging the page moves the chrome (a second finger, a pinch, stops it until the next press). Surface
    /// y, not the page's: the page moves when the chrome hides.
    fn dragged(&mut self, ui: &BrowserApp, id: u8, phase: TouchPhase, y: i32) {
        match (phase, self.page_drag) {
            (TouchPhase::Down, None) => self.page_drag = Some((id, y)),
            (TouchPhase::Down, Some(_)) => self.page_drag = None,
            (TouchPhase::Move, Some((d, last))) if d == id => {
                self.page_drag = Some((id, y));
                self.chrome
                    .dragged((last - y) as f32 / ui.global::<Theme>().get_dp());
            }
            (TouchPhase::Up, Some((d, _))) if d == id => self.page_drag = None,
            _ => {}
        }
    }

    /// B02: the chrome shows while anything but reading goes on, and scrolling starts a run afresh after it.
    fn settle_chrome(&mut self, ui: &BrowserApp) {
        let busy = !self.showing_web
            || self.editing
            || self.finding
            || self.page_keys > 0
            || !self.selection.is_empty()
            || self.live.loading.active()
            || self.live.crashed
            || self.live.error.is_some()
            || self.captive.is_some()
            || ui.get_sheet_open();
        if busy {
            self.chrome.show(self.chrome.offset());
        }
    }

    /// WB9b: the page may go straight into the surface: it shows, and nothing of NEOWEB's lies over it (`None`), or
    /// why not. GL3: `gl`, the GPU page path may still come: it needs no first frame (the engine paints that into the
    /// buffers).
    fn page_block(&self, ui: &BrowserApp, gl: bool) -> Option<&'static str> {
        let st = ui.global::<BrowserState>();
        let blocks = [
            (self.page_refused, "the engine refused the surface rows"),
            (!self.showing_web, "no web page shown"),
            (st.get_page() != 4, "another screen"),
            (self.frame.is_none() && !gl, "no first frame yet"),
            (self.live.fullscreen, "full-screen video"),
            (self.surface, "the video path has the surface"),
            (self.editing, "editing"),
            (self.finding, "find in page"),
            (!self.selection.is_empty(), "a selection"),
            (ui.get_sheet_open(), "a sheet"),
            (st.get_tabs_open(), "open tabs"),
            (st.get_library() != 0, "the library"),
            (ui.global::<Kit>().get_layers() != 0, "a layer"),
        ];
        blocks.into_iter().find(|b| b.0).map(|b| b.1)
    }

    /// Put the model into the UI.
    fn show(&self, ui: &BrowserApp) {
        let header = Header::of(self.url());
        let s = ui.global::<BrowserState>();
        let error = self.live.error.as_ref().filter(|_| self.showing_web);
        s.set_page(
            match (self.showing_web, self.live.crashed, error.map(|e| e.kind)) {
                (false, ..) => 0,
                (_, true, _) => 5,
                (_, _, Some(PageErrorKind::Cert)) => 6,
                (_, _, Some(PageErrorKind::Net)) => 7,
                _ => 4,
            },
        );
        // the error pages' headers: "Not secure" for a certificate, the plain info glyph for one that didn't load
        s.set_security(match error.map(|e| e.kind) {
            Some(PageErrorKind::Cert) => Security::NotSecure,
            Some(PageErrorKind::Net) => Security::Local,
            None if self.unsafe_hosts.contains(&header.domain) => Security::NotSecure,
            None => header.security,
        } as i32);
        if let Some(e) = error {
            let host = if e.host.is_empty() {
                header.domain.clone()
            } else {
                e.host.clone()
            };
            s.set_error_host(host.as_str().into());
            if e.kind == PageErrorKind::Cert {
                let (sentence, code) = safety::cert_cause(&e.reason, &e.cert);
                s.set_error_text(sentence.as_str().into());
                s.set_error_code(code.into());
                s.set_cert_to(e.cert.issued_to.as_str().into());
                s.set_cert_by(e.cert.issued_by.as_str().into());
                let valid = match (e.cert.valid_from.as_str(), e.cert.valid_until.as_str()) {
                    ("", "") => String::new(),
                    (a, b) => {
                        alloc::format!("{} – {}", safety::pretty_date(a), safety::pretty_date(b))
                    }
                };
                s.set_cert_valid(valid.as_str().into());
            } else {
                let c = safety::net_cause(&e.reason);
                s.set_error_title(c.title.into());
                s.set_error_text(c.cause.into());
                s.set_error_code(alloc::format!("{} · {}", c.short, c.code).as_str().into());
            }
        }
        let captive = self
            .captive
            .as_ref()
            .filter(|(t, _)| self.showing_web && Some(*t) == self.tabs.current);
        s.set_captive_ssid(captive.map(|(_, n)| n.as_str()).unwrap_or("").into());
        s.set_domain(header.domain.as_str().into());
        // The local Start page precedes the engine's first history entry.
        s.set_can_back(self.showing_web);
        s.set_can_forward(if self.showing_web {
            self.live.forward
        } else {
            !self.live.url.is_empty()
        });
        s.set_count(count_label(self.tabs.list.len()).as_str().into());
        s.set_finding(self.finding);
        s.set_bookmarked(self.showing_web && self.lib.bookmarks.is_bookmarked(&self.live.url));
        s.set_is_shortcut(self.showing_web && self.lib.shortcuts.has(&self.live.url));
        let tiles: Vec<ShortcutTile> = self
            .lib
            .shortcuts
            .0
            .iter()
            .map(|t| ShortcutTile {
                letters: t.letters.as_str().into(),
                label: t.label.as_str().into(),
                color: slint::Color::from_argb_encoded(0xff00_0000 | t.color),
            })
            .collect();
        s.set_shortcuts(keep(&self.shortcut_rows, tiles));
        if self.showing_web || self.editing {
            s.set_shortcuts_editing(false);
        }
        s.set_desktop_site(self.lib.settings.desktop_site);
        if self.selection.is_empty() {
            s.set_selection_shown(false);
        }
        s.set_loading(self.showing_web && self.live.loading.active());
        s.set_progress(self.live.loading.progress());
        s.set_editing(self.editing);
        s.set_chrome_shown(self.chrome.shown());
        let urls = self.visited.iter().map(|(_, u)| u.as_str());
        let recents: Vec<SharedString> = start::recent(urls)
            .into_iter()
            .map(SharedString::from)
            .collect();
        s.set_recents(keep(&self.recent_rows, recents));
        let paste = self.clip.iter().map(|t| Suggest {
            kind: 3,
            title: "".into(),
            url: t.as_str().into(),
        });
        let rows: Vec<Suggest> = paste
            .chain(self.suggestions.iter().map(|r| match r {
                Suggestion::History(t, u) => Suggest {
                    kind: 0,
                    // a page with no title shows its address
                    title: if t.is_empty() { bare(u) } else { t.as_str() }.into(),
                    url: bare(u).into(),
                },
                Suggestion::Bookmark(t, u) => Suggest {
                    kind: 1,
                    title: t.as_str().into(),
                    url: bare(u).into(),
                },
                Suggestion::Search(t) => Suggest {
                    kind: 2,
                    title: t.as_str().into(),
                    url: "".into(),
                },
            }))
            .collect();
        s.set_suggestions(keep(&self.suggest_rows, rows));
        // br2-video (WB7c): full screen, and the controls once the page reports its media
        let full = self.showing_web && self.live.fullscreen;
        s.set_fullscreen(full);
        if !full {
            s.set_video_controls(true); // the next full screen starts with them
        }
        let video = self.live.media.as_ref().filter(|_| full);
        s.set_video_media(video.is_some());
        if let Some(v) = video {
            let domain = if v.domain.is_empty() {
                header.domain.as_str()
            } else {
                v.domain.as_str()
            };
            s.set_video_title(v.title.as_str().into());
            s.set_video_domain(domain.into());
            s.set_video_playing(v.playing);
            s.set_video_muted(v.volume == 0);
            s.set_video_time(media::clock(v.pos_ms).as_str().into());
            s.set_video_live(v.dur_ms == 0);
            let total = if v.dur_ms == 0 {
                String::new()
            } else {
                media::clock(v.dur_ms)
            };
            s.set_video_total(total.as_str().into());
            s.set_video_played(media::fraction(v.pos_ms, v.dur_ms));
            s.set_video_buffered(media::fraction(v.buffered_ms, v.dur_ms));
        }
    }

    /// The page's media plays: the screen stays on (inline too, WB7c).
    fn playing(&self) -> bool {
        self.showing_web && self.live.media.as_ref().is_some_and(|m| m.playing)
    }
}

/// A sixth of a frame, for Opened pages' cards.
fn thumb(img: &slint::Image) -> slint::Image {
    let Some(src) = img.to_rgb8() else {
        return slint::Image::default();
    };
    let (w, h) = (src.width() / 6, src.height() / 6);
    let mut dst = slint::SharedPixelBuffer::<slint::Rgb8Pixel>::new(w, h);
    let from = src.as_slice();
    let sw = src.width() as usize;
    for (i, px) in dst.make_mut_slice().iter_mut().enumerate() {
        let (x, y) = (i % w as usize, i / w as usize);
        *px = from[y * 6 * sw + x * 6];
    }
    slint::Image::from_rgb8(dst)
}

/// A tab badge's colour from its site's name.
fn badge(domain: &str) -> u32 {
    const COLORS: [u32; 6] = [0x5b6472, 0x24292f, 0x2f80ed, 0x22b46a, 0xe2a92a, 0xe5484d];
    let h = domain
        .bytes()
        .fold(0u32, |h, b| h.wrapping_mul(31).wrapping_add(b.into()));
    0xff00_0000 | COLORS[h as usize % COLORS.len()]
}

fn select_rows(items: &[SelectItem]) -> ModelRc<SelectRow> {
    model(
        items
            .iter()
            .map(|it| SelectRow {
                label: it.label.as_str().into(),
                group: it.id == SelectItem::GROUP,
                disabled: it.disabled,
                selected: it.selected,
            })
            .collect(),
    )
}

/// A recent upload (a full Symbian path) as br2-upload lists it: its name, its folder, a photo or not.
fn recent_file(path: &str) -> RecentFile {
    let (dir, name) = path.rsplit_once('\\').unwrap_or(("", path));
    let ext = name
        .rsplit_once('.')
        .map_or("", |(_, e)| e)
        .to_ascii_lowercase();
    RecentFile {
        name: name.into(),
        detail: dir.into(),
        image: matches!(
            ext.as_str(),
            "jpg" | "jpeg" | "png" | "gif" | "webp" | "bmp"
        ),
    }
}

/// Copy a recent upload (its full path) for the engine, as `copy_for_engine`.
fn copy_path_for_engine(path: &str, pick: u32) -> Result<String, i32> {
    use e32::fs::{File, Fs, mode};
    let fs = Fs::connect()?;
    let f = File::open(
        &fs,
        path,
        mode::READ | mode::SHARE_READERS_ONLY | mode::BIG_FILE,
    )?;
    copy_for_engine(&f, pick)
}

/// Copy a file Files handed over into the engine's upload folder; its path there, as the engine names it.
fn copy_for_engine(src: &e32::fs::File, pick: u32) -> Result<String, i32> {
    use e32::fs::{Fs, mode};
    // a folder per pick keeps two files of one name apart (Servo reads the path again when the form is sent)
    let path = controls::upload_path(&src.full_name()?).replacen(
        controls::UPLOAD_DIR,
        &alloc::format!("{}{}/", controls::UPLOAD_DIR, pick),
        1,
    );
    let fs = Fs::connect()?;
    let sym: String = path.replace('/', "\\");
    let dir = &sym[..=sym.rfind('\\').unwrap_or(0)];
    // the folders may exist
    let _ = fs.mkdir(&controls::UPLOAD_DIR.replace('/', "\\"));
    let _ = fs.mkdir(dir);
    let copy = || -> Result<(), i32> {
        let dst = e32::fs::File::replace(
            &fs,
            &sym,
            mode::WRITE | mode::SHARE_EXCLUSIVE | mode::BIG_FILE,
        )?;
        let mut buf = alloc::vec![0u8; 64 * 1024];
        let mut pos = 0u64;
        loop {
            let n = src.read_at64(pos, &mut buf)?;
            if n == 0 {
                break;
            }
            dst.write(&buf[..n])?;
            pos += n as u64;
        }
        dst.flush()
    };
    // shortcut: the copy runs on the UI loop (a big file stalls the screen); a thread if uploads get large
    copy().inspect_err(|_| {
        let _ = fs.delete(&sym); // no partial file left behind (review #8)
    })?;
    Ok(path)
}

/// Frame timing on the debug log every 2 s while frames come (WB5b): the copy into Slint's image, and the redraw
/// with the shell's DAMAGE (the presentation fence).
#[derive(Default)]
struct FrameStats {
    since: Option<u64>,
    frames: u32,
    copy_us: u64,
    draw_us: u64,
}

impl FrameStats {
    fn add(&mut self, copy_us: u32, draw_us: u32) {
        let now = e32::time::millis();
        let since = *self.since.get_or_insert(now);
        self.frames += 1;
        self.copy_us += u64::from(copy_us);
        self.draw_us += u64::from(draw_us);
        if now - since >= 2000 {
            let n = u64::from(self.frames.max(1));
            dprintln!(
                "neoweb: {} frames/{} ms: copy avg {} ms, draw avg {} ms",
                self.frames,
                now - since,
                self.copy_us / n / 1000,
                self.draw_us / n / 1000
            );
            *self = Self::default();
        }
    }
}

/// Microseconds from `from` (a fast counter value) to now.
fn us_since(from: u32) -> u32 {
    e32::time::counter_us(
        from,
        e32::time::fast_counter(),
        e32::time::fast_counter_hz(),
    )
}

fn model<T: Clone + 'static>(v: Vec<T>) -> ModelRc<T> {
    ModelRc::from(Rc::new(VecModel::from(v)))
}

/// `rows` in a model that lives across `show`s, reset only when they change: a new model (or a reset) makes every
/// row again, so a row pressed then is gone before the finger lifts and its tap is lost. For lists set on every event.
/// Changed rows of the same count are updated in place, which keeps their items (a download's progress).
fn keep<T: Clone + PartialEq + 'static>(m: &Rc<VecModel<T>>, rows: Vec<T>) -> ModelRc<T> {
    if m.row_count() == rows.len() {
        for (i, r) in rows.into_iter().enumerate() {
            if m.row_data(i).as_ref() != Some(&r) {
                m.set_row_data(i, r);
            }
        }
    } else {
        m.set_vec(rows);
    }
    ModelRc::from(m.clone())
}

/// An address as the suggestions list shows it: no scheme.
fn bare(url: &str) -> &str {
    url.trim_start_matches("https://")
        .trim_start_matches("http://")
}

/// The tab list kept across Quit (WB9c), in NEOWEB's private folder.
const TABS_FILE: &str = "tabs.txt";

fn run() -> Result<(), i32> {
    let app = App::connect()?;
    owner::register(&app);
    let ui = BrowserApp::new().map_err(|_| -2)?;
    ui.global::<Theme>().set_dp(app.dp);
    // the text size Settings chose (D7): now and on each change
    if let Err(e) = app.watch_font_scale() {
        dprintln!("neoweb: font size not watched {}", e);
    }
    // the UI language Settings chose (O2): the kit's strings follow it
    if let Err(e) = app.watch_language() {
        dprintln!("neoweb: language not watched {}", e);
    }
    neoapp::font_scale!(ui, app);
    ui.global::<BrowserState>()
        .set_login_can_save(neoweb_core::passwords::PASSWORDS_ENABLED);
    let mut m = Model {
        lib: library::Library::load(),
        ..Model::default()
    };
    // the tabs open at the last Quit (WB9c): the current one's page loads when the engine starts
    m.tabs = Tabs::decode(&library::load(TABS_FILE));
    match m.tabs.current().cloned() {
        Some(t) => {
            m.showing_web = t.url != START;
            m.live.url = t.url;
            m.live.title = t.title;
        }
        None => {
            m.tabs.open(START);
        }
    }
    m.show(&ui);
    let actions = Rc::new(RefCell::new(VecDeque::new()));
    let queue = actions.clone();
    ui.global::<BrowserState>().on_act(move |action, i| {
        queue.borrow_mut().push_back((action, i));
    });
    ui.show().map_err(|_| -2)?;
    let mut shown = Page::default();
    sync(&app, &ui, &mut m, &mut shown)?;
    app.draw()?;

    rt::block_on(async {
        // the engine (Servo) starts once the browser is first shown, or for a page or a clear: never for a hidden
        // start that only measures (a NEOWEB that quits mid-start would leave it running with no client)
        let mut connection = Connection::Offline;
        let mut stats = FrameStats::default();
        // a frame was installed this turn: its copy time (µs), for the timing after the redraw
        let mut framed: Option<u32> = None;
        let mut next = pin!(shell_event(&app));
        loop {
            // Both NEXT_EVENT requests stay pinned when a timer or the other server wakes us.
            // GL5: the page plane's settled frame into neoapp's buffers too (see `plane_sync`)
            let settle = m
                .plane
                .as_ref()
                .and_then(|p| p.shown_at)
                .map(|t| t + SETTLE_MS);
            let pressing = m.press.map(|p| p.at + PRESS_MS).or(m
                .owner
                .wake_at()
                .into_iter()
                .chain(settle)
                .min());
            let event = rt::select(
                next.as_mut(),
                rt::select(
                    connection.next(),
                    rt::select(wake(&app), press_timer(pressing)),
                ),
            )
            .await;
            let mut result = Ok(());
            match event {
                Either::Left(event) => {
                    let event = event?;
                    next.set(shell_event(&app));
                    if event == AppEvent::Quit {
                        let _ = library::save(TABS_FILE, &m.tabs.encode());
                        return Ok(());
                    }
                    let page_typing =
                        m.page_keys > 0 && !m.editing && !m.finding && !ui.get_sheet_open();
                    if let AppEvent::Input(input) = event
                        && let Some(command) = m.touch(&ui, input)
                    {
                        result = connection.send(command);
                    } else if let AppEvent::Input(InputEvent::Key { code, down }) = event
                        && page_typing
                    {
                        result = connection.send(Command::Key { code, down });
                    } else if event != AppEvent::Back {
                        app.handle(&event);
                    }
                    match event {
                        // Back leaves a page's full screen first (WB7c)
                        AppEvent::Back if m.showing_web && m.live.fullscreen => {
                            m.out.push(Command::MediaOp {
                                op: MediaOp::ExitFullscreen,
                                value: 0,
                            })
                        }
                        // the kit's sheets close first (their cancel comes back as an action)
                        AppEvent::Back if neoapp::kit_back!(ui) => {}
                        AppEvent::Back => actions.borrow_mut().push_back(("back".into(), 0)),
                        AppEvent::Keyboard { h } => {
                            let kf = ui.global::<KeyboardFocus>();
                            kf.set_dismissed(h == 0 && kf.get_open());
                            kf.set_text_h(h as f32);
                            ui.global::<BrowserState>().set_keyboard_px(h as i32);
                            // the user put the page's keyboard away
                            if h == 0 && page_typing {
                                m.page_keys = 0;
                                result = connection.send(Command::ImeDismissed);
                            }
                        }
                        AppEvent::Answer { i } if core::mem::take(&mut m.clear_query) => {
                            if i == 0 {
                                m.lib.cleared();
                                m.visited.clear(); // the start page's recents (review #14)
                                m.out.push(Command::ClearData);
                                m.note = Some("Browsing data cleared");
                            }
                        }
                        // only the reloaded page's NOTE has an action (ui.md, br2-evicted)
                        AppEvent::NoteAction => {
                            dprintln!("neoweb: note action");
                            let q = Query {
                                text: WHY.into(),
                                buttons: alloc::vec!["OK".into()],
                                destructive: false,
                            };
                            let _ = app.query(&q);
                        }
                        AppEvent::Notified { id, action } => {
                            m.lib.notified(&app, &ui, id, action.into())
                        }
                        AppEvent::Settings { .. } => {
                            neoapp::font_scale!(ui, app);
                            app.language();
                        }
                        AppEvent::OwnerWork { ticket } | AppEvent::ClearTicket { ticket } => {
                            m.owner.jobs.woken(ticket)
                        }
                        AppEvent::Open { page: PAGE_PORTAL } => {
                            // Wi-Fi's "Sign in" (br2-captive): its login page in a new tab, under the banner
                            let arg = app.arg().unwrap_or_default();
                            let (url, network) = arg.split_once('\n').unwrap_or((arg.as_str(), ""));
                            if url.starts_with("http") {
                                m.switch(&ui, |t| t.open(url));
                                m.captive = m.tabs.current.map(|t| (t, String::from(network)));
                            }
                        }
                        AppEvent::Open {
                            page: page @ (PAGE_DOWNLOADS | PAGE_SETTINGS),
                        } => {
                            ui.invoke_show_library(i32::from(page));
                            m.lib.show(&ui);
                        }
                        AppEvent::Answer { i } => {
                            if let Some(id) = m.query.take() {
                                result = connection.send(Command::Answer {
                                    id,
                                    ok: i == 0,
                                    text: String::new(),
                                });
                            }
                        }
                        // ui.md: a hidden page pauses its media
                        AppEvent::Visible(false) => {
                            if m.playing() {
                                m.out.push(Command::MediaOp {
                                    op: MediaOp::Pause,
                                    value: 0,
                                });
                            }
                            // GL13: hidden, the engine stops painting (an engine before 1.13 refuses: no matter)
                            let _ = connection.send(Command::Visible(false));
                        }
                        AppEvent::Visible(true) => {
                            let _ = connection.send(Command::Visible(true));
                            if !core::mem::replace(&mut m.owner.jobs.shown, true)
                                && matches!(connection, Connection::Offline)
                            {
                                connection = Connection::start();
                            }
                            if let Some(c) = m.picked(&app) {
                                result = connection.send(c);
                            }
                        }
                        _ => {}
                    }
                }
                Either::Right(Either::Left(update)) => {
                    result = update.and_then(|update| match update {
                        Update::Connected => {
                            (m.page_rows, m.page_refused, m.gl_refused) = (None, false, false);
                            // GL5: the old engine's planes go (the shell lets their buffers go)
                            if m.plane.take().is_some() {
                                let _ = app.video_off();
                            }
                            (m.plane_refused, m.plane_sets) = (false, 0);
                            let size = resize(&app, &ui);
                            connection.send(size.clone())?;
                            m.sent = Some(size);
                            for c in m.lib.engine_settings() {
                                connection.send(c)?;
                            }
                            // a new engine has no pages: the current tab's is made again, the others reload when shown
                            m.tabs.forget_pages();
                            if let Some(tab) = m.tabs.current
                                && m.showing_web
                            {
                                m.tabs.show(tab);
                                connection.send(Command::Open {
                                    tab,
                                    url: m.live.url.clone(),
                                })?;
                            }
                            Ok(())
                        }
                        // WB9b: the page is in the surface already: show what changed
                        Update::Event(Event::Frame {
                            seq,
                            buffer: SURFACE_FRAME,
                            width,
                            height,
                            dirty,
                        }) => {
                            if let Some((top, rows)) = m.page_rows {
                                let t = e32::time::fast_counter();
                                let y = dirty.y.clamp(0, rows);
                                let h = (dirty.y + dirty.h).clamp(y, rows) - y;
                                let r = neoui_proto::Rect::new(dirty.x.max(0), top + y, dirty.w.max(0) as u32, h as u32);
                                if let Err(e) = app.damage(r) {
                                    dprintln!("neoweb: damage {:?}: {}", r, e);
                                }
                                stats.add(0, us_since(t));
                                // every 2 s, the engine's sample of the same rows is on its log (neowebe: direct)
                                let now = e32::time::millis();
                                let all = neoui_proto::Rect::new(0, top, width, height.min(rows.max(0) as u32));
                                if now >= m.sample_at
                                    && let Some(mut t) = app.raw_target(all)
                                {
                                    m.sample_at = now + 2000;
                                    let (w, h, stride) = (t.rect.w as usize, t.rect.h as usize, t.stride);
                                    dprintln!(
                                        "neoweb: direct rows {}+{}, damage {:?}, rows sample {:08x}",
                                        top,
                                        rows,
                                        r,
                                        rows_sample(t.pixels(), stride, w, h)
                                    );
                                }
                            }
                            connection.send(Command::FrameShown { seq })
                        }
                        // GL3: a new page frame in the engine's GPU buffer: neoapp fills a buffer with it and presents
                        // it at the next draw
                        Update::Event(Event::Frame {
                            seq,
                            buffer: GL_FRAME,
                            ..
                        }) => {
                            if m.page_gl {
                                app.foreign_changed();
                            }
                            connection.send(Command::FrameShown { seq })
                        }
                        // GL5: a page frame in a page-plane buffer: shown over the page rows, answered once the
                        // shell lets it go; when it can't be shown now (something over NEOWEB), neoapp fills its own
                        // buffers with it (the 1.12 path)
                        Update::Event(Event::Frame { seq, buffer, .. })
                            if buffer & 0xf0 == PLANE_FRAME =>
                        {
                            let k = usize::from(buffer & 3);
                            let width = app.width as u32;
                            let plane = m
                                .plane
                                .as_mut()
                                .filter(|p| p.set & 3 == buffer >> 2 & 3 && k < PLANES && m.page_gl);
                            let shown = plane.map(|p| {
                                let r = neoui_proto::Rect::new(0, p.rows.0, width, p.h as u32);
                                match app.video_show(k, false, false, r) {
                                    Ok(()) => {
                                        p.held[k] = Some(seq);
                                        p.shown_at = Some(e32::time::millis());
                                        true
                                    }
                                    Err(e) => {
                                        if e != e32::sys::err::KERR_NOT_READY {
                                            dprintln!("neoweb: page plane show {}: {}", k, e);
                                        }
                                        false
                                    }
                                }
                            });
                            if shown == Some(true) {
                                Ok(())
                            } else {
                                if shown == Some(false) {
                                    app.foreign_changed();
                                }
                                connection.send(Command::FrameShown { seq })
                            }
                        }
                        Update::Event(Event::Frame {
                            seq,
                            buffer,
                            width,
                            height,
                            ..
                        }) => {
                            // a frame posted before the engine had the rows: Slint drawing it now would cover the
                            // engine's own (WB9b)
                            if m.showing_web && m.page_rows.is_none() {
                                let t = e32::time::fast_counter();
                                let image = connection.frame(buffer, width, height)?;
                                m.frame = Some(image.clone());
                                ui.global::<BrowserState>().set_frame(image);
                                framed = Some(us_since(t));
                            }
                            connection.send(Command::FrameShown { seq })
                        }
                        // WB7c's direct path: a picture is in the surface; show it, then the engine may write again
                        Update::Event(Event::VideoFrame { seq }) => {
                            if m.surface {
                                let _ = app.damage(neoui_proto::Rect::new(
                                    0,
                                    0,
                                    app.width as u32,
                                    app.height() as u32,
                                ));
                            }
                            connection.send(Command::VideoShown { seq })
                        }
                        Update::Event(Event::Crashed(reason)) => {
                            dprintln!("neoweb: page crashed {}", reason);
                            connection = Connection::Offline;
                            m.crash(&ui, reason);
                            Ok(())
                        }
                        Update::Event(
                            event @ (Event::Keyboard { .. }
                            | Event::Dialog { .. }
                            | Event::Select { .. }
                            | Event::FilePick { .. }
                            | Event::ClipboardSet(_)
                            | Event::ClipboardGet { .. }
                            | Event::Login { .. }
                            | Event::Pressed { .. }
                            | Event::Selection { .. }
                            | Event::Found { .. }
                            | Event::TabInfo { .. }
                            | Event::Created { .. }
                            | Event::Download { .. }
                            | Event::SiteInfo { .. }
                            | Event::HistoryList { .. }
                            | Event::HeapPressure { .. }),
                        ) => match m.control(&app, &ui, event) {
                            Some(answer) => connection.send(answer),
                            None => Ok(()),
                        },
                        Update::Event(event) => {
                            // The engine may publish its initial blank document before the first Load: only a shown
                            // page takes events (an empty address never blanks the one typed).
                            if m.showing_web && !matches!(&event, Event::Url(u) if u.is_empty()) {
                                let was = m.playing();
                                m.apply(event);
                                // an ended video gets its controls back, which also ends the direct path below
                                if media::stopped(was, m.live.media.as_ref()) {
                                    ui.global::<BrowserState>().set_video_controls(true);
                                }
                                m.show(&ui);
                            }
                            Ok(())
                        }
                    });
                }
                Either::Right(Either::Right(Either::Left(()))) => {}
                Either::Right(Either::Right(Either::Right(()))) => m.long_press(),
            }
            if let Err(error) = result {
                connection = Connection::Offline;
                m.crash(&ui, alloc::format!("engine IPC {}", error));
            }
            // the borrow ends before the action runs: an action can make Slint queue another (Codex WB5d review #1)
            loop {
                let next = actions.borrow_mut().pop_front();
                let Some((action, i)) = next else { break };
                dprintln!("neoweb: act {} {}", action, i);
                let command = if action == "upload" {
                    m.pick(&app, i)
                } else if m.act2(&app, &ui, &action, i) {
                    None
                } else {
                    m.act(&ui, &action, i)
                };
                if let Some(command) = command
                    && let Err(error) = connection.send(command)
                {
                    connection = Connection::Offline;
                    m.crash(&ui, alloc::format!("engine IPC {}", error));
                }
                m.show(&ui);
            }
            for command in core::mem::take(&mut m.out) {
                if let Err(error) = connection.send(command) {
                    connection = Connection::Offline;
                    m.crash(&ui, alloc::format!("engine IPC {}", error));
                    break;
                }
            }
            // owner work (D4), one ticket at a time: a claimed clear's history part now
            if let Some(ticket) = m.owner.next(&app) {
                m.owner.clearing = Some((ticket, m.lib.clear_history()));
                m.visited.clear();
                m.lib.show(&ui);
                // the engine's part needs the engine: started if it is gone
                if matches!(connection, Connection::Offline) {
                    connection = Connection::start();
                }
            }
            // its engine part, once the engine is there (or known gone)
            if let Some((ticket, history)) = m.owner.clearing
                && !matches!(connection, Connection::Starting(_))
            {
                m.owner.clearing = None;
                let engine = if matches!(connection, Connection::Offline) {
                    Err(e32::sys::err::KERR_SERVER_TERMINATED)
                } else {
                    let r = connection.send(Command::ClearData);
                    if let Err(error) = r {
                        connection = Connection::Offline;
                        m.crash(&ui, alloc::format!("engine IPC {}", error));
                    }
                    r
                };
                m.owner.settle(ticket, history, engine);
            }
            m.owner.tick(&app);
            if m.owner.jobs.done() {
                dprintln!("neoweb: owner work done, never shown: quit");
                m.lib.save();
                // not a return: dropping the polled NEXT_EVENT waits for the shell's next event (SendFuture's drop)
                e32::process::exit(0);
            }
            if let Some(note) = m.note.take() {
                let r = app.note(note, if note == EVICTED { "Why?" } else { "" });
                dprintln!("neoweb: note {} {:?}", note, r);
            }
            m.lib.save();
            m.settle_chrome(&ui);
            m.show(&ui);
            sync(&app, &ui, &mut m, &mut shown)?;
            // the page area changed (the keyboard came or went): tell the engine once
            let size = resize(&app, &ui);
            if m.sent.as_ref() != Some(&size) && connection.send(size.clone()).is_ok() {
                m.sent = Some(size);
            }
            // WB9b: page frames straight into the surface while nothing of NEOWEB's lies over the page. The rows come
            // back before Slint draws over them (and before the video path takes the surface), the page as the engine
            // left it becoming Slint's picture again.
            let online = matches!(connection, Connection::Online { .. });
            let rows = (
                ui.get_page_top_px(),
                ui.get_page_height_px().min(ui.get_page_layout_px()),
            );
            // GL3: an engine on the GPU gets the rows before its first frame, which otherwise comes through a read-back
            // (300 ms a frame on the Pixel); an engine on SWGL refuses them and the surface path waits for a frame
            let gl = !m.gl_refused && app.buffer_handles().is_some();
            let block = if online {
                m.page_block(&ui, gl)
            } else {
                Some("no engine")
            };
            let want = block.is_none().then_some(rows);
            // GL8: why the engine's frames come by read-back (its "0 direct"), on the debug log at each change
            let why = block.or(match (gl, m.gl_refused) {
                (true, _) => None,
                (false, true) => Some("the engine refused the GPU buffers"),
                (false, false) => Some("the shell gives one surface, not 1.26 buffers"),
            });
            if why != m.page_why {
                m.page_why = why;
                dprintln!("neoweb: gpu page path: {}", why.unwrap_or("wanted"));
            }
            // GL3: the rows went with the engine (crash, restart): the buffers' rows are neoapp's again
            if m.page_gl && m.page_rows.is_none() {
                app.set_foreign(None);
                m.page_gl = false;
            }
            if m.page_gl && m.page_rows != want {
                app.set_foreign(None); // the rows that become Slint's are drawn whole again
                // GL15: the new rows (the toolbar came or went, in one step) straight into the engine's GPU buffers
                // (BUFFERS from index 0 imports them again): no Buffers off, so no read-back frame (glReadPixels out
                // of a write-combined buffer, ~400 ms on the Pixel). Anything else goes the old way.
                let now_rows = want
                    .zip(app.buffer_handles())
                    .zip(connection.session())
                    .filter(|((r, h), s)| gl_page(&app, &connection, h, s.clone(), *r).is_ok());
                if let Some(((r, _), _)) = now_rows {
                    m.page_rows = Some(r);
                } else {
                    let _ = connection.buffers(None);
                    (m.page_rows, m.page_gl) = (None, false);
                }
            }
            plane_sync(&app, &mut connection, &mut m);
            if m.page_rows.is_some() && m.page_rows != want {
                let _ = connection.surface(None);
                if let Some((top, n)) = m.page_rows.take()
                    && let Some(img) = snapshot(&app, top, n, ui.get_page_layout_px())
                {
                    m.frame = Some(img.clone());
                    ui.global::<BrowserState>().set_frame(img);
                    // Opened pages was filled before the rows came back, with the frame from before them
                    if ui.global::<BrowserState>().get_tabs_open() {
                        m.show_tabs(&ui);
                    }
                }
            }
            let now = e32::time::millis();
            if want.is_none() || m.page_want.map(|(r, _)| r) != want {
                m.page_want = want.map(|r| (r, now));
            }
            // WB7c's direct path: while the controls are hidden, the playing full-screen video draws straight into the
            // surface (shortcut: the controls' own 3 s timer hides them, seen at the next event, about a second later)
            let want = m.playing()
                && m.live.fullscreen
                && !ui.global::<BrowserState>().get_video_controls();
            if want != m.surface {
                let target = app
                    .surface_handle()
                    .map(|h| (h, app.width as i32, app.height() as i32, 1));
                let target = if want { target } else { None };
                if (!want || target.is_some()) && connection.surface(target).is_ok() {
                    m.surface = want;
                    if !want {
                        // WB9d: Slint's partial repaint takes the surface for its own last frame, but the video wrote
                        // all of it, and a tap's controls are drawn inside `next_event` while a picture is still being
                        // written: repaint everything now that the engine has stopped (a landscape change is neoapp's
                        // only way to a full repaint; shortcut: add `App::repaint_all` to neoapp at the next pin bump)
                        let full = m.showing_web && m.live.fullscreen;
                        app.set_landscape(!full);
                        app.set_landscape(full);
                    }
                }
            }
            let t = e32::time::fast_counter();
            app.redraw()?;
            if let Some(copy) = framed.take() {
                stats.add(copy, us_since(t));
            }
            // the rows go to the engine after Slint's last drawing there, once they held still (a whole frame comes)
            // GL3: on a 1.26 shell with an engine on the GPU, the rows are the engine's in every buffer (no copy at all)
            if m.page_rows.is_none()
                && !m.gl_refused
                && let Some((r, since)) = m.page_want
                && now - since >= SETTLE_MS
                && let Some(handles) = app.buffer_handles()
                && let Some(session) = connection.session()
            {
                match gl_page(&app, &connection, &handles, session, r) {
                    Ok(()) => (m.page_rows, m.page_gl) = (Some(r), true),
                    Err(e) => {
                        dprintln!("neoweb: gpu page path {}", e);
                        let _ = connection.buffers(None);
                        m.gl_refused = e == e32::sys::err::KERR_NOT_SUPPORTED;
                        m.page_want = None;
                    }
                }
            }
            if m.page_rows.is_none()
                && let Some((r @ (top, n), since)) = m.page_want
                && now - since >= SETTLE_MS
                && let Some(h) = app.surface_handle()
            {
                match connection.surface(Some((h, app.width as i32, n, -1 - top))) {
                    Ok(()) => m.page_rows = Some(r),
                    Err(e) => {
                        dprintln!("neoweb: page surface {}", e);
                        m.page_refused = e == e32::sys::err::KERR_NOT_SUPPORTED;
                        m.page_want = None; // tried again once the rows hold still again
                    }
                }
            }
        }
    })
}

/// GL5: the page plane follows the GPU page path: on over its rows once they are the engine's, off (before Slint
/// draws there) when they change or go; the buffers the shell let go back to the engine; and once the page held still
/// SETTLE_MS, its last frame into neoapp's buffers too (one copy), so what shows when the plane can't (a transition,
/// the shade over NEOWEB) is the page as it is.
fn plane_sync(app: &App, connection: &mut Connection, m: &mut Model) {
    let want = m.page_rows.filter(|_| m.page_gl && !m.plane_refused);
    if m.plane.as_ref().is_some_and(|p| Some(p.rows) != want) {
        m.plane = None;
        let _ = app.video_off();
        let _ = connection.plane(None);
        app.foreign_changed();
    }
    if m.plane.is_none()
        && let Some(rows @ (_, n)) = want
    {
        match plane_on(app, connection, n & !1, &mut m.plane_sets) {
            Ok(chunks) => {
                m.plane = Some(PagePlane {
                    _chunks: chunks,
                    rows,
                    h: n & !1,
                    set: m.plane_sets,
                    held: [None; PLANES],
                    shown_at: None,
                })
            }
            Err(e) => {
                dprintln!(
                    "neoweb: page plane {}: the GPU page path goes on without it",
                    e
                );
                m.plane_refused = true;
            }
        }
    }
    let now = e32::time::millis();
    if let Some(p) = &mut m.plane {
        for (k, held) in p.held.iter_mut().enumerate() {
            if held.is_some() && !app.video_holds(k) {
                let _ = connection.send(Command::FrameShown {
                    seq: held.take().unwrap_or(0),
                });
            }
        }
        if p.shown_at.is_some_and(|t| now >= t + SETTLE_MS) {
            p.shown_at = None;
            app.foreign_changed();
        }
    }
}

/// GL5: neoui video-plane buffers `h` rows tall (XRGB8888, the surface's width) handed to the engine for the page.
fn plane_on(
    app: &App,
    connection: &Connection,
    h: i32,
    sets: &mut u8,
) -> Result<Vec<e32::chunk::Chunk>, i32> {
    if h <= 0 {
        return Err(e32::sys::err::KERR_ARGUMENT);
    }
    let w = app.width;
    let chunks = app.video_buffers(false, w, h as usize)?;
    let stride = ipc::video_stride(ipc::VIDEO_XRGB8888, w);
    let handles: Vec<i32> = chunks.iter().map(e32::chunk::Chunk::handle).collect();
    *sets = sets.wrapping_add(1);
    if let Err(e) = connection.plane(Some((&handles, w as i32, h, stride as i32))) {
        let _ = connection.plane(None);
        return Err(e);
    }
    Ok(chunks)
}

/// GL3: hand the engine neoapp's buffers for the page rows `(top, rows)` and make those rows the engine's in neoapp.
/// The rows written start and end on even buffer rows (two 4320-byte rows are whole 64-byte cache lines, so Slint's
/// lines and the GPU's never share one); an odd top row stays Slint's (shortcut: a 1-pixel seam above the page until
/// the chrome's height is even).
fn gl_page(
    app: &App,
    connection: &Connection,
    handles: &[i32],
    session: Rc<e32::ipc::Session>,
    (top, rows): (i32, i32),
) -> Result<(), i32> {
    let first = (top + 1) & !1;
    let end = (top + rows.max(0)) & !1;
    let (skip, n) = (first - top, (end - first).max(0));
    connection.buffers(Some((handles, app.width as i32, (skip, first, n))))?;
    // shortcut: FILL is a synchronous IPC from this UI thread (the engine's main loop runs the GPU copy and waits on
    // its fence); a fence fd handed to the shell instead if it costs frames
    let fill = move |i: usize| {
        // the engine gone: the rows stay as they were (the restart takes them back)
        if let Err(e) = engine::fill(&session, i) {
            dprintln!("neoweb: fill {} {}", i, e);
        }
        Ok(())
    };
    let foreign = Foreign {
        rows: (first as usize, n as usize),
        fill: Box::new(fill),
    };
    if !app.set_foreign(Some(foreign)) {
        return Err(e32::sys::err::KERR_NOT_SUPPORTED);
    }
    Ok(())
}

/// WB9b's check that the engine's frames are in the rows: every 61st pixel of `h` rows `w` wide (`stride` apart),
/// summed, as the engine's `rows_sample` does.
fn rows_sample(px: &[u32], stride: usize, w: usize, h: usize) -> u32 {
    (0..w * h)
        .step_by(61)
        .fold(0u32, |a, i| a.wrapping_add(px[i / w * stride + i % w]))
}

/// WB9b: the page as the engine left it in the surface rows `top`.. (`rows` of them), `layout` rows tall: Slint's
/// picture of it again. Rows past `rows` (under the footer) are white until the engine's next frame.
fn snapshot(app: &App, top: i32, rows: i32, layout: i32) -> Option<slint::Image> {
    let mut t = app.raw_target(neoui_proto::Rect::new(
        0,
        top,
        app.width as u32,
        rows.max(0) as u32,
    ))?;
    let (w, h, stride) = (t.rect.w as usize, t.rect.h as usize, t.stride);
    let px = t.pixels();
    let mut img = SharedPixelBuffer::<Rgb8Pixel>::new(w as u32, (layout as u32).max(h as u32));
    let out = img.make_mut_slice();
    out.fill(Rgb8Pixel::new(255, 255, 255));
    for (y, row) in out.chunks_exact_mut(w).take(h).enumerate() {
        for (d, &s) in row.iter_mut().zip(&px[y * stride..]) {
            *d = Rgb8Pixel::new((s >> 16) as u8, (s >> 8) as u8, s as u8);
        }
    }
    Some(slint::Image::from_rgb8(img))
}

async fn shell_event(app: &App) -> Result<AppEvent, i32> {
    let mut bytes = [0; ipc::EVENT_LEN];
    let mut descriptor = TPtr8::new(&mut bytes);
    let mut args = TIpcArgs::new();
    args.des8(0, &mut descriptor);
    app.server.send(ipc::NEXT_EVENT, &args).await?;
    AppEvent::decode(&bytes).ok_or(-6)
}

/// The long-press deadline (ms on `e32::time::millis`), if a finger is held.
async fn press_timer(at: Option<u64>) {
    match at {
        Some(at) => {
            let left = at.saturating_sub(e32::time::millis()).max(1);
            e32::time::delay((left * 1000).min(i32::MAX as u64) as i32).await
        }
        None => pending().await,
    }
}

async fn wake(app: &App) {
    match app.wake_us() {
        Some(us) => e32::time::delay(us.clamp(1000, i32::MAX as u64) as i32).await,
        None => pending().await,
    }
}

fn resize(app: &App, ui: &BrowserApp) -> Command {
    // shortcut: full screen (2160 x 1080) asks for half the pixels, as the engine's frame buffers are 1080 wide; the
    // picture is scaled up (WebPage's fill) until the direct path draws video frames itself
    let half = if ui.global::<BrowserState>().get_fullscreen() {
        2
    } else {
        1
    };
    Command::Resize {
        w: ui.get_page_width_px() as u32 / half,
        h: ui.get_page_layout_px() as u32 / half,
        dpr_milli: (app.dp * 1000.0 / half as f32 + 0.5) as u32,
    }
}

/// Tell the shell what changed: the page (title, `can_back`) and the keyboard a focused field wants (as Contacts does,
/// NeoSymbian/phone `contacts/src/ctx.rs`).
fn sync(app: &App, ui: &BrowserApp, m: &mut Model, shown: &mut Page) -> Result<(), i32> {
    let title = if m.editing {
        "Address"
    } else if !m.showing_web {
        "New tab"
    } else if m.live.crashed {
        "Page crashed"
    } else if m.live.error.is_some() {
        "Page not loaded"
    } else if m.live.title.is_empty() {
        m.url()
    } else {
        &m.live.title
    };
    let full = m.showing_web && m.live.fullscreen;
    let page = Page {
        title: title[..title.floor_char_boundary(ipc::TITLE_MAX)].into(),
        can_back: m.editing || m.showing_web || ui.global::<Kit>().get_layers() > 0,
        // br2-video (WB7c): no status bar or nav, landscape; the screen stays on while media plays, inline too
        full,
        awake: full || m.playing(),
    };
    app.set_landscape(full);
    if page != *shown {
        app.page(&page)?;
        *shown = page;
    }
    let kf = ui.global::<KeyboardFocus>();
    // a Slint field (address, prompt) first; else the page's focused field (seq -1 marks the page's own)
    let page_keys = m.page_keys > 0 && !m.editing && !m.finding && !ui.get_sheet_open();
    let want = if kf.get_open() || !page_keys {
        (kf.get_open(), kf.get_seq(), kf.get_mode())
    } else {
        (true, -1, i32::from(m.page_keys))
    };
    if want.0 != m.keyboard.0 || (want.0 && (want.1, want.2) != (m.keyboard.1, m.keyboard.2)) {
        m.keyboard = want;
        let mode = if want.0 {
            want.2.max(1)
        } else {
            neoui_proto::ipc::KEYBOARD_HIDDEN
        };
        let h = app.keyboard(mode).unwrap_or(0);
        kf.set_text_h(h as f32);
        // the shell answers with the height now and sends Keyboard { h } only on a later change (review #6)
        ui.global::<BrowserState>().set_keyboard_px(h as i32);
    }
    Ok(())
}
