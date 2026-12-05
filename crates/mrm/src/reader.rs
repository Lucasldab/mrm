//! One chapter open in an external viewer (imv or rv).
//!
//! A [`ReaderSession`] owns everything that lives exactly as long as the
//! chapter is open: the page download task, the private tempdir the pages
//! land in, the viewer child process, the worker that streams later pages to
//! it over `imv-msg`/`rv-msg`, and the host window's fullscreen state.
//! Dropping the session tears all of it down. The owner ticks it, shows the
//! messages it returns, and on [`ReaderEvent::ViewerClosed`] (or any other way
//! of leaving) asks [`ReaderSession::completes_chapter`] whether to mark the
//! chapter read.

use std::path::PathBuf;
use std::sync::Arc;

use anyhow::Result;
use tempfile::TempDir;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::config::{ImvConfig, RvConfig, ViewerKind};
use crate::scraper::{source_unavailable, Registry};
use crate::state_log::open_viewer_log;
use crate::types::Chapter;

/// Which viewer to launch and how it is configured.
#[derive(Debug, Clone)]
pub struct ViewerSettings {
    pub kind: ViewerKind,
    pub imv: ImvConfig,
    pub rv: RvConfig,
}

impl ViewerSettings {
    pub fn from_config(config: &crate::config::Config) -> Self {
        Self {
            kind: config.viewer_kind(),
            imv: config.imv.clone(),
            rv: config.rv.clone(),
        }
    }
}

/// How the Reader was left. Only closing the viewer or moving on to the next
/// chapter says the chapter was read; Esc, the previous chapter and quitting
/// leave it as it was (`r` in Detail marks it by hand).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReaderExit {
    ViewerClosed,
    NextChapter,
    Back,
    PrevChapter,
    Quit,
}

impl ReaderExit {
    pub fn finished(self) -> bool {
        matches!(self, ReaderExit::ViewerClosed | ReaderExit::NextChapter)
    }
}

/// What a tick produced, in order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReaderEvent {
    /// A status-bar message (download errors, viewer problems).
    Message(String),
    /// The user closed the viewer; the Reader screen should close.
    ViewerClosed,
}

/// What the image fetcher sends to the reader: a page index and its file
/// (None = that page failed), or None when every page is resolved.
type ImageMessage = Option<(usize, Option<PathBuf>)>;

/// The running page download. Dropping it cancels the task.
struct PageFetch {
    pages: mpsc::Receiver<ImageMessage>,
    errors: mpsc::Receiver<String>,
    cancel: CancellationToken,
}

impl Drop for PageFetch {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

/// The viewer child and its IPC. Fields drop in order: the child is killed
/// first, then the send worker's queue closes and the imv config dir goes.
struct Viewer {
    child: ManagedChild,
    /// rv's socket path once known (imv is addressed by pid).
    socket: Option<String>,
    /// rv's socket path, delivered by its stdout-draining thread.
    socket_rx: Option<std::sync::mpsc::Receiver<String>>,
    /// Queue to the worker that runs imv-msg/rv-msg off the UI task.
    send_tx: Option<mpsc::UnboundedSender<Vec<String>>>,
    /// Failures reported by that worker.
    send_err_rx: Option<mpsc::UnboundedReceiver<String>>,
    /// imv config dir (private tempdir), alive for the viewer session.
    _imv_config_dir: Option<TempDir>,
}

pub struct ReaderSession {
    chapter: Chapter,
    settings: ViewerSettings,
    /// Off in tests: no hyprctl calls and no viewer logs in the state dir.
    on_desktop: bool,

    fetch: Option<PageFetch>,
    /// Pages received out of order, waiting for the ones before them.
    pending: Vec<(usize, Option<PathBuf>)>,
    next_expected: usize,
    /// Pages ready for the viewer, in page order.
    pages: Vec<PathBuf>,
    pages_ok: usize,
    pages_failed: usize,
    /// The fetch task reported completion (all pages resolved).
    loading_finished: bool,

    viewer: Option<Viewer>,
    /// Pages handed to the viewer so far.
    viewer_loaded_count: usize,
    viewer_drop_warned: bool,
    /// Spawning the viewer failed for this chapter; do not retry every tick.
    viewer_launch_failed: bool,
    /// A viewer was successfully launched for this chapter.
    viewer_launched: bool,
    /// The viewer child exited on its own.
    viewer_exited: bool,
    host_fullscreen: Option<HostFullscreen>,

