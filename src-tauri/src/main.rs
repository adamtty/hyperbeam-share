// Remux a local video, extract subtitles, serve it locally, tunnel it out,
// hand you a URL for Hyperbeam.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::Serialize;
use tauri::async_runtime::JoinHandle;
use tauri::{AppHandle, Emitter, Manager, RunEvent, State};
use tauri_plugin_shell::process::{CommandChild, CommandEvent};
use tauri_plugin_shell::ShellExt;
use tower_http::services::ServeDir;

mod parse;
use parse::SubtitleTrack;

const PLAYER_HTML: &str = include_str!("../assets/player.html");

const JASSUB_ASSETS: &[(&str, &[u8])] = &[
    ("jassub.js", include_bytes!("../assets/jassub/jassub.js")),
    (
        "jassub-worker.js",
        include_bytes!("../assets/jassub/jassub-worker.js"),
    ),
    (
        "jassub-worker.wasm",
        include_bytes!("../assets/jassub/jassub-worker.wasm"),
    ),
    (
        "jassub-worker-modern.wasm",
        include_bytes!("../assets/jassub/jassub-worker-modern.wasm"),
    ),
    (
        "default.woff2",
        include_bytes!("../assets/jassub/default.woff2"),
    ),
];

/// Codecs Chromium (which Hyperbeam runs) can play from an MP4 without re-encoding.
const BROWSER_VIDEO_CODECS: &[&str] = &["h264", "hevc", "av1", "vp9"];

const TUNNEL_TIMEOUT: Duration = Duration::from_secs(45);

#[derive(Default)]
struct ShareState(Mutex<Option<ActiveShare>>);

struct ActiveShare {
    /// The public URL handed to the window, so it can be shown again if the window reloads.
    url: String,
    dir: PathBuf,
    server: JoinHandle<()>,
    tunnel: CommandChild,
}

