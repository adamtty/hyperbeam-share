// Remux a local video, extract subtitles, serve it locally, tunnel it out, hand you a URL for
// Hyperbeam. This is the window; the work itself is in hyperbeam-core and runs on a tokio runtime.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use gpui::{
    ActivityGuard, App, Bounds, ClipboardItem, Context, Div, FocusHandle, Global, KeyBinding, Menu,
    MenuItem, PathPromptOptions, Role, SharedString, Stateful, SystemMenuType, Task,
    TitlebarOptions, Toggled, Window, WindowBounds, WindowOptions, actions, div, prelude::*, px,
    rgb, size, text,
};
use gpui_platform::application;
use hyperbeam_core::{self as core, Sharer, SubtitleTrack, Tools, UpdateInfo};

actions!(
    hyperbeam_share,
    [ChooseVideo, CloseWindow, Quit, FocusNext, FocusPrev]
);

const VERSION: &str = env!("CARGO_PKG_VERSION");

/// The version the update check compares against. A debug build can pretend to be another one with
/// HB_PRETEND_VERSION (e.g. 0.0.1), to see the update banner without a newer release; a release build
/// always uses its own.
fn running_version() -> String {
    #[cfg(debug_assertions)]
    if let Ok(version) = std::env::var("HB_PRETEND_VERSION") {
        return version;
    }
    VERSION.to_string()
}

/// How long "Copied!" shows on the Copy URL button.
const COPIED_FOR: Duration = Duration::from_millis(1200);

mod colors {
    pub const BACKGROUND: u32 = 0x111111;
    pub const TEXT: u32 = 0xeeeeee;
    pub const DIM: u32 = 0x999999;
    pub const LABEL: u32 = 0xcccccc;
    pub const PANEL: u32 = 0x1c1c1c;
    pub const BORDER: u32 = 0x444444;
    pub const PRIMARY: u32 = 0x2563eb;
    pub const PRIMARY_HOVER: u32 = 0x1d4ed8;
    pub const SECONDARY: u32 = 0x333333;
    pub const SECONDARY_HOVER: u32 = 0x3f3f3f;
    pub const DISABLED: u32 = 0x444444;
    pub const FOCUS: u32 = 0x93c5fd;
    pub const STATUS: u32 = 0xf59e0b;
    pub const URL: u32 = 0x4ade80;
    pub const BANNER: u32 = 0x1e293b;
    pub const SELECTED: u32 = 0x1e3a8a;
}

/// The tokio runtime the shares run on, the one share that can be running, and where its tools are.
/// It's taken out of the app when the app quits, so the share is stopped exactly once.
struct Backend {
    runtime: tokio::runtime::Runtime,
    sharer: Arc<Sharer>,
    tools: Arc<Tools>,
}

impl Global for Backend {}

impl Backend {
    fn new() -> Self {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .thread_name("hyperbeam-share")
            .build()
            .expect("couldn't start the tokio runtime");
        Backend {
            runtime,
            sharer: Arc::new(Sharer::default()),
            tools: Arc::new(find_tools()),
        }
    }

    /// Ends the running share, if there is one; returns whether there was.
    fn stop(&self) -> bool {
        // the tunnel process and the server task belong to the runtime, so end them inside it
        let _inside = self.runtime.enter();
        self.sharer.stop()
    }

    /// Stops the share and drops every task still running (a remux, a tunnel that's starting), which
    /// kills their processes and deletes their temp folders.
    fn shut_down(self) {
        self.stop();
        self.runtime.shutdown_timeout(Duration::from_millis(500));
    }
}

/// ffmpeg, ffprobe and cloudflared sit beside the executable in the app bundle (Contents/MacOS). A
/// debug build run with `cargo run` also looks in binaries/, where the README has them put.
fn find_tools() -> Tools {
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(Path::to_path_buf))
        .unwrap_or_default();
    let bundled = Tools::in_dir(&exe_dir, "");
    #[cfg(debug_assertions)]
    if !bundled.missing().is_empty() {
        let dev_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../binaries");
        let suffix = format!("-{}-apple-darwin", std::env::consts::ARCH);
        return Tools::in_dir(&dev_dir, &suffix);
    }
    bundled
}