    /// Holds the downloaded pages; deleted on drop.
    session_dir: Option<TempDir>,
}

impl ReaderSession {
    /// Start downloading `chapter`'s pages from its source. The viewer opens
    /// on the first tick that has a page ready.
    pub fn open(chapter: Chapter, registry: Arc<Registry>, settings: ViewerSettings) -> Self {
        let (tx, rx) = mpsc::channel::<ImageMessage>(32);
        let (err_tx, err_rx) = mpsc::channel::<String>(4);

        // A unique session directory for this chapter's images.
        let session_dir = tempfile::Builder::new().prefix("mrm_").tempdir().ok();
        let session_path = session_dir
            .as_ref()
            .map(|d| d.path().to_path_buf())
            .unwrap_or_else(std::env::temp_dir);

        let cancel = CancellationToken::new();
        let token = cancel.clone();
        let source = chapter.source.clone();
        let url = chapter.url.clone();
        tokio::spawn(async move {
            // Dropping the fetch future on cancel aborts its JoinSet.
            tokio::select! {
                _ = token.cancelled() => {}
                _ = fetch_chapter_images(&registry, &source, &url, session_path, tx, err_tx) => {}
            }
        });

        let mut session = Self::new(chapter, settings, rx, err_rx, cancel);
        session.session_dir = session_dir;
        session.on_desktop = true;
        session
    }

    fn new(
        chapter: Chapter,
        settings: ViewerSettings,
        pages: mpsc::Receiver<ImageMessage>,
        errors: mpsc::Receiver<String>,
        cancel: CancellationToken,
    ) -> Self {
        Self {
            chapter,
            settings,
            on_desktop: false,
            fetch: Some(PageFetch {
                pages,
                errors,
                cancel,
            }),
            pending: Vec::new(),
            next_expected: 0,
            pages: Vec::new(),
            pages_ok: 0,
            pages_failed: 0,
            loading_finished: false,
            viewer: None,
            viewer_loaded_count: 0,
            viewer_drop_warned: false,
            viewer_launch_failed: false,
            viewer_launched: false,
            viewer_exited: false,
            host_fullscreen: None,
            session_dir: None,
        }
    }

    pub fn chapter(&self) -> &Chapter {
        &self.chapter
    }

    /// Pages are still downloading.
    pub fn loading(&self) -> bool {
        self.fetch.is_some()
    }

    /// Pages downloaded and ready, in order.
    pub fn pages_ready(&self) -> usize {
        self.pages.len()
    }

    pub fn viewer_open(&self) -> bool {
        self.viewer.is_some()
    }

    pub fn viewer_name(&self) -> &'static str {
        match self.settings.kind {
            ViewerKind::Imv => "imv",
            ViewerKind::Rv => "rv",
        }
    }

    /// Whether leaving by `exit` finishes the chapter: the user closed the
    /// viewer or moved on, a viewer actually opened, and every page loaded.
    pub fn completes_chapter(&self, exit: ReaderExit) -> bool {
        should_mark_complete(
            self.viewer_launched && exit.finished(),
            self.loading_finished,
            self.pages_ok,
            self.pages_ok + self.pages_failed,
        )
    }

    /// Advance the session: collect downloaded pages, open the viewer or feed
    /// it new pages, and notice the viewer closing. Never blocks.
    pub fn tick(&mut self) -> Vec<ReaderEvent> {
        let mut events = Vec::new();

        // The viewer was closed by the user: stop loading.
        if let Some(v) = &mut self.viewer {
            if let Ok(Some(_)) = v.child.0.try_wait() {
                self.viewer = None;
                self.fetch = None;
                self.viewer_exited = true;
                if let Some(h) = self.host_fullscreen.take() {
                    restore_host_fullscreen(&h);
                }
                events.push(ReaderEvent::ViewerClosed);
                return events;
            }
        }

        // Failures from the imv-msg/rv-msg worker.
        let mut send_errs = Vec::new();
        if let Some(rx) = self.viewer.as_mut().and_then(|v| v.send_err_rx.as_mut()) {
            while let Ok(m) = rx.try_recv() {
                send_errs.push(m);
            }
        }
        if let Some(m) = send_errs.into_iter().next() {
            if !self.viewer_drop_warned {
                self.viewer_drop_warned = true;
                events.push(ReaderEvent::Message(m));
            }
        }

        // Keep ticking after loading ends while pages still wait for the
        // viewer (e.g. rv's socket path not known yet).
        if self.viewer_exited {
            return events;
        }
        if self.fetch.is_none()
            && (self.viewer_launch_failed || self.viewer_loaded_count >= self.pages.len())
        {
            return events;
        }

        // rv socket path, if the reader thread has produced it. Never blocks.
        if let Some(v) = &mut self.viewer {
            if v.socket.is_none() {
                let mut gone = false;
                if let Some(rx) = &v.socket_rx {
                    match rx.try_recv() {
                        Ok(path) if !path.is_empty() => {
                            v.socket = Some(path);
                            gone = true;
                        }
                        Ok(_) | Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                            gone = true;
                            if !self.viewer_drop_warned {
                                self.viewer_drop_warned = true;
                                events.push(ReaderEvent::Message(
                                    "rv gave no socket path; later pages not streamed".into(),
                                ));
                            }
                            // Treat everything as sent so the tick can go idle.
                            self.viewer_loaded_count = usize::MAX;
                        }
                        Err(std::sync::mpsc::TryRecvError::Empty) => {}
                    }
                }
                if gone {
                    v.socket_rx = None;
                }
            }
        }

