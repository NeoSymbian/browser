// SPDX-License-Identifier: Apache-2.0
//! The address bar's text (`br2-address`): an address or a search (B09: DuckDuckGo), and the suggestions under it.

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use crate::library::Bookmark;

/// Where typed text goes: an address as typed (with https:// added), else a DuckDuckGo search.
pub fn parse(text: &str) -> String {
    let t = text.trim();
    if ["file:", "neo:"].iter().any(|s| t.starts_with(s)) {
        return t.into();
    }
    if let Some(rest) = t
        .strip_prefix("https://")
        .or_else(|| t.strip_prefix("http://"))
    {
        // the engine refuses what it can't parse ("not an address" ends its session): a bad host or port is a search
        return if authority_ok(rest) && !t.contains(char::is_whitespace) {
            t.into()
        } else {
            search(t)
        };
    }
    let host = t.split('/').next().unwrap_or("");
    if !t.contains(char::is_whitespace)
        && (host.contains('.') || host == "localhost" || host.starts_with("localhost:"))
    {
        return format!("https://{t}");
    }
    search(t)
}

/// An address's authority (up to the path) as a URL parser takes it: a host, and a port of digits up to 65535 if any.
fn authority_ok(rest: &str) -> bool {
    let auth = rest.split(['/', '?', '#']).next().unwrap_or("");
    let host_port = auth.rsplit('@').next().unwrap_or("");
    let (host, port) = match host_port.strip_prefix('[') {
        // [IPv6]:port
        Some(v6) => match v6.split_once(']') {
            Some((h, p)) => (h, p.strip_prefix(':')),
            None => return false,
        },
        None => match host_port.rsplit_once(':') {
            Some((h, p)) => (h, Some(p)),
            None => (host_port, None),
        },
    };
    let bracketed = host_port.starts_with('[');
    !host.is_empty()
        && (bracketed || !host.contains(':'))
        && port.is_none_or(|p| {
            p.is_empty()
                || (p.len() <= 5
                    && p.bytes().all(|b| b.is_ascii_digit())
                    && p.parse::<u32>().is_ok_and(|n| n <= 65535))
        })
}

/// The web search for `text` (the "Search for …" row), whatever it looks like.
pub fn search(text: &str) -> String {
    format!("https://duckduckgo.com/?q={}", encode(text.trim()))
}

/// Percent-encoding for a query value: unreserved bytes stay, a space is '+'.
pub(crate) fn encode(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                out.push(b as char)
            }
            b' ' => out.push('+'),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// A row under the address bar while editing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Suggestion {
    /// a page visited: (title, address)
    History(String, String),
    /// a bookmark: (title, address)
    Bookmark(String, String),
    /// the last row: search the web for the text
    Search(String),
}

/// The rows for `text`: up to 3 visited pages (newest first), then up to 2 bookmarks, whose title or address contains
/// it (any case), then "Search for …". `visited` is (title, address), oldest first ([`History::pairs`]).
///
/// [`History::pairs`]: crate::library::History::pairs
pub fn suggest(
    text: &str,
    visited: &[(String, String)],
    bookmarks: &[Bookmark],
) -> Vec<Suggestion> {
    let t = text.trim().to_lowercase();
    let matches = |title: &str, url: &str| {
        !t.is_empty() && (title.to_lowercase().contains(&t) || url.to_lowercase().contains(&t))
    };
    let hit = |(title, url): &&(String, String)| matches(title, url);
    let mut out: Vec<Suggestion> = Vec::new();
    for (title, url) in visited.iter().rev().filter(hit) {
        if out.len() == 3 {
            break;
        }
        if !out
            .iter()
            .any(|s| matches!(s, Suggestion::History(_, u) if u == url))
        {
            out.push(Suggestion::History(title.clone(), url.clone()));
        }
    }
    out.extend(
        bookmarks
            .iter()
            .filter(|b| matches(&b.title, &b.url))
            .take(2)
            .map(|b| Suggestion::Bookmark(b.title.clone(), b.url.clone())),
    );
    if !t.is_empty() {
        out.push(Suggestion::Search(text.trim().into()));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn addresses_and_searches() {
        assert_eq!(parse("https://a.org/x"), "https://a.org/x");
        assert_eq!(
            parse(" en.wikipedia.org/wiki/EKA2 "),
            "https://en.wikipedia.org/wiki/EKA2"
        );
        assert_eq!(parse("localhost:8080"), "https://localhost:8080");
        assert_eq!(
            parse("symbian eka2"),
            "https://duckduckgo.com/?q=symbian+eka2"
        );
        assert_eq!(
            parse("c++ & rust"),
            "https://duckduckgo.com/?q=c%2B%2B+%26+rust"
        );
        assert_eq!(parse("neo:start"), "neo:start");
        assert_eq!(
            parse("http://192.168.3.20:8099/a"),
            "http://192.168.3.20:8099/a"
        );
        assert_eq!(parse("http://[::1]:80/"), "http://[::1]:80/");
        // seen on the Pixel: two addresses typed into one, the port "8http" (the engine ended its session)
        assert!(
            parse("http://192.168.3.20:8http://192.168.3.20:8099/x")
                .starts_with("https://duckduckgo.com/")
        );
        assert!(parse("https://a.org:99999/").starts_with("https://duckduckgo.com/"));
        assert!(parse("https:///x").starts_with("https://duckduckgo.com/"));
        assert_eq!(parse("file:///c:/pages/a.html"), "file:///c:/pages/a.html");
    }

    #[test]
    fn suggestions_are_history_then_bookmarks_then_search() {
        let s = |a: &str, b: &str| (String::from(a), String::from(b));
        let visited = [
            s("EKA2 – Wikipedia", "https://en.wikipedia.org/wiki/EKA2"),
            s("Slint", "https://slint.dev/docs"),
            s(
                "Symbian Foundation – Wikipedia",
                "https://en.wikipedia.org/wiki/Symbian_Foundation",
            ),
            s("EKA2 – Wikipedia", "https://en.wikipedia.org/wiki/EKA2"),
        ];
        let marks = [Bookmark {
            title: "NeoSymbian".into(),
            url: "https://github.com/NeoSymbian".into(),
            folder: None,
        }];
        let got = suggest("wiki", &visited, &marks);
        assert_eq!(
            got,
            [
                Suggestion::History(visited[3].0.clone(), visited[3].1.clone()),
                Suggestion::History(visited[2].0.clone(), visited[2].1.clone()),
                Suggestion::Search("wiki".into()),
            ]
        );
        assert!(matches!(
            suggest("neosym", &visited, &marks)[0],
            Suggestion::Bookmark(..)
        ));
        assert!(suggest("  ", &visited, &marks).is_empty());
    }
}