/// What the window knows. `render` is the only place that turns this into which buttons work and
/// what shows, so they can't drift apart from it.
struct ShareWindow {
    focus: FocusHandle,
    /// Why nothing can be shared at all (a bundled tool is missing), if that's the case.
    broken: Option<SharedString>,
    /// The chosen video.
    path: Option<PathBuf>,
    /// Its subtitle tracks, and the one chosen (None for no subtitles).
    tracks: Vec<SubtitleTrack>,
    sub_index: Option<u32>,
    /// Reading the chosen video's subtitle tracks.
    probing: bool,
    /// The chosen video was probed, so it can be shared.
    ready: bool,
    /// A Prepare & Share is running.
    preparing: bool,
    /// The running share's URL, None when nothing is being shared.
    share_url: Option<SharedString>,
    /// The line under the buttons: progress, warnings and errors.
    status: SharedString,
    /// A newer release, if GitHub has one.
    update: Option<UpdateInfo>,
    /// Showing "Copied!", until this task resets it.
    copied: Option<Task<()>>,
    /// Held while a share is starting or running, so that macOS doesn't put the app on App Nap in
    /// the background, which lowers its priority and throttles its timers: the remux, the tunnel
    /// and the server Hyperbeam is streaming from all run in this process.
    awake: Option<ActivityGuard>,
}

impl ShareWindow {
    fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let focus = cx.focus_handle();
        window.focus(&focus, cx);

        let backend = cx.global::<Backend>();
        let missing = backend.tools.missing();
        let broken = (!missing.is_empty()).then(|| {
            format!(
                "This copy of the app is missing {}, so it can't share anything. Reinstall it from the releases page.",
                missing.join(", ")
            )
            .into()
        });

        // Once per launch: if GitHub has a newer release, say so. A failed check (offline,
        // rate-limited) stays quiet; it isn't worth interrupting a share for.
        let check = backend
            .runtime
            .spawn_blocking(|| core::check_for_update(&running_version()));
        cx.spawn(async move |this, cx| {
            if let Ok(Ok(Some(update))) = check.await {
                this.update(cx, |this, cx| {
                    this.update = Some(update);
                    cx.notify();
                })
                .ok();
            }
        })
        .detach();

