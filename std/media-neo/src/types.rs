// SPDX-License-Identifier: Apache-2.0
//! `canPlayType` and MSE's `isTypeSupported` (wb7-media.md, WB7a): what Files' decoders play.

use servo_media::SupportsMediaType;

/// `Probably` for MP4 with H.264/AAC and WebM with VP8/VP9/Vorbis/Opus, `Maybe` for those containers without codecs,
/// `No` for everything else (AV1, HEVC, 10-bit, MP3 in MP4, Ogg, ...).
pub fn can_play_type(mime: &str) -> SupportsMediaType {
    let mut parts = mime.split(';');
    let webm = match parts
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase()
        .as_str()
    {
        "video/mp4" | "audio/mp4" => false,
        "video/webm" | "audio/webm" => true,
        _ => return SupportsMediaType::No,
    };
    let codecs = parts.find_map(|p| {
        let (k, v) = p.split_once('=')?;
        k.trim()
            .eq_ignore_ascii_case("codecs")
            .then(|| v.trim().trim_matches(|c| c == '"' || c == '\''))
    });
    let Some(codecs) = codecs else {
        return SupportsMediaType::Maybe;
    };
    let mut any = false;
    for c in codecs.split(',').map(str::trim).filter(|c| !c.is_empty()) {
        any = true;
        if !codec_ok(&c.to_ascii_lowercase(), webm) {
            return SupportsMediaType::No;
        }
    }
    if any {
        SupportsMediaType::Probably
    } else {
        SupportsMediaType::Maybe
    }
}

fn codec_ok(c: &str, webm: bool) -> bool {
    let mut f = c.split('.');
    let base = f.next().unwrap_or("");
    if webm {
        return match base {
            "vp8" | "vp9" | "vorbis" | "opus" => true,
            // vp09.PP.LL.DD: profile 0 at 8 bits only (rusty_vp9's 10-bit and 4:4:4 pictures are skipped)
            "vp09" => f.next() == Some("00") && f.nth(1).is_none_or(|d| d == "08"),
            _ => false,
        };
    }
    match base {
        // avc1.PPCCLL: Baseline, Main, Extended, High (no High 10, 4:2:2 or 4:4:4)
        "avc1" => f.next().is_none_or(|p| {
            p.get(..2)
                .and_then(|p| u8::from_str_radix(p, 16).ok())
                .is_some_and(|p| matches!(p, 0x42 | 0x4d | 0x58 | 0x64))
        }),
        // MPEG-4 AAC (LC, and HE as LC) and MPEG-2 AAC; not MP3 (0x69, 0x6b, 40.34)
        "mp4a" => match (f.next(), f.next()) {
            (None, _) | (Some("40"), None) => true,
            (Some("40"), Some(o)) => matches!(o, "2" | "02" | "5" | "05" | "29"),
            (Some(o), None) => matches!(o, "66" | "67" | "68"),
            _ => false,
        },
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use SupportsMediaType::*;

    #[test]
    fn the_table() {
        for (t, want) in [
            ("video/mp4", Maybe),
            ("audio/webm", Maybe),
            ("video/mp4; codecs=\"avc1.42E01E, mp4a.40.2\"", Probably),
            ("video/mp4; codecs=\"avc1.64001F\"", Probably),
            ("VIDEO/MP4;CODECS=avc1.4d401e", Probably),
            ("audio/mp4; codecs=\"mp4a.40.5\"", Probably),
            ("audio/mp4; codecs=\"mp4a.40.34\"", No),
            ("audio/mp4; codecs=\"mp4a.69\"", No),
            ("video/mp4; codecs=\"avc1.6E0033\"", No),
            ("video/webm; codecs=\"vp9, opus\"", Probably),
            ("video/webm; codecs=\"vp8, vorbis\"", Probably),
            ("video/webm; codecs=\"vp09.00.10.08\"", Probably),
            ("video/webm; codecs=\"vp09.02.10.10\"", No),
            ("video/webm; codecs=\"av01.0.05M.08\"", No),
            ("video/mp4; codecs=\"av01.0.05M.08\"", No),
            ("video/mp4; codecs=\"hev1.1.6.L93.B0\"", No),
            ("video/mp4; codecs=\"hvc1.1.6.L93.B0\"", No),
            ("video/mp4; codecs=\"avc1.42E01E, hvc1\"", No),
            ("video/mp4; codecs=\"vp9\"", No),
            ("video/webm; codecs=\"avc1.42E01E\"", No),
            ("audio/mpeg", No),
            ("audio/ogg; codecs=vorbis", No),
            ("video/x-matroska", No),
            ("", No),
        ] {
            assert_eq!(can_play_type(t), want, "{t}");
        }
    }
}
