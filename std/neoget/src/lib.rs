// SPDX-License-Identifier: Apache-2.0
//! NEOGET.EXE: `neoget http[s]://HOST[:PORT]/PATH OUT` fetches one file over Wi-Fi into OUT, e.g. the browser
//! engine from atlas's LAN file drop (dev-phonedrop, http://192.168.3.20:8099/) into `C:\sys\bin\neowebe.exe`, or a
//! store index over HTTPS (ST0, the seed of STOREGET). A ROM EXE, so it has the capabilities to write \sys\bin.
//! It writes OUT.part and renames it only when the body has the announced length; a later run resumes a left-over
//! OUT.part with `Range` (206 appends, 200 starts again). Redirects are followed only on the same host.

use cxxrt as _;
use std::io::{BufWriter, Read, Write};
use std::time::{Duration, Instant};
use ureq::http::Uri;

#[cfg(target_os = "symbian")]
e32::main!(main);

/// aws-lc probes the CPU only on Linux and the BSDs: here it runs its portable C code (from webengine's
/// src/random.rs). Its randomness comes from P.I.P.S.'s /dev/urandom (AWS_LC_SYS_NO_JITTER_ENTROPY, .cargo/config.toml);
/// nothing in this graph uses getrandom.
#[cfg(target_os = "symbian")]
#[unsafe(no_mangle)]
extern "C" fn aws_lc_0_46_0_OPENSSL_cpuid_setup() {}

const MAX_REDIRECTS: u32 = 5;

/// Checks `url` is http:// or https:// with a host.
pub fn check_url(url: &str) -> Result<Uri, String> {
    let uri: Uri = url.parse().map_err(|e| format!("{url}: {e}"))?;
    if !matches!(uri.scheme_str(), Some("http" | "https")) {
        return Err(format!("{url}: only http:// and https://"));
    }
    if uri.host().is_none_or(str::is_empty) {
        return Err(format!("{url}: no host"));
    }
    Ok(uri)
}

/// Where a redirect from `from` to `location` goes, if it stays on the same host (and does not drop to http).
pub fn redirect(from: &str, location: &str) -> Result<String, String> {
    let from_uri = check_url(from)?;
    let next = if location.starts_with('/') && !location.starts_with("//") {
        let auth = from_uri.authority().map_or("", |a| a.as_str());
        format!(
            "{}://{auth}{location}",
            from_uri.scheme_str().unwrap_or("http")
        )
    } else {
        location.to_string()
    };
    let to = check_url(&next)?;
    if to.host() != from_uri.host() {
        return Err(format!("redirect to another host: {next}"));
    }
    if from_uri.scheme_str() == Some("https") && to.scheme_str() == Some("http") {
        return Err(format!("redirect from https to http: {next}"));
    }
    Ok(next)
}

