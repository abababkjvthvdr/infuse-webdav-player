//! mpv remains an independent native video window. JSON IPC is reader-first;
//! requests are registered before writing and never wait while owning a writer.
use super::transport::{self, Cancel, Transport};
use parking_lot::Mutex;
use serde::Serialize;
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap};
use std::io::Read;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, SyncSender, TrySendError};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

// A 19 GB Blu-ray remux on AList can block mpv's command loop while it
// opens the demuxer; 3 s was short enough to report a bogus timeout, which
// the player owner treats as a dead connection and answers by spawning a
// second mpv (orphaning the first one, with nothing playing).
const REQUEST_TIMEOUT: Duration = Duration::from_secs(8);
// 15s: the dev build launches mpv with --vo=gpu-next, whose GPU context
// cold-start can exceed the old 5s budget (the test config uses --vo=null
// and never hits this). The socket appears late, not never.
const STARTUP_TIMEOUT: Duration = Duration::from_secs(15);
const SHUTDOWN_TIMEOUT: Duration = Duration::from_millis(1500);
const QUIT_GRACE: Duration = Duration::from_millis(150);
const MAX_LINE: usize = 1024 * 1024;
const QUEUE_CAPACITY: usize = 64;

/// Only a plain local-disk path gets the small cache. Everything that could
/// be slow (http/WebDAV, ftp, smb://, Windows UNC shares, or an unknown form)
/// keeps the deep buffer — misclassifying a stream as local would bring back
/// the stutter the big cache was tuned to remove.
fn is_remote_path(path: &str) -> bool {
    let p = path.trim();
    if p.contains("://") || p.starts_with("\\\\") {
        return true;
    }
    let b = p.as_bytes();
    // C:\movie.mkv or C:/movie.mkv — local disk.
    if b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && (b[2] == b'\\' || b[2] == b'/') {
        return false;
    }
    // Unix/macOS absolute path — local disk (dev/test builds).
    if p.starts_with('/') {
        return false;
    }
    true
}

const OBSERVED: [(&str, u64); 38] = [
    ("pause", 1),
    ("time-pos", 2),
    ("duration", 3),
    ("idle-active", 4),
    ("media-title", 5),
    ("filename", 6),
    ("volume", 7),
    ("mute", 8),
    ("speed", 9),
    ("playlist-count", 10),
    ("playlist-pos", 11),
    ("playlist", 12),
    ("chapter-list", 13),
    ("chapter", 14),
    ("track-list", 15),
    ("ab-loop-a", 16),
    ("ab-loop-b", 17),
    ("loop-file", 18),
    ("loop-playlist", 19),
    ("aid", 20),
    ("sid", 21),
    ("sub-delay", 22),
    ("audio-delay", 23),
    ("hwdec", 24),
    ("deinterlace", 25),
    ("brightness", 26),
    ("contrast", 27),
    ("saturation", 28),
    ("ontop", 29),
    ("video-aspect-override", 30),
    ("video-rotate", 31),
    ("path", 32),
    // Playback health. `container-fps` is the frame rate the FILE declares
    // (23.976 / 25 / 29.97), which is what the user wants to read. The other two
    // report whether playback keeps up with it; `estimated-vf-fps` tracks the VO
    // throughput and would show the monitor's refresh rate instead.
    // Ids continue after the fullscreen block (33-35).
    ("container-fps", 36),
    ("estimated-vf-fps", 37),
    ("frame-drop-count", 38),
    ("decoder-frame-drop-count", 39),
    // Subtitle sidecars wait for the forward buffer to fill before they start
    // downloading (a SUP can be tens of MB and would starve the picture).
    // Without these two observed, `snapshot()` always reported 0 for them, so
    // that wait could never see a healthy buffer and sat out its full 30 s
    // timeout on EVERY episode — which is what kept the CC button grey for
    // half a minute.
    ("cache-buffering-state", 40),
    ("demuxer-cache-duration", 41),
];


/// `fullscreen` only exists where a real window exists (the mac dev build
/// renders into `--vo=null`, so observing it there fails and blocks startup).
#[cfg(target_os = "windows")]
const FULLSCREEN_OBSERVED: &[(&str, u64)] = &[
    ("fullscreen", 33),
    // Needed to size the clickable picture rectangle; absent with vo=null.
    ("dwidth", 34),
    ("dheight", 35),
];
#[cfg(not(target_os = "windows"))]
const FULLSCREEN_OBSERVED: &[(&str, u64)] = &[];

fn observed() -> impl Iterator<Item = (&'static str, u64)> {
    OBSERVED.iter().copied().chain(FULLSCREEN_OBSERVED.iter().copied())
}

type Reply = Result<Value, String>;
pub type StateSink = Arc<dyn Fn(StateSnapshot) + Send + Sync>;

#[derive(Clone, Debug, Serialize)]
pub struct EndFile {
    pub reason: String,
    pub file_error: Option<String>,
}

/// Full snapshots make delayed frontend startup/refresh recoverable. Revisions
/// also order an invoke snapshot against events already in the webview queue.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StateSnapshot {
    /// A new monotonically increasing id for every detected playback stall.
    /// The UI watches this to show one toast per stall without polling logs.
    pub stutter_id: u64,
    pub generation: u64,
    pub media_epoch: u64,
    pub revision: u64,
    pub connected: bool,
    pub ready: bool,
    pub properties: BTreeMap<String, Value>,
    pub end_file: Option<EndFile>,
    pub error: Option<String>,
}

impl StateSnapshot {
    fn empty(generation: u64) -> Self {
        Self {
            stutter_id: 0,
            generation,
            media_epoch: 0,
            revision: 0,
            connected: false,
            ready: false,
            properties: BTreeMap::new(),
            end_file: None,
            error: None,
        }
    }
}

