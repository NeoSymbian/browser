// SPDX-License-Identifier: Apache-2.0
//! STOREGET.EXE (0xE0009004): NeoStore's HTTPS (docs apps/store.md NS14, "ST7 contracts"; the IPC is the crate
//! storeget-ipc), grown from NEOGET. The server `NeoStoreGet` answers only NEOSTORE and fetches only store URLs.
//! - **GET:** a few worker threads fetch into memory. A body too big for the client's buffer is kept for its retry.
//! - **DOWNLOAD:** one thread per download writes `DL_DIR<sha256>.part`, resumed with `Range` (a 200 or 416 reply
//!   starts it again), checks the sha256 and renames it `<sha256>.pkg`. A network failure keeps the part for a later
//!   resume; a wrong sha256 deletes it.
//! - **POST** (1.1, ratings; 1.2 POST_REPLY, app reports): the same worker threads send a JSON body to an app's rating
//!   or reports URL; no redirects. POST_REPLY hands back the reply's body (the report's tracker).
//! - **WATCH** is completed by the download's thread (message handles are valid in every thread of the process).

#[cfg(target_os = "symbian")]
use cxxrt as _;
use std::collections::HashMap;
use std::io::{BufWriter, ErrorKind, Read, Write};
use std::ops::ControlFlow;
use std::sync::mpsc::{Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use e32::server::{Message, Server, Service};
use e32::sys::TVersion;
use e32::sys::err::{
    KERR_ARGUMENT, KERR_CANCEL, KERR_GENERAL, KERR_IN_USE, KERR_NO_MEMORY, KERR_NOT_FOUND,
    KERR_NOT_SUPPORTED, KERR_OVERFLOW, KERR_PERMISSION_DENIED,
};
#[allow(dead_code)]
// the whole contract is kept identical to the store copy, client-side items included
mod ipc;
use ipc::{
    CLIENT_SID, DL_DIR, FINISHED, KERR_CORRUPT, MAX_POST, MAX_REPLY, ORIGIN, allowed, allowed_post,
    http_error, op,
};

#[cfg(target_os = "symbian")]
e32::main!(main);

/// aws-lc probes the CPU only on Linux and the BSDs: here it runs its portable C code (as neoget, webengine).
#[cfg(target_os = "symbian")]
#[unsafe(no_mangle)]
extern "C" fn aws_lc_0_46_0_OPENSSL_cpuid_setup() {}

/// Any transport failure (DNS, TLS, a dropped connection, a short body): `KErrDisconnected`.
const KERR_DISCONNECTED: i32 = -36;
const KERR_DISK_FULL: i32 = -26;
const GET_THREADS: usize = 2;
/// A worker's stack, TLS included (as NEOWEBE's download threads).
const STACK: usize = 256 * 1024;
const MAX_REDIRECTS: u32 = 5;
const WATCH_EVERY: Duration = Duration::from_millis(250);
const CHUNK: usize = 64 * 1024; // 64 KB RFile writes (1 KB ones cost ~13 ms each, neoget)

type Response = ureq::http::Response<ureq::Body>;

fn agent() -> ureq::Agent {
    // P.I.P.S. sockets take no TCP_NODELAY or timeouts (ENOPROTOOPT): ureq sets neither (as neoget).
    // shortcut: no connection reuse (as neoget and NEOWEBE), each GET pays a TLS handshake; pool if pages load slowly
    ureq::Agent::config_builder()
        .no_delay(false)
        .max_idle_connections(0)
        .max_redirects(0)
        .http_status_as_error(false)
        .build()
        .new_agent()
}

fn net_err(e: ureq::Error) -> i32 {
    match e {
        ureq::Error::StatusCode(s) => http_error(s),
        ureq::Error::BodyExceedsLimit(_) => KERR_NO_MEMORY,
        e => {
            println!("storeget: {e}");
            KERR_DISCONNECTED
        }
    }
}

fn io_err(e: std::io::Error) -> i32 {
    if e.kind() == ErrorKind::StorageFull {
        KERR_DISK_FULL
    } else {
        KERR_GENERAL
    }
}

fn header<'a>(resp: &'a Response, name: &str) -> Option<&'a str> {
    resp.headers().get(name).and_then(|v| v.to_str().ok())
}