        // Download errors go to the status bar.
        let mut done = false;
        if let Some(fetch) = &mut self.fetch {
            while let Ok(msg) = fetch.errors.try_recv() {
                events.push(ReaderEvent::Message(msg));
            }
            loop {
                match fetch.pages.try_recv() {
                    Ok(Some((idx, path))) => {
                        if path.is_some() {
                            self.pages_ok += 1;
                        } else {
                            self.pages_failed += 1;
                        }
                        self.pending.push((idx, path));
                    }
                    Ok(None) | Err(mpsc::error::TryRecvError::Disconnected) => {
                        done = true;
                        break;
                    }
                    Err(mpsc::error::TryRecvError::Empty) => break,
                }
            }
        }

        // Sort pending and flush in order. Failed pages (None) advance
        // next_expected without being pushed, so later pages aren't blocked.
        self.pending.sort_by_key(|(i, _)| *i);
        while self.pending.first().map(|(i, _)| *i) == Some(self.next_expected) {
            let (_, maybe_path) = self.pending.remove(0);
            self.next_expected += 1;
            if let Some(path) = maybe_path {
                self.pages.push(path);
            }
        }

        if self.viewer.is_none() {
            if !self.pages.is_empty() && !self.viewer_launch_failed {
                match self.launch_viewer() {
                    Ok(()) => self.viewer_launched = true,
                    Err(m) => {
                        // One error message; don't retry per tick.
                        events.push(ReaderEvent::Message(m));
                        self.viewer_launch_failed = true;
                    }
                }
            }
        } else {
            self.feed_viewer();
        }

        if done {
            self.loading_finished = true;
            self.fetch = None;
        }
        events
    }

    /// Send pages the viewer has not seen yet, one batch per tick. rv pages
    /// wait (stay queued) until its socket path is known.
    fn feed_viewer(&mut self) {
        let kind = self.settings.kind;
        let Some(v) = &mut self.viewer else {
            return;
        };
        let ready = match kind {
            ViewerKind::Imv => true,
            ViewerKind::Rv => v.socket.is_some(),
        };
        let total = self.pages.len();
        if !ready || self.viewer_loaded_count >= total {
            return;
        }
        let batch: Vec<String> = self.pages[self.viewer_loaded_count..total]
            .iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect();
        self.viewer_loaded_count = total;
        if v.send_tx.is_none() {
            // rv: the worker starts once the socket path is known.
            if let (ViewerKind::Rv, Some(sock)) = (kind, v.socket.clone()) {
                v.start_send_worker(kind, sock);
            }
        }
        if let Some(tx) = &v.send_tx {
            let _ = tx.send(batch);
        }
    }

    fn launch_viewer(&mut self) -> std::result::Result<(), String> {
        // Snapshot the host window's fullscreen state so it can be restored
        // after the viewer (which steals fullscreen on Hyprland) exits.
        if self.on_desktop {
            self.host_fullscreen = snapshot_host_fullscreen();
        }
        let log = self.on_desktop;
        let viewer = match self.settings.kind {
            ViewerKind::Imv => launch_imv(&self.settings.imv, &self.pages, log)?,
            ViewerKind::Rv => launch_rv(&self.settings.rv, &self.pages, log)?,
        };
        self.viewer_loaded_count = self.pages.len();
        self.viewer = Some(viewer);
        Ok(())
    }
}

