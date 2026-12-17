//! Bundled OpenList service: lifecycle, credentials and the WebDAV entry that
//! makes it reachable from the library screen without typing anything.
//!
//! Infuse ships `openlist.exe` beside the player and starts it as a child
//! process, so a user gets a file server without installing anything else. The
//! child follows the app: it starts with the player and is killed when the app
//! really exits. Parking in the tray keeps it alive, which is the point —
//! playback keeps working while the window is hidden.
//!
//! ## How the admin account gets created
//!
//! On a fresh data directory OpenList creates *only* `guest`; the `admin`
//! account normally comes from the web UI. Its `admin set` command then updates
//! a row that does not exist, printing nothing, writing nothing and still
//! exiting 0 — verified against the shipped binary.
//!
//! Setting `OPENLIST_ADMIN_PASSWORD` before the first launch makes OpenList
//! create the admin account itself, with its own hash format. That is the only
//! path used here: re-implementing the hash would break on the next upgrade.
//! Later password changes go through `openlist admin set`, which works once the
//! row exists.

use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// OpenList's WebDAV/API port used everywhere in the field.
///
/// This must stay at 5247: users' browser tabs, bookmarks and saved video
/// links all point at `127.0.0.1:5247`. Moving the port (even to a "cleaner"
/// one) leaves every one of those addresses showing "localhost refused to
/// connect". AListHelper holding 5244 is fine — the server simply picks 5247.
pub const DEFAULT_PORT: u16 = 5247;

/// The short-lived dedicated port from the build that broke saved addresses.
/// It is migrated back to DEFAULT_PORT on startup.
const RETIRED_PORT: u16 = 52741;

pub const SETTINGS_FILE: &str = "openlist.json";

/// Everything the settings card can change.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OpenListSettings {
    pub port: u16,
    /// Keep serving while the player sits in the tray.
    #[serde(default = "default_true")]
    pub run_in_background: bool,
    /// Start the server together with the app.
    #[serde(default = "default_true")]
    pub auto_start: bool,
    /// Admin password, kept here because OpenList's store is an opaque hash.
    #[serde(default = "default_password")]
    pub password: String,
    /// Backend-owned entry marker and server ID. Not sent by the frontend.
    #[serde(default)]
    pub webdav_entry_installed: bool,
    /// Actual id assigned by ServerStore. Legacy settings have no id.
    #[serde(default)]
    pub webdav_entry_id: String,
    /// Unix seconds of the last successful update check. Drives the daily
    /// cadence; a restart does not re-check.
    #[serde(default)]
    pub last_update_check: i64,
    /// Version installed by the updater. When set, the runtime copy wins over
    /// the embedded one so an update is not undone on the next launch.
    #[serde(default)]
    pub updated_version: String,
}

fn default_true() -> bool {
    true
}

fn default_password() -> String {
    "admin".to_string()
}

impl Default for OpenListSettings {
    fn default() -> Self {
        Self {
            port: DEFAULT_PORT,
            run_in_background: true,
            auto_start: true,
            password: default_password(),
            webdav_entry_installed: false,
            webdav_entry_id: String::new(),
            last_update_check: 0,
            updated_version: String::new(),
        }
    }
}

/// What the settings card shows.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OpenListStatus {
    pub running: bool,
    /// The server answered /ping just now.
    pub ready: bool,
    pub port: u16,
    /// False when the shipped binary is missing from the install directory.
    pub installed: bool,
    pub username: String,
    pub webdav_url: String,
    pub web_url: String,
    pub auto_start: bool,
    pub run_in_background: bool,
    pub password: String,
    pub error: Option<String>,
}

const WATCH_INTERVAL: Duration = Duration::from_secs(3);
const STARTUP_GRACE: Duration = Duration::from_secs(15);
const STABLE_FOR: Duration = Duration::from_secs(30);
const MAX_BACKOFF: Duration = Duration::from_secs(60);

#[derive(Debug, PartialEq, Eq)]
enum Intent {
    Running,
    Stopped,
    Shutdown,
}

/// A single lock serializes spawn, stop, port changes and recovery. Probes run
/// outside it and are valid only for the generation they started against.
struct Lifecycle {
    intent: Intent,
    child: Option<Child>,
    watching: bool,
    generation: u64,
    grace_until: Instant,
    healthy_since: Option<Instant>,
    misses: u8,
    sync_pending: bool,
    retry_at: Instant,
    backoff: Duration,
}

impl Lifecycle {
    fn new(auto_start: bool) -> Self {
        let now = Instant::now();
        Self {
            intent: if auto_start { Intent::Running } else { Intent::Stopped },
            child: None,
            watching: false,
            generation: 0,
            grace_until: now,
            healthy_since: None,
            misses: 0,
            sync_pending: false,
            retry_at: now,
            backoff: WATCH_INTERVAL,
        }
    }

    fn arm(&mut self) -> Result<(), String> {
        if self.intent == Intent::Shutdown {
            return Err("应用正在退出".into());
        }
        self.intent = Intent::Running;
        self.backoff = WATCH_INTERVAL;
        self.retry_at = Instant::now();
        Ok(())
    }

    fn disarm(&mut self, shutdown: bool) {
        if shutdown {
            self.intent = Intent::Shutdown;
        } else if self.intent != Intent::Shutdown {
            self.intent = Intent::Stopped;
        }
    }

    fn launched(&mut self, now: Instant) {
        self.generation = self.generation.wrapping_add(1);
        self.grace_until = now + STARTUP_GRACE;
        self.healthy_since = None;
        self.misses = 0;
        self.sync_pending = true;
    }

