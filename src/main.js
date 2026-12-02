// Uses the globals exposed by `withGlobalTauri` so this page needs no bundler.
const { invoke } = window.__TAURI__.core;
const { open } = window.__TAURI__.dialog;
const { listen } = window.__TAURI__.event;

// What the window knows. `render` is the only place that turns this into which buttons work and
// what shows, so they can't drift apart from it.
const state = {
  path: null, // the chosen video
  probing: false, // reading the chosen video's subtitle tracks
  ready: false, // the chosen video was probed, so it can be shared
  preparing: false, // a Prepare & Share is running
  shareUrl: null, // the running share's URL, null when nothing is being shared
};

const pickBtn = document.getElementById("pick");
const pathEl = document.getElementById("path");
const subsSelect = document.getElementById("subs");
const goBtn = document.getElementById("go");
const stopBtn = document.getElementById("stop");
const logEl = document.getElementById("log");
const resultEl = document.getElementById("result");
const urlEl = document.getElementById("url");
const copyBtn = document.getElementById("copy");

function render() {
  const busy = state.probing || state.preparing;
  const sharing = state.shareUrl !== null;
  pathEl.textContent = state.path ?? "";
  pickBtn.disabled = busy || sharing;
  subsSelect.disabled = busy || sharing || !state.ready;
  goBtn.disabled = busy || sharing || !state.ready;
  stopBtn.style.display = sharing ? "inline-block" : "none";
  resultEl.style.display = sharing ? "block" : "none";
  urlEl.textContent = state.shareUrl ?? "";
}

pickBtn.addEventListener("click", async () => {
  const file = await open({
    multiple: false,
    filters: [{ name: "Video", extensions: ["mkv", "mp4", "mov", "avi", "webm"] }],
  });
  if (!file) return;

  Object.assign(state, { path: file, probing: true, ready: false });
  subsSelect.innerHTML = '<option value="">None</option>';
  logEl.textContent = "Probing subtitle tracks…";
  render();

  try {
    const tracks = await invoke("probe_subtitles", { path: file });
    for (const t of tracks) {
      const opt = document.createElement("option");
      opt.value = t.index;
      opt.textContent = `#${t.index} — ${t.codec}${t.language ? " [" + t.language + "]" : ""}${t.title ? " — " + t.title : ""}`;
      subsSelect.appendChild(opt);
    }
    state.ready = true;
    logEl.textContent = tracks.length
      ? `Found ${tracks.length} subtitle track(s).`
      : "No subtitle tracks found in this file.";
  } catch (e) {
    logEl.textContent = `Probe failed: ${e}`;
  } finally {
    state.probing = false;
    render();
  }
});

// Whole percent from the Rust side, sent only when the video's duration is known.
listen("remux-progress", ({ payload }) => {
  if (!state.preparing) return;
  logEl.textContent =
    payload >= 100
      ? "Remuxed. Extracting subtitles and starting the tunnel…"
      : `Remuxing… ${payload}%`;
});

goBtn.addEventListener("click", async () => {
  const subIndex = subsSelect.value === "" ? null : parseInt(subsSelect.value, 10);
  state.preparing = true;
  logEl.textContent = "Remuxing and starting the tunnel — this can take a little while for large files…";
  render();

  try {
    const result = await invoke("prepare_and_share", { path: state.path, subIndex });
    state.shareUrl = result.url;
    logEl.textContent = result.warnings.length ? result.warnings.join("\n") : "";
  } catch (e) {
    // prepare_and_share ends any earlier share before it starts, so nothing is running now
    state.shareUrl = null;
    logEl.textContent = `Failed: ${e}`;
  } finally {
    state.preparing = false;
    render();
  }
});

stopBtn.addEventListener("click", async () => {
  const stopped = await invoke("stop_sharing");
  state.shareUrl = null;
  logEl.textContent = stopped
    ? "Stopped — tunnel closed and temp files removed."
    : "Nothing was being shared.";
  render();
});

// On load, take the share state from the Rust side rather than assuming there's none: if the
// window reloads mid-share, Stop and the URL come back.
render();
invoke("current_share")
  .then((url) => {
    state.shareUrl = url;
    render();
  })
  .catch((e) => console.warn("Couldn't read the share state:", e));

// Once per launch: if GitHub has a newer release, say so. A failed check (offline, rate-limited)
// stays quiet; it isn't worth interrupting a share for.
const updateEl = document.getElementById("update");
invoke("check_for_update")
  .then((update) => {
    if (!update) return;
    document.getElementById("update-text").textContent =
      `Version ${update.latest} is available (you have ${update.current}).`;
    updateEl.style.display = "flex";
  })
  .catch((e) => console.warn("Update check failed:", e));

document.getElementById("update-open").addEventListener("click", () => {
  invoke("open_latest_release").catch((e) => {
    logEl.textContent = `Couldn't open the releases page: ${e}`;
  });
});

copyBtn.addEventListener("click", () => {
  navigator.clipboard.writeText(urlEl.textContent);
  copyBtn.textContent = "Copied!";
  setTimeout(() => (copyBtn.textContent = "Copy URL"), 1200);
});