        ShareWindow {
            focus,
            status: broken.clone().unwrap_or_default(),
            broken,
            path: None,
            tracks: Vec::new(),
            sub_index: None,
            probing: false,
            ready: false,
            preparing: false,
            share_url: None,
            update: None,
            copied: None,
            awake: None,
        }
    }

    fn busy(&self) -> bool {
        self.probing || self.preparing
    }

    fn sharing(&self) -> bool {
        self.share_url.is_some()
    }

    fn can_choose(&self) -> bool {
        self.broken.is_none() && !self.busy() && !self.sharing()
    }

    fn can_share(&self) -> bool {
        self.can_choose() && self.ready
    }

    /// Keeps the app off App Nap until `sleep_if_idle` finds no share starting or running.
    fn stay_awake(&mut self, cx: &mut Context<Self>) {
        if self.awake.is_none() {
            self.awake = Some(
                cx.background_executor()
                    .prevent_app_nap("Preparing or serving a video for Hyperbeam"),
            );
        }
    }

    fn sleep_if_idle(&mut self) {
        if !self.preparing && !self.sharing() {
            self.awake = None;
        }
    }

    fn choose_video(&mut self, cx: &mut Context<Self>) {
        if !self.can_choose() {
            return;
        }
        let picked = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some("Choose".into()),
        });
        cx.spawn(async move |this, cx| {
            let Ok(Ok(Some(paths))) = picked.await else {
                return;
            };
            let Some(path) = paths.into_iter().next() else {
                return;
            };
            this.update(cx, |this, cx| this.probe(path, cx)).ok();
        })
        .detach();
    }

    fn probe(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        if !self.can_choose() {
            return;
        }
        self.tracks.clear();
        self.sub_index = None;
        self.ready = false;
        if !core::is_video(&path) {
            self.path = None;
            self.status = format!(
                "That isn't a video this app can share. Choose a {} file.",
                core::VIDEO_EXTENSIONS.join(", ")
            )
            .into();
            cx.notify();
            return;
        }
        self.path = Some(path.clone());
        self.probing = true;
        self.status = "Probing subtitle tracks…".into();
        cx.notify();

        let backend = cx.global::<Backend>();
        let tools = backend.tools.clone();
        let probe = backend
            .runtime
            .spawn(async move { core::probe_subtitles(&tools, &path).await });
        cx.spawn(async move |this, cx| {
            let result = probe.await.unwrap_or_else(|e| Err(e.to_string()));
            this.update(cx, |this, cx| {
                this.probing = false;
                match result {
                    Ok(tracks) => {
                        this.status = match tracks.len() {
                            0 => "No subtitle tracks found in this file.".into(),
                            n => format!("Found {n} subtitle track(s).").into(),
                        };
                        this.tracks = tracks;
                        this.ready = true;
                    }
                    Err(e) => this.status = format!("Probe failed: {e}").into(),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn share(&mut self, cx: &mut Context<Self>) {
        let Some(path) = self.path.clone().filter(|_| self.can_share()) else {
            return;
        };
        self.preparing = true;
        self.stay_awake(cx);
        self.status =
            "Remuxing and starting the tunnel — this can take a little while for large files…"
                .into();
        cx.notify();

        let backend = cx.global::<Backend>();
        let (tools, sharer) = (backend.tools.clone(), backend.sharer.clone());
        let sub_index = self.sub_index;
        let (progress_tx, mut progress) = tokio::sync::mpsc::unbounded_channel();
        let start = backend.runtime.spawn(async move {
            sharer
                .start(&tools, &path, sub_index, move |percent| {
                    let _ = progress_tx.send(percent);
                })
                .await
        });

        cx.spawn(async move |this, cx| {
            // the channel closes when the share has finished starting, either way
            while let Some(percent) = progress.recv().await {
                this.update(cx, |this, cx| {
                    this.status = if percent >= 100 {
                        "Remuxed. Extracting subtitles and starting the tunnel…".into()
                    } else {
                        format!("Remuxing… {percent}%").into()
                    };
                    cx.notify();
                })
                .ok();
            }
            let result = start.await.unwrap_or_else(|e| Err(e.to_string()));
            this.update(cx, |this, cx| {
                this.preparing = false;
                match result {
                    Ok(share) => {
                        this.share_url = Some(share.url.into());
                        this.status = share.warnings.join("\n").into();
                    }
                    // start ends any earlier share before it begins, so nothing is running now
                    Err(e) => {
                        this.share_url = None;
                        this.status = format!("Failed: {e}").into();
                    }
                }
                this.sleep_if_idle();
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn stop(&mut self, cx: &mut Context<Self>) {
        let stopped = cx.try_global::<Backend>().is_some_and(Backend::stop);
        self.share_url = None;
        self.copied = None;
        self.sleep_if_idle();
        self.status = if stopped {
            "Stopped — tunnel closed and temp files removed.".into()
        } else {
            "Nothing was being shared.".into()
        };
        cx.notify();
    }

    fn copy_url(&mut self, cx: &mut Context<Self>) {
        let Some(url) = &self.share_url else { return };
        cx.write_to_clipboard(ClipboardItem::new_string(url.to_string()));
        let reset = cx.background_executor().timer(COPIED_FOR);
        self.copied = Some(cx.spawn(async move |this, cx| {
            reset.await;
            this.update(cx, |this, cx| {
                this.copied = None;
                cx.notify();
            })
            .ok();
        }));
        cx.notify();
    }

    fn track_label(track: &SubtitleTrack) -> String {
        let mut label = format!("#{} — {}", track.index, track.codec);
        if let Some(language) = &track.language {
            label.push_str(&format!(" [{language}]"));
        }
        if let Some(title) = &track.title {
            label.push_str(&format!(" — {title}"));
        }
        label
    }

    fn render_update(&self) -> Option<impl IntoElement> {
        let update = self.update.as_ref()?;
        Some(
            div()
                .id("update")
                .role(Role::Banner)
                .flex()
                .items_center()
                .justify_between()
                .gap_3()
                .px_3()
                .py_2()
                .rounded_md()
                .bg(rgb(colors::BANNER))
                .text_sm()
                .child(text!(
                    id = "update-text",
                    format!(
                        "Version {} is available (you have {}).",
                        update.latest, update.current
                    )
                ))
                .child(
                    button("update-open", "Download", Kind::Primary, true)
                        .on_click(|_, _, cx| cx.open_url(core::LATEST_RELEASE_PAGE)),
                ),
        )
    }

    fn render_tracks(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let enabled = self.can_share();
        let options = std::iter::once((None, "None".to_string()))
            .chain(
                self.tracks
                    .iter()
                    .map(|t| (Some(t.index), Self::track_label(t))),
            )
            .collect::<Vec<_>>();
        let count = options.len();

        div()
            .id("subs")
            .role(Role::RadioGroup)
            .aria_label("Subtitle track")
            .flex()
            .flex_col()
            .max_h(px(150.))
            .overflow_y_scroll()
            .p_1()
            .rounded_md()
            .border_1()
            .border_color(rgb(colors::BORDER))
            .bg(rgb(colors::PANEL))
            .when(!enabled, |list| list.opacity(0.5))
            .children(options.into_iter().enumerate().map(|(i, (index, label))| {
                let selected = self.sub_index == index;
                div()
                    .id(("sub", i))
                    .role(Role::RadioButton)
                    .aria_label(SharedString::from(label.clone()))
                    .aria_toggled(if selected {
                        Toggled::True
                    } else {
                        Toggled::False
                    })
                    .aria_position_in_set(i + 1)
                    .aria_size_of_set(count)
                    .flex()
                    .items_center()
                    .gap_2()
                    .px_2()
                    .py_1()
                    .rounded_sm()
                    .border_1()
                    .border_color(gpui::transparent_black())
                    .text_sm()
                    .when(selected, |row| row.bg(rgb(colors::SELECTED)))
                    .child(
                        div()
                            .size(px(10.))
                            .flex_none()
                            .rounded_full()
                            .border_1()
                            .border_color(rgb(colors::LABEL))
                            .when(selected, |dot| dot.bg(rgb(colors::LABEL))),
                    )
                    .child(div().truncate().child(label))
                    .when(enabled, |row| {
                        row.focusable()
                            .tab_stop(true)
                            .cursor_pointer()
                            .hover(|s| s.bg(rgb(colors::SECONDARY)))
                            .focus_visible(|s| s.border_color(rgb(colors::FOCUS)))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.sub_index = index;
                                cx.notify();
                            }))
                    })
            }))
    }

    fn render_result(&self, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        let url = self.share_url.clone()?;
        let copy_label = if self.copied.is_some() {
            "Copied!"
        } else {
            "Copy URL"
        };
        Some(
            div()
                .id("result")
                .role(Role::Group)
                .aria_label("Share URL")
                .flex()
                .flex_col()
                .gap_2()
                .p_3()
                .rounded_md()
                .bg(rgb(colors::PANEL))
                .child(text!(id = "url-intro", "Paste this into Hyperbeam:"))
                .child(
                    div()
                        .id("url")
                        .text_sm()
                        .text_color(rgb(colors::URL))
                        .child(text!(id = "url-text", url)),
                )
                .child(
                    div().flex().child(
                        button("copy", copy_label, Kind::Secondary, true)
                            .on_click(cx.listener(|this, _, _, cx| this.copy_url(cx))),
                    ),
                ),
        )
    }
}

impl Render for ShareWindow {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let sharing = self.sharing();
        div()
            .id("root")
            .role(Role::Application)
            .aria_label("Hyperbeam Share")
            .track_focus(&self.focus)
            .key_context("ShareWindow")
            .on_action(cx.listener(|this, _: &ChooseVideo, _, cx| this.choose_video(cx)))
            .on_action(|_: &CloseWindow, window, _| window.remove_window())
            .on_action(|_: &FocusNext, window, cx| window.focus_next(cx))
            .on_action(|_: &FocusPrev, window, cx| window.focus_prev(cx))
            .size_full()
            .flex()
            .flex_col()
            .gap_3()
            .p_6()
            .overflow_y_scroll()
            .bg(rgb(colors::BACKGROUND))
            .text_color(rgb(colors::TEXT))
            .text_base()
            .children(self.render_update())
            .child(
                div()
                    .id("heading")
                    .role(Role::Heading)
                    .aria_level(1)
                    .text_xl()
                    .font_weight(gpui::FontWeight::BOLD)
                    .child(text!(id = "heading-text", "Hyperbeam Share")),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(
                        div().flex().child(
                            button(
                                "pick",
                                "Choose video file…",
                                Kind::Primary,
                                self.can_choose(),
                            )
                            .when(self.can_choose(), |b| {
                                b.on_click(cx.listener(|this, _, _, cx| this.choose_video(cx)))
                            }),
                        ),
                    )
                    .children(self.path.as_ref().map(|path| {
                        div()
                            .text_xs()
                            .text_color(rgb(colors::DIM))
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_ellipsis_middle()
                            .child(text!(id = "path-text", path.to_string_lossy().to_string()))
                    })),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(
                        div()
                            .text_sm()
                            .text_color(rgb(colors::LABEL))
                            .child(text!(id = "subs-label", "Subtitle track")),
                    )
                    .child(self.render_tracks(cx)),
            )
            .child(
                div()
                    .flex()
                    .gap_2()
                    .child(
                        button("go", "Prepare & Share", Kind::Primary, self.can_share())
                            .when(self.can_share(), |b| {
                                b.on_click(cx.listener(|this, _, _, cx| this.share(cx)))
                            }),
                    )
                    .when(sharing, |row| {
                        row.child(
                            button("stop", "Stop Sharing", Kind::Secondary, true)
                                .on_click(cx.listener(|this, _, _, cx| this.stop(cx))),
                        )
                    }),
            )
            .when(!self.status.is_empty(), |root| {
                root.child(
                    div()
                        .id("status")
                        .role(Role::Status)
                        .text_xs()
                        .text_color(rgb(colors::STATUS))
                        .child(text!(id = "status-text", self.status.clone())),
                )
            })
            .children(self.render_result(cx))
    }
}

#[derive(Clone, Copy)]
enum Kind {
    Primary,
    Secondary,
}

/// A button: focusable, reachable with Tab and pressed with Enter or Space when enabled, greyed out
/// and inert when not. The caller adds `on_click` only when it's enabled.
fn button(
    id: &'static str,
    label: impl Into<SharedString>,
    kind: Kind,
    enabled: bool,
) -> Stateful<Div> {
    let label = label.into();
    let (bg, hover) = match kind {
        Kind::Primary => (colors::PRIMARY, colors::PRIMARY_HOVER),
        Kind::Secondary => (colors::SECONDARY, colors::SECONDARY_HOVER),
    };
    let button = div()
        .id(id)
        .role(Role::Button)
        .aria_label(label.clone())
        .flex_none()
        .px_4()
        .py_2()
        .rounded_md()
        .border_1()
        .border_color(gpui::transparent_black())
        .text_sm()
        .text_color(gpui::white())
        .child(label);
    if enabled {
        button
            .focusable()
            .tab_stop(true)
            .cursor_pointer()
            .bg(rgb(bg))
            .hover(move |s| s.bg(rgb(hover)))
            .focus_visible(|s| s.border_color(rgb(colors::FOCUS)))
    } else {
        button
            .bg(rgb(colors::DISABLED))
            .text_color(rgb(colors::DIM))
    }
}

fn set_menus(cx: &mut App) {
    cx.set_menus([
        Menu::new("Hyperbeam Share").items([
            MenuItem::os_submenu("Services", SystemMenuType::Services),
            MenuItem::separator(),
            MenuItem::action("Quit Hyperbeam Share", Quit),
        ]),
        Menu::new("File").items([
            MenuItem::action("Choose Video File…", ChooseVideo),
            MenuItem::separator(),
            MenuItem::action("Close Window", CloseWindow),
        ]),
    ]);
}

fn main() {
    application().run(|cx: &mut App| {
        cx.set_global(Backend::new());

        cx.bind_keys([
            KeyBinding::new("cmd-o", ChooseVideo, None),
            KeyBinding::new("cmd-w", CloseWindow, None),
            KeyBinding::new("cmd-q", Quit, None),
            KeyBinding::new("tab", FocusNext, None),
            KeyBinding::new("shift-tab", FocusPrev, None),
        ]);
        cx.on_action(|_: &Quit, cx| cx.quit());
        set_menus(cx);

        // One window: closing it quits.
        cx.on_window_closed(|cx, _| {
            if cx.windows().is_empty() {
                cx.quit();
            }
        })
        .detach();

        // Don't leave a tunnel, an ffmpeg or temp files behind when the app quits.
        cx.on_app_quit(|cx| {
            if cx.has_global::<Backend>() {
                cx.remove_global::<Backend>().shut_down();
            }
            async {}
        })
        .detach();

        let bounds = Bounds::centered(None, size(px(520.), px(560.)), cx);
        cx.open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                titlebar: Some(TitlebarOptions {
                    title: Some("Hyperbeam Share".into()),
                    ..Default::default()
                }),
                ..Default::default()
            },
            |window, cx| {
                cx.new(|cx| {
                    let mut view = ShareWindow::new(window, cx);
                    // `hyperbeam-share <video>` starts with that video chosen. It's made absolute
                    // here (the core takes nothing else); anything that isn't an existing file, like
                    // the -psn_ argument older macOS versions pass, is ignored.
                    if let Some(path) = std::env::args_os()
                        .nth(1)
                        .and_then(|arg| std::fs::canonicalize(arg).ok())
                        .filter(|path| path.is_file())
                    {
                        view.probe(path, cx);
                    }
                    view
                })
            },
        )
        .detach_and_log_err(cx);
        cx.activate(true);
    });
}