    fn failed(&mut self, now: Instant) {
        self.backoff = (self.backoff * 2).min(MAX_BACKOFF);
        self.retry_at = now + self.backoff;
    }

    fn can_retry(&self, now: Instant) -> bool {
        self.intent == Intent::Running && now >= self.retry_at
    }

    fn accepts_probe(&self, generation: u64) -> bool {
        self.intent == Intent::Running && generation == self.generation
    }

    /// A short-lived successful ping does not reset crash-loop backoff.
    fn needs_restart(&mut self, now: Instant, ready: bool) -> bool {
        if ready {
            self.misses = 0;
            if now.duration_since(*self.healthy_since.get_or_insert(now)) >= STABLE_FOR {
                self.backoff = WATCH_INTERVAL;
            }
        } else {
            self.healthy_since = None;
            if now >= self.grace_until {
                self.misses = self.misses.saturating_add(1);
            }
        }
        if self.misses >= 3 && self.can_retry(now) {
            self.misses = 0;
            true
        } else {
            false
        }
    }

    fn is_running(&mut self) -> bool {
        let Some(child) = self.child.as_mut() else { return false };
        match child.try_wait() {
            Ok(None) => true,
            Ok(Some(status)) => {
                self.child = None;
                if self.intent == Intent::Running {
                    log::warn!("openlist: child exited ({status}), scheduling recovery");
                    self.failed(Instant::now());
                }
                false
            }
            Err(error) => {
                // Keep ownership until the exit is confirmed. Never spawn a duplicate.
                log::warn!("openlist: cannot check child status: {error}");
                true
            }
        }
    }

    fn stop_process(&mut self) -> Result<(), String> {
        let Some(child) = self.child.as_mut() else { return Ok(()) };
        // Only use our owned handle. A PID can be reused after a crash.
        if !matches!(child.try_wait(), Ok(Some(_))) {
            if let Err(error) = child.kill() {
                if !matches!(child.try_wait(), Ok(Some(_))) {
                    return Err(format!("无法停止 OpenList：{error}"));
                }
            }
            child.wait().map_err(|error| format!("无法等待 OpenList 退出：{error}"))?;
        }
        self.child = None;
        log::info!("openlist: stopped");
        Ok(())
    }
}

/// Owns the child process and the settings file.
pub struct OpenListService {
    lifecycle: Mutex<Lifecycle>,
    settings: Mutex<OpenListSettings>,
    data_dir: PathBuf,
    settings_path: PathBuf,
    /// `openlist.exe`, resolved once at startup.
    exe: Option<PathBuf>,
}

impl OpenListService {
    /// `data_dir` is the per-user app data directory; the server keeps its
    /// database and logs in a subfolder so it can be backed up or deleted as a
    /// unit.
    pub fn new(data_dir: PathBuf) -> Self {
        let settings_path = data_dir.join(SETTINGS_FILE);
        let mut settings = load_settings(&settings_path);
        // One build briefly used 52741; older ones could drift around 5244-5290
        // when AListHelper held 5244. Any of those stale values in openlist.json
        // would leave the server on a port that no saved browser tab uses, so
        // fold them all back to the one address users actually bookmarked.
        if migrate_legacy_port(&mut settings.port) {
            log::info!(
                "openlist: migrated legacy port -> {}",
                settings.port
            );
            if let Err(error) = save_settings(&settings_path, &mut settings) {
                log::warn!("openlist: failed to persist migrated port: {error}");
            }
        }
        let exe = resolve_exe();
        if let Some(path) = &exe {
            log::info!("openlist: binary at {}", path.display());
        } else {
            log::warn!("openlist: openlist.exe not found next to the app");
        }
        Self {
            lifecycle: Mutex::new(Lifecycle::new(settings.auto_start)),
            settings: Mutex::new(settings),
            data_dir,
            settings_path,
            exe,
        }
    }

    pub fn server_dir(&self) -> PathBuf {
        self.data_dir.join("openlist")
    }

    pub fn settings(&self) -> OpenListSettings {
        self.settings.lock().clone()
    }

    pub fn installed(&self) -> bool {
        self.exe.is_some()
    }

    pub fn mark_webdav_entry_installed(&self, id: &str) -> Result<(), String> {
        if id.trim().is_empty() {
            return Err("OpenList 服务器 ID 不能为空".into());
        }
        let mut guard = self.settings.lock();
        if guard.webdav_entry_installed && guard.webdav_entry_id == id {
            return Ok(());
        }
        let mut next = guard.clone();
        next.webdav_entry_installed = true;
        next.webdav_entry_id = id.to_owned();
        save_settings(&self.settings_path, &mut next)?;
        *guard = next;
        Ok(())
    }

    /// Persist a settings patch.
    ///
    /// A port change restarts a running server so the WebDAV entry keeps
    /// pointing at something that answers; a password change is applied through
    /// OpenList's own command.
    pub fn update_settings(&self, patch: OpenListSettings) -> Result<OpenListSettings, String> {
        if patch.port < 1024 {
            return Err("端口需要是 1024 以上的数字".into());
        }
        let password = patch.password.trim().to_string();
        if password.is_empty() {
            return Err("密码不能为空".into());
        }
        let mut patch = patch;
        patch.password = password;

        let mut lifecycle = self.lifecycle.lock();
        if lifecycle.intent == Intent::Shutdown {
            return Err("应用正在退出".into());
        }
        let mut previous = self.settings.lock();
        let port_changed = patch.port != previous.port;
        // The settings card owns neither the generated entry nor updater state.
        patch.webdav_entry_installed = previous.webdav_entry_installed;
        patch.webdav_entry_id = previous.webdav_entry_id.clone();
        if patch.password != previous.password {
            self.apply_password(&patch.password)?;
        }
        save_settings(&self.settings_path, &mut patch)?;
        *previous = patch;
        drop(previous);
        // auto_start controls the next app launch. Keep this session's intent.
        if port_changed && lifecycle.intent == Intent::Running && lifecycle.is_running() {
            lifecycle.stop_process()?;
            self.launch(&mut lifecycle)?;
        }
        Ok(self.settings())
    }

