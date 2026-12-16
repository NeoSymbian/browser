// SPDX-License-Identifier: Apache-2.0
//! Sign-ins on the engine's side (B11, browser WB8e): the page script that reports a sent sign-in form, the password
//! store in the engine's private folder (format: `neoweb_core::passwords`), and the fill into a sign-in form.
//!
//! The store is only read and written while `PASSWORDS_ENABLED` is on (on since WB9); off, the script reports the user
//! name alone and nothing is filled. Since WB10e the file is sealed by KEYSTORE.EXE ([`keystore`]): a plain store from
//! before is sealed in its place when first read, and without the key store nothing is saved.

use neoweb_core::passwords::{Login, PASSWORDS_ENABLED, PATH, Passwords};
use servo::WebView;

/// The start of the console line [`script`] writes.
pub const MARK: &str = "neoweb:login ";

/// Run in every page: a form sent with a password reports its user name and, with the store enabled, its password,
/// for Save password (br2-login-save). Both are base64 (`MARK USER PASSWORD`): the console formats `%` sequences.
pub fn script() -> String {
    r#"addEventListener('submit', e => {
  const f = e.target, pw = f.querySelector && f.querySelector('input[type=password]');
  if (!pw || !pw.value || e.defaultPrevented) return;
  const u = [...f.querySelectorAll('input')].find(i => i !== pw && /^(text|email|tel|)$/.test(i.type) && i.value);
  const b = s => btoa(unescape(encodeURIComponent(s)));
  console.log('neoweb:login ' + b(u ? u.value : '') + ' ' + (SEND_PW ? b(pw.value) : ''));
}, true);"#
        .replace("SEND_PW", if PASSWORDS_ENABLED { "true" } else { "false" })
}

/// The store; an error when it is there but can't be opened (then nothing may overwrite it).
fn load() -> Result<Passwords, String> {
    let bytes = match std::fs::read(PATH) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Passwords::default()),
        Err(e) => return Err(format!("{PATH}: {e}")),
    };
    if bytes.starts_with(keystore::MAGIC) {
        let plain = keystore::unseal(&bytes).map_err(|e| format!("unseal: {e}"))?;
        return Ok(Passwords::decode(&String::from_utf8_lossy(&plain)));
    }
    // a plain store from before WB10e: sealed in its place (it stays plain only while there is no key store)
    let p = Passwords::decode(&String::from_utf8_lossy(&bytes));
    match store(&p) {
        Ok(()) => println!("neowebe: password store sealed"),
        Err(e) => println!("neowebe: password store not sealed ({e})"),
    }
    Ok(p)
}

fn store(p: &Passwords) -> Result<(), String> {
    let blob = keystore::seal(p.encode().as_bytes()).map_err(|e| format!("seal: {e}"))?;
    std::fs::write(PATH, blob).map_err(|e| format!("{PATH}: {e}"))
}

fn load_or_log() -> Passwords {
    load().unwrap_or_else(|e| {
        println!("neowebe: password store {e}");
        Passwords::default()
    })
}

/// `login` is already in the store as it is: no Save password offer.
pub fn known(login: &Login) -> bool {
    PASSWORDS_ENABLED && load_or_log().has(login)
}

/// Save password's Save: keep `login` (an empty password, from a store that was off, is not kept).
pub fn save(login: Login) {
    if !PASSWORDS_ENABLED || login.password.is_empty() {
        return;
    }
    let site = login.site.clone();
    match load().and_then(|mut p| {
        p.save(login);
        store(&p)
    }) {
        Ok(()) => println!("neowebe: password saved for {site}"),
        Err(e) => println!("neowebe: password not saved, store {e}"),
    }
}

/// The script that fills the focused sign-in form of `view` with its site's saved sign-in: only on https pages, only
/// empty fields, in the top document (a field in a frame is the frame's own page).
pub fn fill_script(view: &WebView) -> Option<String> {
    if !PASSWORDS_ENABLED {
        return None;
    }
    let url = view.url()?;
    if url.scheme() != "https" {
        return None;
    }
    let p = load_or_log();
    let login = p.for_site(url.host_str()?)?;
    Some(format!(
        r#"((u, p) => {{
  const a = document.activeElement;
  if (!a || a.tagName != 'INPUT') return;
  const f = a.form || document, pw = f.querySelector('input[type=password]');
  if (!pw) return;
  const user = [...f.querySelectorAll('input')].find(i => i !== pw && /^(text|email|tel|)$/.test(i.type));
  const set = (i, v) => {{ i.value = v; i.dispatchEvent(new Event('input', {{bubbles: true}})); i.dispatchEvent(new Event('change', {{bubbles: true}})); }};
  if (user && !user.value && u) set(user, u);
  if (!pw.value) set(pw, p);
}})({}, {})"#,
        crate::serve::js_str(&login.user),
        crate::serve::js_str(&login.password)
    ))
}

/// NeoKeyStore's client (neohw `crates/keystore-ipc`, which this mirrors: that crate's e32 is another revision).
/// KEYSTORE.EXE seals with the device key for this process alone (its SID is the blob's associated data); a session
/// per call, started on demand.
mod keystore {
    use e32::ipc::{Session, TIpcArgs, TVersion};
    use e32::process::Process;
    use e32::sys::{TPtr8, TPtrC8, err};
    use std::time::{Duration, Instant};

    const NAME: &str = "!NeoKeyStore";
    /// KEYSTORE.EXE's SID: only the real server gets the store
    const UID: u32 = 0xE000_3006;
    const SEAL: i32 = 1;
    const UNSEAL: i32 = 2;
    /// a blob's start, nonce and tag
    pub const MAGIC: &[u8] = b"NKS1";
    const OVERHEAD: usize = 4 + 12 + 16;

    fn connect() -> Result<Session, i32> {
        let v = TVersion {
            major: 1,
            minor: 0,
            build: 0,
        };
        let mut started: Option<Instant> = None;
        loop {
            match Session::connect_checked(NAME, v, UID) {
                Ok(s) => return Ok(s),
                Err(err::KERR_NOT_FOUND) => match started {
                    None => {
                        Process::spawn("KEYSTORE.EXE", "")?.resume();
                        started = Some(Instant::now());
                    }
                    Some(t) if t.elapsed() < Duration::from_secs(5) => {
                        std::thread::sleep(Duration::from_millis(20))
                    }
                    Some(_) => return Err(err::KERR_NOT_FOUND),
                },
                Err(e) => return Err(e),
            }
        }
    }

    fn call(function: i32, input: &[u8], out_len: usize) -> Result<Vec<u8>, i32> {
        let s = connect()?;
        let i = TPtrC8::new(input);
        let mut out = vec![0u8; out_len];
        let mut o = TPtr8::new(&mut out);
        let mut a = TIpcArgs::new();
        a.desc8(0, &i).des8(1, &mut o);
        s.send_receive(function, &a)?;
        let n = o.len();
        out.truncate(n);
        Ok(out)
    }

    pub fn seal(plain: &[u8]) -> Result<Vec<u8>, i32> {
        call(SEAL, plain, plain.len() + OVERHEAD)
    }

    pub fn unseal(blob: &[u8]) -> Result<Vec<u8>, i32> {
        call(UNSEAL, blob, blob.len())
    }
}