impl ActiveShare {
    fn shutdown(self) {
        let _ = self.tunnel.kill();
        self.server.abort();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

#[derive(Serialize)]
struct ShareResult {
    url: String,
    warnings: Vec<String>,
}

async fn ffprobe(app: &AppHandle, args: &[&str]) -> Result<String, String> {
    let out = app
        .shell()
        .sidecar("ffprobe")
        .map_err(|e| e.to_string())?
        .args(args)
        .output()
        .await
        .map_err(|e| format!("couldn't run ffprobe: {e}"))?;
    if !out.status.success() {
        return Err(String::from_utf8_lossy(&out.stderr).trim().to_string());
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

async fn run_ffmpeg(app: &AppHandle, args: &[&str]) -> Result<(), String> {
    let out = app
        .shell()
        .sidecar("ffmpeg")
        .map_err(|e| e.to_string())?
        .args(args)
        .output()
        .await
        .map_err(|e| format!("couldn't run ffmpeg: {e}"))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        // ffmpeg's last few lines hold the actual error; the rest is banner.
        let tail: Vec<&str> = stderr.lines().rev().take(4).collect();
        return Err(tail.into_iter().rev().collect::<Vec<_>>().join("\n"));
    }
    Ok(())
}

/// The window event carrying remux progress as a whole percent (0–100).
const REMUX_PROGRESS_EVENT: &str = "remux-progress";

/// How many of ffmpeg's last stderr lines an error message keeps (the rest is banner).
const FFMPEG_ERROR_LINES: usize = 4;

/// Runs ffmpeg like `run_ffmpeg`, and while it works sends the window a `remux-progress` event each
/// time the whole percent changes, then 100 once ffmpeg exits cleanly. Without a known duration
/// only that final 100 is sent: there's nothing to measure against until then.
async fn run_ffmpeg_with_progress(
    app: &AppHandle,
    args: &[&str],
    total_secs: Option<f64>,
) -> Result<(), String> {
    // -progress writes key=value lines to stdout; -nostats drops the stderr status line it replaces
    let mut full = vec!["-nostats", "-progress", "pipe:1"];
    full.extend_from_slice(args);
    let (mut rx, _child) = app
        .shell()
        .sidecar("ffmpeg")
        .map_err(|e| e.to_string())?
        .args(&full)
        .spawn()
        .map_err(|e| format!("couldn't run ffmpeg: {e}"))?;

    let mut tail = VecDeque::with_capacity(FFMPEG_ERROR_LINES);
    let mut last_percent = None;
    while let Some(event) = rx.recv().await {
        match event {
            CommandEvent::Stdout(line) => {
                let Some(total) = total_secs else { continue };
                if let Some(done) = parse::progress_secs(&String::from_utf8_lossy(&line)) {
                    // 100 means ffmpeg exited cleanly, which only the Terminated arm below can know
                    let percent = parse::percent(done, total).min(99);
                    if last_percent != Some(percent) {
                        last_percent = Some(percent);
                        let _ = app.emit(REMUX_PROGRESS_EVENT, percent);
                    }
                }
            }
            CommandEvent::Stderr(line) => {
                if tail.len() == FFMPEG_ERROR_LINES {
                    tail.pop_front();
                }
                tail.push_back(String::from_utf8_lossy(&line).trim_end().to_string());
            }
            CommandEvent::Terminated(status) => {
                if status.code == Some(0) {
                    // the last out_time usually lands just short of the probed duration, and percent
                    // rounds down, so without this the window would sit on 99%
                    let _ = app.emit(REMUX_PROGRESS_EVENT, 100u8);
                    return Ok(());
                }
                let msg = Vec::from(tail).join("\n");
                return Err(if msg.trim().is_empty() {
                    format!("ffmpeg failed ({status:?})")
                } else {
                    msg
                });
            }
            CommandEvent::Error(e) => return Err(format!("ffmpeg: {e}")),
            _ => {}
        }
    }
    Err("ffmpeg stopped without reporting how it exited".into())
}

/// The first video stream's codec and the file's duration, from one ffprobe run. The duration is only
/// for showing progress, so asking for it here adds no extra subprocess to wait on.
async fn probe_video(app: &AppHandle, path: &str) -> Result<parse::VideoInfo, String> {
    let json = ffprobe(
        app,
        &[
            "-v",
            "error",
            "-select_streams",
            "v:0",
            "-show_entries",
            "stream=codec_name:format=duration",
            "-of",
            "json",
            path,
        ],
    )
    .await?;
    parse::video_info(&json)
}

/// First stream's codec_name for a selector like "a:0", or None if absent.
async fn probe_codec(
    app: &AppHandle,
    path: &str,
    selector: &str,
) -> Result<Option<String>, String> {
    let codec = ffprobe(
        app,
        &[
            "-v",
            "error",
            "-select_streams",
            selector,
            "-show_entries",
            "stream=codec_name",
            "-of",
            "default=nw=1:nk=1",
            path,
        ],
    )
    .await?;
    Ok(codec
        .lines()
        .next()
        .map(str::to_string)
        .filter(|c| !c.is_empty()))
}

#[tauri::command]
async fn probe_subtitles(app: AppHandle, path: String) -> Result<Vec<SubtitleTrack>, String> {
    let json = ffprobe(
        &app,
        &[
            "-v",
            "error",
            "-select_streams",
            "s",
            "-show_entries",
            "stream=index,codec_name:stream_tags=language,title",
            "-of",
            "json",
            &path,
        ],
    )
    .await?;
    parse::subtitle_tracks(&json)
}

fn write_jassub_assets(dir: &Path) -> Result<(), String> {
    for (name, bytes) in JASSUB_ASSETS {
        std::fs::write(dir.join(name), bytes).map_err(|e| e.to_string())?;
    }
    Ok(())
}

async fn remux_video(
    app: &AppHandle,
    path: &str,
    out: &Path,
    warnings: &mut Vec<String>,
) -> Result<(), String> {
    let info = probe_video(app, path).await?;
    let video = info.codec.ok_or("No video stream found in this file.")?;
    let audio = probe_codec(app, path, "a:0").await?;

    let out = out.to_string_lossy().to_string();
    let mut args = vec!["-y", "-i", path, "-map", "0:v:0", "-c:v", "copy"];
    if video == "hevc" {
        // Chromium only plays HEVC-in-MP4 tagged as hvc1.
        args.extend(["-tag:v", "hvc1"]);
    } else if !BROWSER_VIDEO_CODECS.contains(&video.as_str()) {
        warnings.push(format!(
            "Video is {video}, which browsers usually can't play. It was copied as-is; re-encode to H.264 if Hyperbeam shows a black screen."
        ));
    }
    match audio.as_deref() {
        None => warnings.push("No audio track found in this file.".into()),
        Some("aac") => args.extend(["-map", "0:a:0", "-c:a", "copy"]),
        Some(_) => args.extend(["-map", "0:a:0", "-c:a", "aac", "-b:a", "192k", "-ac", "2"]),
    }
    args.extend([
        "-sn",
        "-dn",
        "-map_chapters",
        "-1",
        "-movflags",
        "+faststart",
        out.as_str(),
    ]);
    run_ffmpeg_with_progress(app, &args, info.duration_secs).await
}

/// Extracts the chosen subtitle track; returns the player's SUB_KIND.
async fn extract_subtitles(
    app: &AppHandle,
    path: &str,
    sub_index: u32,
    dir: &Path,
) -> Result<&'static str, String> {
    let tracks = probe_subtitles(app.clone(), path.to_string()).await?;
    let track = tracks
        .iter()
        .find(|t| t.index == sub_index)
        .ok_or(format!("Subtitle track #{sub_index} not found."))?;
    let (kind, file) = parse::subtitle_output(&track.codec);
    let map = format!("0:{sub_index}");
    let out = dir.join(file).to_string_lossy().to_string();
    let codec = if kind == "ass" { "copy" } else { "webvtt" };
    run_ffmpeg(app, &["-y", "-i", path, "-map", &map, "-c:s", codec, &out]).await?;
    Ok(kind)
}

async fn start_tunnel(app: &AppHandle, port: u16) -> Result<(String, CommandChild), String> {
    let (mut rx, child) = app
        .shell()
        .sidecar("cloudflared")
        .map_err(|e| e.to_string())?
        .args([
            "tunnel",
            "--no-autoupdate",
            "--url",
            &format!("http://127.0.0.1:{port}"),
        ])
        .spawn()
        .map_err(|e| format!("couldn't start cloudflared: {e}"))?;

    let found = tokio::time::timeout(TUNNEL_TIMEOUT, async {
        while let Some(event) = rx.recv().await {
            match event {
                CommandEvent::Stdout(line) | CommandEvent::Stderr(line) => {
                    if let Some(url) = parse::tunnel_url(&String::from_utf8_lossy(&line)) {
                        return Some(url);
                    }
                }
                CommandEvent::Terminated(_) => return None,
                _ => {}
            }
        }
        None
    })
    .await
    .ok()
    .flatten();

    let Some(url) = found else {
        let _ = child.kill();
        return Err("cloudflared never reported a public URL (check your network, or that quick tunnels aren't being rate-limited).".into());
    };
    // Keep draining cloudflared's output so it never blocks on a full pipe.
    tauri::async_runtime::spawn(async move { while rx.recv().await.is_some() {} });
    Ok((url, child))
}

/// Serves one share's directory and nothing else. ServeDir handles Range requests (which <video>
/// seeking relies on), rejects `..` paths and never lists directories; the tests check all three.
fn share_router(dir: &Path) -> axum::Router {
    axum::Router::new().fallback_service(ServeDir::new(dir))
}

/// A new temp directory for one share: an unguessable name, owner-only, and creation fails if the path
/// already exists, so on a shared /tmp another user can't pre-create it (or a symlink) to see or swap
/// what gets served.
fn fresh_share_dir() -> Result<PathBuf, String> {
    use std::collections::hash_map::RandomState;
    use std::hash::{BuildHasher, Hasher};
    for _ in 0..8 {
        let mut h = RandomState::new().build_hasher(); // randomly keyed per process
        h.write_u128(
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos(),
        );
        h.write_u32(std::process::id());
        let dir = std::env::temp_dir().join(format!("hb-share-{:016x}", h.finish()));
        let mut builder = std::fs::DirBuilder::new();
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
        match builder.create(&dir) {
            Ok(()) => return Ok(dir),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e.to_string()),
        }
    }
    Err("couldn't create a temporary directory".into())
}

#[tauri::command]
async fn prepare_and_share(
    app: AppHandle,
    state: State<'_, ShareState>,
    path: String,
    sub_index: Option<u32>,
) -> Result<ShareResult, String> {
    if let Some(old) = state.0.lock().unwrap().take() {
        old.shutdown();
    }

    let dir = fresh_share_dir()?;

    let result = prepare_dir(&app, &path, sub_index, &dir).await;
    let warnings = match result {
        Ok(w) => w,
        Err(e) => {
            let _ = std::fs::remove_dir_all(&dir);
            return Err(e);
        }
    };

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .map_err(|e| e.to_string())?;
    let port = listener.local_addr().map_err(|e| e.to_string())?.port();
    let router = share_router(&dir);
    let server = tauri::async_runtime::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });

    let (url, tunnel) = match start_tunnel(&app, port).await {
        Ok(t) => t,
        Err(e) => {
            server.abort();
            let _ = std::fs::remove_dir_all(&dir);
            return Err(e);
        }
    };

    let url = format!("{url}/");
    *state.0.lock().unwrap() = Some(ActiveShare {
        url: url.clone(),
        dir,
        server,
        tunnel,
    });
    Ok(ShareResult { url, warnings })
}