/// Where a redirect's `Location` goes, if it stays a store URL.
fn redirect(location: &str) -> Option<String> {
    let url = match location.strip_prefix('/') {
        Some(path) if !path.starts_with('/') => format!("{ORIGIN}{path}"),
        _ => location.to_string(),
    };
    allowed(&url).then_some(url)
}

/// GET `url` (from byte `from` with `Range`), following redirects that stay under [`ORIGIN`]: the reply, any status.
fn call(agent: &ureq::Agent, url: &str, from: u64) -> Result<Response, i32> {
    let mut url = url.to_string();
    let mut hops = 0;
    loop {
        let mut req = agent.get(&url).header("User-Agent", "storeget");
        if from > 0 {
            req = req.header("Range", &format!("bytes={from}-"));
        }
        let resp = req.call().map_err(net_err)?;
        let status = resp.status().as_u16();
        if !resp.status().is_redirection() {
            return Ok(resp);
        }
        hops += 1;
        url = header(&resp, "location")
            .and_then(redirect)
            .filter(|_| hops <= MAX_REDIRECTS)
            .ok_or(http_error(status))?;
    }
}

/// Slot 2's lines: `x-neo-sig`, `etag` and `date` (NEOSTORE's clock for signed ratings), when the reply has them.
fn header_lines(sig: Option<&str>, etag: Option<&str>, date: Option<&str>) -> String {
    [("x-neo-sig", sig), ("etag", etag), ("date", date)]
        .into_iter()
        .filter_map(|(name, v)| v.map(|v| format!("{name}: {v}\n")))
        .collect()
}

/// WATCH's text.
fn progress_text(done: u64, total: u64, path: Option<&str>) -> String {
    let path = path.map(|p| format!("path={p}\n")).unwrap_or_default();
    format!("done={done}\ntotal={total}\n{path}")
}

/// A GET's body and slot 2's lines.
struct Fetched {
    body: Vec<u8>,
    headers: String,
}

fn fetch(agent: &ureq::Agent, url: &str) -> Result<Fetched, i32> {
    let mut resp = call(agent, url, 0)?;
    let status = resp.status().as_u16();
    if status != 200 {
        return Err(http_error(status));
    }
    let headers = header_lines(
        header(&resp, "x-neo-sig"),
        header(&resp, "etag"),
        header(&resp, "date"),
    );
    // shortcut: ureq's 10 MB body limit (KErrNoMemory past it); the index and images are far smaller
    let body = resp.body_mut().read_to_vec().map_err(net_err)?;
    Ok(Fetched { body, headers })
}

enum Reply {
    Body(Fetched),
    /// Slot 2's text for `KErrOverflow`: `need: N` and the headers.
    Need(String),
}

/// The one body a GET could not hand over (slot 1 too small), kept for its retry.
#[derive(Default)]
struct Kept(Mutex<Option<(String, Fetched)>>);

impl Kept {
    /// GET `url` into a slot of `max` bytes: the body kept for `url` if there is one, else `fetch`'s.
    fn get(
        &self,
        url: &str,
        max: usize,
        fetch: impl FnOnce() -> Result<Fetched, i32>,
    ) -> Result<Reply, i32> {
        let kept = {
            let mut k = self.0.lock().unwrap();
            if k.as_ref().is_some_and(|(u, _)| u == url) {
                k.take()
            } else {
                None
            }
        };
        let f = match kept {
            Some((_, f)) => f,
            None => fetch()?,
        };
        if f.body.len() <= max {
            return Ok(Reply::Body(f));
        }
        let need = format!("need: {}\n{}", f.body.len(), f.headers);
        *self.0.lock().unwrap() = Some((url.to_string(), f));
        Ok(Reply::Need(need))
    }
}

/// Slot 0's URL, if it is a store URL.
fn read_url(m: &Message) -> Result<String, i32> {
    let url = String::from_utf8(m.read8_vec(0)?).map_err(|_| KERR_ARGUMENT)?;
    if allowed(&url) {
        Ok(url)
    } else {
        Err(KERR_PERMISSION_DENIED)
    }
}

