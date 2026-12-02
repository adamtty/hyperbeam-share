//! Parsing of what ffprobe and cloudflared print. ffprobe's output carries the video file's own
//! metadata (track titles, languages), so it's treated as untrusted. This module uses no Tauri, so
//! the fuzz targets in `fuzz/` include it directly.

use regex::Regex;
use serde::Serialize;
use std::sync::OnceLock;

#[derive(Serialize, Clone, Debug, PartialEq)]
pub struct SubtitleTrack {
    pub index: u32,
    pub codec: String,
    pub language: Option<String>,
    pub title: Option<String>,
}

/// Subtitle tracks from ffprobe's `-of json` output. A track without a usable stream index is
/// dropped rather than guessed: index 0 is usually the video, and a truncated index would point
/// ffmpeg at the wrong stream.
pub fn subtitle_tracks(json: &str) -> Result<Vec<SubtitleTrack>, String> {
    let parsed: serde_json::Value = serde_json::from_str(json).map_err(|e| e.to_string())?;
    let streams = parsed["streams"].as_array().cloned().unwrap_or_default();
    Ok(streams
        .iter()
        .filter_map(|s| {
            Some(SubtitleTrack {
                index: u32::try_from(s["index"].as_u64()?).ok()?,
                // missing and empty both mean unknown (an empty name was found by fuzzing)
                codec: s["codec_name"]
                    .as_str()
                    .filter(|c| !c.is_empty())
                    .unwrap_or("unknown")
                    .to_string(),
                language: s["tags"]["language"].as_str().map(str::to_string),
                title: s["tags"]["title"].as_str().map(str::to_string),
            })
        })
        .collect())
}

/// How a subtitle codec is served: ASS/SSA kept for JASSUB, everything else converted to WebVTT.
pub fn subtitle_output(codec: &str) -> (&'static str, &'static str) {
    match codec {
        "ass" | "ssa" => ("ass", "subs.ass"),
        _ => ("vtt", "subs.vtt"),
    }
}

/// The quick-tunnel URL in a line of cloudflared's output, if there is one. Cloudflare's own API host
/// (api.trycloudflare.com) shows up in cloudflared's error messages and is never a tunnel.
pub fn tunnel_url(line: &str) -> Option<String> {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re =
        RE.get_or_init(|| Regex::new(r"https://([a-zA-Z0-9\-]+)\.trycloudflare\.com").unwrap());
    re.captures_iter(line)
        .find(|c| !c[1].eq_ignore_ascii_case("api"))
        .map(|c| c[0].to_string())
}

#[derive(Debug, PartialEq)]
pub struct VideoInfo {
    /// The first video stream's codec, None when there's no video stream.
    pub codec: Option<String>,
    /// The container duration, None when unknown.
    pub duration_secs: Option<f64>,
}

/// The video codec and duration from `ffprobe -select_streams v:0
/// -show_entries stream=codec_name:format=duration -of json`.
pub fn video_info(json: &str) -> Result<VideoInfo, String> {
    let parsed: serde_json::Value = serde_json::from_str(json).map_err(|e| e.to_string())?;
    Ok(VideoInfo {
        codec: parsed["streams"][0]["codec_name"]
            .as_str()
            .filter(|c| !c.is_empty())
            .map(str::to_string),
        // ffprobe writes the duration as a string ("3.025000"); accept a bare number too
        duration_secs: match &parsed["format"]["duration"] {
            serde_json::Value::String(s) => duration_secs(s),
            v => v.as_f64().and_then(|n| duration_secs(&n.to_string())),
        },
    })
}

/// A duration in seconds as ffprobe prints it. "N/A", zero, negative or non-finite all mean
/// unknown: there's nothing to show progress against.
pub fn duration_secs(text: &str) -> Option<f64> {
    let secs: f64 = text.lines().next()?.trim().parse().ok()?;
    (secs.is_finite() && secs > 0.0).then_some(secs)
}

/// How far ffmpeg has written, in seconds, from one line of its `-progress` output. Only
/// `out_time_us` is read: `out_time_ms` is also microseconds (a long-standing ffmpeg misnomer), and
/// `out_time` is a clock string. Before the first frame ffmpeg prints "N/A" or a negative time.
pub fn progress_secs(line: &str) -> Option<f64> {
    let us: i64 = line.trim().strip_prefix("out_time_us=")?.parse().ok()?;
    (us >= 0).then(|| us as f64 / 1_000_000.0)
}

