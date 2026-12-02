// SPDX-License-Identifier: GPL-3.0-only
//! D4: NEOWEB as the owner of the browser's data (protocol 1.20 owner work, docs neoui-shell/protocol.md "Owner work",
//! settings.md D4). Settings → Apps → Browser measures it: the library in NEOWEB's private folder and the engine's
//! profile (cookies, site storage, caches), both on C:. It clears `wire::scope::BROWSER` only: the history and the
//! start page's recents here, the cookies, site storage and cache in the engine (`Command::ClearData`); bookmarks,
//! downloads and the browser's own settings stay. Nothing is deleted before the claim answered. A report the shell
//! didn't take is kept and sent again ([`Unsent`]), never made again.

use alloc::string::String;
use alloc::vec;
use e32::dprintln;
use e32::fs::Fs;
use e32::sys::err;
use neoapp::App;
use neoui_proto::settings::kerr;
use neoui_proto::settings_app::owner::Unsent;
use neoui_proto::settings_app::wire::{
    self, DriveUsage, OwnerReport, capability, coverage, scope, state,
};

/// The engine's private folder (NEOWEBE.EXE, SID 0xE0007008: Servo's profile); a ROM NEOWEB reads it (AllFiles).
const ENGINE_DIR: &str = "C:\\Private\\e0007008\\";
const DRIVE_C: u8 = 2;
/// Folders deeper than this aren't counted (the measurement is partial then).
const DEPTH_MAX: u8 = 16;
/// A report the shell didn't take is sent again this often while nothing else wakes NEOWEB.
const RETRY_MS: u64 = 250;

/// Tell the shell NEOWEB measures and clears the browser's data (after every connect).
pub fn register(app: &App) {
    if let Err(e) = app.register_owner(capability::MEASURE | capability::CLEAR) {
        dprintln!("neoweb: not an owner ({})", e);
    }
}

#[derive(Default)]
pub struct Owner {
    unsent: Option<Unsent>,
    /// A claimed clear (its ticket) whose history part is done (its result): the engine's part waits for the engine.
    pub clearing: Option<(u32, Result<(), i32>)>,
    /// Owner work came in this run; the user saw the browser in it (then it never quits for being done).
    worked: bool,
    pub shown: bool,
}

impl Owner {
    /// `AppEvent::OwnerWork` / `AppEvent::ClearTicket`: claim `ticket`; a measurement is done and reported here. True
    /// for a claimed clear of the browser's data: the caller clears the history now, sets [`Owner::clearing`] and,
    /// once the engine is there, calls [`Owner::cleared`].
    pub fn work(&mut self, app: &App, ticket: u32) -> bool {
        self.worked = true;
        if self.unsent.as_ref().is_some_and(|u| u.ticket == ticket) {
            self.resend(app);
            return false;
        }
        self.resend(app); // an older one first
        if self.unsent.is_some() || self.clearing.is_some() {
            // not claimed: the shell wakes the owner again for a job still queued
            dprintln!("neoweb: work {} waits", ticket);
            return false;
        }
        let w = match app.claim_owner_work(ticket) {
            Ok(w) => w,
            Err(e) => {
                dprintln!("neoweb: work {} not claimed ({})", ticket, e);
                return false;
            }
        };
        match (w.work, w.scope) {
            (wire::WORK_CLEAR, scope::BROWSER) => return true,
            (wire::WORK_CLEAR, _) => self.finish(app, ticket, failed(kerr::NOT_SUPPORTED)),
            _ => self.finish(app, ticket, measure()),
        }
        false
    }

    /// The clear `ticket` is done: `history` the history's result, `engine` the engine's `ClearData`'s.
    pub fn cleared(
        &mut self,
        app: &App,
        ticket: u32,
        history: Result<(), i32>,
        engine: Result<(), i32>,
    ) {
        // the data left, for the app's page
        let mut r = measure();
        (r.state, r.committed_scope, r.result) = match history.and(engine) {
            Ok(()) => (state::COMMITTED, scope::BROWSER, 0),
            // a part may be gone: never reported as nothing done
            Err(e) => (state::PARTIAL, 0, e.min(0)),
        };
        self.finish(app, ticket, r);
    }

    fn finish(&mut self, app: &App, ticket: u32, report: OwnerReport) {
        dprintln!(
            "neoweb: work {} state {} result {}",
            ticket,
            report.state,
            report.result
        );
        self.unsent = Some(Unsent::new(ticket, report));
        self.resend(app);
    }

    /// Send the report the shell didn't take yet, exactly as made.
    pub fn resend(&mut self, app: &App) {
        if let Some(u) = self.unsent.take() {
            let r = app.finish_owner_work(u.ticket, &u.report);
            if let Err(e) = r {
                dprintln!("neoweb: report {} not taken ({})", u.ticket, e);
            }
            self.unsent = u.after(r);
        }
    }

    /// When to send an untaken report again (the event loop's timer).
    pub fn retry_at(&self) -> Option<u64> {
        self.unsent.as_ref().map(|_| e32::time::millis() + RETRY_MS)
    }

    /// Started only for owner work, never shown, and all of it reported: NEOWEB quits.
    pub fn done(&self) -> bool {
        self.worked && !self.shown && self.unsent.is_none() && self.clearing.is_none()
    }
}

fn failed(e: i32) -> OwnerReport {
    OwnerReport {
        state: state::FAILED,
        result: e,
        coverage: coverage::FAILED,
        measured_utc: e32::time::utc_now().0,
        ..OwnerReport::default()
    }
}

/// The browser's bytes on C: (its data; the shell knows the EXE). A folder that can't be read makes it partial.
fn measure() -> OwnerReport {
    let fs = match Fs::connect() {
        Ok(fs) => fs,
        Err(e) => return failed(e),
    };
    let (mut bytes, mut complete) = (0, true);
    for dir in [crate::library::DIR, ENGINE_DIR] {
        match size(&fs, dir, 0) {
            Ok(n) => bytes += n,
            Err(err::KERR_NOT_FOUND | err::KERR_PATH_NOT_FOUND) => {}
            Err(e) => {
                dprintln!("neoweb: {} not measured ({})", dir, e);
                complete = false;
            }
        }
    }
    OwnerReport {
        state: if complete {
            state::COMMITTED
        } else {
            state::PARTIAL
        },
        coverage: if complete {
            coverage::COMPLETE
        } else {
            coverage::PARTIAL
        },
        measured_utc: e32::time::utc_now().0,
        // no version is inferred (an empty one is unavailable)
        version: String::new(),
        drives: vec![DriveUsage {
            drive: DRIVE_C,
            data: Some(bytes),
            ..DriveUsage::default()
        }],
        ..OwnerReport::default()
    }
}

/// The bytes of the files in `dir` (`X:\dir\`) and its folders.
fn size(fs: &Fs, dir: &str, depth: u8) -> Result<u64, i32> {
    let mut n = 0;
    for e in fs.read_dir(dir)? {
        n += if !e.is_dir() {
            e.size
        } else if depth < DEPTH_MAX {
            size(fs, &alloc::format!("{dir}{}\\", e.name), depth + 1)?
        } else {
            return Err(kerr::TOO_BIG);
        };
    }
    Ok(n)
}
