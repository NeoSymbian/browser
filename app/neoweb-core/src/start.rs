// SPDX-License-Identifier: Apache-2.0
//! The start page (`br2-start`, B06): eight shortcuts in a 4 × 2 grid, then Recently visited.

use alloc::string::String;
use alloc::vec::Vec;

/// A shortcut tile: its letters, label, tile colour (0xRRGGBB) and address.
#[derive(Debug, Clone, Copy)]
pub struct Shortcut {
    pub letters: &'static str,
    pub label: &'static str,
    pub color: u32,
    pub url: &'static str,
}

/// The board's eight: the first run's shortcuts.
pub const SHORTCUTS: [Shortcut; 8] = [
    Shortcut {
        letters: "N",
        label: "NeoSymbian",
        color: 0x2f80ed,
        url: "https://github.com/NeoSymbian",
    },
    Shortcut {
        letters: "Nw",
        label: "News",
        color: 0xe5484d,
        url: "https://news.example.org/",
    },
    Shortcut {
        letters: "M",
        label: "Maps",
        color: 0x22b46a,
        url: "https://maps.example.org/",
    },
    Shortcut {
        letters: "W",
        label: "Wiki",
        color: 0x5b6472,
        url: "https://en.wikipedia.org/wiki/Symbian",
    },
    Shortcut {
        letters: "Wx",
        label: "Weather",
        color: 0x1fa9c4,
        url: "https://weather.example.org/",
    },
    Shortcut {
        letters: "@",
        label: "Mail",
        color: 0xf2994a,
        url: "https://mail.example.org/",
    },
    Shortcut {
        letters: "F",
        label: "Forum",
        color: 0x8656e8,
        url: "https://forum.example.org/",
    },
    Shortcut {
        letters: "S",
        label: "Store",
        color: 0xe2a92a,
        url: "https://store.notallow.cc/",
    },
];

/// The start page's most shortcuts (the 4 × 2 grid).
pub const MAX: usize = 8;

/// A shortcut as the user keeps it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tile {
    pub letters: String,
    pub label: String,
    pub color: u32,
    pub url: String,
}

/// The start page's shortcuts (Edit removes, a page's Options adds); saved in the library folder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Shortcuts(pub Vec<Tile>);

impl Default for Shortcuts {
    fn default() -> Self {
        Self(
            SHORTCUTS
                .iter()
                .map(|t| Tile {
                    letters: t.letters.into(),
                    label: t.label.into(),
                    color: t.color,
                    url: t.url.into(),
                })
                .collect(),
        )
    }
}

impl Shortcuts {
    pub fn has(&self, url: &str) -> bool {
        self.0.iter().any(|t| t.url == url)
    }

    /// Add the page `url` named `title` (the domain when it has none); false when full or already there.
    pub fn add(&mut self, title: &str, url: &str) -> bool {
        if self.0.len() >= MAX || self.has(url) {
            return false;
        }
        let label = match title.trim() {
            "" => crate::library::domain(url),
            t => t.into(),
        };
        let letters = label
            .chars()
            .find(|c| c.is_alphanumeric())
            .map_or("?".into(), |c| c.to_uppercase().collect());
        // the board's colours, the first one no tile has
        let colors = SHORTCUTS.iter().map(|t| t.color);
        let color = colors
            .clone()
            .find(|c| !self.0.iter().any(|t| t.color == *c))
            .unwrap_or(SHORTCUTS[self.0.len() % MAX].color);
        self.0.push(Tile {
            letters,
            label,
            color,
            url: url.into(),
        });
        true
    }

    pub fn remove(&mut self, i: usize) {
        if i < self.0.len() {
            self.0.remove(i);
        }
    }

    pub fn remove_url(&mut self, url: &str) {
        self.0.retain(|t| t.url != url);
    }

    /// A first `shortcuts` line (so none left stays none), then `letters label colour url` lines.
    pub fn encode(&self) -> String {
        let mut out = String::from("shortcuts\n");
        for t in &self.0 {
            let color = alloc::format!("{:06x}", t.color);
            crate::library::line(&mut out, &[&t.letters, &t.label, &color, &t.url]);
        }
        out
    }

    /// The first run's (no file) or the saved ones.
    pub fn decode(text: &str) -> Self {
        if !text.starts_with("shortcuts") {
            return Self::default();
        }
        Self(
            crate::library::records(text)
                .skip(1)
                .filter_map(|r| {
                    let [letters, label, color, url] = r.as_slice() else {
                        return None;
                    };
                    Some(Tile {
                        letters: letters.clone(),
                        label: label.clone(),
                        color: u32::from_str_radix(color, 16).ok()?,
                        url: url.clone(),
                    })
                })
                .take(MAX)
                .collect(),
        )
    }
}

/// Original addresses for the recent rows, so selecting one preserves the scheme and path.
pub fn recent_urls<'a>(
    visited: impl DoubleEndedIterator<Item = &'a str>,
) -> alloc::vec::Vec<&'a str> {
    let mut out: alloc::vec::Vec<&str> = alloc::vec::Vec::new();
    for url in visited.rev() {
        if url != crate::START && !out.iter().any(|old| recent_label(old) == recent_label(url)) {
            out.push(url);
        }
        if out.len() == 3 {
            break;
        }
    }
    out
}

/// Recently visited as the start page lists it: the address without its web scheme, newest first, at most 3.
pub fn recent<'a>(visited: impl DoubleEndedIterator<Item = &'a str>) -> alloc::vec::Vec<&'a str> {
    recent_urls(visited).into_iter().map(recent_label).collect()
}

fn recent_label(url: &str) -> &str {
    url.trim_start_matches("https://")
        .trim_start_matches("http://")
        .trim_end_matches('/')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shortcuts_add_remove_and_round_trip() {
        let mut s = Shortcuts::decode("");
        assert_eq!(s, Shortcuts::default());
        assert!(!s.add("Full", "https://x.org/"));
        s.remove(1);
        s.remove(1);
        assert!(s.add("", "https://x.org/a"));
        assert!(!s.add("Again", "https://x.org/a"));
        let t = s.0.last().unwrap();
        assert_eq!((t.letters.as_str(), t.label.as_str()), ("X", "x.org"));
        // a colour no other tile has: News's and Maps's went
        assert!(t.color == 0xe5484d || t.color == 0x22b46a);
        assert_eq!(Shortcuts::decode(&s.encode()), s);
        let none = Shortcuts(Vec::new());
        assert_eq!(Shortcuts::decode(&none.encode()), none);
    }

    #[test]
    fn recent_is_newest_first_unique_and_short() {
        let v = [
            "neo:start",
            "https://a.org/",
            "https://b.org/x",
            "https://a.org/",
            "http://c.org",
            "https://d.org",
        ];
        assert_eq!(
            super::recent(v.iter().copied()),
            ["d.org", "c.org", "a.org"]
        );
        assert_eq!(
            super::recent_urls(v.iter().copied()),
            ["https://d.org", "http://c.org", "https://a.org/"]
        );
    }
}
