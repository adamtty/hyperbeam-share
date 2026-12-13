//! Remux a local video, extract subtitles, serve it locally, tunnel it out, hand back a URL for
//! Hyperbeam. Everything here runs on a tokio runtime and knows nothing about the window.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Mutex;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use tokio::io::{AsyncBufReadExt, AsyncRead, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tower_http::services::ServeDir;

pub mod parse;
pub use parse::SubtitleTrack;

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

/// File extensions the app offers to share (the same list the file dialog used to filter on).
pub const VIDEO_EXTENSIONS: &[&str] = &["mkv", "mp4", "mov", "avi", "webm"];

/// Codecs Chromium (which Hyperbeam runs) can play from an MP4 without re-encoding.
const BROWSER_VIDEO_CODECS: &[&str] = &["h264", "hevc", "av1", "vp9"];

const TUNNEL_TIMEOUT: Duration = Duration::from_secs(45);

/// How many of ffmpeg's last stderr lines an error message keeps (the rest is banner).
const FFMPEG_ERROR_LINES: usize = 4;

/// Where the bundled ffmpeg, ffprobe and cloudflared live. They're always run by absolute path, with
/// argument lists and never through a shell.
#[derive(Clone, Debug)]
pub struct Tools {
    pub ffmpeg: PathBuf,
    pub ffprobe: PathBuf,
    pub cloudflared: PathBuf,
}

impl Tools {
    /// The three tools in `dir`, each named with `suffix` after it (e.g. "-aarch64-apple-darwin" for
    /// the copies in `binaries/`, or "" inside the app bundle).
    pub fn in_dir(dir: &Path, suffix: &str) -> Self {
        let tool = |name: &str| dir.join(format!("{name}{suffix}"));
        Tools {
            ffmpeg: tool("ffmpeg"),
            ffprobe: tool("ffprobe"),
            cloudflared: tool("cloudflared"),
        }
    }

    /// The tools that are missing, by name, so the window can say what's wrong before anything runs.
    pub fn missing(&self) -> Vec<&'static str> {
        [
            ("ffmpeg", &self.ffmpeg),
            ("ffprobe", &self.ffprobe),
            ("cloudflared", &self.cloudflared),
        ]
        .into_iter()
        .filter(|(_, path)| !path.is_file())
        .map(|(name, _)| name)
        .collect()
    }
}

/// Whether `path` has one of [`VIDEO_EXTENSIONS`], in any case.
pub fn is_video(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| VIDEO_EXTENSIONS.iter().any(|v| v.eq_ignore_ascii_case(e)))
}

fn utf8(path: &Path) -> Result<&str, String> {
    path.to_str()
        .ok_or_else(|| "The file's path isn't valid UTF-8, so ffmpeg can't be given it.".into())
}

/// The chosen video's path as ffprobe and ffmpeg are given it. Only an absolute path is taken: it
/// starts with "/", so neither tool can mistake it for an option, however the file is named.
fn video_arg(path: &Path) -> Result<&str, String> {
    if !path.is_absolute() {
        return Err(format!("{} isn't an absolute path.", path.display()));
    }
    utf8(path)
}

fn command(program: &Path) -> Command {
    let mut cmd = Command::new(program);
    cmd.stdin(Stdio::null()).kill_on_drop(true);
    cmd
}