impl Drop for ReaderSession {
    fn drop(&mut self) {
        self.fetch = None; // cancels the download task
        self.viewer = None; // kills the viewer, ends its IPC worker
        self.session_dir = None; // deletes /tmp/mrm_*/
        if let Some(h) = self.host_fullscreen.take() {
            restore_host_fullscreen(&h);
        }
    }
}

/// A chapter counts as read only when the user closed the viewer and every
/// page loaded: a mistaken open, a skipped chapter or a partly failed
/// download must not complete it.
fn should_mark_complete(
    user_closed: bool,
    loading_done: bool,
    pages_ok: usize,
    pages_total: usize,
) -> bool {
    user_closed && loading_done && pages_total > 0 && pages_ok == pages_total
}

// ---------------------------------------------------------------------------
// Viewer processes
// ---------------------------------------------------------------------------

/// Wrapper around std::process::Child that kills the process on drop.
/// Prevents the viewer from becoming an orphan when the TUI exits or panics.
struct ManagedChild(std::process::Child);

impl Drop for ManagedChild {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Check if a binary exists on PATH (or is an absolute/relative path that resolves).
fn binary_exists(bin: &str) -> bool {
    if bin.contains('/') {
        return std::path::Path::new(bin).is_file();
    }
    if let Ok(path) = std::env::var("PATH") {
        for dir in path.split(':') {
            if std::path::Path::new(dir).join(bin).is_file() {
                return true;
            }
        }
    }
    false
}

fn launch_imv(
    cfg: &ImvConfig,
    pages: &[PathBuf],
    log: bool,
) -> std::result::Result<Viewer, String> {
    // Write a temporary imv config to a fake XDG_CONFIG_HOME so imv picks
    // it up instead of the user's global config. The directory is a
    // private (0700) tempdir held for the viewer session.
    let cfg_dir = tempfile::Builder::new()
        .prefix("mrm_imv_")
        .tempdir()
        .map_err(|e| format!("imv config dir: {e}"))?;
    let imv_dir = cfg_dir.path().join("imv");
    std::fs::create_dir(&imv_dir)
        .and_then(|_| std::fs::write(imv_dir.join("config"), cfg.to_config_string()))
        .map_err(|e| format!("imv config: {e}"))?;

    let args: Vec<String> = pages
        .iter()
        .map(|p| p.to_string_lossy().into_owned())
        .collect();
    let bin = &cfg.binary;
    if !binary_exists(bin) {
        return Err(format!("{bin} not found in PATH"));
    }
    let stderr = log
        .then(|| open_viewer_log("imv.log"))
        .flatten()
        .map(std::process::Stdio::from)
        .unwrap_or_else(std::process::Stdio::null);
    let child = std::process::Command::new(bin)
        .env("XDG_CONFIG_HOME", cfg_dir.path())
        .args(&args)
        .stdout(std::process::Stdio::null())
        .stderr(stderr)
        .spawn()
        .map_err(|e| format!("{bin} error: {e}"))?;
    let pid = child.id();
    let mut viewer = Viewer {
        child: ManagedChild(child),
        socket: None,
        socket_rx: None,
        send_tx: None,
        send_err_rx: None,
        _imv_config_dir: Some(cfg_dir),
    };
    viewer.start_send_worker(ViewerKind::Imv, pid.to_string());
    Ok(viewer)
}

fn launch_rv(cfg: &RvConfig, pages: &[PathBuf], log: bool) -> std::result::Result<Viewer, String> {
    let mut args = cfg.to_args();
    for path in pages {
        args.push(path.to_string_lossy().into_owned());
    }
    let bin = &cfg.binary;
    if !binary_exists(bin) {
        return Err(format!("{bin} not found in PATH"));
    }
    let stderr = log
        .then(|| open_viewer_log("rv.log"))
        .flatten()
        .map(std::process::Stdio::from)
        .unwrap_or_else(std::process::Stdio::null);
    let mut child = std::process::Command::new(bin)
        .args(&args)
        .stdout(std::process::Stdio::piped())
        .stderr(stderr)
        .spawn()
        .map_err(|e| format!("{bin} error: {e}"))?;
    // rv prints the socket path as its first stdout line. A helper thread
    // sends it over a channel that tick checks without blocking, then keeps
    // draining stdout so later writes by rv never hit a closed pipe.
    let socket_rx = child.stdout.take().map(|stdout| {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || forward_rv_socket(stdout, tx));
        rx
    });
    Ok(Viewer {
        child: ManagedChild(child),
        socket: None,
        socket_rx,
        send_tx: None,
        send_err_rx: None,
        _imv_config_dir: None,
    })
}