/// Fills `dir` with video.mp4, optional subs, index.html and any player assets.
async fn prepare_dir(
    app: &AppHandle,
    path: &str,
    sub_index: Option<u32>,
    dir: &Path,
) -> Result<Vec<String>, String> {
    let mut warnings = Vec::new();
    remux_video(app, path, &dir.join("video.mp4"), &mut warnings).await?;

    let mut sub_kind = "none";
    if let Some(index) = sub_index {
        match extract_subtitles(app, path, index, dir).await {
            Ok(kind) => sub_kind = kind,
            Err(e) => warnings.push(format!(
                "Subtitle extraction failed — the track is probably image-based (PGS/VobSub), which needs OCR rather than a straight extract. ({e})"
            )),
        }
    }
    if sub_kind == "ass" {
        write_jassub_assets(dir)?;
    }

    let html = PLAYER_HTML.replace("__SUB_KIND__", sub_kind);
    std::fs::write(dir.join("index.html"), html).map_err(|e| e.to_string())?;
    Ok(warnings)
}

/// Where the update check asks for the newest release, and the page the Download button opens. Both
/// are fixed: nothing from the API's response is ever opened or run.
const LATEST_RELEASE_API: &str =
    "https://api.github.com/repos/adamtty/hyperbeam-share/releases/latest";