    pub fn is_running(&self) -> bool {
        self.lifecycle.lock().is_running()
    }

    pub fn start(&self) -> Result<(), String> {
        let mut lifecycle = self.lifecycle.lock();
        lifecycle.arm()?;
        if lifecycle.is_running() {
            return Ok(());
        }
        self.launch(&mut lifecycle)
    }

    fn launch(&self, lifecycle: &mut Lifecycle) -> Result<(), String> {
        debug_assert!(lifecycle.intent == Intent::Running && lifecycle.child.is_none());
        match self.spawn_child() {
            Ok(child) => {
                lifecycle.child = Some(child);
                lifecycle.launched(Instant::now());
                Ok(())
            }
            Err(error) => {
                lifecycle.failed(Instant::now());
                Err(error)
            }
        }
    }

    fn spawn_child(&self) -> Result<Child, String> {
        let Some(exe) = self.exe.clone() else {
            return Err("安装目录里没有找到 openlist.exe".into());
        };

        // AListHelper, another AList, or a previous copy of this server may
        // already hold the configured port. Wasting a launch on a bind failure
        // would leave the user staring at "stopped" with no explanation, so the
        // port is chosen before the child starts.
        let desired = self.settings().port;
        let port = available_port(desired, port_is_free)
            .ok_or_else(|| format!("端口 {desired} 附近没有可用的端口"))?;
        self.set_runtime_port(port)?;

        let dir = self.server_dir();
        std::fs::create_dir_all(&dir).map_err(|error| format!("无法创建数据目录：{error}"))?;
        self.write_config(&dir)?;

        let settings = self.settings();
        let mut command = Command::new(&exe);
        command
            .arg("server")
            .arg("--data")
            .arg(&dir)
            .current_dir(&dir)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .stdin(Stdio::null());
        // On a fresh directory this is what creates the admin account; on an
        // existing one it is ignored because the account is already there.
        command.env("OPENLIST_ADMIN_PASSWORD", &settings.password);
        #[cfg(target_os = "windows")]
        {
            use std::os::windows::process::CommandExt;
            command.creation_flags(CREATE_NO_WINDOW);
        }

        let child = command
            .spawn()
            .map_err(|error| format!("无法启动 OpenList：{error}"))?;
        log::info!("openlist: started on port {port} (pid {})", child.id());
        Ok(child)
    }

    /// Record the port the server actually bound, so the card and the saved
    /// WebDAV entry do not advertise a port nobody is listening on.
    fn set_runtime_port(&self, port: u16) -> Result<(), String> {
        let mut guard = self.settings.lock();
        if guard.port == port {
            return Ok(());
        }
        let mut next = guard.clone();
        next.port = port;
        save_settings(&self.settings_path, &mut next)?;
        *guard = next;
        Ok(())
    }

    pub fn stop(&self) {
        self.disarm(false);
    }

    pub fn shutdown(&self) {
        self.disarm(true);
    }

    fn disarm(&self, shutdown: bool) {
        let mut lifecycle = self.lifecycle.lock();
        lifecycle.disarm(shutdown);
        if let Err(error) = lifecycle.stop_process() {
            log::error!("openlist: {error}");
        }
    }

    pub fn restart(&self) -> Result<(), String> {
        let mut lifecycle = self.lifecycle.lock();
        lifecycle.arm()?;
        lifecycle.stop_process()?;
        self.launch(&mut lifecycle)
    }

    /// Run one watchdog for this service. Never invoke Tauri or the server
    /// store under a lifecycle/settings lock: sync calls back into this service.
    pub fn start_watchdog(self: &Arc<Self>, app: tauri::AppHandle) {
        use tauri::Manager;
        let mut lifecycle = self.lifecycle.lock();
        if lifecycle.watching || lifecycle.intent == Intent::Shutdown || !self.installed() {
            return;
        }
        lifecycle.watching = true;
        drop(lifecycle);
        let weak = Arc::downgrade(self);
        std::thread::spawn(move || loop {
            std::thread::sleep(WATCH_INTERVAL);
            let Some(service) = weak.upgrade() else { return };
            let (generation, port, should_probe) = {
                let mut lifecycle = service.lifecycle.lock();
                match lifecycle.intent {
                    Intent::Shutdown => return,
                    Intent::Stopped => continue,
                    Intent::Running => {}
                }
                if !lifecycle.is_running() {
                    if lifecycle.can_retry(Instant::now()) {
                        if let Err(error) = service.launch(&mut lifecycle) {
                            log::error!("openlist: watchdog restart failed: {error}");
                        }
                    }
                    continue;
                }
                (lifecycle.generation, service.settings().port, Instant::now() >= lifecycle.grace_until)
            };
            let ready = if should_probe { service.ping(port) } else { false };
            {
                let mut lifecycle = service.lifecycle.lock();
                if !lifecycle.accepts_probe(generation) || !lifecycle.is_running() {
                    continue;
                }
                if lifecycle.needs_restart(Instant::now(), ready) {
                    log::warn!("openlist: repeated ping failures, scheduling recovery");
                    if let Err(error) = lifecycle.stop_process() {
                        log::error!("openlist: {error}");
                    }
                    lifecycle.failed(Instant::now());
                    continue;
                }
                if !ready || !lifecycle.sync_pending {
                    continue;
                }
            }
            let Some(store) = app.try_state::<crate::servers::model::ServerStore>() else {
                continue;
            };
            if let Err(error) = crate::sync_webdav_entry(&service, &store, &app) {
                log::warn!("openlist: WebDAV sync failed: {error}");
                continue;
            }
            let mut lifecycle = service.lifecycle.lock();
            if lifecycle.accepts_probe(generation) {
                lifecycle.sync_pending = false;
            }
        });
    }