impl Viewer {
    /// Spawn the worker that runs `imv-msg`/`rv-msg` for this viewer.
    /// `target` is imv's pid or rv's socket path. Batches arrive over a
    /// channel and run sequentially (keeping page order) off the UI task.
    fn start_send_worker(&mut self, kind: ViewerKind, target: String) {
        let prog = match kind {
            ViewerKind::Imv => "imv-msg",
            ViewerKind::Rv => "rv-msg",
        };
        let (tx, mut rx) = mpsc::unbounded_channel::<Vec<String>>();
        let (err_tx, err_rx) = mpsc::unbounded_channel::<String>();
        self.send_tx = Some(tx);
        self.send_err_rx = Some(err_rx);
        tokio::spawn(async move {
            while let Some(batch) = rx.recv().await {
                for path in batch {
                    let status = tokio::process::Command::new(prog)
                        .args([target.as_str(), "open", path.as_str()])
                        .stdin(std::process::Stdio::null())
                        .stdout(std::process::Stdio::null())
                        .stderr(std::process::Stdio::null())
                        .kill_on_drop(true)
                        .status()
                        .await;
                    if !matches!(status, Ok(s) if s.success()) {
                        let _ = err_tx.send(format!("{prog} failed; later pages may not stream"));
                    }
                }
            }
        });
    }
}

/// Read rv's stdout: send the first line (the socket path) down `tx`, then
/// drain the rest until EOF so rv never writes to a closed pipe. A first line
/// that is not valid UTF-8 is converted lossily; a read error ends the thread.
fn forward_rv_socket<R: std::io::Read>(reader: R, tx: std::sync::mpsc::Sender<String>) {
    use std::io::BufRead;
    let mut reader = std::io::BufReader::new(reader);
    let mut first = Vec::new();
    if reader.read_until(b'\n', &mut first).is_ok() && !first.is_empty() {
        let _ = tx.send(String::from_utf8_lossy(&first).trim().to_string());
    }
    drop(tx);
    let _ = std::io::copy(&mut reader, &mut std::io::sink());
}

// ---------------------------------------------------------------------------
// Hyprland host fullscreen preservation
// ---------------------------------------------------------------------------
//
// When the viewer (rv/imv) requests compositor fullscreen, Hyprland demotes
// whatever else on the workspace was fullscreen — including the terminal
// hosting mrm. On viewer exit, Hyprland does not auto-restore. We snapshot the
// active window's fullscreen state before launching the viewer and re-assert
// it on exit. No-op off Hyprland.

struct HostFullscreen {
    address: String,
    internal: i64,
    client: i64,
}

fn snapshot_host_fullscreen() -> Option<HostFullscreen> {
    std::env::var_os("HYPRLAND_INSTANCE_SIGNATURE")?;
    let out = std::process::Command::new("hyprctl")
        .args(["activewindow", "-j"])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).ok()?;
    let address = v.get("address")?.as_str()?.to_string();
    let internal = v.get("fullscreen").and_then(|x| x.as_i64()).unwrap_or(0);
    let client = v
        .get("fullscreenClient")
        .and_then(|x| x.as_i64())
        .unwrap_or(0);
    if internal == 0 && client == 0 {
        return None;
    }
    Some(HostFullscreen {
        address,
        internal,
        client,
    })
}

fn restore_host_fullscreen(h: &HostFullscreen) {
    let _ = std::process::Command::new("hyprctl")
        .args(["dispatch", "focuswindow", &format!("address:{}", h.address)])
        .status();
    let _ = std::process::Command::new("hyprctl")
        .args([
            "dispatch",
            "fullscreenstate",
            &h.internal.to_string(),
            &h.client.to_string(),
        ])
        .status();
}

// ---------------------------------------------------------------------------
// Page fetching
// ---------------------------------------------------------------------------