const LATEST_RELEASE_PAGE: &str = "https://github.com/adamtty/hyperbeam-share/releases/latest";

#[derive(Serialize)]
struct UpdateInfo {
    current: String,
    latest: String,
}

/// Asks GitHub for the latest release and returns it if it's newer than this build. It uses macOS's
/// own curl (this is a macOS-only app) so the app needs no TLS stack of its own just for this.
#[tauri::command]
async fn check_for_update(app: AppHandle) -> Result<Option<UpdateInfo>, String> {
    let out = tauri::async_runtime::spawn_blocking(|| {
        std::process::Command::new("/usr/bin/curl")
            .args([
                // must come first: ignore ~/.curlrc, which could add headers to the output
                "--disable",
                "--silent",
                "--show-error",
                "--fail",
                "--proto",
                "=https",
                "--max-time",
                "10",
                "--max-filesize",
                "1000000",
                "--header",
                "Accept: application/vnd.github+json",
                LATEST_RELEASE_API,
            ])
            .output()
    })
    .await
    .map_err(|e| e.to_string())?
    .map_err(|e| format!("couldn't run curl: {e}"))?;
    if !out.status.success() {
        return Err(String::from_utf8_lossy(&out.stderr).trim().to_string());
    }

    let current = app.package_info().version.to_string();
    let (Some(latest), Some(running)) = (
        parse::release_version(&String::from_utf8_lossy(&out.stdout)),
        parse::version(&current),
    ) else {
        return Ok(None);
    };
    Ok((latest > running).then(|| UpdateInfo {
        current,
        latest: format!("{}.{}.{}", latest.0, latest.1, latest.2),
    }))
}

#[tauri::command]
async fn open_latest_release() -> Result<(), String> {
    let status = tauri::async_runtime::spawn_blocking(|| {
        std::process::Command::new("/usr/bin/open")
            .arg(LATEST_RELEASE_PAGE)
            .status()
    })
    .await
    .map_err(|e| e.to_string())?
    .map_err(|e| format!("couldn't open the releases page: {e}"))?;
    if !status.success() {
        return Err(format!("couldn't open the releases page ({status})"));
    }
    Ok(())
}

#[tauri::command]
/// Ends the running share, if there is one; returns whether there was.
fn stop_sharing(state: State<'_, ShareState>) -> bool {
    // the lock is held through shutdown, so an overlapping stop waits for this one to finish
    // rather than reporting nothing running while the tunnel is still closing
    let mut active = state.0.lock().unwrap();
    match active.take() {
        Some(share) => {
            share.shutdown();
            true
        }
        None => false,
    }
}