    pub fn status(&self) -> OpenListStatus {
        let settings = self.settings();
        let running = self.is_running();
        OpenListStatus {
            running,
            ready: running && self.ping(settings.port),
            port: settings.port,
            installed: self.installed(),
            username: "admin".to_string(),
            webdav_url: format!("http://127.0.0.1:{}/dav", settings.port),
            web_url: format!("http://127.0.0.1:{}", settings.port),
            auto_start: settings.auto_start,
            run_in_background: settings.run_in_background,
            password: settings.password,
            error: if self.installed() {
                None
            } else {
                Some("安装目录里没有 openlist.exe".to_string())
            },
        }
    }

    /// Liveness probe against the server's own /ping route.
    pub fn ping(&self, port: u16) -> bool {
        use std::io::Read;
        let agent = ureq::AgentBuilder::new()
            .redirects(0)
            .timeout(Duration::from_secs(1))
            .build();
        let Ok(response) = agent.get(&format!("http://127.0.0.1:{port}/ping")).call() else {
            return false;
        };
        let mut body = String::new();
        response.status() == 200
            && response.into_reader().take(64).read_to_string(&mut body).is_ok()
            && body.trim() == "pong"
    }

    /// Apply a password the user just typed, through OpenList's own command so
    /// the stored hash format stays whatever that build expects.
    pub fn apply_password(&self, password: &str) -> Result<(), String> {
        let Some(exe) = self.exe.clone() else {
            return Err("安装目录里没有找到 openlist.exe".into());
        };
        let dir = self.server_dir();
        if !dir.join("data.db").exists() {
            // Nothing to update yet; the value is applied on first start.
            return Ok(());
        }
        let mut command = Command::new(exe);
        command
            .arg("admin")
            .arg("set")
            .arg(password)
            .arg("--data")
            .arg(&dir)
            .current_dir(&dir)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        #[cfg(target_os = "windows")]
        {
            use std::os::windows::process::CommandExt;
            command.creation_flags(CREATE_NO_WINDOW);
        }
        let output = command
            .output()
            .map_err(|error| format!("无法设置 OpenList 密码：{error}"))?;
        if output.status.success() {
            log::info!("openlist: admin password applied");
            Ok(())
        } else {
            Err(format!(
                "设置 OpenList 密码失败：{}",
                String::from_utf8_lossy(&output.stderr).trim()
            ))
        }
    }

    /// Write the config OpenList reads, as canonical JSON without a BOM.
    ///
    /// A BOM here is fatal: the server's JSON reader rejects it with
    /// `readObjectStart: expect { or n, but found ï`.
    fn write_config(&self, dir: &std::path::Path) -> Result<(), String> {
        let port = self.settings().port;
        let path = dir.join("config.json");
        let existing = match std::fs::read_to_string(&path) {
            Ok(text) => Some(text),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => return Err(format!("无法读取 OpenList 配置：{error}")),
        };
        if let Some(text) = desired_config(existing.as_deref(), dir, port)? {
            std::fs::write(path, text).map_err(|error| format!("无法写入 OpenList 配置：{error}"))?;
        }
        Ok(())
    }

    /// The WebDAV entry that makes the library screen connect on its own.
    pub fn auto_server_entry(&self) -> crate::servers::model::ServerSource {
        let settings = self.settings();
        let id = settings.webdav_entry_id.clone();
        crate::servers::model::ServerSource {
            id: if id.is_empty() {
                "openlist-local".to_string()
            } else {
                id
            },
            kind: crate::servers::model::KIND_WEBDAV.to_string(),
            name: "OpenList".to_string(),
            base_url: format!("http://127.0.0.1:{}/dav", settings.port),
            username: "admin".to_string(),
            password: settings.password,
        }
    }
}