async fn ffprobe(tools: &Tools, args: &[&str]) -> Result<String, String> {
    let out = command(&tools.ffprobe)
        .args(args)
        .output()
        .await
        .map_err(|e| format!("couldn't run ffprobe: {e}"))?;
    if !out.status.success() {
        return Err(String::from_utf8_lossy(&out.stderr).trim().to_string());
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// ffmpeg's last few stderr lines, which hold the actual error; the rest is banner.
fn ffmpeg_error(stderr: &str) -> String {
    let tail: Vec<&str> = stderr.lines().rev().take(FFMPEG_ERROR_LINES).collect();
    tail.into_iter().rev().collect::<Vec<_>>().join("\n")
}

async fn run_ffmpeg(tools: &Tools, args: &[&str]) -> Result<(), String> {
    let out = command(&tools.ffmpeg)
        .args(args)
        .output()
        .await
        .map_err(|e| format!("couldn't run ffmpeg: {e}"))?;
    if !out.status.success() {
        return Err(ffmpeg_error(&String::from_utf8_lossy(&out.stderr)));
    }
    Ok(())
}

/// Sends each line `reader` produces to `tx`, and keeps reading after `tx`'s receiver is gone, so the
/// process writing it never blocks on a full pipe.
fn forward_lines(
    reader: impl AsyncRead + Unpin + Send + 'static,
    tx: mpsc::UnboundedSender<String>,
) {
    tokio::spawn(async move {
        let mut lines = LossyLines::new(reader);
        while let Some(line) = lines.next().await {
            let _ = tx.send(line);
        }
    });
}

/// Reads a tool's output a line at a time, to the end. Bytes that aren't UTF-8 (ffmpeg echoes a
/// file's metadata as it is) become U+FFFD rather than ending the read, which would stop draining
/// the pipe and lose the lines after it.
struct LossyLines<R> {
    reader: BufReader<R>,
    buf: Vec<u8>,
}

impl<R: AsyncRead + Unpin> LossyLines<R> {
    fn new(reader: R) -> Self {
        Self {
            reader: BufReader::new(reader),
            buf: Vec::new(),
        }
    }

    /// The next line without its line ending, or `None` at the end of the stream (or on a read error).
    async fn next(&mut self) -> Option<String> {
        self.buf.clear();
        match self.reader.read_until(b'\n', &mut self.buf).await {
            Ok(0) | Err(_) => None,
            Ok(_) => {
                let line = String::from_utf8_lossy(&self.buf);
                Some(line.trim_end_matches(['\r', '\n']).to_string())
            }
        }
    }
}

/// Runs ffmpeg like `run_ffmpeg`, and while it works calls `progress` each time the whole percent
/// changes, then with 100 once ffmpeg exits cleanly. Without a known duration only that final 100 is
/// sent: there's nothing to measure against until then.
async fn run_ffmpeg_with_progress(
    tools: &Tools,
    args: &[&str],
    total_secs: Option<f64>,
    progress: &(dyn Fn(u8) + Send + Sync),
) -> Result<(), String> {
    // -progress writes key=value lines to stdout; -nostats drops the stderr status line it replaces
    let mut child = command(&tools.ffmpeg)
        .args(["-nostats", "-progress", "pipe:1"])
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("couldn't run ffmpeg: {e}"))?;

    let stderr = child.stderr.take().expect("stderr is piped");
    let tail = tokio::spawn(async move {
        let mut tail = VecDeque::with_capacity(FFMPEG_ERROR_LINES);
        let mut lines = LossyLines::new(stderr);
        while let Some(line) = lines.next().await {
            if tail.len() == FFMPEG_ERROR_LINES {
                tail.pop_front();
            }
            tail.push_back(line.trim_end().to_string());
        }
        Vec::from(tail).join("\n")
    });

    let mut lines = LossyLines::new(child.stdout.take().expect("stdout is piped"));
    let mut last_percent = None;
    while let Some(line) = lines.next().await {
        let Some(total) = total_secs else { continue };
        if let Some(done) = parse::progress_secs(&line) {
            // 100 means ffmpeg exited cleanly, which only the wait below can know
            let percent = parse::percent(done, total).min(99);
            if last_percent != Some(percent) {
                last_percent = Some(percent);
                progress(percent);
            }
        }
    }

    let status = child.wait().await.map_err(|e| format!("ffmpeg: {e}"))?;
    if status.success() {
        // the last out_time usually lands just short of the probed duration, and percent rounds
        // down, so without this the window would sit on 99%
        progress(100);
        return Ok(());
    }
    let msg = tail.await.unwrap_or_default();
    Err(if msg.trim().is_empty() {
        format!("ffmpeg failed ({status})")
    } else {
        msg
    })
}

/// The first video stream's codec and the file's duration, from one ffprobe run. The duration is only
/// for showing progress, so asking for it here adds no extra subprocess to wait on.
async fn probe_video(tools: &Tools, path: &str) -> Result<parse::VideoInfo, String> {
    let json = ffprobe(
        tools,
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
async fn probe_codec(tools: &Tools, path: &str, selector: &str) -> Result<Option<String>, String> {
    let codec = ffprobe(
        tools,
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

/// The video's subtitle tracks, for the window to offer.
pub async fn probe_subtitles(tools: &Tools, path: &Path) -> Result<Vec<SubtitleTrack>, String> {
    subtitle_tracks(tools, video_arg(path)?).await
}

async fn subtitle_tracks(tools: &Tools, path: &str) -> Result<Vec<SubtitleTrack>, String> {
    let json = ffprobe(
        tools,
        &[
            "-v",
            "error",
            "-select_streams",
            "s",
            "-show_entries",
            "stream=index,codec_name:stream_tags=language,title",
            "-of",
            "json",
            path,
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
    tools: &Tools,
    path: &str,
    out: &Path,
    warnings: &mut Vec<String>,
    progress: &(dyn Fn(u8) + Send + Sync),
) -> Result<(), String> {
    let info = probe_video(tools, path).await?;
    let video = info.codec.ok_or("No video stream found in this file.")?;
    let audio = probe_codec(tools, path, "a:0").await?;

    let out = utf8(out)?;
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
        out,
    ]);
    run_ffmpeg_with_progress(tools, &args, info.duration_secs, progress).await
}

/// Extracts the chosen subtitle track; returns the player's SUB_KIND.
async fn extract_subtitles(
    tools: &Tools,
    path: &str,
    sub_index: u32,
    dir: &Path,
) -> Result<&'static str, String> {
    let tracks = subtitle_tracks(tools, path).await?;
    let track = tracks
        .iter()
        .find(|t| t.index == sub_index)
        .ok_or(format!("Subtitle track #{sub_index} not found."))?;
    let (kind, file) = parse::subtitle_output(&track.codec);
    let map = format!("0:{sub_index}");
    let out = dir.join(file);
    let codec = if kind == "ass" { "copy" } else { "webvtt" };
    run_ffmpeg(
        tools,
        &["-y", "-i", path, "-map", &map, "-c:s", codec, utf8(&out)?],
    )
    .await?;
    Ok(kind)
}

/// Starts a quick tunnel to `port` and waits for cloudflared to report its public URL.
async fn start_tunnel(tools: &Tools, port: u16) -> Result<(String, Child), String> {
    let mut child = command(&tools.cloudflared)
        .args([
            "tunnel",
            "--no-autoupdate",
            "--url",
            &format!("http://127.0.0.1:{port}"),
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("couldn't start cloudflared: {e}"))?;

    // Both streams are drained for as long as cloudflared runs, so it never blocks on a full pipe.
    let (tx, mut rx) = mpsc::unbounded_channel();
    forward_lines(child.stdout.take().expect("stdout is piped"), tx.clone());
    forward_lines(child.stderr.take().expect("stderr is piped"), tx);

    // the channel closes once cloudflared has exited and both pipes are at their end
    let found = tokio::time::timeout(TUNNEL_TIMEOUT, async {
        while let Some(line) = rx.recv().await {
            if let Some(url) = parse::tunnel_url(&line) {
                return Some(url);
            }
        }
        None
    })
    .await
    .ok()
    .flatten();

    match found {
        Some(url) => Ok((url, child)),
        None => {
            let _ = child.start_kill();
            Err("cloudflared never reported a public URL (check your network, or that quick tunnels aren't being rate-limited).".into())
        }
    }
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

/// Fills `dir` with video.mp4, optional subs, index.html and any player assets.
async fn prepare_dir(
    tools: &Tools,
    path: &str,
    sub_index: Option<u32>,
    dir: &Path,
    progress: &(dyn Fn(u8) + Send + Sync),
) -> Result<Vec<String>, String> {
    let mut warnings = Vec::new();
    remux_video(tools, path, &dir.join("video.mp4"), &mut warnings, progress).await?;

    let mut sub_kind = "none";
    if let Some(index) = sub_index {
        match extract_subtitles(tools, path, index, dir).await {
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

/// A share's temp folder, deleted when this is dropped: when the share ends, and also when starting
/// it fails or is abandoned partway (the app quitting mid-remux drops the `start` future).
struct ShareDir(PathBuf);

impl Drop for ShareDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// The local server's task, stopped when this is dropped.
struct Server(JoinHandle<()>);

impl Drop for Server {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// A running share: the local server, the tunnel and the temp folder they serve. Dropping it ends
/// all three (the tunnel is a `kill_on_drop` child).
struct ActiveShare {
    url: String,
    tunnel: Child,
    _server: Server,
    _dir: ShareDir,
}

impl ActiveShare {
    fn shutdown(mut self) {
        let _ = self.tunnel.start_kill();
        // dropping the rest stops the server and deletes the folder
    }
}

/// What a share hands back to the window.
#[derive(Clone, Debug)]
pub struct ShareResult {
    pub url: String,
    pub warnings: Vec<String>,
}

/// The one share that can be running at a time. Its methods must be called inside the tokio runtime
/// the share runs on.
#[derive(Default)]
pub struct Sharer {
    active: Mutex<Option<ActiveShare>>,
    /// Held for the whole of `start`, so overlapping starts run one after the other and each ends
    /// the share before it, rather than one replacing another's without cleaning it up.
    starting: tokio::sync::Mutex<()>,
}

impl Sharer {
    /// Ends any earlier share, then remuxes `path` (with subtitle track `sub_index`, if any) into a
    /// fresh temp folder, serves it on 127.0.0.1 and tunnels it out. `progress` gets the remux's
    /// whole percent as it changes. On failure nothing is left running and the folder is gone.
    pub async fn start(
        &self,
        tools: &Tools,
        path: &Path,
        sub_index: Option<u32>,
        progress: impl Fn(u8) + Send + Sync,
    ) -> Result<ShareResult, String> {
        let _starting = self.starting.lock().await;
        self.stop();
        let path = video_arg(path)?;
        // from here on, returning early or being dropped deletes the folder and stops the server
        let dir = ShareDir(fresh_share_dir()?);

        let warnings = prepare_dir(tools, path, sub_index, &dir.0, &progress).await?;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .map_err(|e| e.to_string())?;
        let port = listener.local_addr().map_err(|e| e.to_string())?.port();
        let router = share_router(&dir.0);
        let server = Server(tokio::spawn(async move {
            let _ = axum::serve(listener, router).await;
        }));

        let (url, tunnel) = start_tunnel(tools, port).await?;

        let url = format!("{url}/");
        *self.active.lock().unwrap() = Some(ActiveShare {
            url: url.clone(),
            tunnel,
            _server: server,
            _dir: dir,
        });
        Ok(ShareResult { url, warnings })
    }

    /// Ends the running share, if there is one; returns whether there was.
    pub fn stop(&self) -> bool {
        // the lock is held through shutdown, so an overlapping stop waits for this one to finish
        // rather than reporting nothing running while the tunnel is still closing
        let mut active = self.active.lock().unwrap();
        match active.take() {
            Some(share) => {
                share.shutdown();
                true
            }
            None => false,
        }
    }

    /// The running share's URL, if a share is running.
    pub fn url(&self) -> Option<String> {
        self.active.lock().unwrap().as_ref().map(|s| s.url.clone())
    }
}

/// Where the update check asks for the newest release, and the page the Download button opens. Both
/// are fixed: nothing from the API's response is ever opened or run.
const LATEST_RELEASE_API: &str =
    "https://api.github.com/repos/adamtty/hyperbeam-share/releases/latest";
pub const LATEST_RELEASE_PAGE: &str = "https://github.com/adamtty/hyperbeam-share/releases/latest";

#[derive(Clone, Debug)]
pub struct UpdateInfo {
    pub current: String,
    pub latest: String,
}

/// Asks GitHub for the latest release and returns it if it's newer than `current`. It uses macOS's
/// own curl (this is a macOS-only app) so the app needs no TLS stack of its own just for this. This
/// blocks for up to ten seconds, so run it off the UI thread.
pub fn check_for_update(current: &str) -> Result<Option<UpdateInfo>, String> {
    let out = std::process::Command::new("/usr/bin/curl")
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
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("couldn't run curl: {e}"))?;
    if !out.status.success() {
        return Err(String::from_utf8_lossy(&out.stderr).trim().to_string());
    }

    let (Some(latest), Some(running)) = (
        parse::release_version(&String::from_utf8_lossy(&out.stdout)),
        parse::version(current),
    ) else {
        return Ok(None);
    };
    Ok((latest > running).then(|| UpdateInfo {
        current: current.to_string(),
        latest: format!("{}.{}.{}", latest.0, latest.1, latest.2),
    }))
}

#[cfg(test)]
mod tests;
