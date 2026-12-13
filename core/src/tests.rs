use super::*;
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// A raw HTTP/1.1 GET, so the test needs no HTTP client: (status, headers, body)
async fn get(port: u16, path: &str, extra: &str) -> (u16, String, Vec<u8>) {
    let mut s = tokio::net::TcpStream::connect(("127.0.0.1", port))
        .await
        .unwrap();
    let req = format!("GET {path} HTTP/1.1\r\nHost: 127.0.0.1\r\n{extra}Connection: close\r\n\r\n");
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
    assert!(
        a.file_name()
            .unwrap()
            .to_str()
            .unwrap()
            .starts_with("hb-share-")
    );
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

#[test]
fn video_extensions_in_any_case() {
    assert!(is_video(Path::new("/a/film.mkv")));
    assert!(is_video(Path::new("/a/FILM.MP4")));
    assert!(!is_video(Path::new("/a/notes.txt")));
    assert!(!is_video(Path::new("/a/mkv")));
}

/// Stand-in tools: shell scripts in their own temp folder, named the way `Tools::in_dir` looks for
/// them. Each test gets its own folder, so they can run in parallel.
struct FakeTools {
    dir: PathBuf,
    tools: Tools,
}

impl FakeTools {
    fn new(name: &str, ffmpeg: &str, cloudflared: &str) -> Self {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("hb-fake-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        for (file, body) in [
            ("ffmpeg", ffmpeg),
            ("cloudflared", cloudflared),
            ("ffprobe", "exit 1"),
        ] {
            let path = dir.join(file);
            std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let tools = Tools::in_dir(&dir, "");
        FakeTools { dir, tools }
    }
}

impl Drop for FakeTools {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

#[test]
fn missing_tools_are_named() {
    let fake = FakeTools::new("missing", "exit 0", "exit 0");
    assert!(fake.tools.missing().is_empty());
    std::fs::remove_file(&fake.tools.cloudflared).unwrap();
    assert_eq!(fake.tools.missing(), vec!["cloudflared"]);
}

fn recorder() -> (Arc<Mutex<Vec<u8>>>, impl Fn(u8) + Send + Sync) {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let sink = seen.clone();
    (seen, move |p| sink.lock().unwrap().push(p))
}

#[tokio::test]
async fn remux_progress_counts_up_and_ends_at_100() {
    let fake = FakeTools::new(
        "progress",
        // what -progress pipe:1 writes, with the banner on stderr
        "echo banner >&2\n\
         echo out_time_us=N/A\n\
         echo out_time_us=2500000\n\
         echo out_time_us=2600000\n\
         echo out_time_us=9990000\n\
         echo progress=end",
        "exit 0",
    );
    let (seen, progress) = recorder();
    run_ffmpeg_with_progress(&fake.tools, &[], Some(10.0), &progress)
        .await
        .unwrap();
    // each whole percent once, capped at 99 until ffmpeg exits cleanly
    assert_eq!(*seen.lock().unwrap(), vec![25, 26, 99, 100]);
}

#[tokio::test]
async fn remux_without_a_duration_only_reports_done() {
    let fake = FakeTools::new("no-duration", "echo out_time_us=2500000", "exit 0");
    let (seen, progress) = recorder();
    run_ffmpeg_with_progress(&fake.tools, &[], None, &progress)
        .await
        .unwrap();
    assert_eq!(*seen.lock().unwrap(), vec![100]);
}

#[tokio::test]
async fn remux_failure_keeps_ffmpegs_last_lines() {
    let fake = FakeTools::new(
        "fail",
        "for i in 1 2 3 4 5 6; do echo \"line $i\" >&2; done\nexit 1",
        "exit 0",
    );
    let (seen, progress) = recorder();
    let err = run_ffmpeg_with_progress(&fake.tools, &[], Some(10.0), &progress)
        .await
        .unwrap_err();
    assert_eq!(err, "line 3\nline 4\nline 5\nline 6");
    assert!(seen.lock().unwrap().is_empty());
}

#[tokio::test]
async fn output_that_isnt_utf8_is_read_to_the_end() {
    // ffmpeg echoes a file's metadata byte for byte, so a title can carry a stray 0xff
    let fake = FakeTools::new(
        "not-utf8",
        "printf 'a\\nb\\n\\377title\\nc\\nd\\n' >&2\nexit 1",
        "exit 0",
    );
    let (_, progress) = recorder();
    let err = run_ffmpeg_with_progress(&fake.tools, &[], None, &progress)
        .await
        .unwrap_err();
    assert_eq!(err, "b\n\u{fffd}title\nc\nd");
}

#[tokio::test]
async fn an_abandoned_start_leaves_no_temp_folder() {
    // a remux that never finishes, and says where it's writing
    let fake = FakeTools::new(
        "abandoned",
        "for last; do :; done\necho \"${last%/*}\" > \"$(dirname \"$0\")/share-dir\"\nexec sleep 30",
        "exit 0",
    );
    std::fs::write(
        &fake.tools.ffprobe,
        "#!/bin/sh\necho '{\"streams\":[{\"codec_name\":\"h264\"}],\"format\":{\"duration\":\"10\"}}'\n",
    )
    .unwrap();
    let marker = fake.dir.join("share-dir");
    let sharer = Sharer::default();
    let (_, progress) = recorder();
    // boxed, so that dropping it below really drops the future (a stack pin would outlive the drop)
    let mut start =
        Box::pin(sharer.start(&fake.tools, Path::new("/videos/film.mkv"), None, progress));
    // let it get as far as the remux, then drop it there, as quitting mid-remux does
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while !marker.exists() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the remux never started"
        );
        let _ = tokio::time::timeout(Duration::from_millis(50), &mut start).await;
    }
    let dir = PathBuf::from(std::fs::read_to_string(&marker).unwrap().trim());
    assert!(
        dir.starts_with(std::env::temp_dir()) && dir.exists(),
        "{dir:?}"
    );
    drop(start);
    assert!(!dir.exists(), "{dir:?} was left behind");
    assert_eq!(sharer.url(), None);
}

#[tokio::test]
async fn tunnel_url_is_read_from_cloudflareds_output() {
    let fake = FakeTools::new(
        "tunnel",
        "exit 0",
        // the API host in an earlier line is never taken for the tunnel
        "echo 'ERR failed to reach https://api.trycloudflare.com, retrying' >&2\n\
         echo '|  https://quiet-river-1234.trycloudflare.com  |' >&2\n\
         exec sleep 30",
    );
    let (url, mut child) = start_tunnel(&fake.tools, 1).await.unwrap();
    assert_eq!(url, "https://quiet-river-1234.trycloudflare.com");
    // still running until it's stopped
    assert!(child.try_wait().unwrap().is_none());
    child.start_kill().unwrap();
    let status = tokio::time::timeout(Duration::from_secs(5), child.wait())
        .await
        .unwrap()
        .unwrap();
    assert!(!status.success());
}

#[tokio::test]
async fn a_tunnel_that_exits_fails_at_once() {
    let fake = FakeTools::new("tunnel-exit", "exit 0", "echo 'no network' >&2\nexit 1");
    let started = std::time::Instant::now();
    let err = start_tunnel(&fake.tools, 1).await.unwrap_err();
    assert!(err.contains("never reported a public URL"), "{err}");
    // not after the 45 second timeout
    assert!(started.elapsed() < Duration::from_secs(5));
}

#[tokio::test]
async fn only_absolute_video_paths_reach_the_tools() {
    // ffprobe here would succeed with no tracks, so an error can only come from the path check
    let fake = FakeTools::new("relative", "exit 0", "exit 0");
    std::fs::write(&fake.tools.ffprobe, "#!/bin/sh\necho '{}'\n").unwrap();
    for path in ["-show_entries.mkv", "film.mkv", "./film.mkv"] {
        let err = probe_subtitles(&fake.tools, Path::new(path))
            .await
            .unwrap_err();
        assert!(err.contains("isn't an absolute path"), "{path}: {err}");
    }
    let tracks = probe_subtitles(&fake.tools, Path::new("/videos/film.mkv"))
        .await
        .unwrap();
    assert!(tracks.is_empty());
}