impl Drop for OpenListService {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[cfg(target_os = "windows")]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// OpenList adds its own keys on first boot. Only override the local HTTP
/// endpoint in an existing config, and never replace a corrupt config.
fn desired_config(
    existing: Option<&str>,
    dir: &std::path::Path,
    port: u16,
) -> Result<Option<String>, String> {
    use serde_json::{json, Value};
    let mut config: Value = if let Some(text) = existing {
        serde_json::from_str(text.trim_start_matches('\u{feff}'))
            .map_err(|error| format!("无法解析 OpenList 配置：{error}"))?
    } else {
        let dir_text = dir.display().to_string().replace('\\', "/");
        json!({
            "scheme": { "https_port": -1 },
            "database": { "type": "sqlite3", "db_file": format!("{dir_text}/data.db") },
            "temp_dir": format!("{dir_text}/temp"),
            "bleve_dir": format!("{dir_text}/bleve"),
        })
    };
    let scheme = config.as_object_mut().ok_or("OpenList 配置必须是 JSON 对象")?
        .entry("scheme").or_insert_with(|| json!({"https_port": -1}));
    if !scheme.is_object() {
        return Err("OpenList 配置的 scheme 必须是 JSON 对象".into());
    }
    // Bind the wildcard address instead of 127.0.0.1: Go's net package opens a
    // dual-stack listener for "0.0.0.0" on Windows, so both 127.0.0.1 and the
    // IPv6 loopback (::1) work. Browsers may resolve `localhost` to either;
    // binding only IPv4 is what produced "localhost refused to connect".
    if scheme["address"] == "0.0.0.0" && scheme["http_port"] == port
        && existing.is_some_and(|text| !text.starts_with('\u{feff}'))
    {
        return Ok(None);
    }
    scheme["address"] = json!("0.0.0.0");
    scheme["http_port"] = json!(port);
    serde_json::to_string_pretty(&config).map(Some)
        .map_err(|error| format!("无法生成 OpenList 配置：{error}"))
}

/// Rewrite any stale port back to DEFAULT_PORT (5247).
///
/// Everything users saved lives on 5247: tabs, bookmarks, and the video links
/// stored by the library. Two kinds of stale values show up in openlist.json:
/// the old fallback range (5244-5290, walked into when AListHelper held 5244)
/// and the short-lived 52741 "dedicated port" build. Both make the server
/// listen on an address no saved tab uses, which surfaces as "localhost
/// refused to connect". Fold them back to 5247. Custom ports outside those
/// ranges are respected. Returns true when a rewrite happened.
fn migrate_legacy_port(port: &mut u16) -> bool {
    if *port != DEFAULT_PORT && ((5200..=5290).contains(port) || *port == RETIRED_PORT) {
        *port = DEFAULT_PORT;
        true
    } else {
        false
    }
}

/// At the upper boundary, try lower ports for the remaining candidates.
fn available_port(desired: u16, mut free: impl FnMut(u16) -> bool) -> Option<u16> {
    let desired = desired.max(1024);
    let last = desired.saturating_add(40);
    let lower = desired.saturating_sub(40).max(1024);
    (desired..=last)
        .chain((lower..desired).rev())
        .find(|&port| free(port))
}

/// Whether the loopback port can be bound right now.
///
/// A connect attempt is not enough (nothing may be listening yet on a port the
/// OS still reserves), so this tries to bind, which is exactly what the server
/// will do a moment later.
fn port_is_free(port: u16) -> bool {
    use std::net::TcpListener;
    // Match the wildcard bind used by the server so a port held on any
    // interface is correctly seen as taken.
    TcpListener::bind(("0.0.0.0", port)).is_ok()
}

/// `openlist.exe` locations, in order:
///
/// 1. `bin/openlist.exe` beside (or above) the player — the portable and
///    development layout.
/// 2. The bundle's resource directory.
/// 3. A copy embedded in the executable and unpacked under LOCALAPPDATA — what
///    the shipped single-file build uses, matching how mpv is delivered.
///
/// Embedding costs ~152 MB of exe size but removes the "the server is missing
/// because one file did not get copied" failure entirely, which is the whole
/// point of shipping it.
fn resolve_exe() -> Option<PathBuf> {
    let mut roots: Vec<PathBuf> = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        for ancestor in exe.ancestors().skip(1) {
            roots.push(ancestor.to_path_buf());
            roots.push(ancestor.join("bin"));
            roots.push(ancestor.join("resources"));
        }
    }
    roots.push(PathBuf::from("."));
    roots.push(PathBuf::from("bin"));
    roots.push(PathBuf::from("resources"));
    // An updater-installed copy wins over everything: it is newer than the
    // binary that shipped inside this build.
    let updated = runtime_dir().join("openlist.exe");
    if updated.exists() {
        return Some(updated);
    }
    for root in roots {
        let candidate = root.join("openlist.exe");
        if candidate.exists() {
            return Some(candidate);
        }
    }
    unpack_embedded_openlist()
}

/// No embedded copy.
///
/// A 152 MB include_bytes! grows the executable to ~243 MB and, on this
/// machine, made WebView2 fail to initialise with HRESULT 0x800700AA
/// ("the requested resource is in use") — the window never appeared. Shipping
/// the binary next to the player keeps the exe at its original size and works
/// for both the portable and the installed layout.
fn unpack_embedded_openlist() -> Option<PathBuf> {
    None
}

// The updater runs independently of the service. Merge only its two fields at
// commit time so a slow download cannot undo a port change or a WebDAV id.
static SETTINGS_IO: Mutex<()> = Mutex::new(());

fn load_settings(path: &std::path::Path) -> OpenListSettings {
    let _io = SETTINGS_IO.lock();
    read_settings(path)
}

fn read_settings(path: &std::path::Path) -> OpenListSettings {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default()
}

fn save_settings(path: &std::path::Path, settings: &mut OpenListSettings) -> Result<(), String> {
    let _io = SETTINGS_IO.lock();
    let disk = read_settings(path);
    settings.last_update_check = disk.last_update_check;
    settings.updated_version = disk.updated_version;
    // Preserve the authoritative marker if a concurrent updater used an older
    // settings snapshot. Callers may intentionally change only the id via its
    // dedicated method.
    write_settings(path, settings)
}

fn record_update(path: &std::path::Path, now: i64, version: Option<&str>) -> Result<(), String> {
    let _io = SETTINGS_IO.lock();
    let mut settings = read_settings(path);
    settings.last_update_check = settings.last_update_check.max(now);
    if let Some(version) = version {
        settings.updated_version = version.to_owned();
    }
    write_settings(path, &settings)
}