struct SharedInner {
    snapshot: StateSnapshot,
    pending: HashMap<u64, Sender<Reply>>,
    last_position_publish: Option<Instant>,
    stall_candidate_since: Option<Instant>,
    stall_candidate_position: Option<f64>,
    last_stall_report: Option<Instant>,
}
struct Shared {
    inner: Mutex<SharedInner>,
    sink: StateSink,
}
impl Shared {
    fn new(generation: u64, sink: StateSink) -> Self {
        Self {
            inner: Mutex::new(SharedInner {
                snapshot: StateSnapshot::empty(generation),
                pending: HashMap::new(),
                last_position_publish: None,
                stall_candidate_since: None,
                stall_candidate_position: None,
                last_stall_report: None,
            }),
            sink,
        }
    }
    fn snapshot(&self) -> StateSnapshot {
        self.inner.lock().snapshot.clone()
    }
    fn publish(&self, snapshot: StateSnapshot) {
        (self.sink)(snapshot);
    }
    fn update(&self, change: impl FnOnce(&mut StateSnapshot)) {
        self.update_coalesced(false, change);
    }
    // Detect sustained buffering only when mpv is actively playing and its
    // position is not advancing. A per-file cooldown prevents repeated toasts
    // while a slow remote source remains stalled.
    fn update_coalesced(&self, position_only: bool, change: impl FnOnce(&mut StateSnapshot)) {
        const STALL_AFTER: Duration = Duration::from_secs(3);
        const STALL_COOLDOWN: Duration = Duration::from_secs(15);
        let mut stall_diagnostic: Option<String> = None;
        let snapshot = {
            let mut inner = self.inner.lock();
            if !inner.snapshot.connected {
                return;
            }
            change(&mut inner.snapshot);
            inner.snapshot.revision += 1;
            let now = Instant::now();

            let props = &inner.snapshot.properties;
            let paused = props.get("pause").and_then(Value::as_bool).unwrap_or(false);
            let idle = props.get("idle-active").and_then(Value::as_bool).unwrap_or(true);
            let buffering = props.get("cache-buffering-state").and_then(Value::as_f64);
            let position = props.get("time-pos").and_then(Value::as_f64);
            let duration = props.get("duration").and_then(Value::as_f64);
            let cache_seconds = props.get("demuxer-cache-duration").and_then(Value::as_f64);
            let playing = !paused && !idle && duration.is_some_and(|value| value > 1.0);
            let stalled = playing && buffering.is_some_and(|value| value < 99.0);

            if !stalled {
                inner.stall_candidate_since = None;
                inner.stall_candidate_position = position;
            } else {
                let anchor = inner.stall_candidate_position;
                let position_moved = match (anchor, position) {
                    (Some(old), Some(current)) => (current - old).abs() >= 0.25,
                    _ => false,
                };
                if position_moved || inner.stall_candidate_since.is_none() {
                    inner.stall_candidate_since = Some(now);
                    inner.stall_candidate_position = position;
                }
                let sustained = inner.stall_candidate_since
                    .is_some_and(|since| now.saturating_duration_since(since) >= STALL_AFTER);
                let cooldown_elapsed = inner.last_stall_report
                    .is_none_or(|last| now.saturating_duration_since(last) >= STALL_COOLDOWN);
                if sustained && cooldown_elapsed {
                    inner.last_stall_report = Some(now);
                    inner.snapshot.stutter_id = inner.snapshot.stutter_id.saturating_add(1);
                    let file = inner.snapshot.properties.get("media-title")
                        .or_else(|| inner.snapshot.properties.get("filename"))
                        .and_then(Value::as_str)
                        .map(|value| std::path::Path::new(value).file_name().and_then(|name| name.to_str()).unwrap_or("media").to_string())
                        .unwrap_or_else(|| "media".to_string());
                    stall_diagnostic = Some(format!(
                        "playback stall file={file:?} position={:?} duration={:?} buffering={:?}% cache={:?}s",
                        position, duration, buffering, cache_seconds
                    ));
                }
            }

            if position_only
                && inner.snapshot.properties.get("pause") != Some(&json!(true))
                && inner.last_position_publish.is_some_and(|last| {
                    now.saturating_duration_since(last) < Duration::from_millis(100)
                })
            {
                // Still publish once when a stall is diagnosed, even if this
                // was a throttled position event.
                if stall_diagnostic.is_none() {
                    return;
                }
            }
            inner.last_position_publish = Some(now);
            inner.snapshot.clone()
        };
        if let Some(diagnostic) = stall_diagnostic {
            log::warn!("diagnostic: {diagnostic}");
        }
        self.publish(snapshot);
    }
    fn connected(&self, closing: &AtomicBool) -> bool {
        let snapshot = {
            let mut inner = self.inner.lock();
            if closing.load(Ordering::Acquire) {
                return false;
            }
            inner.snapshot.connected = true;
            inner.snapshot.revision += 1;
            inner.snapshot.clone()
        };
        self.publish(snapshot);
        true
    }
    fn invalidate(&self, message: Option<String>) {
        let (snapshot, pending) = {
            let mut inner = self.inner.lock();
            let was_connected = inner.snapshot.connected;
            inner.snapshot.connected = false;
            inner.snapshot.ready = false;
            inner.snapshot.properties.clear();
            if let Some(message) = message {
                inner.snapshot.error = Some(message);
            }
            if !was_connected && inner.pending.is_empty() {
                return;
            }
            inner.snapshot.revision += 1;
            (inner.snapshot.clone(), std::mem::take(&mut inner.pending))
        };
        for (_, reply) in pending {
            let _ = reply.send(Err("mpv IPC disconnected".into()));
        }
        self.publish(snapshot);
    }
    fn dispatch(&self, message: Value) {
        if let Some(id) = message.get("request_id").and_then(Value::as_u64) {
            let reply = self.inner.lock().pending.remove(&id);
            if let Some(reply) = reply {
                let result = match message.get("error").and_then(Value::as_str) {
                    Some("success") => Ok(message.get("data").cloned().unwrap_or(Value::Null)),
                    Some(error) => Err(format!("mpv command failed: {error}")),
                    None => Err("mpv reply missing error status".into()),
                };
                let _ = reply.send(result);
            }
            return; // Late replies never mutate state or satisfy another request.
        }
        match message.get("event").and_then(Value::as_str) {
            Some("property-change") => {
                let Some(name) = message.get("name").and_then(Value::as_str) else {
                    return;
                };
                if !observed().any(|(property, _)| property == name) {
                    return;
                }
                let value = message.get("data").cloned().unwrap_or(Value::Null);
                self.update_coalesced(name == "time-pos", |state| {
                    state.properties.insert(name.to_owned(), value);
                });
            }
            Some("start-file") => self.update(|state| {
                state.media_epoch += 1;
                state.stutter_id = 0;
                state.error = None;
                state.end_file = None;
                // Media-scoped state is reset; global settings (brightness,
                // contrast, saturation, hwdec, deinterlace, loop-*, ontop)
                // survive across files.
                for property in [
                    "time-pos",
                    "duration",
                    "media-title",
                    "filename",
                    "path",
                    "playlist",
                    "chapter-list",
                    "chapter",
                    "track-list",
                    "ab-loop-a",
                    "ab-loop-b",
                    "aid",
                    "sid",
                    "sub-delay",
                    "audio-delay",
                    // Counters belong to the file that just ended.
                    "container-fps",
                    "estimated-vf-fps",
                    "frame-drop-count",
                    "decoder-frame-drop-count",
                    // The new file starts with an empty buffer.
                    "cache-buffering-state",
                    "demuxer-cache-duration",
                ] {
                    state.properties.insert(property.into(), Value::Null);
                }
            }),
            Some("file-loaded") => self.update(|state| {
                state.error = None;
                state.end_file = None;
            }),
            Some("end-file") => {
                let reason = message
                    .get("reason")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown")
                    .to_owned();
                let file_error = message
                    .get("file_error")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                self.update(|state| {
                    state.error = (reason == "error").then(|| {
                        file_error
                            .clone()
                            .unwrap_or_else(|| "Media loading failed".into())
                    });
                    state.end_file = Some(EndFile { reason, file_error });
                });
            }
            Some("shutdown") => self.invalidate(None),
            _ => (),
        }
    }
}

