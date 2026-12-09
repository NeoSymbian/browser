// SPDX-License-Identifier: Apache-2.0
//! Sign-ins on the engine's side (B11, browser WB8e): the page script that reports a sent sign-in form, the password
//! store in the engine's private folder (format: `neoweb_core::passwords`), and the fill into a sign-in form.
//!
//! The store is only read and written while `PASSWORDS_ENABLED` is on (on since WB9, not encrypted yet); off, the
//! script reports the user name alone and nothing is filled.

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

fn load() -> Passwords {
    std::fs::read_to_string(PATH)
        .map(|t| Passwords::decode(&t))
        .unwrap_or_default()
}

/// `login` is already in the store as it is: no Save password offer.
pub fn known(login: &Login) -> bool {
    PASSWORDS_ENABLED && load().has(login)
}

/// Save password's Save: keep `login` (an empty password, from a store that was off, is not kept).
pub fn save(login: Login) {
    if !PASSWORDS_ENABLED || login.password.is_empty() {
        return;
    }
    let site = login.site.clone();
    let mut p = load();
    p.save(login);
    match std::fs::write(PATH, p.encode()) {
        Ok(()) => println!("neowebe: password saved for {site}"),
        Err(e) => println!("neowebe: password store {PATH}: {e}"),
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
    let p = load();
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