async fn fetch_chapter_images(
    registry: &Registry,
    source: &str,
    chapter_url: &str,
    session_dir: PathBuf,
    tx: mpsc::Sender<ImageMessage>,
    err_tx: mpsc::Sender<String>,
) {
    use tokio::sync::Semaphore;
    use tokio::task::JoinSet;

    let scraper = match registry.get(source) {
        Some(s) => s,
        None => {
            let _ = err_tx.send(source_unavailable(source)).await;
            let _ = tx.send(None).await;
            return;
        }
    };

    // Fetch image URLs (with the scraper's built-in retry)
    let urls = match scraper.get_chapter_image_urls(chapter_url).await {
        Ok(u) => u,
        Err(e) => {
            let _ = err_tx.send(format!("Could not load chapter: {e}")).await;
            let _ = tx.send(None).await;
            return;
        }
    };

    let total = urls.len();
    if total == 0 {
        let _ = err_tx.send("Chapter has no images".into()).await;
        let _ = tx.send(None).await;
        return;
    }

    let client = match crate::scraper::image_client(source) {
        Ok(c) => Arc::new(c),
        Err(e) => {
            let _ = err_tx.send(format!("Could not load chapter: {e}")).await;
            let _ = tx.send(None).await;
            return;
        }
    };
    let referer: Arc<str> = Arc::from(chapter_url);
    let sem = Arc::new(Semaphore::new(4));

    // Each task returns (index, Option<PathBuf>) — None = this index failed.
    // Reporting the index on failure lets the session skip it instead of stalling.
    let mut set: JoinSet<(usize, Option<PathBuf>)> = JoinSet::new();
    let mut task_page: std::collections::HashMap<tokio::task::Id, usize> =
        std::collections::HashMap::new();

    for (page, url) in urls.into_iter().enumerate() {
        let client = client.clone();
        let sem = sem.clone();
        let session_dir = session_dir.clone();
        let referer = referer.clone();
        let handle = set.spawn(async move {
            let result = async {
                let _permit = sem.acquire_owned().await.ok()?;
                let resp = crate::scraper::fetch_image(&client, &url, Some(&referer))
                    .await
                    .ok()?;
                let bytes = resp.bytes().await.ok()?;
                // Validation, file write and any fallback decode are blocking work.
                tokio::task::spawn_blocking(move || save_page(&bytes, &session_dir, page))
                    .await
                    .ok()?
            }
            .await;
            (page, result)
        });
        task_page.insert(handle.id(), page);
    }

    // Collect results as they complete (streaming, not batch)
    let mut failures = 0usize;
    while let Some(joined) = set.join_next_with_id().await {
        match joined_page_result(joined, &task_page) {
            (page, Some(path)) => {
                let _ = tx.send(Some((page, Some(path)))).await;
            }
            (page, None) => {
                failures += 1;
                // Report the failed index so the session can advance past it
                let _ = tx.send(Some((page, None))).await;
            }
        }
    }

    if failures > 0 {
        let _ = err_tx
            .send(format!("{failures}/{total} pages failed to load"))
            .await;
    }

    let _ = tx.send(None).await;
}

/// Flatten a joined page task into `(page, result)`. A panicked or cancelled
/// task is reported as a failed page so the received count stays equal to
/// the real page count.
fn joined_page_result(
    joined: Result<(tokio::task::Id, (usize, Option<PathBuf>)), tokio::task::JoinError>,
    task_page: &std::collections::HashMap<tokio::task::Id, usize>,
) -> (usize, Option<PathBuf>) {
    match joined {
        Ok((_, r)) => r,
        Err(e) => (task_page.get(&e.id()).copied().unwrap_or(usize::MAX), None),
    }
}

/// File extension for a downloaded page, from its magic bytes. Only formats
/// both viewers (imv, rv/SDL2_image) can open are accepted; anything else
/// (HTML error pages, unknown data) is an error.
fn page_extension(bytes: &[u8]) -> Result<&'static str> {
    use image::ImageFormat;
    match image::guess_format(bytes)? {
        ImageFormat::Jpeg => Ok("jpg"),
        ImageFormat::Png => Ok("png"),
        ImageFormat::WebP => Ok("webp"),
        ImageFormat::Gif => Ok("gif"),
        ImageFormat::Avif => Ok("avif"),
        other => Err(anyhow::anyhow!("unsupported page format {other:?}")),
    }
}

/// Write a page to `dir`. Original bytes are kept (no re-encode) when the
/// viewers can read the format; otherwise fall back to decoding to PNG.
/// Blocking: call from `spawn_blocking`.
fn save_page(bytes: &[u8], dir: &std::path::Path, page: usize) -> Option<PathBuf> {
    match page_extension(bytes) {
        Ok(ext) => {
            let path = dir.join(format!("page_{page}.{ext}"));
            std::fs::write(&path, bytes).ok()?;
            Some(path)
        }
        Err(_) => {
            let img = image::load_from_memory(bytes).ok()?;
            let path = dir.join(format!("page_{page}.png"));
            img.save(&path).ok()?;
            Some(path)
        }
    }
}