struct WriteJob {
    bytes: Vec<u8>,
    deadline: Instant,
    /// None is the best-effort quit job; no response is required at exit.
    request: Option<u64>,
}
#[derive(Default)]
struct Workers {
    sender: Option<SyncSender<WriteJob>>,
    cancel: Option<Arc<dyn Cancel>>,
    threads: Vec<JoinHandle<()>>,
}

pub struct MpvController {
    child: Mutex<Option<Child>>,
    workers: Mutex<Workers>,
    shared: Arc<Shared>,
    request_id: AtomicU64,
    closing: AtomicBool,
    stop_workers: Arc<AtomicBool>,
    endpoint: String,
    #[cfg(not(target_os = "windows"))]
    endpoint_dir: PathBuf,
}

#[derive(Clone)]
struct LaunchConfig {
    binary: PathBuf,
    args: Vec<String>,
    /// Tests use a synthetic media directory and isolated HOME/config/cache.
    isolation: Option<PathBuf>,
    /// Persistent watch-later directory (IINA watch-later-directory). None
    /// keeps mpv's default (a session temp location); the app always sets it
    /// to `<app_data_dir>/watch_later` so resume data survives restarts.
    watch_later_dir: Option<PathBuf>,
    /// Windows child HWND for `--wid`; None keeps mpv's own top-level window.
    video_host: Option<isize>,
}
impl Default for LaunchConfig {
    fn default() -> Self {
        Self {
            binary: MpvController::find_mpv(),
            isolation: None,
            watch_later_dir: None,
            video_host: None,
            args: {
                let mut args = vec![
                    "--no-terminal",
                    "--no-config",
                    "--load-scripts=no",
                    // mpv's own controls: single click pauses, double click
                    // toggles fullscreen, and the OSC bar gives seek/volume/
                    // subtitles/speed inside the video even if the app chrome
                    // is hidden behind the native surface.
                    "--osc=yes",
                    "--input-default-bindings=yes",
                    "--osd-level=1",
                    "--keepaspect=yes",
                    // Draw subtitles *inside* the picture, never in the black
                    // borders: "fill" crops those borders away, and a subtitle
                    // parked there vanished (or was cut in half) exactly when
                    // the user asked for a borderless picture.
                    "--sub-use-margins=no",
                    // Bitmap subtitles that carry their own position (PGS/DVD)
                    // follow `sub-pos` too, which the subtitle menu drives.
                    "--sub-pos=100",
                    "--hwdec=auto-safe",
                    "--cache=yes",
                    // A WebDAV stream starts with a network round trip; a
                    // generous forward buffer keeps the first seconds smooth
                    // instead of stalling again a moment after the picture
                    // appears.
                    // 4K/Blu-ray remuxes on a WebDAV drive need a deep forward
                    // buffer: at ~2.7 MB/s the old 30 s window drained between
                    // peaks and playback stalled every few seconds. 90 s of
                    // cache (capped by the byte budget) keeps the picture
                    // smooth without starving memory on an 8 GB machine.
                    "--cache-secs=90",
                    "--demuxer-max-bytes=512MiB",
                    "--demuxer-max-back-bytes=128MiB",
                    // The demuxer only read ONE second ahead of the play
                    // position by default, so the big cache above stayed empty
                    // and the first seconds of every file starved on the
                    // WebDAV round trip. Reading 20 s ahead fills the buffer
                    // during that network latency instead of stalling.
                    // Read further ahead than the picture needs: after a switch
                    // the connection is cold and the first seconds are the ones
                    // that used to stutter. 30 s of readahead is cheap (the byte
                    // budget still caps memory) and rides out the cold start.
                    "--demuxer-readahead-secs=30",
                    // A 128 KiB read buffer is smaller than a single 4K frame:
                    // every refill became a visible hitch. 2 MiB rides out
                    // normal network jitter.
                    "--stream-buffer-size=2MiB",
                    // Wait a little before pausing on a cache underrun. With
                    // the default 1 s, a single late read froze the picture for
                    // a moment — the "stutters for the first few seconds"
                    // symptom. Short dips are now absorbed silently.
                    "--cache-pause-wait=3",
                    "--network-timeout=20",
                    // Always-on-top is OFF by default and controlled solely by
                    // the user (on-screen button or Ctrl+A). The frontend applies
                    // the saved preference to both this mpv property and the
                    // Tauri window once it is ready — never auto-toggled.
                    "--ontop=no",
                    "--idle=yes",
                    // Explicit writes via write-watch-later-config; quitting must
                    // not save (IINA savePlaybackPosition pattern).
                    "--save-position-on-quit=no",
                    // mpv default; loadfile then resumes from watch-later files.
                    "--resume-playback=yes",
                ];
                // macOS: no GPU-based VO can initialize in a subprocess of
                // the Tauri app (verified live: gpu-next and gpu both fail
                // with "no audio or video data played" while vo=null plays
                // fine — the subprocess cannot acquire a window-server GPU
                // context). The Tauri app on macOS is a control panel for
                // developing the Windows UI; actual video display is the
                // native macOS app's job. Windows: gpu-next is the modern
                // default and mpv creates its own window fine there.
                #[cfg(target_os = "macos")]
                args.push("--vo=null");
                #[cfg(not(target_os = "macos"))]
                args.push("--vo=gpu-next");
                let mut args: Vec<String> = args.into_iter().map(str::to_owned).collect();
                // Optional picture quality chosen in Settings: extra scalers
                // (no shader files, negligible cost) and/or RAVU/FSRCNNX/Anime4K
                // user shaders. gpu-next accepts mpv's //!HOOK user shaders.
                #[cfg(not(target_os = "macos"))]
                {
                    if crate::shaders::get().mode == "scalers" {
                        args.push("--scale=ewa_lanczossharp".into());
                        args.push("--cscale=ewa_lanczossoft".into());
                        args.push("--dscale=mitchell".into());
                    }
                    for shader in crate::shaders::active_files() {
                        args.push(format!("--glsl-shader={shader}"));
                    }
                }
                args
            },
        }
    }
}