fn write_settings(path: &std::path::Path, settings: &OpenListSettings) -> Result<(), String> {
    let text = serde_json::to_string_pretty(settings)
        .map_err(|error| format!("无法保存 OpenList 设置：{error}"))?;
    std::fs::write(path, text).map_err(|error| format!("无法保存 OpenList 设置：{error}"))
}

#[cfg(test)]
mod keepalive_tests {
    use super::*;

    #[test]
    fn stale_ports_migrate_to_5247() {
        // The short-lived dedicated port must fold back to the address every
        // saved browser tab uses.
        let mut retired = 52741;
        assert!(migrate_legacy_port(&mut retired));
        assert_eq!(retired, 5247);
        // The exact stale value seen after AListHelper grabbed 5244, plus both
        // ends of the old fallback range.
        let mut a = 5244;
        assert!(migrate_legacy_port(&mut a));
        assert_eq!(a, 5247);
        let mut low = 5200;
        assert!(migrate_legacy_port(&mut low));
        assert_eq!(low, 5247);
        let mut high = 5290;
        assert!(migrate_legacy_port(&mut high));
        assert_eq!(high, 5247);
        // 5247 itself and a deliberately chosen custom port stay untouched.
        let mut stable = DEFAULT_PORT;
        assert!(!migrate_legacy_port(&mut stable));
        assert_eq!(stable, 5247);
        let mut custom = 6100;
        assert!(!migrate_legacy_port(&mut custom));
        assert_eq!(custom, 6100);
    }