fn get(agent: &ureq::Agent, kept: &Kept, m: &Message) -> Result<i32, i32> {
    let url = read_url(m)?;
    match kept.get(&url, m.des_max_len(1)?, || fetch(agent, &url))? {
        Reply::Body(f) => {
            m.write8(1, &f.body, 0)?;
            m.write8(2, f.headers.as_bytes(), 0)?;
            Ok(f.body.len() as i32)
        }
        Reply::Need(text) => {
            m.write8(2, text.as_bytes(), 0)?;
            Ok(KERR_OVERFLOW)
        }
    }
}

/// POST slot 1's JSON to slot 0's rating or reports URL: for a 2xx reply 0 (POST) or the reply's length, written
/// to slot 2 (POST_REPLY); else its [`http_error`].
fn post(agent: &ureq::Agent, m: &Message) -> Result<i32, i32> {
    let url = String::from_utf8(m.read8_vec(0)?).map_err(|_| KERR_ARGUMENT)?;
    if !allowed_post(&url) {
        return Err(KERR_PERMISSION_DENIED);
    }
    let body = m.read8_vec(1)?;
    if body.len() > MAX_POST {
        return Err(KERR_ARGUMENT);
    }
    let mut resp = agent
        .post(&url)
        .header("User-Agent", "storeget")
        .header("Content-Type", "application/json")
        .send(&body[..])
        .map_err(net_err)?;
    let status = resp.status();
    if !status.is_success() {
        return Err(http_error(status.as_u16()));
    }
    if m.function() != op::POST_REPLY {
        return Ok(0);
    }
    let max = m.des_max_len(2)?.min(MAX_REPLY);
    let reply = resp
        .body_mut()
        .with_config()
        .limit(max as u64)
        .read_to_vec()
        .map_err(|e| match e {
            ureq::Error::BodyExceedsLimit(_) => KERR_OVERFLOW,
            e => net_err(e),
        })?;
    m.write8(2, &reply, 0)?;
    Ok(reply.len() as i32)
}

/// The GET threads: they take GET and POST messages from the returned queue.
fn get_threads(agent: &ureq::Agent) -> Sender<Message> {
    let (tx, rx) = channel::<Message>();
    let rx = Arc::new(Mutex::new(rx));
    let kept = Arc::new(Kept::default());
    for _ in 0..GET_THREADS {
        let (rx, kept, agent) = (rx.clone(), kept.clone(), agent.clone());
        let _ = std::thread::Builder::new()
            .name("storeget-get".into())
            .stack_size(STACK)
            .spawn(move || {
                loop {
                    let m = rx.lock().unwrap().recv();
                    let Ok(m) = m else { break };
                    let r = if matches!(m.function(), op::POST | op::POST_REPLY) {
                        post(&agent, &m)
                    } else {
                        get(&agent, &kept, &m)
                    };
                    m.complete(r.unwrap_or_else(|e| e));
                }
            });
    }
    tx
}

/// How a download goes on from a `.part` of `have` bytes, after its reply.
#[derive(Debug, PartialEq)]
enum Resume {
    /// Write the body from this offset (0: truncate the part).
    From(u64),
    /// The part is not a prefix of this file: ask for all of it.
    Again,
    Fail(i32),
}