impl MpvController {
    /// Spawn and register ownership BEFORE waiting for the IPC endpoint. This
    /// lets app exit kill a process even while another command is starting it.
    fn spawn(generation: u64, sink: StateSink, config: &LaunchConfig) -> Result<Self, String> {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let name = format!("brushllm-{}-{generation}-{nonce:x}", std::process::id());
        #[cfg(not(target_os = "windows"))]
        let endpoint_dir = {
            use std::os::unix::fs::DirBuilderExt;
            // Short private path stays inside Unix sockaddr limits on macOS.
            let dir = PathBuf::from("/tmp").join(&name);
            std::fs::DirBuilder::new()
                .mode(0o700)
                .create(&dir)
                .map_err(|e| e.to_string())?;
            dir
        };
        #[cfg(not(target_os = "windows"))]
        let endpoint = endpoint_dir.join("ipc.sock").to_string_lossy().into_owned();
        #[cfg(target_os = "windows")]
        let endpoint = format!("\\\\.\\pipe\\{name}");
        let mut controller = Self {
            child: Mutex::new(None),
            workers: Mutex::new(Workers::default()),
            shared: Arc::new(Shared::new(generation, sink)),
            request_id: AtomicU64::new(1),
            closing: AtomicBool::new(false),
            stop_workers: Arc::new(AtomicBool::new(false)),
            endpoint,
            #[cfg(not(target_os = "windows"))]
            endpoint_dir,
        };
        let mut command = Command::new(&config.binary);
        command
            .args(&config.args)
            .arg(format!("--input-ipc-server={}", controller.endpoint));
        if let Some(dir) = &config.watch_later_dir {
            // Created here so mpv never sees a missing directory.
            if let Err(error) = std::fs::create_dir_all(dir) {
                log::warn!("Cannot create watch-later dir {}: {error}", dir.display());
            }
            command.arg(format!("--watch-later-directory={}", dir.display()));
        }
        if let Some(window) = config.video_host {
            command.arg(format!("--wid={window}"));
        }
        command
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            // mpv's stderr carries the decode/demux diagnostics that explain
            // load failures ("no audio or video data played" gives no root
            // cause). Pipe it into the app log instead of discarding it.
            .stderr(Stdio::piped());
        if let Some(dir) = &config.isolation {
            command
                .current_dir(dir)
                .env("HOME", dir)
                .env("XDG_CONFIG_HOME", dir)
                .env("XDG_CACHE_HOME", dir)
                .env("XDG_STATE_HOME", dir);
        }
        *controller.child.get_mut() = Some(
            command
                .spawn()
                .map_err(|e| format!("Failed to launch mpv: {e}"))?,
        );

        // Drain mpv's stderr on a dedicated thread; every line goes to the
        // app log so load failures leave a diagnostic trail. --no-terminal
        // keeps mpv quiet unless something actually breaks.
        if let Some(child) = controller.child.get_mut().as_mut() {
            if let Some(stderr) = child.stderr.take() {
                std::thread::spawn(move || {
                    use std::io::{BufRead, BufReader};
                    let reader = BufReader::new(stderr);
                    for line in reader.lines().map_while(Result::ok) {
                        log::info!("[mpv] {line}");
                    }
                });
            }
        }
        Ok(controller)
    }

