// SPDX-License-Identifier: GPL-3.0-only
//! D4: NEOWEB as the owner of the browser's data (protocol 1.20 owner work, docs neoui-shell/protocol.md "Owner work",
//! settings.md D4). Settings → Apps → Browser measures it: the library in NEOWEB's private folder and the engine's
//! profile (cookies, site storage, caches), both on C:. It clears `wire::scope::BROWSER` only: the history and the
//! start page's recents here, the cookies, site storage and cache in the engine (`Command::ClearData`); bookmarks,
//! downloads and the browser's own settings stay. Nothing is deleted before the claim answered. A report the shell
//! didn't take is kept and sent again ([`Unsent`]), never made again. One ticket at a time ([`Jobs`]).

use alloc::string::String;
use alloc::vec;
use e32::dprintln;
use e32::fs::Fs;
use e32::sys::err;
use neoapp::App;
use neoui_proto::settings::kerr;
use neoui_proto::settings_app::owner::{Unsent, refused_for_good};
use neoui_proto::settings_app::wire::{
    self, DriveUsage, OwnerReport, capability, coverage, scope, state,
};
use neoweb_core::owner::Jobs;

/// The engine's private folder (NEOWEBE.EXE, SID 0xE0007008: Servo's profile); a ROM NEOWEB reads it (AllFiles).
const ENGINE_DIR: &str = "C:\\Private\\e0007008\\";
const DRIVE_C: u8 = 2;
/// Folders deeper than this aren't counted (the measurement is partial then).
const DEPTH_MAX: u8 = 16;
/// A report the shell didn't take, or a claim that failed for now, is tried again this often.
const RETRY_MS: u64 = 250;
/// How long a clear's engine part gets before the clear is reported (and a hidden NEOWEB quits).
const SETTLE_MS: u64 = 2000;

/// Tell the shell NEOWEB measures and clears the browser's data (after every connect).
pub fn register(app: &App) {
    if let Err(e) = app.register_owner(capability::MEASURE | capability::CLEAR) {
        dprintln!("neoweb: not an owner ({})", e);
    }
}

/// A clear's two results: the history's and the engine's `ClearData`'s.
type Parts = (Result<(), i32>, Result<(), i32>);

#[derive(Default)]
pub struct Owner {
    /// The woken tickets, one worked on at a time (the shell wakes each once).
    pub jobs: Jobs,
    unsent: Option<Unsent>,
    /// A claimed clear (its ticket) whose history part is done (its result): the engine's part waits for the engine.
    pub clearing: Option<(u32, Result<(), i32>)>,
    /// A clear whose engine command went out: reported at the time (ms), once the engine had time to run it.
    settling: Option<(u32, Parts, u64)>,
}

impl Owner {
    /// Claim the next woken ticket: a measurement is done and reported here. `Some(ticket)` for a claimed clear of
    /// the browser's data: the caller clears the history now, sets [`Owner::clearing`] and, once the engine is
    /// there, calls [`Owner::settle`]. Nothing is deleted before the claim answered.
    pub fn next(&mut self, app: &App) -> Option<u32> {
        let ticket = self.jobs.take()?;
        let w = match app.claim_owner_work(ticket) {
            Ok(w) => w,
            Err(e) => {
                dprintln!("neoweb: work {} not claimed ({})", ticket, e);
                if refused_for_good(e) {
                    self.jobs.ended(ticket);
                } else {
                    self.jobs.later(ticket);
                }
                return None;
            }
        };
        match (w.work, w.scope) {
            (wire::WORK_CLEAR, scope::BROWSER) => return Some(ticket),
            (wire::WORK_CLEAR, _) => self.finish(app, ticket, failed(kerr::NOT_SUPPORTED)),
            _ => self.finish(app, ticket, measure()),
        }
        None
    }

    /// The clear `ticket`'s engine command went out (`engine`, its result): reported once the engine ran it.
    pub fn settle(&mut self, ticket: u32, history: Result<(), i32>, engine: Result<(), i32>) {
        // shortcut: NEOWEBE completes ClearData when it queues it, and a client that goes at once can make it quit
        // before running it (serve.rs checks `quit` first): a fixed wait, until the engine reports the clear done
        let wait = if engine.is_ok() { SETTLE_MS } else { 0 };
        self.settling = Some((ticket, (history, engine), e32::time::millis() + wait));
    }

    /// From the event loop: a settled clear reported, an untaken report sent again.
    pub fn tick(&mut self, app: &App) {
        if let Some((ticket, (history, engine), at)) = self.settling
            && e32::time::millis() >= at
        {
            self.settling = None;
            // the data left, for the app's page
            let mut r = measure();
            (r.state, r.committed_scope, r.result) = match history.and(engine) {
                Ok(()) => (state::COMMITTED, scope::BROWSER, 0),
                // a part may be gone: never reported as nothing done
                Err(e) => (state::PARTIAL, 0, e.min(0)),
            };
            self.finish(app, ticket, r);
        }
        self.resend(app);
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

    /// Send the report the shell didn't take yet, exactly as made; its ticket is over once taken (or given up).
    fn resend(&mut self, app: &App) {
        if let Some(u) = self.unsent.take() {
            let (ticket, r) = (u.ticket, app.finish_owner_work(u.ticket, &u.report));
            if let Err(e) = r {
                dprintln!("neoweb: report {} not taken ({})", ticket, e);
            }
            self.unsent = u.after(r);
            if self.unsent.is_none() {
                self.jobs.ended(ticket);
            }
        }
    }

    /// When the event loop must come back: a report to send again, a claim to make, a clear to report.
    pub fn wake_at(&self) -> Option<u64> {
        let now = e32::time::millis();
        let retry = (self.unsent.is_some() || self.jobs.waiting()).then_some(now + RETRY_MS);
        retry.into_iter().chain(self.settling.map(|s| s.2)).min()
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