fn resume(have: u64, status: u16, content_range: Option<&str>) -> Resume {
    match status {
        200 => Resume::From(0),
        206 if have > 0
            && content_range.is_some_and(|r| r.starts_with(&format!("bytes {have}-"))) =>
        {
            Resume::From(have)
        }
        206 | 416 if have > 0 => Resume::Again,
        s => Resume::Fail(http_error(s)),
    }
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn is_sha256(s: &str) -> bool {
    s.len() == 64
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn sha256_file(path: &str) -> std::io::Result<String> {
    let mut f = std::fs::File::open(path)?;
    let mut ctx = aws_lc_rs::digest::Context::new(&aws_lc_rs::digest::SHA256);
    let mut buf = vec![0u8; CHUNK];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        ctx.update(&buf[..n]);
    }
    Ok(hex(ctx.finish().as_ref()))
}

/// A download, shared by the server and its thread.
struct Job {
    sha: String,
    url: String,
    st: Mutex<JobState>,
}

#[derive(Default)]
struct JobState {
    done: u64,
    total: u64,
    /// FINISHED or the error, once the thread is done
    end: Option<i32>,
    cancel: bool,
    /// the held WATCH and its session
    watch: Option<(u32, Message)>,
    /// progress since the last WATCH reply, and when that was
    changed: bool,
    told: Option<Instant>,
}

impl Job {
    /// The thread's progress; true once CANCEL asked it to stop.
    fn progress(&self, done: u64, total: u64) -> bool {
        let mut st = self.st.lock().unwrap();
        if (st.done, st.total) != (done, total) {
            (st.done, st.total, st.changed) = (done, total, true);
        }
        self.tell(&mut st);
        st.cancel
    }

    fn end(&self, code: i32) {
        let mut st = self.st.lock().unwrap();
        st.end = Some(code);
        self.tell(&mut st);
    }

    fn watch(&self, session: u32, m: Message) {
        let mut st = self.st.lock().unwrap();
        if st.watch.is_some() {
            return m.complete(KERR_IN_USE);
        }
        st.watch = Some((session, m));
        self.tell(&mut st);
    }

    /// Complete the held WATCH if there is news: the end, or progress at most every [`WATCH_EVERY`].
    fn tell(&self, st: &mut JobState) {
        let due =
            st.end.is_some() || (st.changed && st.told.is_none_or(|t| t.elapsed() >= WATCH_EVERY));
        if !due {
            return;
        }
        let Some((_, m)) = st.watch.take() else {
            return;
        };
        (st.told, st.changed) = (Some(Instant::now()), false);
        let path = (st.end == Some(FINISHED)).then(|| format!("{DL_DIR}{}.pkg", self.sha));
        let text = progress_text(st.done, st.total, path.as_deref());
        let r = match m.write8(1, text.as_bytes(), 0) {
            Ok(()) => st.end.unwrap_or(0),
            Err(e) => e,
        };
        m.complete(r);
    }
}

/// The download thread's work: FINISHED, or the error.
fn run(job: &Job, agent: &ureq::Agent) -> Result<i32, i32> {
    let dir = DL_DIR.replace('\\', "/"); // std's paths split on '/'
    let (pkg, part) = (
        format!("{dir}{}.pkg", job.sha),
        format!("{dir}{}.part", job.sha),
    );
    if let Ok(meta) = std::fs::metadata(&pkg) {
        if sha256_file(&pkg).is_ok_and(|h| h == job.sha) {
            job.progress(meta.len(), meta.len());
            return Ok(FINISHED);
        }
        let _ = std::fs::remove_file(&pkg);
    }
    std::fs::create_dir_all(&dir).map_err(io_err)?;
    let mut have = std::fs::metadata(&part).map_or(0, |m| m.len());
    let resp = loop {
        let resp = call(agent, &job.url, have)?;
        match resume(have, resp.status().as_u16(), header(&resp, "content-range")) {
            Resume::From(at) => {
                have = at;
                break resp;
            }
            Resume::Again => have = 0,
            Resume::Fail(e) => return Err(e),
        }
    };
    let len: Option<u64> = header(&resp, "content-length").and_then(|v| v.parse().ok());
    let total = len.map_or(0, |l| have + l);
    let file = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .append(have > 0)
        .truncate(have == 0)
        .open(&part)
        .map_err(io_err)?;
    // dropped (flushed) on every return: the part keeps what came, for a resume
    let mut w = BufWriter::with_capacity(CHUNK, file);
    let mut body = resp.into_body().into_reader();
    let mut buf = vec![0u8; CHUNK];
    let mut done = have;
    loop {
        if job.progress(done, total) {
            return Err(KERR_CANCEL);
        }
        let n = body.read(&mut buf).map_err(|_| KERR_DISCONNECTED)?;
        if n == 0 {
            break;
        }
        w.write_all(&buf[..n]).map_err(io_err)?;
        done += n as u64;
    }
    w.flush().map_err(io_err)?;
    drop(w);
    if total > 0 && done != total {
        return Err(KERR_DISCONNECTED);
    }
    if sha256_file(&part).map_err(io_err)? != job.sha {
        let _ = std::fs::remove_file(&part);
        return Err(KERR_CORRUPT);
    }
    let _ = std::fs::remove_file(&pkg); // rename onto an existing file fails on Symbian
    std::fs::rename(&part, &pkg).map_err(io_err)?;
    job.progress(done, done);
    Ok(FINISHED)
}

struct StoreGet {
    agent: ureq::Agent,
    gets: Sender<Message>,
    jobs: HashMap<i32, Arc<Job>>,
    next_job: i32,
    next_session: u32,
    sessions: u32,
}

impl StoreGet {
    fn download(&mut self, m: &Message) -> Result<i32, i32> {
        let url = read_url(m)?;
        let sha = String::from_utf8(m.read8_vec(1)?)
            .map_err(|_| KERR_ARGUMENT)?
            .to_ascii_lowercase();
        if !is_sha256(&sha) {
            return Err(KERR_ARGUMENT);
        }
        // one thread per file: the running job for this sha256 goes on (a CANCEL before is undone)
        for (&id, job) in &self.jobs {
            let mut st = job.st.lock().unwrap();
            if job.sha == sha && st.end.is_none() {
                st.cancel = false;
                return Ok(id);
            }
        }
        let job = Arc::new(Job {
            sha,
            url,
            st: Mutex::default(),
        });
        let (j, agent) = (job.clone(), self.agent.clone());
        std::thread::Builder::new()
            .name("storeget-dl".into())
            .stack_size(STACK)
            .spawn(move || j.end(run(&j, &agent).unwrap_or_else(|e| e)))
            .map_err(|_| KERR_NO_MEMORY)?;
        self.next_job += 1;
        self.jobs.insert(self.next_job, job);
        Ok(self.next_job)
    }
}

impl Service for StoreGet {
    type Session = u32;

    fn connect(&mut self, _: TVersion) -> Result<u32, i32> {
        Err(KERR_PERMISSION_DENIED) // connect_from decides
    }

    fn connect_from(&mut self, v: TVersion, sid: u32) -> Result<u32, i32> {
        if sid != CLIENT_SID {
            return Err(KERR_PERMISSION_DENIED);
        }
        if v.major != ipc::VERSION.0 {
            return Err(KERR_NOT_SUPPORTED);
        }
        self.sessions += 1;
        self.next_session += 1;
        Ok(self.next_session)
    }

    fn message(&mut self, session: &mut u32, m: Message) {
        let job = || self.jobs.get(&m.int(0)).cloned();
        match m.function() {
            op::GET | op::POST | op::POST_REPLY => {
                if let Err(e) = self.gets.send(m) {
                    e.0.complete(KERR_NO_MEMORY);
                }
            }
            op::DOWNLOAD => {
                let r = self.download(&m);
                m.complete(r.unwrap_or_else(|e| e));
            }
            op::WATCH => match job() {
                Some(j) => j.watch(*session, m),
                None => m.complete(KERR_NOT_FOUND),
            },
            op::CANCEL => match job() {
                Some(j) => {
                    j.st.lock().unwrap().cancel = true;
                    m.complete(0);
                }
                None => m.complete(KERR_NOT_FOUND),
            },
            _ => m.complete(KERR_NOT_SUPPORTED),
        }
    }

    fn disconnect(&mut self, session: u32) -> ControlFlow<()> {
        for job in self.jobs.values() {
            let mut st = job.st.lock().unwrap();
            if st.watch.as_ref().is_some_and(|(s, _)| *s == session) {
                st.watch.take().unwrap().1.complete(KERR_CANCEL);
            }
        }
        self.sessions -= 1;
        // shortcut: a download running at the last close keeps STOREGET until a later client's last close; end it
        // from the download thread if idle STOREGETs linger
        let running = self
            .jobs
            .values()
            .any(|j| j.st.lock().unwrap().end.is_none());
        if self.sessions == 0 && !running {
            ControlFlow::Break(())
        } else {
            ControlFlow::Continue(())
        }
    }
}

pub fn main() -> i32 {
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    let server = match Server::create(ipc::NAME) {
        Ok(s) => s,
        Err(e) => {
            println!("storeget: server: {e}");
            return 1;
        }
    };
    e32::process::rendezvous(0); // NEOSTORE, waiting to connect, may go on
    let agent = agent();
    let mut svc = StoreGet {
        gets: get_threads(&agent),
        agent,
        jobs: HashMap::new(),
        next_job: 0,
        next_session: 0,
        sessions: 0,
    };
    let r = e32::rt::block_on(e32::server::serve(&server, &mut svc));
    println!("storeget: server ended: {r:?}");
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resumes() {
        let r = Some("bytes 100-199/200");
        assert_eq!(resume(100, 206, r), Resume::From(100));
        assert_eq!(resume(100, 200, None), Resume::From(0)); // a 200 to a Range starts again
        assert_eq!(resume(0, 200, None), Resume::From(0));
        assert_eq!(resume(50, 206, r), Resume::Again); // another range
        assert_eq!(resume(100, 416, None), Resume::Again);
        assert_eq!(resume(0, 416, None), Resume::Fail(-1416));
        assert_eq!(resume(0, 206, r), Resume::Fail(-1206));
        assert_eq!(resume(100, 404, None), Resume::Fail(-1404));
    }

    #[test]
    fn redirects_stay_in_the_store() {
        assert_eq!(
            redirect("/dl/ab").as_deref(),
            Some("https://store.neosymbian.org/dl/ab")
        );
        assert_eq!(
            redirect("https://store.neosymbian.org/x").as_deref(),
            Some("https://store.neosymbian.org/x")
        );
        assert_eq!(redirect("//evil.example/x"), None);
        assert_eq!(redirect("https://evil.example/x"), None);
        assert_eq!(redirect("http://store.neosymbian.org/x"), None);
        assert_eq!(redirect("/../x"), None);
    }

    #[test]
    fn texts() {
        assert_eq!(
            header_lines(Some("abc"), Some("\"e1\""), None),
            "x-neo-sig: abc\netag: \"e1\"\n"
        );
        assert_eq!(header_lines(None, Some("e"), None), "etag: e\n");
        assert_eq!(header_lines(None, None, None), "");
        assert_eq!(
            header_lines(None, None, Some("Wed, 16 Dec 2026 10:24:00 GMT")),
            "date: Wed, 16 Dec 2026 10:24:00 GMT\n"
        );
        assert_eq!(progress_text(5, 10, None), "done=5\ntotal=10\n");
        assert_eq!(
            progress_text(10, 10, Some("C:\\private\\e0009004\\dl\\a.pkg")),
            "done=10\ntotal=10\npath=C:\\private\\e0009004\\dl\\a.pkg\n"
        );
    }

    #[test]
    fn a_body_too_big_is_kept_for_the_retry() {
        let kept = Kept::default();
        let url = "https://store.neosymbian.org/v1/index";
        let fetched = || {
            Ok(Fetched {
                body: b"12345".to_vec(),
                headers: "etag: e\n".into(),
            })
        };
        let Ok(Reply::Need(t)) = kept.get(url, 4, fetched) else {
            panic!("no need")
        };
        assert_eq!(t, "need: 5\netag: e\n");
        // the retry comes from memory
        let Ok(Reply::Body(f)) = kept.get(url, 5, || panic!("fetched again")) else {
            panic!("no body")
        };
        assert_eq!(f.body, b"12345");
        // and only once
        let Ok(Reply::Body(_)) = kept.get(url, 5, fetched) else {
            panic!("no body")
        };
        // another URL doesn't take it
        let _ = kept.get(url, 1, fetched);
        assert!(matches!(
            kept.get("https://store.neosymbian.org/v1/x", 9, || Err(-1404)),
            Err(-1404)
        ));
        assert!(matches!(
            kept.get(url, 9, || panic!("fetched again")),
            Ok(Reply::Body(_))
        ));
    }

    #[test]
    fn sha256s() {
        let path = std::env::temp_dir().join(format!("storeget-test-{}", std::process::id()));
        std::fs::write(&path, b"abc").unwrap();
        let h = sha256_file(path.to_str().unwrap()).unwrap();
        let _ = std::fs::remove_file(&path);
        assert_eq!(
            h,
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert!(is_sha256(&h));
        assert!(!is_sha256(&h.to_uppercase()));
        assert!(!is_sha256(&h[1..]));
        assert!(!is_sha256(&format!("../{}", &h[3..])));
    }
}
