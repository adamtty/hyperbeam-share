//! Shares a video from the command line, with no window: the whole pipeline end to end, for trying
//! changes to the core against real ffmpeg and cloudflared.
//!
//!     cargo run -p hyperbeam-core --example share -- <video> [subtitle stream index]
//!
//! It uses the tools in src-tauri/binaries (see the README) and shares until you press Enter.

use std::path::{Path, PathBuf};

use hyperbeam_core::{Sharer, Tools};

#[tokio::main]
async fn main() -> Result<(), String> {
    let mut args = std::env::args().skip(1);
    let video = PathBuf::from(args.next().ok_or("usage: share <video> [subtitle index]")?);
    let sub_index = args
        .next()
        .map(|i| i.parse::<u32>().map_err(|e| e.to_string()))
        .transpose()?;

    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../src-tauri/binaries");
    let tools = Tools::in_dir(&dir, &format!("-{}-apple-darwin", std::env::consts::ARCH));
    if !tools.missing().is_empty() {
        return Err(format!(
            "missing from {}: {:?}",
            dir.display(),
            tools.missing()
        ));
    }

    let tracks = hyperbeam_core::probe_subtitles(&tools, &video).await?;
    for t in &tracks {
        eprintln!("subtitle track {t:?}");
    }

    let sharer = Sharer::default();
    let share = sharer
        .start(&tools, &video, sub_index, |p| eprintln!("remux {p}%"))
        .await?;
    for w in &share.warnings {
        eprintln!("warning: {w}");
    }
    println!("{}", share.url);

    eprintln!("Sharing. Press Enter to stop.");
    tokio::task::spawn_blocking(|| std::io::stdin().read_line(&mut String::new()))
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())?;
    eprintln!("stopped: {}", sharer.stop());
    Ok(())
}