    fn initialize(&self, timeout: Duration) -> Result<(), String> {
        let deadline = Instant::now() + timeout;
        let started = Instant::now();
        let mut logged_slow = false;
        loop {
            if self.closing.load(Ordering::Acquire) {
                return Err("Player is shutting down".into());
            }
            if let Some(child) = self.child.lock().as_mut() {
                if let Some(status) = child.try_wait().map_err(|e| e.to_string())? {
                    return Err(format!("mpv exited during startup: {status}"));
                }
            }
            if let Ok(transport) = transport::connect(&self.endpoint) {
                log::info!(
                    "mpv IPC connected after {:.2?}s (endpoint {})",
                    started.elapsed().as_secs_f64(),
                    self.endpoint
                );
                self.attach(transport)?;
                break;
            }
            // One diagnostic when the socket is unusually slow to appear —
            // cold GPU-context init in the dev build can take >5s.
            if !logged_slow && started.elapsed() > Duration::from_secs(3) {
                logged_slow = true;
                log::warn!(
                    "mpv IPC socket not ready after {:.2?}s (endpoint {}); still retrying until {:.0?}",
                    started.elapsed().as_secs_f64(),
                    self.endpoint,
                    timeout
                );
            }
            if Instant::now() >= deadline {
                return Err("Timed out connecting to mpv IPC".into());
            }
            std::thread::sleep(
                transport::IO_POLL.min(deadline.saturating_duration_since(Instant::now())),
            );
        }
        // The reader and reply dispatcher are already running. All IDs are JSON
        // numbers; ordinary property string values remain legal and unchanged.
        for (name, id) in observed() {
            self.request_until(
                &[json!("observe_property"), json!(id), json!(name)],
                deadline,
            )?;
        }
        // Initial observer events can follow their acknowledgement. A get reply
        // barrier drains them before ready; frontend also already listens, and
        // every subsequent event includes the full cached state.
        self.request_until(&[json!("get_property"), json!("idle-active")], deadline)?;
        self.shared.update(|state| state.ready = true);
        if !self.is_ready() {
            return Err("mpv disconnected during startup".into());
        }
        Ok(())
    }

    fn attach(&self, transport: Transport) -> Result<(), String> {
        let mut workers = self.workers.lock();
        if self.closing.load(Ordering::Acquire) {
            transport.cancel.cancel();
            return Err("Player is shutting down".into());
        }
        if !self.shared.connected(&self.closing) {
            transport.cancel.cancel();
            return Err("Player is shutting down".into());
        }
        let Transport {
            mut reader,
            mut writer,
            cancel,
        } = transport;
        let (sender, jobs): (SyncSender<WriteJob>, Receiver<WriteJob>) =
            mpsc::sync_channel(QUEUE_CAPACITY);
        workers.sender = Some(sender);
        workers.cancel = Some(cancel.clone());
        // Start reader FIRST; one connection owns one pending map and generation.
        let shared = self.shared.clone();
        let stopped = self.stop_workers.clone();
        let reader_cancel = cancel.clone();
        workers.threads.push(std::thread::spawn(move || {
            let mut buffer = [0u8; 8192];
            let mut line = Vec::new();
            let failure = loop {
                if stopped.load(Ordering::Acquire) || !shared.snapshot().connected {
                    break None;
                }
                match reader.read(&mut buffer) {
                    Ok(0) => break Some("mpv IPC closed".to_owned()),
                    Ok(count) => {
                        for byte in &buffer[..count] {
                            if *byte == b'\n' {
                                if let Ok(message) = serde_json::from_slice::<Value>(&line) {
                                    shared.dispatch(message);
                                }
                                line.clear();
                            } else {
                                line.push(*byte);
                            }
                        }
                        if line.len() > MAX_LINE {
                            break Some("mpv IPC message exceeded size limit".into());
                        }
                    }
                    Err(e)
                        if matches!(
                            e.kind(),
                            std::io::ErrorKind::Interrupted
                                | std::io::ErrorKind::TimedOut
                                | std::io::ErrorKind::WouldBlock
                        ) =>
                    {
                        ()
                    }
                    Err(_) => break Some("mpv IPC read failed".to_owned()),
                }
            };
            shared.invalidate(failure);
            reader_cancel.cancel();
        }));
        let shared = self.shared.clone();
        let stopped = self.stop_workers.clone();
        workers.threads.push(std::thread::spawn(move || {
            while !stopped.load(Ordering::Acquire) {
                let job = match jobs.recv_timeout(transport::IO_POLL) {
                    Ok(job) => job,
                    Err(mpsc::RecvTimeoutError::Timeout) => continue,
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                };
                if let Some(id) = job.request {
                    if !shared.inner.lock().pending.contains_key(&id) {
                        continue;
                    }
                    if Instant::now() >= job.deadline {
                        if let Some(reply) = shared.inner.lock().pending.remove(&id) {
                            let _ = reply.send(Err("mpv request timed out before write".into()));
                        }
                        continue;
                    }
                }
                if writer.write_until(&job.bytes, job.deadline).is_err() {
                    // A partial JSON line must never be reused as a new command.
                    shared.invalidate(Some("mpv IPC write failed".into()));
                    cancel.cancel();
                    break;
                }
            }
        }));
        Ok(())
    }