    #[test]
    fn defaults_auto_start_and_legacy_entry_id() {
        let settings: OpenListSettings = serde_json::from_str(r#"{"port":5244}"#).unwrap();
        assert!(settings.auto_start);
        assert!(!settings.webdav_entry_installed);
        assert!(settings.webdav_entry_id.is_empty());
        assert_eq!(Lifecycle::new(settings.auto_start).intent, Intent::Running);
        assert_eq!(Lifecycle::new(false).intent, Intent::Stopped);
    }

    #[test]
    fn manual_stop_disarms_and_shutdown_is_permanent() {
        let mut state = Lifecycle::new(true);
        state.disarm(false);
        assert!(!state.can_retry(Instant::now() + Duration::from_secs(1000)));
        assert!(state.arm().is_ok());
        state.disarm(true);
        assert!(state.arm().is_err());
    }

    #[test]
    fn stale_probe_is_ignored_after_new_child_generation() {
        let mut state = Lifecycle::new(true);
        state.launched(Instant::now());
        let old = state.generation;
        state.launched(Instant::now());
        assert!(!state.accepts_probe(old));
        assert!(state.accepts_probe(state.generation));
    }

    #[test]
    fn ping_failures_need_grace_and_three_misses() {
        let mut state = Lifecycle::new(true);
        let launch = Instant::now();
        state.launched(launch);
        for _ in 0..5 {
            assert!(!state.needs_restart(launch + Duration::from_secs(2), false));
        }
        let now = launch + STARTUP_GRACE + Duration::from_secs(1);
        assert!(!state.needs_restart(now, false));
        assert!(!state.needs_restart(now, false));
        assert!(state.needs_restart(now, false));
    }

    #[test]
    fn repeated_failures_back_off_and_stability_resets_it() {
        let mut state = Lifecycle::new(true);
        let now = Instant::now();
        state.failed(now);
        assert_eq!(state.backoff, Duration::from_secs(6));
        assert!(!state.can_retry(now + Duration::from_secs(5)));
        assert!(state.can_retry(now + Duration::from_secs(6)));
        state.failed(now + Duration::from_secs(6));
        assert_eq!(state.backoff, Duration::from_secs(12));
        state.launched(now + Duration::from_secs(18));
        assert!(!state.needs_restart(now + Duration::from_secs(18), true));
        assert!(!state.needs_restart(now + Duration::from_secs(18) + STABLE_FOR, true));
        assert_eq!(state.backoff, WATCH_INTERVAL);
    }

    #[test]
    fn port_search_does_not_overflow_or_leave_valid_range() {
        assert_eq!(available_port(65535, |port| port == 65534), Some(65534));
        assert_eq!(available_port(65535, |_| false), None);
        assert_eq!(available_port(1024, |port| port == 1024), Some(1024));
    }

    #[test]
    fn config_merge_preserves_unknown_keys_and_rejects_invalid_config() {
        let dir = std::path::Path::new("C:/data/openlist");
        let merged = desired_config(Some(r#"{"extra":{"keep":true},"scheme":{"https_port":-1,"http_port":5244,"address":"0.0.0.0"}}"#), dir, 5290)
            .unwrap().unwrap();
        let value: serde_json::Value = serde_json::from_str(&merged).unwrap();
        assert_eq!(value["extra"]["keep"], true);
        assert_eq!(value["scheme"]["https_port"], -1);
        assert_eq!(value["scheme"]["address"], "0.0.0.0");
        assert!(desired_config(Some("broken"), dir, 5290).is_err());
    }
}


/// GitHub release page the updater reads. The repository publishes one
/// openlist-windows-amd64.zip per release containing a single
/// openlist.exe, which is what this formats into a download URL.
const RELEASE_API: &str = "https://api.github.com/repos/OpenListTeam/OpenList/releases/latest";
const ASSET_SUFFIX: &str = "openlist-windows-amd64.zip";
const UPDATE_INTERVAL: i64 = 24 * 60 * 60;

/// Unix seconds, without pulling in a date crate.
fn now_seconds() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Download and stage a newer OpenList binary, silently.
///
/// The check runs at most once a day and never surfaces UI: a failure is a log
/// line, because a media server that failed to update is not something to
/// interrupt playback over. The new binary is written next to the running one
/// and only replaces it after OpenList's own ersion command confirms it
/// starts — a truncated download must not leave the user without a server.
pub fn check_for_update(data_dir: &std::path::Path, force: bool) -> Result<String, String> {
    let settings_path = data_dir.join(SETTINGS_FILE);
    let settings = load_settings(&settings_path);

    let now = now_seconds();
    if !force && settings.last_update_check > 0 && now - settings.last_update_check < UPDATE_INTERVAL {
        return Ok(String::new());
    }

    let remote = fetch_latest_tag()?;
    let current = installed_version(data_dir);
    record_update(&settings_path, now, None)?;

    if !version_is_newer(&remote, &current) {
        log::info!("openlist: up to date ({current})");
        return Ok(String::new());
    }

    log::info!("openlist: updating {current} -> {remote}");
    let binary = download_and_extract(&remote)?;

    // Prove the new binary runs before it is allowed to replace the old one.
    let probe = std::process::Command::new(&binary)
        .arg("version")
        .output()
        .map_err(|error| format!("更新后的程序无法运行：{error}"))?;
    if !probe.status.success() {
        let _ = std::fs::remove_file(&binary);
        return Err("下载的 OpenList 无法启动，已放弃更新".into());
    }

    // The staged file becomes the one resolve_exe prefers.
    let base = runtime_dir();
    std::fs::create_dir_all(&base).map_err(|error| format!("无法创建运行目录：{error}"))?;
    let target = base.join("openlist.exe");
    // A running server holds the old image; Windows lets it be renamed but not
    // overwritten, so the stale copy is moved aside first.
    if target.exists() {
        let aside = base.join("openlist.exe.old");
        let _ = std::fs::remove_file(&aside);
        let _ = std::fs::rename(&target, &aside);
        let _ = std::fs::remove_file(&aside);
    }
    std::fs::copy(&binary, &target).map_err(|error| format!("无法替换 OpenList：{error}"))?;
    let _ = std::fs::remove_file(&binary);

    record_update(&settings_path, now, Some(&remote))?;
    log::info!("openlist: updated to {remote}");
    Ok(remote)
}

/// Startup update check with user-facing progress callbacks. Unlike
/// check_for_update this ALWAYS contacts GitHub (no 24h gate) — the app may be
/// closed for days, so "check on launch" is the only reliable cadence.
/// `on_start` fires only when a newer build is actually being downloaded;
/// `on_done` fires after it has been installed. Silent when already current.
pub fn check_for_update_on_launch(
    data_dir: &std::path::Path,
    on_start: impl FnOnce(&str),
    on_done: impl FnOnce(&str),
) -> Result<(), String> {
    let settings_path = data_dir.join(SETTINGS_FILE);
    let now = now_seconds();
    let remote = fetch_latest_tag()?;
    let current = installed_version(data_dir);
    record_update(&settings_path, now, None)?;
    if !version_is_newer(&remote, &current) {
        log::info!("openlist: up to date on launch ({current})");
        return Ok(());
    }
    // Only now do we know there is a real upgrade — tell the user to wait.
    on_start(&remote);
    log::info!("openlist: launch update {current} -> {remote}");
    let binary = download_and_extract(&remote)?;
    let probe = std::process::Command::new(&binary)
        .arg("version")
        .output()
        .map_err(|error| format!("更新后的程序无法运行：{error}"))?;
    if !probe.status.success() {
        let _ = std::fs::remove_file(&binary);
        return Err("下载的 OpenList 无法启动，已放弃更新".into());
    }
    let base = runtime_dir();
    std::fs::create_dir_all(&base).map_err(|error| format!("无法创建运行目录：{error}"))?;
    let target = base.join("openlist.exe");
    if target.exists() {
        let aside = base.join("openlist.exe.old");
        let _ = std::fs::remove_file(&aside);
        let _ = std::fs::rename(&target, &aside);
        let _ = std::fs::remove_file(&aside);
    }
    std::fs::copy(&binary, &target).map_err(|error| format!("无法替换 OpenList：{error}"))?;
    let _ = std::fs::remove_file(&binary);
    record_update(&settings_path, now, Some(&remote))?;
    on_done(&remote);
    log::info!("openlist: launch updated to {remote}");
    Ok(())
}

fn runtime_dir() -> std::path::PathBuf {
    std::env::var_os("LOCALAPPDATA")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
        .join("Infuse")
        .join("runtime")
}

/// The version currently on disk: whatever the updater installed, else what the
/// embedded binary reports.
fn installed_version(data_dir: &std::path::Path) -> String {
    let settings = load_settings(&data_dir.join(SETTINGS_FILE));
    if !settings.updated_version.is_empty() {
        return settings.updated_version;
    }
    // Fall back to asking the binary, so a user who replaced it by hand is not
    // told to "update" to the version they already run.
    resolve_exe()
        .and_then(|exe| std::process::Command::new(exe).arg("version").output().ok())
        .and_then(|out| String::from_utf8(out.stdout).ok())
        .and_then(|text| {
            text.lines()
                .find_map(|line| line.strip_prefix("Version:").map(|v| v.trim().to_string()))
        })
        .filter(|v| !v.is_empty() && v != "dev")
        .unwrap_or_default()
}

/// Latest release tag, from the redirect GitHub answers for /releases/latest.
///
/// The REST API is the obvious choice but it rate-limits anonymous callers per
/// IP (HTTP 403), which on a shared or proxied connection means the updater
/// silently stops working. The web redirect carries the same information in its
/// Location header and is not rate limited.
fn fetch_latest_tag() -> Result<String, String> {
    const LATEST: &str = "https://github.com/OpenListTeam/OpenList/releases/latest";

    // 1) Redirect target: .../releases/tag/vX.Y.Z
    let agent = ureq::AgentBuilder::new()
        .redirects(0)
        .timeout(std::time::Duration::from_secs(20))
        .build();
    match agent.get(LATEST).set("User-Agent", "Infuse").call() {
        Ok(response) => {
            if let Some(location) = response.header("location") {
                if let Some(tag) = tag_from_location(location) {
                    return Ok(tag);
                }
            }
        }
        Err(ureq::Error::Status(status, response)) if (300..400).contains(&status) => {
            if let Some(location) = response.header("location") {
                if let Some(tag) = tag_from_location(location) {
                    return Ok(tag);
                }
            }
        }
        Err(error) => log::warn!("openlist: release redirect failed: {error}"),
    }

    // 2) REST API, for the case where the redirect is unavailable but the API
    //    is not rate limited.
    let agent = ureq::AgentBuilder::new()
        .timeout(std::time::Duration::from_secs(20))
        .build();
    let response = agent
        .get(RELEASE_API)
        .set("User-Agent", "Infuse")
        .set("Accept", "application/vnd.github+json")
        .call()
        .map_err(|error| format!("无法查询 OpenList 版本：{error}"))?;
    let body = response
        .into_string()
        .map_err(|error| format!("无法读取版本信息：{error}"))?;
    let value: serde_json::Value =
        serde_json::from_str(&body).map_err(|error| format!("版本信息格式错误：{error}"))?;
    value
        .get("tag_name")
        .and_then(|tag| tag.as_str())
        .map(str::to_string)
        .filter(|tag| !tag.is_empty())
        .ok_or_else(|| "版本信息里没有 tag_name".to_string())
}

/// Pull X.Y.Z out of a release URL.
fn tag_from_location(location: &str) -> Option<String> {
    let tail = location.rsplit('/').next()?;
    if tail.starts_with('v') && tail.chars().any(|c| c.is_ascii_digit()) {
        Some(tail.to_string())
    } else {
        None
    }
}

/// Numeric dotted-version comparison: "4.2.10" > "4.2.9". A leading  and any
/// -suffix are ignored.
fn version_is_newer(remote: &str, current: &str) -> bool {
    fn parts(text: &str) -> Vec<u64> {
        text.trim_start_matches('v')
            .split('-')
            .next()
            .unwrap_or("")
            .split('.')
            .map(|part| part.parse::<u64>().unwrap_or(0))
            .collect()
    }
    let a = parts(remote);
    let b = parts(current);
    for index in 0..a.len().max(b.len()) {
        let x = a.get(index).copied().unwrap_or(0);
        let y = b.get(index).copied().unwrap_or(0);
        if x != y {
            return x > y;
        }
    }
    false
}

/// Download the release zip and unpack the single openlist.exe it contains.
fn download_and_extract(tag: &str) -> Result<std::path::PathBuf, String> {
    let url = format!(
        "https://github.com/OpenListTeam/OpenList/releases/download/{tag}/{ASSET_SUFFIX}"
    );
    let staging = runtime_dir().join("staging");
    std::fs::create_dir_all(&staging).map_err(|error| format!("无法创建临时目录：{error}"))?;
    let archive = staging.join("openlist.zip");

    let agent = ureq::AgentBuilder::new()
        .timeout(std::time::Duration::from_secs(600))
        .build();
    let response = agent
        .get(&url)
        .set("User-Agent", "Infuse")
        .call()
        .map_err(|error| format!("下载 OpenList 失败：{error}"))?;
    let mut reader = response.into_reader();
    let mut file =
        std::fs::File::create(&archive).map_err(|error| format!("无法写入下载文件：{error}"))?;
    std::io::copy(&mut reader, &mut file).map_err(|error| format!("下载中断：{error}"))?;
    drop(file);

    let extracted = staging.join("openlist.exe");
    let _ = std::fs::remove_file(&extracted);
    extract_single(&archive, "openlist.exe", &extracted)?;
    let _ = std::fs::remove_file(&archive);
    Ok(extracted)
}

/// Unpack the release archive and move openlist.exe into place.
///
/// The published asset is a single deflated entry, so the platform's own zip
/// support does the work instead of adding a compression crate: PowerShell's
/// Expand-Archive is present on every supported Windows version and takes a few
/// seconds for the ~57 MB asset.
fn extract_single(
    archive: &std::path::Path,
    name: &str,
    destination: &std::path::Path,
) -> Result<(), String> {
    let dir = archive.parent().unwrap_or(archive);
    let script = format!(
        "Expand-Archive -LiteralPath '{}' -DestinationPath '{}' -Force",
        archive.display(),
        dir.display()
    );
    let mut command = std::process::Command::new("powershell");
    command.args(["-NoProfile", "-NonInteractive", "-Command", &script]);
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    let status = command
        .status()
        .map_err(|error| format!("无法调用解压程序：{error}"))?;
    let produced = dir.join(name);
    if !status.success() || !produced.exists() {
        return Err("压缩包解压失败".into());
    }
    std::fs::rename(&produced, destination)
        .map_err(|error| format!("无法移动解压文件：{error}"))
}

/// Shared handle stored in Tauri state.
pub type SharedOpenList = Arc<OpenListService>;
