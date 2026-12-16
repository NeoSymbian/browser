// SPDX-License-Identifier: Apache-2.0
//! The password store (B11, browser WB8e): saved sign-ins, one per site and user name, in the engine's private
//! folder (NEOWEBE's [`PATH`]: only the engine reads it). Saved from the `br2-login-save` sheet's Save, filled into
//! the site's sign-in form when the user touches one of its fields.
//!
//! The file: one record per sign-in, `site \t user \t password` (library's escaped tab-separated lines), the most
//! recently saved last; on the phone this text is sealed by KEYSTORE.EXE (WB10e, the engine's `logins.rs`).

use alloc::string::String;
use alloc::vec::Vec;

use crate::library::{line, records};

/// Save is on (the owner, 2026-12-09, WB9): the store is in the engine's data-caged folder, sealed since WB10e by
/// KEYSTORE.EXE's device key (AES-256-GCM, shared with the Wi-Fi keys). Off, the engine neither captures nor fills
/// passwords.
pub const PASSWORDS_ENABLED: bool = true;

/// The store, in NEOWEBE's data cage (SID 0xE0007008).
pub const PATH: &str = "C:/Private/e0007008/passwords";

/// One saved sign-in. `site` is the page's host (`github.com`, `accounts.google.com`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Login {
    pub site: String,
    pub user: String,
    pub password: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Passwords {
    list: Vec<Login>,
}

impl Passwords {
    /// The records of `text`; damaged lines are skipped.
    pub fn decode(text: &str) -> Self {
        let list = records(text)
            .filter_map(|r| match <[String; 3]>::try_from(r) {
                Ok([site, user, password]) if !site.is_empty() && !password.is_empty() => {
                    Some(Login {
                        site,
                        user,
                        password,
                    })
                }
                _ => None,
            })
            .collect();
        Self { list }
    }

    pub fn encode(&self) -> String {
        let mut out = String::new();
        for l in &self.list {
            line(&mut out, &[&l.site, &l.user, &l.password]);
        }
        out
    }

    /// Save `login`: it replaces the site's entry for the same user and becomes the site's latest.
    pub fn save(&mut self, login: Login) {
        self.list
            .retain(|l| !(l.site == login.site && l.user == login.user));
        self.list.push(login);
    }

    /// `login` is already saved as it is (no Save password offer for it).
    pub fn has(&self, login: &Login) -> bool {
        self.list.contains(login)
    }

    /// The site's most recently saved sign-in.
    pub fn for_site(&self, site: &str) -> Option<&Login> {
        self.list.iter().rev().find(|l| l.site == site)
    }

    /// Forget every sign-in of `site` (Clear site data).
    pub fn forget_site(&mut self, site: &str) {
        self.list.retain(|l| l.site != site);
    }

    pub fn is_empty(&self) -> bool {
        self.list.is_empty()
    }
}

/// The engine's login report after its mark: `USER PASSWORD`, each base64 of UTF-8 (the console formats `%`
/// sequences, base64 has none); the password is empty unless the store is enabled. `None` for a damaged report.
pub fn parse_report(rest: &str) -> Option<(String, String)> {
    let (user, password) = rest.split_once(' ')?;
    let text = |b64: &str| String::from_utf8(crate::safety::base64(b64)?).ok();
    Some((text(user)?, text(password)?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::string::ToString;

    fn login(site: &str, user: &str, password: &str) -> Login {
        Login {
            site: site.to_string(),
            user: user.to_string(),
            password: password.to_string(),
        }
    }

    #[test]
    fn saves_replaces_and_round_trips() {
        let mut p = Passwords::default();
        p.save(login("github.com", "ava", "one"));
        p.save(login(
            "accounts.google.com",
            "ava@example.org",
            "tab\there\\n",
        ));
        p.save(login("github.com", "bob", "two"));
        assert_eq!(p.for_site("github.com").unwrap().user, "bob");
        p.save(login("github.com", "ava", "three")); // the same user again: replaced, now the latest
        assert_eq!(
            p.for_site("github.com"),
            Some(&login("github.com", "ava", "three"))
        );
        assert!(p.has(&login("github.com", "ava", "three")));
        assert!(!p.has(&login("github.com", "ava", "one")));
        let back = Passwords::decode(&p.encode());
        assert_eq!(back, p);
        assert_eq!(
            back.for_site("accounts.google.com").unwrap().password,
            "tab\there\\n"
        );
        p.forget_site("github.com");
        assert!(p.for_site("github.com").is_none());
        assert!(p.for_site("example.org").is_none());
    }

    #[test]
    fn reports() {
        // btoa(unescape(encodeURIComponent("ava@example.org"))), btoa("50%%off") and an empty password
        assert_eq!(
            parse_report("YXZhQGV4YW1wbGUub3Jn NTAlJW9mZg=="),
            Some(("ava@example.org".to_string(), "50%%off".to_string()))
        );
        assert_eq!(
            parse_report("0JDQstCw "),
            Some(("Ава".to_string(), String::new()))
        );
        assert_eq!(parse_report("no-space"), None);
        assert_eq!(parse_report("*** x"), None);
    }

    #[test]
    fn damaged_lines_are_skipped() {
        let p =
            Passwords::decode("github.com\tava\n\tnobody\tpw\nexample.org\tx\t\nok.org\tu\tp\n");
        assert_eq!(p.encode(), "ok.org\tu\tp\n");
    }
}