/// -> (bytes this run, the file's size, time)
fn fetch(url: &str, out: &str) -> Result<(u64, u64, Duration), String> {
    check_url(url)?;
    let started = Instant::now();
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    // P.I.P.S. sockets take no TCP_NODELAY or receive/send timeouts (ENOPROTOOPT): ureq sets neither (as webengine)
    let agent = ureq::Agent::config_builder()
        .no_delay(false)
        .max_idle_connections(0)
        .max_redirects(0)
        .build()
        .new_agent();

    let part = format!("{out}.part");
    let mut have = std::fs::metadata(&part).map_or(0, |m| m.len());
    let mut url = url.to_string();
    let mut hops = 0;
    let resp = loop {
        let mut req = agent.get(&url).header("User-Agent", "neoget");
        if have > 0 {
            req = req.header("Range", &format!("bytes={have}-"));
        }
        let resp = match req.call() {
            // the part is not a prefix of this file any more: start again
            Err(ureq::Error::StatusCode(416)) if have > 0 => {
                have = 0;
                continue;
            }
            r => r.map_err(|e| e.to_string())?,
        };
        if !resp.status().is_redirection() {
            break resp;
        }
        hops += 1;
        if hops > MAX_REDIRECTS {
            return Err("too many redirects".into());
        }
        let loc = resp
            .headers()
            .get("location")
            .and_then(|v| v.to_str().ok())
            .ok_or(format!("HTTP {} without Location", resp.status().as_u16()))?;
        url = redirect(&url, loc)?;
    };
    let status = resp.status().as_u16();
    let resumed = have > 0 && status == 206;
    let base = if resumed { have } else { 0 };
    if resumed {
        // a 206 must continue exactly where the part ends (as webengine's downloads)
        let range = resp
            .headers()
            .get("content-range")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        if !range.starts_with(&format!("bytes {have}-")) {
            return Err(format!("asked from {have}, got range {range:?}"));
        }
        println!("neoget: resuming at {have}");
    } else if status != 200 {
        return Err(format!("HTTP {status}"));
    }
    let len: Option<u64> = resp
        .headers()
        .get("content-length")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse().ok());

    let file = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .append(resumed)
        .truncate(!resumed)
        .open(&part)
        .map_err(|e| format!("open {part}: {e}"))?;
    let mut w = BufWriter::with_capacity(64 * 1024, file); // 64 KB RFile writes (1 KB ones cost ~13 ms each)
    let mut body = resp.into_body().into_reader();
    let mut buf = vec![0u8; 64 * 1024];
    let mut got = 0u64;
    let mut shown = Instant::now();
    loop {
        // the part keeps what came so far, for the next run to resume
        let n = match body.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) => {
                let _ = w.flush();
                return Err(format!("read after {got} bytes: {e}"));
            }
        };
        w.write_all(&buf[..n]).map_err(|e| format!("write: {e}"))?;
        got += n as u64;
        if shown.elapsed() >= Duration::from_secs(2) {
            shown = Instant::now();
            println!("neoget: {:.1} MB", (base + got) as f64 / 1e6);
        }
    }
    w.flush().map_err(|e| format!("write: {e}"))?;
    drop(w);
    if let Some(l) = len.filter(|&l| l != got) {
        return Err(format!("got {got} of {l} bytes"));
    }
    let _ = std::fs::remove_file(out); // rename onto an existing file fails on Symbian
    std::fs::rename(&part, out).map_err(|e| format!("rename {part} -> {out}: {e}"))?;
    Ok((got, base + got, started.elapsed()))
}

pub fn main() -> i32 {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [url, out] = args.as_slice() else {
        println!("usage: neoget http[s]://HOST[:PORT]/PATH OUT");
        return 2;
    };
    match fetch(url, out) {
        Ok((n, size, t)) => {
            let ms = t.as_millis().max(1);
            println!(
                "neoget: {n} bytes in {ms} ms ({} KB/s) -> {out} ({size} bytes)",
                n as u128 * 1000 / ms / 1000
            );
            0
        }
        Err(e) => {
            // keep it short: the debug monitor faults on long writes
            let e: String = e.chars().take(200).collect();
            println!("neoget: {e}");
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn urls() {
        assert!(check_url("http://192.168.3.20:8099/neowebe.exe").is_ok());
        assert!(check_url("https://store.neosymbian.org/v1/index").is_ok());
        assert!(check_url("ftp://example.com/").is_err());
        assert!(check_url("example.com/x").is_err());
        assert!(check_url("http:///x").is_err());
    }

    #[test]
    fn redirects() {
        let from = "http://h.org:8080/a/b";
        assert_eq!(redirect(from, "/c").unwrap(), "http://h.org:8080/c");
        assert_eq!(
            redirect(from, "https://h.org/c").unwrap(),
            "https://h.org/c"
        );
        assert!(redirect(from, "https://evil.org/c").is_err());
        assert!(redirect(from, "//evil.org/c").is_err());
        assert!(redirect("https://h.org/a", "http://h.org/a").is_err());
        assert!(redirect(from, "c").is_err()); // relative paths: not seen from our servers
    }
}