/// The running share's URL, if a share is running. The window asks on load, so its buttons
/// follow what's really happening rather than what it last assumed.
#[tauri::command]
fn current_share(state: State<'_, ShareState>) -> Option<String> {
    state.0.lock().unwrap().as_ref().map(|s| s.url.clone())
}

fn main() {
    tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_shell::init())
        .manage(ShareState::default())
        .invoke_handler(tauri::generate_handler![
            probe_subtitles,
            prepare_and_share,
            stop_sharing,
            current_share,
            check_for_update,
            open_latest_release
        ])
        .build(tauri::generate_context!())
        .expect("error while building tauri application")
        .run(|app, event| {
            // Don't leave a tunnel or temp files behind when the app quits.
            if let RunEvent::Exit = event {
                if let Some(share) = app.state::<ShareState>().0.lock().unwrap().take() {
                    share.shutdown();
                }
            }
        });
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    /// A raw HTTP/1.1 GET, so the test needs no HTTP client: (status, headers, body)
    async fn get(port: u16, path: &str, extra: &str) -> (u16, String, Vec<u8>) {
        let mut s = tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .unwrap();
        let req =
            format!("GET {path} HTTP/1.1\r\nHost: 127.0.0.1\r\n{extra}Connection: close\r\n\r\n");
        s.write_all(req.as_bytes()).await.unwrap();
        let mut raw = Vec::new();
        s.read_to_end(&mut raw).await.unwrap();
        let split = raw.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
        let head = String::from_utf8_lossy(&raw[..split]).to_string();
        let status = head.split(' ').nth(1).unwrap().parse().unwrap();
        (status, head, raw[split + 4..].to_vec())
    }

    #[tokio::test]
    async fn share_server_serves_only_the_share() {
        // <tmp>/hb-test-<pid>/{secret.txt, share/{video.mp4, index.html, sub/x.txt}}
        let root = std::env::temp_dir().join(format!("hb-test-{}", std::process::id()));
        let share = root.join("share");
        std::fs::create_dir_all(share.join("sub")).unwrap();
        let video: Vec<u8> = (0..=255u8).collect();
        std::fs::write(share.join("video.mp4"), &video).unwrap();
        std::fs::write(share.join("index.html"), "player").unwrap();
        std::fs::write(share.join("sub/x.txt"), "x").unwrap();
        std::fs::write(root.join("secret.txt"), "SECRET").unwrap();

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let router = share_router(&share);
        let server = tokio::spawn(async move { axum::serve(listener, router).await });

        let (status, _, body) = get(port, "/video.mp4", "").await;
        assert_eq!((status, body), (200, video.clone()));

        // seeking: a byte range comes back as 206 with exactly those bytes
        let (status, head, body) = get(port, "/video.mp4", "Range: bytes=10-19\r\n").await;
        assert_eq!(status, 206);
        assert!(
            head.to_lowercase()
                .contains("content-range: bytes 10-19/256"),
            "{head}"
        );
        assert_eq!(body, video[10..20]);

        // nothing outside the share, however the path is spelled
        for path in [
            "/../secret.txt",
            "/%2e%2e/secret.txt",
            "/%2E%2E%2Fsecret.txt",
            "/..%2fsecret.txt",
            "/sub/../../secret.txt",
            "/sub/%2e%2e/%2e%2e/secret.txt",
            "//../secret.txt",
        ] {
            let (status, _, body) = get(port, path, "").await;
            assert_ne!(status, 200, "{path} was served");
            assert!(
                !String::from_utf8_lossy(&body).contains("SECRET"),
                "{path} leaked the file"
            );
        }

        // a directory without index.html is a 404, never a listing
        let (status, _, body) = get(port, "/sub/", "").await;
        assert_eq!(status, 404);
        assert!(!String::from_utf8_lossy(&body).contains("x.txt"));

        server.abort();
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn share_dirs_are_new_private_and_never_reused() {
        let a = fresh_share_dir().unwrap();
        let b = fresh_share_dir().unwrap();
        assert_ne!(a, b);
        assert!(a
            .file_name()
            .unwrap()
            .to_str()
            .unwrap()
            .starts_with("hb-share-"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&a).unwrap().permissions().mode() & 0o777,
                0o700
            );
        }
        // the exclusive create that fresh_share_dir relies on refuses an existing path
        assert_eq!(
            std::fs::DirBuilder::new().create(&a).unwrap_err().kind(),
            std::io::ErrorKind::AlreadyExists
        );
        std::fs::remove_dir(&a).unwrap();
        std::fs::remove_dir(&b).unwrap();
    }
}