// ---------------------------------------------------------------------------
// Test support
// ---------------------------------------------------------------------------

/// A session whose download already delivered `pages` (None = a failed page)
/// and finished. The viewer is `sleep`, so each page "path" is its argument:
/// `"30"` keeps it open, `"0"` closes it at once.
#[cfg(test)]
pub(crate) fn test_session(chapter: Chapter, pages: &[Option<&str>]) -> ReaderSession {
    let (tx, rx) = mpsc::channel(pages.len() + 1);
    let (_err_tx, err_rx) = mpsc::channel(1);
    for (i, p) in pages.iter().enumerate() {
        tx.try_send(Some((i, p.map(PathBuf::from)))).unwrap();
    }
    tx.try_send(None).unwrap();
    let settings = ViewerSettings {
        kind: ViewerKind::Imv,
        imv: ImvConfig {
            binary: "sleep".into(),
            ..Default::default()
        },
        rv: RvConfig::default(),
    };
    ReaderSession::new(chapter, settings, rx, err_rx, CancellationToken::new())
}

#[cfg(test)]
pub(crate) fn test_chapter(id: i64) -> Chapter {
    Chapter {
        id,
        manhwa_id: 1,
        number: 1.0,
        title: None,
        url: "https://x/ch1".into(),
        released_at: None,
        source: "asura".into(),
        completed: false,
        scroll_pct: 0.0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    /// Tick until the viewer reports closing (or give up after 5 s).
    async fn tick_until_closed(s: &mut ReaderSession) -> bool {
        for _ in 0..500 {
            if s.tick().contains(&ReaderEvent::ViewerClosed) {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        false
    }

    #[test]
    fn only_closing_the_viewer_or_moving_on_counts_as_finished() {
        assert!(ReaderExit::ViewerClosed.finished());
        assert!(ReaderExit::NextChapter.finished());
        assert!(
            !ReaderExit::Back.finished(),
            "Esc must not mark the chapter read"
        );
        assert!(!ReaderExit::PrevChapter.finished());
        assert!(!ReaderExit::Quit.finished());
    }

    #[test]
    fn mistaken_open_then_esc_is_not_complete() {
        // Viewer never opened / still loading when closed.
        assert!(!should_mark_complete(false, true, 10, 10));
        assert!(!should_mark_complete(true, false, 1, 10));
    }

    #[test]
    fn partial_failures_are_not_complete() {
        assert!(!should_mark_complete(true, true, 20, 40));
    }

    #[test]
    fn all_loaded_and_closed_is_complete() {
        assert!(should_mark_complete(true, true, 40, 40));
    }

    #[test]
    fn zero_pages_is_not_complete() {
        assert!(!should_mark_complete(true, true, 0, 0));
    }

    #[tokio::test]
    async fn esc_does_not_finish_a_fully_loaded_chapter() {
        let mut s = test_session(test_chapter(1), &[Some("30"), Some("30")]);
        assert!(s.tick().is_empty());
        assert!(s.viewer_open() && !s.loading());
        assert_eq!(s.pages_ready(), 2);
        assert!(!s.completes_chapter(ReaderExit::Back));
        assert!(!s.completes_chapter(ReaderExit::PrevChapter));
        assert!(!s.completes_chapter(ReaderExit::Quit));
        assert!(s.completes_chapter(ReaderExit::NextChapter));
    }

    #[tokio::test]
    async fn closing_the_viewer_finishes_the_chapter() {
        let mut s = test_session(test_chapter(1), &[Some("0")]);
        assert!(tick_until_closed(&mut s).await, "viewer exit not noticed");
        assert!(!s.viewer_open());
        assert!(s.completes_chapter(ReaderExit::ViewerClosed));
    }

    #[tokio::test]
    async fn a_failed_page_keeps_the_chapter_unread() {
        let mut s = test_session(test_chapter(1), &[None, Some("0")]);
        assert!(tick_until_closed(&mut s).await);
        assert_eq!(s.pages_ready(), 1, "the failed page must not block page 2");
        assert!(!s.completes_chapter(ReaderExit::ViewerClosed));
    }

    #[tokio::test]
    async fn a_viewer_that_cannot_start_never_finishes_the_chapter() {
        let mut s = test_session(test_chapter(1), &[Some("30")]);
        s.settings.imv.binary = "mrm-no-such-viewer".into();
        assert_eq!(
            s.tick(),
            vec![ReaderEvent::Message(
                "mrm-no-such-viewer not found in PATH".into()
            )]
        );
        assert!(s.tick().is_empty(), "launch must not be retried every tick");
        assert!(!s.completes_chapter(ReaderExit::ViewerClosed));
    }

    #[tokio::test]
    async fn dropping_the_session_kills_the_viewer() {
        let mut s = test_session(test_chapter(1), &[Some("30")]);
        s.tick();
        let pid = s.viewer.as_ref().unwrap().child.0.id();
        assert!(std::path::Path::new(&format!("/proc/{pid}")).exists());
        drop(s);
        assert!(
            !std::path::Path::new(&format!("/proc/{pid}")).exists(),
            "viewer outlived its session"
        );
    }

    #[tokio::test]
    async fn panicked_page_is_reported_as_failed_page() {
        use std::collections::HashMap;
        use tokio::task::JoinSet;
        let mut set: JoinSet<(usize, Option<PathBuf>)> = JoinSet::new();
        let mut map = HashMap::new();
        let h = set.spawn(async { (0usize, Some(PathBuf::from("a"))) });
        map.insert(h.id(), 0usize);
        let h = set.spawn(async { panic!("boom") });
        map.insert(h.id(), 1usize);
        let mut got = Vec::new();
        while let Some(j) = set.join_next_with_id().await {
            got.push(joined_page_result(j, &map));
        }
        got.sort_by_key(|(p, _)| *p);
        assert_eq!(got.len(), 2);
        assert!(got[0].1.is_some());
        assert_eq!(got[1], (1, None));
    }

    #[test]
    fn detects_formats_by_magic_bytes() {
        assert_eq!(
            page_extension(&[0xFF, 0xD8, 0xFF, 0xE0, 0, 0x10, b'J', b'F', b'I', b'F']).unwrap(),
            "jpg"
        );
        assert_eq!(
            page_extension(b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR").unwrap(),
            "png"
        );
        assert_eq!(page_extension(b"RIFF\x24\0\0\0WEBPVP8 ").unwrap(), "webp");
        assert_eq!(page_extension(b"GIF89a\x01\0\x01\0").unwrap(), "gif");
    }

    #[test]
    fn unknown_or_html_is_an_error() {
        assert!(page_extension(b"<html><body>403</body></html>").is_err());
        assert!(page_extension(b"").is_err());
    }

    #[test]
    fn rv_stdout_first_line_is_the_socket_and_the_rest_is_drained() {
        struct Counting<'a>(&'a [u8], &'a std::sync::atomic::AtomicUsize);
        impl std::io::Read for Counting<'_> {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                let n = std::io::Read::read(&mut self.0, buf)?;
                self.1.fetch_add(n, std::sync::atomic::Ordering::SeqCst);
                Ok(n)
            }
        }
        let total = std::sync::atomic::AtomicUsize::new(0);
        let data = b"/run/rv.sock\nmore\nlines\n";
        let (tx, rx) = std::sync::mpsc::channel();
        forward_rv_socket(Counting(data, &total), tx);
        assert_eq!(rx.try_recv().unwrap(), "/run/rv.sock");
        assert_eq!(
            total.load(std::sync::atomic::Ordering::SeqCst),
            data.len(),
            "stdout not drained to EOF"
        );
    }

    #[test]
    fn rv_stdout_invalid_utf8_first_line_does_not_stall_the_drain() {
        let mut data = b"/run/\xff\xfe.sock\n".to_vec();
        data.extend_from_slice(b"tail\n");
        let (tx, rx) = std::sync::mpsc::channel();
        forward_rv_socket(&data[..], tx);
        assert_eq!(rx.try_recv().unwrap(), "/run/\u{fffd}\u{fffd}.sock");
    }

    #[test]
    fn rv_stdout_persistent_read_error_terminates() {
        struct Broken;
        impl std::io::Read for Broken {
            fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
                Err(std::io::Error::other("bad"))
            }
        }
        let (tx, rx) = std::sync::mpsc::channel();
        forward_rv_socket(Broken, tx); // must return, not spin
        assert!(rx.try_recv().is_err());
    }
}