    fn request_until(&self, args: &[Value], deadline: Instant) -> Reply {
        if self.closing.load(Ordering::Acquire) {
            return Err("Player is shutting down".into());
        }
        if Instant::now() >= deadline {
            return Err("mpv request timed out".into());
        }
        let id = self.request_id.fetch_add(1, Ordering::Relaxed);
        let (reply, response) = mpsc::channel();
        let mut bytes = serde_json::to_vec(&json!({ "command": args, "request_id": id }))
            .map_err(|e| e.to_string())?;
        bytes.push(b'\n');
        {
            let mut inner = self.shared.inner.lock();
            if !inner.snapshot.connected {
                return Err("mpv IPC disconnected; open a file to restart".into());
            }
            inner.pending.insert(id, reply);
        }
        let sender = self.workers.lock().sender.clone();
        let queued = match sender {
            Some(sender) => sender.try_send(WriteJob {
                bytes,
                deadline,
                request: Some(id),
            }),
            None => Err(TrySendError::Disconnected(WriteJob {
                bytes,
                deadline,
                request: Some(id),
            })),
        };
        if let Err(error) = queued {
            self.shared.inner.lock().pending.remove(&id);
            return Err(match error {
                TrySendError::Full(_) => "mpv request queue is full",
                _ => "mpv writer disconnected",
            }
            .into());
        }
        // No writer, process or state lock is held during the bounded wait.
        match response.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
            Ok(result) => result,
            Err(_) => {
                self.shared.inner.lock().pending.remove(&id);
                Err("mpv request timed out".into())
            }
        }
    }
    pub fn send_command(&self, args: &[Value]) -> Reply {
        self.request_until(args, Instant::now() + REQUEST_TIMEOUT)
    }
    pub fn snapshot(&self) -> StateSnapshot {
        self.shared.snapshot()
    }
    /// Bring the separate mpv window to the foreground after a load. mpv may
    /// create its window after the IPC command returns, so retry briefly on a
    /// helper thread instead of blocking playback startup.
    pub fn focus_window(&self) {
        #[cfg(target_os = "windows")]
        {
            let pid = self.child.lock().as_ref().map(|child| child.id());
            if let Some(pid) = pid {
                std::thread::spawn(move || {
                    for _ in 0..30 {
                        if focus_mpv_window(pid) {
                            return;
                        }
                        std::thread::sleep(Duration::from_millis(150));
                    }
                });
            }
        }
    }
    /// Apply a per-file demuxer cache profile right before a `loadfile`.
    /// mpv is a single long-lived `--idle` process, so the big 512MiB launch
    /// cache applies to every file. That buffer is needed for slow WebDAV
    /// streams but pure memory waste for local files. `demuxer-max-bytes`
    /// and friends are runtime-settable, so we shrink them for local paths
    /// and restore the deep buffer for anything remote. Applied on EVERY
    /// load (both branches) so a local file can never leave the cache small
    /// for the next network stream.
    pub fn apply_cache_profile(&self, path: &str) {
        let remote = is_remote_path(path);
        let (max_bytes, back_bytes, cache_secs, readahead) = if remote {
            ("512MiB", "128MiB", "90", "30")
        } else {
            ("64MiB", "16MiB", "10", "8")
        };
        for (name, value) in [
            ("demuxer-max-bytes", max_bytes),
            ("demuxer-max-back-bytes", back_bytes),
            ("cache-secs", cache_secs),
            ("demuxer-readahead-secs", readahead),
        ] {
            // Best-effort: an option mpv does not know must not abort a load.
            let _ = self.send_command(&[
                json!("set_property"),
                json!(name),
                json!(value),
            ]);
        }
    }

    /// Clear a previous load failure before a new `loadfile`. Without this,
    /// the first snapshot returned while mpv is opening the next file can
    /// briefly show the previous "Could not play this file" banner even
    /// though the new file is already playing in the mpv window.
    pub fn clear_load_error(&self) {
        self.shared.update(|state| {
            state.error = None;
            state.end_file = None;
        });
    }
    fn is_ready(&self) -> bool {
        let state = self.snapshot();
        state.connected && state.ready && !self.closing.load(Ordering::Acquire)
    }

    /// Mouse defaults: a single click pauses, a double click asks for
    /// fullscreen (translated to the app window by the frontend bridge).
    /// `keybind` exists in modern mpv; older builds ignore the error.
    fn apply_mouse_bindings(&self) {
        // All pointer clicks go through the app's native hook so single and
        // double clicks cannot be processed independently by mpv and WebView.
        for (key, command) in [
            ("MBTN_LEFT", "ignore"),
            ("MBTN_LEFT_DBL", "ignore"),
        ] {
            let _ = self.send_command(&[json!("keybind"), json!(key), json!(command)]);
        }
    }

    /// Absolute deadline includes queuing quit, killing, reaping and worker
    /// cleanup. Killing/cancelling NEVER waits for the writer or for a reply.
    pub fn shutdown(&self) -> Result<(), String> {
        self.shutdown_for(SHUTDOWN_TIMEOUT)
    }
    fn shutdown_for(&self, timeout: Duration) -> Result<(), String> {
        if self.closing.swap(true, Ordering::AcqRel) {
            return Ok(());
        }
        let deadline = Instant::now() + timeout;
        self.shared.invalidate(None);
        let graceful_deadline = (Instant::now() + QUIT_GRACE).min(deadline);
        if let Some(workers) = self.workers.try_lock_until(graceful_deadline) {
            if let Some(sender) = &workers.sender {
                let _ = sender.try_send(WriteJob {
                    bytes: b"{\"command\":[\"quit\"]}\n".to_vec(),
                    deadline: graceful_deadline,
                    request: None,
                });
            }
        }
        while Instant::now() < graceful_deadline {
            if self.reap_until(deadline) {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        self.stop_workers.store(true, Ordering::Release);
        // No writer lock/ack is needed for the force-termination path.
        if let Some(mut child) = self.child.try_lock_until(deadline) {
            if let Some(child) = child.as_mut() {
                let _ = child.kill();
            }
        }
        if let Some(workers) = self.workers.try_lock_until(deadline) {
            if let Some(cancel) = &workers.cancel {
                cancel.cancel();
            }
        }
        let mut reaped = false;
        let mut drained = false;
        while Instant::now() < deadline {
            reaped = self.reap_until(deadline);
            if let Some(mut workers) = self.workers.try_lock_until(deadline) {
                workers.sender.take();
                let mut index = 0;
                while index < workers.threads.len() {
                    if workers.threads[index].is_finished() {
                        let _ = workers.threads.swap_remove(index).join();
                    } else {
                        index += 1;
                    }
                }
                drained = workers.threads.is_empty();
            }
            if reaped && drained {
                break;
            }
            std::thread::sleep(
                Duration::from_millis(5).min(deadline.saturating_duration_since(Instant::now())),
            );
        }
        #[cfg(not(target_os = "windows"))]
        {
            // Only the endpoint in this controller's private directory. No stale
            // or external paths are recursively deleted.
            let _ = std::fs::remove_file(&self.endpoint);
            let _ = std::fs::remove_dir(&self.endpoint_dir);
        }
        if reaped && drained {
            Ok(())
        } else {
            Err("mpv cleanup exceeded its deadline".into())
        }
    }
    fn reap_until(&self, deadline: Instant) -> bool {
        let Some(mut child) = self.child.try_lock_until(deadline) else {
            return false;
        };
        let Some(process) = child.as_mut() else {
            return true;
        };
        match process.try_wait() {
            Ok(Some(_)) => {
                child.take();
                true
            }
            Ok(None) => false,
            Err(error) => {
                log::warn!("mpv reap failed: {error}");
                false
            }
        }
    }
    fn find_mpv() -> PathBuf {
        let exe_name = if cfg!(target_os = "windows") {
            "mpv.exe"
        } else {
            "mpv"
        };
        if let Ok(exe) = std::env::current_exe() {
            for ancestor in exe.ancestors().skip(1) {
                let candidate = ancestor.join("bin").join(exe_name);
                if candidate.exists() {
                    return candidate;
                }
            }
            #[cfg(target_os = "macos")]
            if let Some(resources) = exe.parent().map(|p| p.join("../Resources/bin/mpv")) {
                if resources.exists() {
                    return resources;
                }
            }
        }
        // Windows x64 ships as a single portable .exe: the mpv runtime is
        // embedded and unpacked once under LOCALAPPDATA. This removes the
        // "exe plus bin folder" distribution footgun while keeping the
        // external bin/mpv.exe path usable for development.
        #[cfg(all(target_os = "windows", target_arch = "x86_64"))]
        if let Some(path) = unpack_embedded_mpv() {
            return path;
        }
        PathBuf::from(exe_name)
    }
}

#[cfg(all(target_os = "windows", target_arch = "x86_64"))]
fn unpack_embedded_mpv() -> Option<PathBuf> {
    const MPV: &[u8] = include_bytes!("../../bin/mpv.exe");
    const VULKAN: &[u8] = include_bytes!("../../bin/vulkan-1.dll");
    let base = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
        .join("Infuse")
        .join("runtime");
    if std::fs::create_dir_all(&base).is_err() {
        return None;
    }
    fn write_runtime(dir: &std::path::Path, name: &str, bytes: &[u8]) -> bool {
        let target = dir.join(name);
        if std::fs::metadata(&target).map(|m| m.len()).ok() == Some(bytes.len() as u64) {
            return true;
        }
        let temp = dir.join(format!(".{name}.{}.tmp", std::process::id()));
        if std::fs::write(&temp, bytes).is_err() {
            let _ = std::fs::remove_file(&temp);
            return false;
        }
        // Windows rename does not replace an existing file. A stale runtime
        // from an older app build is removed first; a locked file (mpv still
        // running) makes the write fail and falls back to the external path.
        if target.exists() {
            let _ = std::fs::remove_file(&target);
        }
        if std::fs::rename(&temp, &target).is_err() {
            let _ = std::fs::remove_file(&temp);
            return false;
        }
        true
    }
    if !write_runtime(&base, "mpv.exe", MPV) || !write_runtime(&base, "vulkan-1.dll", VULKAN) {
        log::warn!(
            "Could not unpack the embedded mpv runtime into {}",
            base.display()
        );
        return None;
    }
    Some(base.join("mpv.exe"))
}

#[cfg(target_os = "windows")]
fn focus_mpv_window(pid: u32) -> bool {
    use windows::Win32::Foundation::{BOOL, HWND, LPARAM};
    use windows::Win32::UI::WindowsAndMessaging::{
        BringWindowToTop, EnumWindows, GetWindowThreadProcessId, IsWindowVisible,
        SetForegroundWindow, ShowWindow, SW_RESTORE,
    };

    struct State {
        pid: u32,
        hwnd: HWND,
    }

    unsafe extern "system" fn callback(hwnd: HWND, lparam: LPARAM) -> BOOL {
        let state = &mut *(lparam.0 as *mut State);
        if !IsWindowVisible(hwnd).as_bool() {
            return BOOL(1);
        }
        let mut found_pid = 0u32;
        let _ = GetWindowThreadProcessId(hwnd, Some(&mut found_pid as *mut u32));
        if found_pid == state.pid {
            state.hwnd = hwnd;
            return BOOL(0);
        }
        BOOL(1)
    }

    let mut state = State {
        pid,
        hwnd: HWND::default(),
    };
    unsafe {
        let _ = EnumWindows(Some(callback), LPARAM(&mut state as *mut State as isize));
    }
    if state.hwnd.0.is_null() {
        return false;
    }
    unsafe {
        let _ = ShowWindow(state.hwnd, SW_RESTORE);
        let _ = SetForegroundWindow(state.hwnd);
        let _ = BringWindowToTop(state.hwnd);
    }
    true
}
impl Drop for MpvController {
    fn drop(&mut self) {
        if let Err(error) = self.shutdown() {
            log::warn!("{error}");
        }
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct PlayerError {
    pub generation: u64,
    pub message: String,
}
#[derive(Debug, Serialize)]
pub struct CommandResult {
    pub generation: u64,
    pub data: Value,
}

/// A short slot lock protects ownership, not I/O. Startup has a separate gate;
/// exit never needs that gate and can see the child before IPC initialization.
pub struct MpvPlayer {
    current: Mutex<Option<Arc<MpvController>>>,
    startup: Mutex<()>,
    generation: AtomicU64,
    exiting: AtomicBool,
    sink: StateSink,
    config: LaunchConfig,
}
impl MpvPlayer {
    pub fn new(sink: StateSink) -> Self {
        Self {
            current: Mutex::new(None),
            startup: Mutex::new(()),
            generation: AtomicU64::new(0),
            exiting: AtomicBool::new(false),
            sink,
            config: LaunchConfig::default(),
        }
    }
    /// Setup-time only (before the player is shared behind an Arc), so a
    /// running player's watch-later location can never change.
    pub fn set_watch_later_dir(&mut self, dir: PathBuf) {
        self.config.watch_later_dir = Some(dir);
    }
    /// A throw-away player used only to read media properties: no video/audio
    /// output, no window, no scripts, separate generation.
    pub fn new_probe() -> Self {
        let mut player = Self::new(Arc::new(|_snapshot| {}));
        player
            .config
            .args
            .retain(|arg| arg != "--vo=gpu-next" && arg != "--vo=null");
        for arg in [
            "--vo=null",
            "--ao=null",
            "--force-window=no",
            "--no-osc",
            "--idle=yes",
            "--cache=yes",
        ] {
            player.config.args.push(arg.to_string());
        }
        player
    }
    pub fn set_video_host(&mut self, hwnd: isize) {
        self.config.video_host = Some(hwnd);
    }
    pub fn snapshot(&self) -> StateSnapshot {
        self.current
            .lock()
            .as_ref()
            .map(|player| player.snapshot())
            .unwrap_or_else(|| StateSnapshot::empty(self.generation.load(Ordering::Acquire)))
    }
    pub fn error(&self, message: impl Into<String>) -> PlayerError {
        PlayerError {
            generation: self.snapshot().generation,
            message: message.into(),
        }
    }
    fn ensure(&self) -> Result<Arc<MpvController>, PlayerError> {
        if self.exiting.load(Ordering::Acquire) {
            return Err(self.error("Player is shutting down"));
        }
        if let Some(current) = self
            .current
            .lock()
            .as_ref()
            .filter(|p| p.is_ready())
            .cloned()
        {
            return Ok(current);
        }
        let _startup = self
            .startup
            .try_lock_for(STARTUP_TIMEOUT + SHUTDOWN_TIMEOUT)
            .ok_or_else(|| self.error("Timed out waiting for player startup"))?;
        if self.exiting.load(Ordering::Acquire) {
            return Err(self.error("Player is shutting down"));
        }
        if let Some(current) = self
            .current
            .lock()
            .as_ref()
            .filter(|p| p.is_ready())
            .cloned()
        {
            return Ok(current);
        }
        // Keep the old child visible to app exit until cleanup completes; an
        // exit concurrent with reconnect must not see an empty ownership slot.
        let previous = self.current.lock().clone();
        if let Some(previous) = previous {
            previous.shutdown().map_err(|message| PlayerError {
                generation: previous.snapshot().generation,
                message,
            })?;
        }
        let generation = self.generation.fetch_add(1, Ordering::AcqRel) + 1;
        let controller = {
            let mut current = self.current.lock();
            if self.exiting.load(Ordering::Acquire) {
                return Err(PlayerError {
                    generation,
                    message: "Player is shutting down".into(),
                });
            }
            let controller = Arc::new(
                MpvController::spawn(generation, self.sink.clone(), &self.config).map_err(
                    |message| PlayerError {
                        generation,
                        message,
                    },
                )?,
            );
            *current = Some(controller.clone());
            controller
        };
        if let Err(message) = controller.initialize(STARTUP_TIMEOUT) {
            controller.shared.invalidate(Some(message.clone()));
            let _ = controller.shutdown();
            return Err(PlayerError {
                generation,
                message,
            });
        }
        Ok(controller)
    }
    pub fn ready(&self) -> Result<StateSnapshot, PlayerError> {
        Ok(self.ensure()?.snapshot())
    }
    pub fn command(&self, args: &[Value], reopen: bool) -> Result<CommandResult, PlayerError> {
        let current = if reopen {
            self.ensure()?
        } else {
            let current = self.current.lock().clone().filter(|p| p.is_ready());
            current.ok_or_else(|| self.error("mpv is disconnected; open a file to restart"))?
        };
        let generation = current.snapshot().generation;
        if args.first().and_then(Value::as_str) == Some("loadfile") {
            // Same loadfile choke point used by posters, folders, history,
            // playlists and server playback. Pick the cache profile from the
            // path about to be opened, before mpv starts the demuxer.
            if let Some(path) = args.get(1).and_then(Value::as_str) {
                current.apply_cache_profile(path);
            }
            current.clear_load_error();
            current.focus_window();
        }
        current
            .send_command(args)
            .map(|data| CommandResult { generation, data })
            .map_err(|message| PlayerError {
                generation,
                message,
            })
    }
    pub fn shutdown(&self) -> Result<(), String> {
        self.exiting.store(true, Ordering::Release);
        let current = self.current.lock().clone();
        if let Some(current) = current {
            current.shutdown()
        } else {
            Ok(())
        }
    }
}

#[cfg(test)]
#[path = "controller_tests.rs"]
mod tests;