/// Whole percent done, clamped to 0..=100 (the output can run past the probed duration).
pub fn percent(done_secs: f64, total_secs: f64) -> u8 {
    if total_secs.is_nan() || total_secs <= 0.0 || !done_secs.is_finite() {
        return 0;
    }
    (done_secs / total_secs * 100.0).clamp(0.0, 100.0) as u8
}

/// A plain `MAJOR.MINOR.PATCH` version, optionally with a leading `v` as release tags have. Anything
/// else (pre-release suffixes, signs, missing or extra parts) is None, so it never counts as newer.
pub fn version(text: &str) -> Option<(u64, u64, u64)> {
    let text = text.strip_prefix('v').unwrap_or(text);
    let mut parts = text.split('.').map(|p| {
        // u64's parser takes a leading '+', which isn't a version
        (!p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
            .then(|| p.parse().ok())
            .flatten()
    });
    let v = (parts.next()??, parts.next()??, parts.next()??);
    parts.next().is_none().then_some(v)
}

/// The version of the release in GitHub's `releases/latest` JSON (its `tag_name`). That endpoint
/// already leaves out drafts and pre-releases.
pub fn release_version(json: &str) -> Option<(u64, u64, u64)> {
    let parsed: serde_json::Value = serde_json::from_str(json).ok()?;
    version(parsed["tag_name"].as_str()?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn durations() {
        assert_eq!(duration_secs("5423.104000\n"), Some(5423.104));
        assert_eq!(duration_secs("  12.5  "), Some(12.5));
        for unknown in ["N/A", "", "0.000000", "-3", "nan", "inf"] {
            assert_eq!(duration_secs(unknown), None, "{unknown:?}");
        }
    }

    #[test]
    fn video_info_from_real_ffprobe_output() {
        let json = r#"{"programs":[],"stream_groups":[],"streams":[{"codec_name":"mpeg4"}],
            "format":{"duration":"3.025000"}}"#;
        assert_eq!(
            video_info(json).unwrap(),
            VideoInfo {
                codec: Some("mpeg4".into()),
                duration_secs: Some(3.025)
            }
        );
        // no video stream, unknown duration, a bare number, junk
        let none = video_info(r#"{"streams":[],"format":{"duration":"N/A"}}"#).unwrap();
        assert_eq!((none.codec, none.duration_secs), (None, None));
        let bare = video_info(r#"{"streams":[{"codec_name":""}],"format":{"duration":12.5}}"#);
        assert_eq!(
            bare.unwrap(),
            VideoInfo {
                codec: None,
                duration_secs: Some(12.5)
            }
        );
        assert_eq!(video_info("{}").unwrap().duration_secs, None);
        assert!(video_info("not json").is_err());
    }

    #[test]
    fn versions() {
        assert_eq!(version("0.1.2"), Some((0, 1, 2)));
        assert_eq!(version("v10.20.30"), Some((10, 20, 30)));
        for bad in [
            "",
            "v",
            "1.2",
            "1.2.3.4",
            "1.2.3-rc1",
            "v1.2.x",
            "+1.2.3",
            "1.+2.3",
            "1..3",
            "vv1.2.3",
            " 1.2.3",
            "99999999999999999999.0.0",
        ] {
            assert_eq!(version(bad), None, "{bad:?}");
        }
        // compared as numbers, not text
        assert!(version("v0.10.0") > version("0.9.9"));
    }

    #[test]
    fn release_versions_from_github_json() {
        let json = r#"{"tag_name":"v0.1.3","name":"Hyperbeam Share v0.1.3","draft":false}"#;
        assert_eq!(release_version(json), Some((0, 1, 3)));
        assert_eq!(release_version(r#"{"tag_name":"nightly"}"#), None);
        assert_eq!(
            release_version(r#"{"message":"API rate limit exceeded"}"#),
            None
        );
        assert_eq!(release_version("<html>"), None);
    }

    #[test]
    fn progress_lines() {
        assert_eq!(progress_secs("out_time_us=1500000"), Some(1.5));
        assert_eq!(progress_secs("out_time_us=0\n"), Some(0.0));
        // before the first frame, and the other two time keys
        assert_eq!(progress_secs("out_time_us=N/A"), None);
        assert_eq!(progress_secs("out_time_us=-9223372036854775807"), None);
        assert_eq!(progress_secs("out_time_ms=1500000"), None);
        assert_eq!(progress_secs("out_time=00:00:01.500000"), None);
        assert_eq!(progress_secs("progress=continue"), None);
    }

    #[test]
    fn percents() {
        assert_eq!(percent(0.0, 100.0), 0);
        assert_eq!(percent(42.9, 100.0), 42);
        assert_eq!(percent(100.0, 100.0), 100);
        assert_eq!(percent(130.0, 100.0), 100);
        assert_eq!(percent(5.0, 0.0), 0);
        assert_eq!(percent(f64::NAN, 100.0), 0);
        assert_eq!(percent(5.0, f64::NAN), 0);
    }

    #[test]
    fn subtitle_tracks_from_real_ffprobe_output() {
        let json = r#"{"programs":[],"stream_groups":[],"streams":[
            {"index":2,"codec_name":"subrip","tags":{"language":"eng"}},
            {"index":3,"codec_name":"ass","tags":{"language":"jpn","title":"Signs"}}]}"#;
        let tracks = subtitle_tracks(json).unwrap();
        assert_eq!(tracks.len(), 2);
        assert_eq!(
            (
                tracks[0].index,
                tracks[0].codec.as_str(),
                tracks[0].language.as_deref()
            ),
            (2, "subrip", Some("eng"))
        );
        assert_eq!(
            (tracks[1].index, tracks[1].title.as_deref()),
            (3, Some("Signs"))
        );
    }

    #[test]
    fn tracks_without_a_usable_index_are_dropped() {
        // missing, negative, fractional and too large for u32 (which `as u32` used to wrap to 1)
        let json = r#"{"streams":[{"codec_name":"ass"},{"index":-1},{"index":1.5},{"index":4294967297},{"index":7}]}"#;
        let tracks = subtitle_tracks(json).unwrap();
        assert_eq!(tracks.iter().map(|t| t.index).collect::<Vec<_>>(), vec![7]);
        assert!(subtitle_tracks("not json").is_err());
        // found by cargo-fuzz: an empty codec name
        let empty = subtitle_tracks(r#"{"streams":[{"index":3,"codec_name":""}]}"#).unwrap();
        assert_eq!(empty[0].codec, "unknown");
        assert!(subtitle_tracks("[]").unwrap().is_empty());
    }

    #[test]
    fn subtitle_kinds() {
        assert_eq!(subtitle_output("ass"), ("ass", "subs.ass"));
        assert_eq!(subtitle_output("ssa"), ("ass", "subs.ass"));
        assert_eq!(subtitle_output("subrip"), ("vtt", "subs.vtt"));
        assert_eq!(subtitle_output("ass\"; rm -rf ~"), ("vtt", "subs.vtt"));
    }

    #[test]
    fn tunnel_urls() {
        let line = "2026-10-20 INF |  https://wild-river-42.trycloudflare.com  |";
        assert_eq!(
            tunnel_url(line).as_deref(),
            Some("https://wild-river-42.trycloudflare.com")
        );
        assert_eq!(tunnel_url("https://evil.example/?.trycloudflare.com"), None);
        assert_eq!(tunnel_url("http://x.trycloudflare.com"), None);
    }

    #[test]
    fn cloudflare_api_errors_are_not_share_urls() {
        // what cloudflared logs when it can't get a quick tunnel: not a URL to hand out
        let err = r#"ERR failed to request quick Tunnel: Post "https://api.trycloudflare.com/tunnel": dial tcp: lookup api.trycloudflare.com: no such host"#;
        assert_eq!(tunnel_url(err), None);
        assert_eq!(
            tunnel_url(
                "retrying https://api.trycloudflare.com then https://calm-sea-7.trycloudflare.com"
            )
            .as_deref(),
            Some("https://calm-sea-7.trycloudflare.com")
        );
    }
}
