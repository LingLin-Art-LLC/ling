//! Horizon's HTTP cache: scripts, stylesheets and pictures a page asks for again.
//!
//! - In memory only; the owner clears it (reload, "forget cookies", the browser closing).
//! - Separate for each site in the address bar, so one site can't tell from a fast answer what
//!   another one loaded.
//! - Only what the server allows, for as long as it allows (`Cache-Control: max-age`). Nothing
//!   is guessed, and an answer that sets or depends on cookies is never kept.
#![no_std]
extern crate alloc;

use alloc::string::{String, ToString};
use alloc::vec::Vec;

#[derive(Clone, Debug, PartialEq)]
pub struct Answer {
    /// "Name: value" lines.
    pub head: String,
    pub body: Vec<u8>,
}

struct Entry {
    site: String,
    url: String,
    until: u64,
    used: u64,
    answer: Answer,
}

pub struct Cache {
    entries: Vec<Entry>,
    bytes: usize,
    max: usize,
    tick: u64,
}

fn header<'a>(head: &'a str, name: &'a str) -> impl Iterator<Item = &'a str> + 'a {
    head.lines().filter_map(move |l| {
        let (k, v) = l.split_once(':')?;
        k.trim().eq_ignore_ascii_case(name).then(|| v.trim())
    })
}

/// How many seconds an answer with these headers may be used again.
pub fn fresh_for(head: &str) -> Option<u64> {
    if header(head, "set-cookie").next().is_some() {
        return None;
    }
    // Horizon sends every request for a page's files with the same other headers
    let varies = header(head, "vary").flat_map(|v| v.split(',')).any(|v| {
        !["", "accept-encoding", "accept", "accept-language", "user-agent", "origin"]
            .contains(&v.trim().to_ascii_lowercase().as_str())
    });
    if varies {
        return None;
    }
    let mut max_age = None;
    for part in header(head, "cache-control").flat_map(|v| v.split(',')) {
        let part = part.trim().to_ascii_lowercase();
        if part == "no-store" || part.starts_with("no-cache") {
            return None;
        }
        if let Some(n) = part.strip_prefix("max-age=") {
            max_age = n.trim_matches('"').parse::<u64>().ok();
        }
    }
    let age = header(head, "age").next().and_then(|a| a.parse().ok()).unwrap_or(0);
    max_age?.checked_sub(age).filter(|n| *n > 0)
}

impl Cache {
    /// A cache of at most `max` bytes (one answer: an eighth of that).
    pub const fn new(max: usize) -> Self {
        Self { entries: Vec::new(), bytes: 0, max, tick: 0 }
    }

    /// `now`: seconds on any clock that only moves forward.
    pub fn get(&mut self, site: &str, url: &str, now: u64) -> Option<Answer> {
        let i = self.entries.iter().position(|e| e.url == url && e.site == site)?;
        if now >= self.entries[i].until {
            self.drop_at(i);
            return None;
        }
        self.tick += 1;
        self.entries[i].used = self.tick;
        Some(self.entries[i].answer.clone())
    }

    /// Keep a 200 answer if its headers allow it.
    pub fn put(&mut self, site: &str, url: &str, head: &str, body: &[u8], now: u64) {
        let size = head.len() + body.len() + url.len();
        let Some(secs) = fresh_for(head) else { return };
        if size > self.max / 8 {
            return;
        }
        if let Some(i) = self.entries.iter().position(|e| e.url == url && e.site == site) {
            self.drop_at(i);
        }
        while self.bytes + size > self.max {
            let Some(i) = (0..self.entries.len()).min_by_key(|&i| self.entries[i].used) else { break };
            self.drop_at(i);
        }
        self.tick += 1;
        self.bytes += size;
        self.entries.push(Entry {
            site: site.to_string(),
            url: url.to_string(),
            until: now.saturating_add(secs),
            used: self.tick,
            answer: Answer { head: head.to_string(), body: body.to_vec() },
        });
    }

    fn drop_at(&mut self, i: usize) {
        let e = self.entries.swap_remove(i);
        self.bytes -= e.answer.head.len() + e.answer.body.len() + e.url.len();
    }

    pub fn clear(&mut self) {
        self.entries = Vec::new();
        self.bytes = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn headers_decide() {
        assert_eq!(fresh_for("Cache-Control: public, max-age=60"), Some(60));
        assert_eq!(fresh_for("cache-control: max-age=60\nAge: 20"), Some(40));
        assert_eq!(fresh_for("cache-control: max-age=60\nAge: 90"), None);
        assert_eq!(fresh_for("cache-control: max-age=60, no-store"), None);
        assert_eq!(fresh_for("cache-control: max-age=60\nSet-Cookie: a=b"), None);
        assert_eq!(fresh_for("cache-control: max-age=60\nVary: Accept-Encoding, Cookie"), None);
        assert_eq!(fresh_for("cache-control: max-age=60\nVary: Accept-Encoding"), Some(60));
        assert_eq!(fresh_for("Expires: tomorrow"), None);
    }

    #[test]
    fn per_site_expiry_and_limit() {
        let h = "cache-control: max-age=10";
        let mut c = Cache::new(8000);
        c.put("a.com", "u", h, b"x", 100);
        assert!(c.get("b.com", "u", 101).is_none());
        assert_eq!(c.get("a.com", "u", 109).unwrap().body, b"x");
        assert!(c.get("a.com", "u", 110).is_none());
        for i in 0..20 {
            c.put("a.com", &i.to_string(), h, &[0; 900], 100);
        }
        assert!(c.bytes <= 8000 && c.get("a.com", "0", 100).is_none() && c.get("a.com", "19", 100).is_some());
        c.put("a.com", "big", h, &[0; 2000], 100);
        assert!(c.get("a.com", "big", 100).is_none());
        c.clear();
        assert_eq!((c.bytes, c.entries.len()), (0, 0));
    }
}
