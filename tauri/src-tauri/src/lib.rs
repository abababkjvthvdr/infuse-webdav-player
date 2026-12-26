mod associations;
mod catalog;
mod danmaku;
mod favorites;
mod library;
mod metadata;
mod mpv;
mod openlist;
mod preload;
mod probe;
mod servers;
mod shaders;
mod tmdb;
mod video_host;

use library::{Bookmark, HistoryEntry, LibraryStore};
use mpv::controller::{CommandResult, MpvPlayer, PlayerError, StateSnapshot};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::sync::Arc;
use tauri::{Emitter, Manager};

/// While a native file dialog is open, temporarily drop the main window's
/// topmost flag so the dialog can never be hidden behind it, then restore the
/// previous state on drop (including error/cancel paths). The dialog is also
/// bound to the window as its parent in every call site — together these two
/// measures guarantee the picker appears above an always-on-top player.
pub(crate) struct DialogTopmostGuard {
    window: Option<tauri::WebviewWindow>,
    was_topmost: bool,
}
impl DialogTopmostGuard {
    pub(crate) fn suspend(app: &tauri::AppHandle) -> Self {
        let window = app.get_webview_window("main");
        let was_topmost = window.as_ref().and_then(|w| w.is_always_on_top().ok()).unwrap_or(false);
        if was_topmost {
            if let Some(w) = &window { let _ = w.set_always_on_top(false); }
        }
        Self { window, was_topmost }
    }
}
impl Drop for DialogTopmostGuard {
    fn drop(&mut self) {
        if self.was_topmost {
            if let Some(w) = &self.window { let _ = w.set_always_on_top(true); }
        }
    }
}

/// Shared owner, not a permanently-bound IPC connection. A dead mpv is rebuilt
/// only on frontend readiness or the next open; ordinary controls report errors.
struct Player(Arc<MpvPlayer>);

/// The bundled OpenList file server, tied to this app's lifetime.
struct OpenList(openlist::SharedOpenList);

/// Log to a file the user can send me: `<app data>/logs/brushllm.log`.
/// Also mirrors to stderr for development runs.
pub fn log_file_path() -> Option<std::path::PathBuf> {
    use tauri::Manager;
    // The path is resolved from the known bundle identifier (no AppHandle yet).
    let base = std::env::var_os("APPDATA")
        .map(std::path::PathBuf::from)
        .map(|dir| dir.join("dev.brushllm.player"))
        .or_else(|| {
            std::env::var_os("HOME").map(|home| {
                std::path::PathBuf::from(home).join("Library/Application Support/dev.brushllm.player")
            })
        })?;
    let _ = &base;
    Some(base.join("logs").join("brushllm.log"))
}

/// One log file per day, `brushllm-YYYY-MM-DD.log`, and anything older than a
/// week is deleted. A single ever-growing file was impossible to reason about:
/// the interesting minutes were buried in megabytes of playback stats.
fn rotated_log_path(dir: &std::path::Path) -> std::path::PathBuf {
    let today = {
        let seconds = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs() as i64;
        // Days since the epoch → civil date (Howard Hinnant's algorithm).
        let days = seconds.div_euclid(86_400);
        let z = days + 719_468;
        let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
        let doe = z - era * 146_097;
        let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
        let y = yoe + era * 400;
        let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
        let mp = (5 * doy + 2) / 153;
        let d = doy - (153 * mp + 2) / 5 + 1;
        let m = if mp < 10 { mp + 3 } else { mp - 9 };
        let y = if m <= 2 { y + 1 } else { y };
        format!("{y:04}-{m:02}-{d:02}")
    };
    dir.join(format!("brushllm-{today}.log"))
}

/// Deletes log files older than `keep_days`. Matches both the rotated names and
/// the legacy single `brushllm.log`, so an existing install is cleaned up too.
fn prune_logs(dir: &std::path::Path, keep_days: u64) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let cutoff = std::time::SystemTime::now()
        .checked_sub(std::time::Duration::from_secs(keep_days * 86_400));
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        if !name.starts_with("brushllm") || !name.ends_with(".log") {
            continue;
        }
        let Ok(metadata) = entry.metadata() else {
            continue;
        };
        let age_reference = metadata.modified().ok();
        let expired = match (cutoff, age_reference) {
            (Some(cutoff), Some(modified)) => modified < cutoff,
            _ => false,
        };
        if expired {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

fn setup_logging() {
    use std::io::Write;
    let filter = std::env::var("RUST_LOG").unwrap_or_else(|_| "info".to_string());
    let mut builder = env_logger::Builder::new();
    builder.parse_filters(&filter);
    builder.format_timestamp_millis();
    if let Some(legacy) = log_file_path() {
        let Some(dir) = legacy.parent().map(|path| path.to_path_buf()) else {
            builder.init();
            return;
        };
        let _ = std::fs::create_dir_all(&dir);
        // Keep a week of history; older files are removed on every start.
        prune_logs(&dir, 7);
        // The old single-file scheme cannot be rotated, so it is retired here:
        // its tail is carried over once and the file is left out of rotation.
        let path = rotated_log_path(&dir);
        if let Ok(file) = std::fs::OpenOptions::new().create(true).append(true).open(&path) {
            let mut file = file;
            let _ = writeln!(file, "--- Infuse started ---");
            builder.target(env_logger::Target::Pipe(Box::new(file)));
            builder.init();
            log::info!("log file: {}", path.display());
            let _ = std::fs::remove_file(&legacy);
            prune_logs(&dir, 7);
            return;
        }
    }
    builder.init();
}

/// The tail of the log as text (for the Copy button).
#[tauri::command]
fn read_log() -> Result<String, String> {
    let Some(path) = log_file_path() else {
        return Err("No log path".into());
    };
    let text = std::fs::read_to_string(&path).unwrap_or_default();
    const LIMIT: usize = 512 * 1024;
    if text.len() > LIMIT {
        let mut start = text.len() - LIMIT;
        while !text.is_char_boundary(start) {
            start += 1;
        }
        Ok(text[start..].to_string())
    } else {
        Ok(text)
    }
}

/// Save the log next to the app data folder as a .txt the user can attach.
#[tauri::command]
fn export_log() -> Result<String, String> {
    let Some(path) = log_file_path() else {
        return Err("No log path".into());
    };
    let text = std::fs::read_to_string(&path).unwrap_or_default();
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|value| value.as_secs())
        .unwrap_or_default();
    let dir = std::env::var_os("USERPROFILE")
        .map(std::path::PathBuf::from)
        .map(|home| home.join("Desktop"))
        .filter(|desktop| desktop.is_dir())
        .or_else(|| path.parent().map(|parent| parent.to_path_buf()))
        .unwrap_or_else(std::env::temp_dir);
    let target = dir.join(format!(
        "BrushLLM-log-{}-{}.txt",
        stamp,
        std::process::id()
    ));
    std::fs::write(&target, text).map_err(|error| format!("Cannot write the log: {error}"))?;
    Ok(target.display().to_string())
}

#[tauri::command]
fn open_log_dir() -> Result<String, String> {
    let Some(path) = log_file_path() else {
        return Err("No log path".into());
    };
    let dir = path.parent().unwrap_or(&path).to_path_buf();
    let _ = std::fs::create_dir_all(&dir);
    std::process::Command::new("explorer")
        .arg(&dir)
        .spawn()
        .map_err(|error| format!("Cannot open the log folder: {error}"))?;
    Ok(dir.display().to_string())
}

/// Frontend breadcrumbs in the same log file.
#[tauri::command]
fn ui_log(message: String) {
    log::info!("ui: {message}");
}

#[tauri::command]
fn log_location() -> Option<String> {
    log_file_path().map(|path| path.display().to_string())
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct DiagnosticsProbe {
    kind: String,
    ok: bool,
    elapsed_ms: u128,
    error_code: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct DiagnosticsReport {
    generated_at_unix: u64,
    app_version: String,
    os: String,
    architecture: String,
    /// Whether the bundled mpv playback engine is present and usable. This is
    /// the meaningful health signal: `player_connected`/`player_ready` only
    /// reflect the *current* IPC session, which is idle until playback starts
    /// and would otherwise be misreported as a red "disconnected" fault.
    player_available: bool,
    player_connected: bool,
    player_ready: bool,
    player_idle: bool,
    player_paused: Option<bool>,
    openlist_running: bool,
    openlist_ready: bool,
    openlist_installed: bool,
    openlist_port: u16,
    servers: Vec<DiagnosticsProbe>,
    recent_error_counts: std::collections::BTreeMap<String, u32>,
    recent_errors: Vec<String>,
    privacy: String,
}

/// Reads at most the final `max_bytes` of a log file without loading the whole
/// (potentially 100 MB) file into memory. Drops a partial first line so only
/// complete records are summarised.
fn read_log_tail(path: &std::path::Path, max_bytes: u64) -> Option<String> {
    use std::io::{Read, Seek, SeekFrom};
    let mut file = std::fs::File::open(path).ok()?;
    let len = file.metadata().ok()?.len();
    let start = len.saturating_sub(max_bytes);
    file.seek(SeekFrom::Start(start)).ok()?;
    let mut buf = Vec::with_capacity((len - start) as usize + 1);
    file.read_to_end(&mut buf).ok()?;
    let mut text = String::from_utf8_lossy(&buf).into_owned();
    if start > 0 {
        // First line may be a fragment; skip through its newline.
        if let Some(index) = text.find('\n') {
            text = text[index + 1..].to_string();
        }
    }
    Some(text)
}

/// Summarises recent errors from the rotated daily logs
/// (`brushllm-YYYY-MM-DD.log`) plus the legacy `brushllm.log`. Only category,
/// event kind and a short numeric code are emitted: no server addresses,
/// credentials, media titles or full paths leave the machine. Reading is
/// bounded to the tail of the newest few files so this stays fast and cheap.
fn collect_recent_error_summaries() -> (std::collections::BTreeMap<String, u32>, Vec<String>) {
    let mut counts = std::collections::BTreeMap::new();
    let mut errors = Vec::new();
    let Some(log_path) = log_file_path() else {
        return (counts, errors);
    };
    let dir = log_path.parent().unwrap_or(&log_path);
    let mut files: Vec<std::path::PathBuf> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| {
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().into_owned();
            let is_log = name == "brushllm.log"
                || (name.starts_with("brushllm-") && name.ends_with(".log"));
            is_log.then_some(path)
        })
        .collect();
    // Newest first by modification time.
    files.sort_by_key(|path| {
        std::fs::metadata(path)
            .and_then(|meta| meta.modified())
            .unwrap_or(std::time::SystemTime::UNIX_EPOCH)
    });
    files.reverse();

    let mut scanned = 0usize;
    for path in files.into_iter().take(3) {
        let Some(text) = read_log_tail(&path, 256 * 1024) else { continue };
        for line in text.lines().rev() {
            let lower = line.to_ascii_lowercase();
            let is_error = lower.contains("error")
                || lower.contains("failed")
                || lower.contains("timeout")
                || lower.contains("stalled");
            if !is_error { continue; }
            scanned += 1;
            let category = if lower.contains("openlist") { "openlist" }
                else if lower.contains("smb") || lower.contains("wnet") { "smb" }
                else if lower.contains("webdav") || lower.contains("http") { "network" }
                else if lower.contains("mpv") || lower.contains("play") { "playback" }
                else { "other" };
            *counts.entry(category.to_string()).or_insert(0) += 1;
            if errors.len() < 20 {
                let event = if lower.contains("timeout") { "timeout" }
                    else if lower.contains("stalled") { "stalled" }
                    else if lower.contains("failed") { "failed" }
                    else { "error" };
                let code = lower.split(|ch: char| !ch.is_ascii_alphanumeric())
                    .find(|part| part.len() >= 3 && part.len() <= 5 && part.chars().any(|ch| ch.is_ascii_digit()))
                    .unwrap_or("unspecified");
                errors.push(format!("{category}: event={event} code={code}"));
            }
            if scanned >= 200 { break; }
        }
        errors.reverse();
        if scanned >= 200 { break; }
    }
    errors.dedup();
    (counts, errors)
}

fn collect_diagnostics(
    player: &MpvPlayer,
    openlist: &openlist::SharedOpenList,
    servers: Vec<(String, bool, u128, Option<String>)>,
) -> DiagnosticsReport {
    let snapshot = player.snapshot();
    let open_status = openlist.status();
    let probes = servers.into_iter().map(|(kind, ok, elapsed_ms, error_code)| DiagnosticsProbe {
        kind, ok, elapsed_ms, error_code,
    }).collect();
    let (recent_error_counts, recent_errors) = collect_recent_error_summaries();
    // The engine is available when an mpv binary can be resolved. If a session
    // is live that is definitive; otherwise fall back to locating the runtime.
    let player_available = snapshot.connected || preview_mpv_path().is_some();
    DiagnosticsReport {
        generated_at_unix: std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_secs(),
        app_version: env!("CARGO_PKG_VERSION").to_string(),
        os: std::env::consts::OS.to_string(),
        architecture: std::env::consts::ARCH.to_string(),
        player_available,
        player_connected: snapshot.connected,
        player_ready: snapshot.ready,
        player_idle: snapshot.properties.get("idle-active").and_then(Value::as_bool).unwrap_or(true),
        player_paused: snapshot.properties.get("pause").and_then(Value::as_bool),
        openlist_running: open_status.running,
        openlist_ready: open_status.ready,
        openlist_installed: open_status.installed,
        openlist_port: open_status.port,
        servers: probes,
        recent_error_counts,
        recent_errors,
        privacy: "Server addresses, names, credentials, tokens, media titles and full file paths are omitted or redacted.".into(),
    }
}

async fn diagnostics_collect(
    player: Arc<MpvPlayer>,
    service: openlist::SharedOpenList,
    sources: Vec<servers::model::ServerSource>,
) -> Result<DiagnosticsReport, String> {
    let mut probes = Vec::with_capacity(sources.len());
    for source in sources {
        let kind = source.kind.clone();
        let started = std::time::Instant::now();
        let result = tauri::async_runtime::spawn_blocking(move || servers::diagnostics_probe(&source))
            .await
            .map_err(|error| error.to_string())?;
        let error_code = result.as_ref().err().map(|error| error.code.clone());
        probes.push((kind, result.is_ok(), started.elapsed().as_millis(), error_code));
    }
    tauri::async_runtime::spawn_blocking(move || Ok(collect_diagnostics(&player, &service, probes)))
        .await.map_err(|error| error.to_string())?
}

#[tauri::command]
async fn diagnostics_snapshot(
    player: tauri::State<'_, Player>,
    openlist: tauri::State<'_, OpenList>,
    servers: tauri::State<'_, servers::model::ServerStore>,
) -> Result<DiagnosticsReport, String> {
    diagnostics_collect(player.0.clone(), openlist.0.clone(), servers.list()).await
}

/// Formats unix seconds as `YYYY-MM-DD HH:MM:SS UTC` without adding a date crate.
fn format_report_time(secs: u64) -> String {
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let mut y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    if m <= 2 { y += 1; }
    format!(
        "{y:04}-{m:02}-{d:02} {:02}:{:02}:{:02} UTC",
        rem / 3600,
        (rem % 3600) / 60,
        rem % 60
    )
}

/// Renders the report as a plain-text file a user can attach to a bug report.
fn render_report_text(report: &DiagnosticsReport) -> String {
    let mut out = String::new();
    out.push_str("Infuse 诊断报告 / Diagnostics Report\n");
    out.push_str("========================================\n");
    out.push_str(&format!("生成时间 / Generated: {}\n\n", format_report_time(report.generated_at_unix)));

    out.push_str("[播放器 / Player]\n");
    out.push_str(&format!("  版本 / Version: {}\n", report.app_version));
    out.push_str(&format!("  系统 / OS: {} ({})\n", report.os, report.architecture));
    out.push_str(&format!("  播放引擎可用 / Engine available: {}\n", report.player_available));
    out.push_str(&format!("  控制连接 / IPC connected: {}\n", report.player_connected));
    out.push_str(&format!("  就绪 / Ready: {}\n", report.player_ready));
    out.push_str(&format!("  空闲 / Idle: {}\n", report.player_idle));
    if let Some(paused) = report.player_paused {
        out.push_str(&format!("  暂停 / Paused: {paused}\n"));
    }
    out.push('\n');

    out.push_str("[OpenList 文件服务 / Service]\n");
    out.push_str(&format!("  已安装 / Installed: {}\n", report.openlist_installed));
    out.push_str(&format!("  进程运行 / Process running: {}\n", report.openlist_running));
    out.push_str(&format!("  响应 ping / Responding: {}\n", report.openlist_ready));
    out.push_str(&format!("  端口 / Port: {}\n", report.openlist_port));
    out.push('\n');

    out.push_str("[媒体源连通性 / Saved media sources]\n");
    if report.servers.is_empty() {
        out.push_str("  (无 / none)\n");
    } else {
        for probe in &report.servers {
            let state = if probe.ok { "可访问 / reachable" } else { "不可用 / unavailable" };
            let code = probe.error_code.as_deref().unwrap_or("-");
            out.push_str(&format!(
                "  - {}: {} ({} ms, code={})\n",
                probe.kind, state, probe.elapsed_ms, code
            ));
        }
    }
    out.push('\n');

    out.push_str("[近期错误摘要 / Recent error summary]\n");
    if report.recent_error_counts.is_empty() {
        out.push_str("  (未发现 / none found)\n");
    } else {
        let mut categories: Vec<_> = report.recent_error_counts.iter().collect();
        categories.sort_by(|a, b| b.1.cmp(a.1).then_with(|| a.0.cmp(b.0)));
        for (category, count) in categories {
            out.push_str(&format!("  - {category}: {count}\n"));
        }
        if !report.recent_errors.is_empty() {
            out.push_str("  样本 / Samples:\n");
            for sample in &report.recent_errors {
                out.push_str(&format!("    · {sample}\n"));
            }
        }
    }
    out.push('\n');

    out.push_str("[隐私 / Privacy]\n");
    out.push_str(&format!("  {}\n", report.privacy));
    out
}

/// Folder that holds exported privacy-safe reports. Kept in one dedicated
/// place so "open report folder" always lands on the files, not a cluttered
/// Desktop. Falls back to app data, then temp.
fn diagnostics_report_dir(app: &tauri::AppHandle) -> std::path::PathBuf {
    let dir = std::env::var_os("USERPROFILE")
        .map(std::path::PathBuf::from)
        .map(|home| home.join("Desktop").join("Infuse诊断报告"))
        .filter(|path| path.parent().map(|p| p.is_dir()).unwrap_or(false))
        .or_else(|| app.path().app_data_dir().ok().map(|p| p.join("diagnostics")))
        .unwrap_or_else(std::env::temp_dir);
    let _ = std::fs::create_dir_all(&dir);
    dir
}

/// Collect, render and save a fresh report. Shared by export and open-folder
/// so both always point at the same, up-to-date file.
async fn write_diagnostics_report(
    app: &tauri::AppHandle,
    player: Arc<MpvPlayer>,
    service: openlist::SharedOpenList,
    sources: Vec<servers::model::ServerSource>,
) -> Result<std::path::PathBuf, String> {
    let report = diagnostics_collect(player, service, sources).await?;
    let dir = diagnostics_report_dir(app);
    let path = dir.join(format!("Infuse-diagnostics-{}.txt", report.generated_at_unix));
    std::fs::write(&path, render_report_text(&report))
        .map_err(|error| format!("Cannot write diagnostics: {error}"))?;
    Ok(path)
}

#[tauri::command]
async fn diagnostics_export(
    app: tauri::AppHandle,
    player: tauri::State<'_, Player>,
    openlist: tauri::State<'_, OpenList>,
    servers: tauri::State<'_, servers::model::ServerStore>,
) -> Result<String, String> {
    let path = write_diagnostics_report(
        &app, player.0.clone(), openlist.0.clone(), servers.list()
    ).await?;
    Ok(path.display().to_string())
}

/// Return the exact privacy-safe text the export writes, for clipboard copy.
/// No file is created; the report is kept entirely in memory.
#[tauri::command]
async fn diagnostics_report_text(
    player: tauri::State<'_, Player>,
    openlist: tauri::State<'_, OpenList>,
    servers: tauri::State<'_, servers::model::ServerStore>,
) -> Result<String, String> {
    let report = diagnostics_collect(player.0.clone(), openlist.0.clone(), servers.list()).await?;
    Ok(render_report_text(&report))
}

/// Save a fresh report and reveal its folder in Windows Explorer.
#[tauri::command]
async fn diagnostics_open_dir(
    app: tauri::AppHandle,
    player: tauri::State<'_, Player>,
    openlist: tauri::State<'_, OpenList>,
    servers: tauri::State<'_, servers::model::ServerStore>,
) -> Result<String, String> {
    let _path = write_diagnostics_report(
        &app, player.0.clone(), openlist.0.clone(), servers.list()
    ).await?;
    let dir = diagnostics_report_dir(&app);
    std::process::Command::new("explorer")
        .arg(&dir)
        .spawn()
        .map_err(|error| format!("Cannot open the report folder: {error}"))?;
    Ok(dir.display().to_string())
}

// ---- Bundled OpenList service -------------------------------------------

#[tauri::command]
fn openlist_status(state: tauri::State<'_, OpenList>) -> openlist::OpenListStatus {
    state.0.status()
}

#[tauri::command]
fn openlist_start(state: tauri::State<'_, OpenList>) -> Result<(), String> {
    state.0.start()
}

#[tauri::command]
fn openlist_stop(state: tauri::State<'_, OpenList>) -> Result<(), String> {
    state.0.stop();
    Ok(())
}

#[tauri::command]
fn openlist_restart(state: tauri::State<'_, OpenList>) -> Result<(), String> {
    state.0.restart()
}

#[tauri::command]
fn openlist_settings_get(state: tauri::State<'_, OpenList>) -> openlist::OpenListSettings {
    state.0.settings()
}

/// Force an update check now instead of waiting for the daily cadence.
///
/// Not shown in the UI: the daily check is the normal path. This exists so the
/// first run after installing can pull the current release immediately rather
/// than serving whatever was embedded in that build for a day.
#[tauri::command]
async fn openlist_update_now(
    app: tauri::AppHandle,
    state: tauri::State<'_, OpenList>,
) -> Result<String, String> {
    let data_dir = app
        .path()
        .app_data_dir()
        .map_err(|error| error.to_string())?;
    tauri::async_runtime::spawn_blocking(move || openlist::check_for_update(&data_dir, true))
        .await
        .map_err(|error| error.to_string())?
}

#[tauri::command]
fn openlist_settings_set(
    app: tauri::AppHandle,
    state: tauri::State<'_, OpenList>,
    store: tauri::State<'_, servers::model::ServerStore>,
    settings: openlist::OpenListSettings,
) -> Result<openlist::OpenListSettings, String> {
    let saved = state.0.update_settings(settings)?;
    // A port or password change makes the saved WebDAV entry stale; rewrite it
    // so the library keeps playing without the user editing the server by hand.
    if let Err(error) = sync_webdav_entry(&state.0, &store, &app) {
        log::warn!("openlist: could not refresh the WebDAV entry: {error}");
    }
    Ok(saved)
}

/// Open the server's web UI in the system browser (password changes and storage
/// setup both live there).
///
/// The web UI lives on the bundled OpenList service (127.0.0.1:<port>). Opening
/// the URL while that service is stopped produced Chrome's "localhost refused
/// to connect" page — reported by users as "the app has no internet". Make the
/// button self-healing: start the service if needed, wait until it actually
/// answers /ping, and only then hand the URL to the browser. If it still will
/// not come up, return a clear Chinese message instead of a dead browser tab.
#[tauri::command]
fn openlist_open_web(state: tauri::State<'_, OpenList>) -> Result<(), String> {
    let service = state.0.clone();
    let mut status = service.status();
    if !service.installed() {
        return Err("安装目录里没有找到 openlist.exe，无法打开后台管理页面".to_string());
    }
    if !status.running || !status.ready {
        service.start().map_err(|error| {
            format!("媒体服务启动失败，无法打开后台管理页面：{error}")
        })?;
        // Wait for the listener to answer /ping before opening a tab. OpenList
        // needs a moment to bind its port and load its config on first start.
        for _ in 0..40 {
            std::thread::sleep(std::time::Duration::from_millis(250));
            status = service.status();
            if status.ready {
                break;
            }
        }
    }
    if !status.ready {
        return Err(format!(
            "媒体服务已启动但暂未就绪（端口 {}），请稍后重试或点击重启",
            status.port
        ));
    }
    tauri_plugin_opener::open_url(status.web_url, None::<&str>)
        .map_err(|error| error.to_string())
}

/// Keep the generated WebDAV entry in step with the running server.
///
/// This is what lets the library screen show OpenList without the user typing
/// an address or a password. It runs at startup and after every settings save:
///
/// * no entry yet and the flag is unset → create it once;
/// * an entry exists → rewrite address/user/password so a port or password
///   change does not leave a dead server in the list;
/// * the user deleted the entry → the flag stays set and nothing comes back.
#[tauri::command]
fn openlist_ensure_server(
    app: tauri::AppHandle,
    openlist: tauri::State<'_, OpenList>,
    store: tauri::State<'_, servers::model::ServerStore>,
) -> Result<bool, String> {
    let service = openlist.0.clone();
    sync_webdav_entry(&service, &store, &app)
}

/// Shared by the command and the startup path.
fn sync_webdav_entry(
    service: &openlist::SharedOpenList,
    store: &servers::model::ServerStore,
    app: &tauri::AppHandle,
) -> Result<bool, String> {
    let settings = service.settings();
    let entry = service.auto_server_entry();

    // Match on the fixed id this app writes, then fall back to the display
    // name: ServerStore::add assigns a random UUID, so a row created before
    // this marker existed would otherwise be duplicated on every port change.
    let configured = store.list();
    let existing: Vec<_> = if !settings.webdav_entry_id.is_empty() {
        configured
            .iter()
            .filter(|source| source.id == settings.webdav_entry_id)
            .cloned()
            .collect()
    } else {
        // One-time migration from versions that tracked only the generated
        // display name. Never use the name as the long-term identity.
        configured
            .iter()
            .filter(|source| source.id == entry.id || source.name == entry.name)
            .cloned()
            .collect()
    };

    let mut changed = false;

    if existing.is_empty() {
        // Only generate once; a deleted entry is a deliberate choice.
        if settings.webdav_entry_installed {
            return Ok(false);
        }
        let created = store
            .add(
                entry.kind.clone(),
                entry.name.clone(),
                entry.base_url.clone(),
                entry.username.clone(),
                entry.password.clone(),
            )
            .map_err(|error| format!("无法添加 OpenList 服务器：{error}"))?;
        service.mark_webdav_entry_installed(&created.id)?;
        changed = true;
    } else {
        // Refresh the first row in place (keeping its id so update finds it).
        let first = &existing[0];
        let stale = first.base_url != entry.base_url
            || first.username != entry.username
            || first.password != entry.password
            || first.id != entry.id;
        if stale {
            let mut refreshed = entry.clone();
            refreshed.id = first.id.clone();
            let _ = store.update(refreshed);
            changed = true;
        }
        // Drop every duplicate this used to leave behind.
        for extra in existing.iter().skip(1) {
            let _ = store.remove(&extra.id);
            changed = true;
        }
    }

    let entry_id = store
        .list()
        .into_iter()
        .find(|source| source.id == entry.id || source.name == entry.name)
        .map(|source| source.id)
        .ok_or_else(|| "OpenList 服务器条目保存后未找到".to_string())?;
    service.mark_webdav_entry_installed(&entry_id)?;

    if changed {
        use tauri::Emitter;
        let _ = app.emit("servers-changed", ());
    }
    Ok(changed)
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    setup_logging();
    let app = tauri::Builder::default()
        // Must be the first plugin: a second launch must hand off to the
        // running instance (also while it sits in the tray) instead of
        // starting another player process.
        .plugin(tauri_plugin_single_instance::init(|app, argv, _cwd| {
            show_main_window(app);
            if let Some(path) = associations::first_video_arg(argv.into_iter()) {
                use tauri::Emitter;
                let _ = app.emit("open-file", path);
            }
        }))
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_dialog::init())
        .setup(|app| {
            // The window/taskbar icon is set from bytes compiled into the
            // binary. Loading it from the exe's icon resource failed after the
            // resource rebuild (`ERROR_RESOURCE_TYPE_NOT_FOUND`), which left a
            // blank button on the taskbar; a 32x32 RGBA bitmap needs no resource
            // lookup and no image-decoder feature.
            // The window does not necessarily exist yet when setup runs, which
            // is why setting the icon here did nothing and the taskbar button
            // stayed blank. Wait for it, then apply the bitmap that is compiled
            // into the binary.
            {
                use tauri::Manager;
                let handle = app.handle().clone();
                std::thread::spawn(move || {
                    let rgba: &[u8] = include_bytes!("../icons/icon32.rgba");
                    // Applied more than once on purpose: the taskbar button may
                    // already exist when the first WM_SETICON arrives and keep
                    // showing its placeholder, so the icon is re-sent once the
                    // window is settled.
                    let mut applied = 0usize;
                    for step in 0..60 {
                        if let Some(window) = handle.get_webview_window("main") {
                            let icon = tauri::image::Image::new_owned(rgba.to_vec(), 32, 32);
                            match window.set_icon(icon) {
                                Ok(()) => {
                                    applied += 1;
                                    if applied == 1 {
                                        log::info!("window icon: applied");
                                    }
                                }
                                Err(error) => {
                                    log::warn!("window icon: could not be applied yet: {error}");
                                }
                            }
                        }
                        // Retry after 0.15s, 0.6s, 1.5s and 3s, then stop.
                        let wait = match step {
                            0 => 150,
                            1..=3 => 450,
                            4..=9 => 900,
                            _ => 0,
                        };
                        if applied >= 4 {
                            log::info!("window icon: re-applied {applied} times");
                            return;
                        }
                        if wait == 0 {
                            break;
                        }
                        std::thread::sleep(std::time::Duration::from_millis(wait));
                    }
                    log::warn!("window icon: gave up, the main window never appeared");
                });
            }

            // Portable build: register "Open with Infuse" for video files on
            // startup, so a freshly extracted green build immediately shows up
            // in Explorer's Open-with menu. Never changes the default player.
            std::thread::spawn(|| {
                associations::auto_register();
            });

            // Preserve the independent video window on every platform. Frontend
            // installs its listener before player_ready starts IPC/observers.
            let handle = app.handle().clone();
            let mut player = MpvPlayer::new(Arc::new(move |snapshot| {
                let _ = handle.emit("mpv-state", snapshot.clone());
                // mpv's own OSC (and its double-click/fullscreen key) cannot
                // fullscreen a `--wid` child window; translate the request into
                // the app window instead.
                let requested = snapshot
                    .properties
                    .get("fullscreen")
                    .map(|value| value.as_bool().unwrap_or(false) || value.as_str() == Some("yes"))
                    .unwrap_or(false);
                // Fullscreen is owned by the app/native host. The video input
                // hook toggles the parent once; mpv's observer must not toggle it
                // a second time from a transient property notification.
                if requested {
                    if let Some(player) = handle.try_state::<Player>() {
                        let _ = player.0.command(&[json!("set_property"), json!("fullscreen"), json!("no")], false);
                    }
                }
            }));
            // IINA watch-later-directory: persistent resume data in the app
            // data dir (created on demand by the controller at spawn).
            let data_dir = app.path().app_data_dir().map_err(|e| e.to_string())?;
            // Cached sidecars outlive a session now, so stale ones are cleared
            // once at startup (before mpv can hold any of them open): files from
            // the old pid-based naming scheme and anything unused for 30 days.
            servers::subtitles::prune_cache(&data_dir.join("subtitles"), 30);
            // Posters are cached on disk as well: the wall must render instantly
            // on the next launch instead of re-querying TMDB for every card.
            tmdb::set_cache_dir(data_dir.join("tmdb_posters"));
            tmdb::prune_poster_cache(30);
            player.set_watch_later_dir(data_dir.join("watch_later"));
    {
        // Seek-preview frames live beside the other caches and are wiped on the
        // same schedule, so hovering never grows unbounded.
        let thumbs = data_dir.join("thumbs");
        let _ = std::fs::create_dir_all(&thumbs);
        *THUMB_DIR
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = Some(thumbs);
    }
            // TMDB key entered in Settings (overrides the compile-time key).
            tmdb::set_user_key(
                std::fs::read_to_string(data_dir.join("tmdb_key.txt"))
                    .ok()
                    .map(|text| text.trim().to_string())
                    .filter(|text| !text.is_empty()),
            );
            // Optional RAVU/FSRCNNX shaders: load the saved choice before the
            // first mpv launch so its command line already has the shaders.
            shaders::init(data_dir.join("shaders.json"), data_dir.join("shaders"));
            let video_host: Option<video_host::VideoHost> = {
                #[cfg(target_os = "windows")]
                {
                    use tauri::Manager;
                    app.get_webview_window("main")
                        .and_then(|window| window.hwnd().ok())
                        .and_then(|hwnd| {
                            video_host::VideoHost::create_with(
                                hwnd.0 as isize,
                                Some(app.handle().clone()),
                            )
                        })
                }
                #[cfg(not(target_os = "windows"))]
                {
                    None
                }
            };
            if let Some(host) = &video_host {
                player.set_video_host(host.id());
            }
            app.manage(video_host::VideoHostState(video_host));
            #[cfg(target_os = "windows")]
            {
                video_host::install_mouse_hook(app.handle().clone());
                // All keyboard shortcuts (playlist, fill, numpad volume,
                // main-row PiP size, mute) are registered with the OS in one
                // place. RegisterHotKey matches modifiers itself, so it stays
                // reliable under an IME and regardless of which window owns
                // keyboard focus. The old WH_KEYBOARD_LL hooks are gone.
                video_host::install_shortcut_hotkeys(app.handle().clone());
            }
            app.manage(CloseChoice::open(app.handle()));
            // Double-clicking a video passes its path as the first argument.
            let initial = associations::first_video_arg(std::env::args());
            app.manage(PendingOpen(parking_lot::Mutex::new(initial)));
            app.manage(FullscreenState::default());
            app.manage(PipState::default());
            app.manage(Player(Arc::new(player)));
            start_playback_stats(app.handle().clone());
            app.manage(LibraryStore::open(app.handle()));
            app.manage(metadata::MetaStore::open(app.handle()));
            app.manage(catalog::CatalogStore::open(app.handle()));
            app.manage(favorites::FavoritesStore::open(app.handle()));
            app.manage(servers::model::ServerStore::open(app.handle()));

            // Bundled OpenList server. It lives beside the player and follows
            // its lifetime, so a user gets WebDAV/LocalStorage playback without
            // installing anything. Auto-start honours the saved setting.
            {
                let service = Arc::new(openlist::OpenListService::new(data_dir.clone()));
                if service.installed() {
                    let settings = service.settings();
                    if settings.auto_start {
                        if let Err(error) = service.start() {
                            log::warn!("openlist: auto-start failed: {error}");
                        }
                    }
                }
                service.start_watchdog(app.handle().clone());
                app.manage(OpenList(service));
            }

            // Check for an OpenList update on EVERY launch (the app is often
            // closed for days, so a fixed 24h timer is unreliable). Tell the
            // user with a transient toast only when there is a real upgrade:
            // first "updating, please wait", then "ready to watch". Both toasts
            // auto-dismiss in the frontend; no buttons, no confirmation.
            {
                let update_app = app.handle().clone();
                std::thread::spawn(move || {
                    use tauri::Emitter;
                    match openlist::check_for_update_on_launch(
                        &data_dir,
                        |version| {
                            let _ = update_app.emit("openlist-update-toast", format!("start|{version}"));
                        },
                        |version| {
                            let _ = update_app.emit("openlist-update-toast", format!("done|{version}"));
                        },
                    ) {
                        Ok(()) => {}
                        Err(error) => log::warn!("openlist: update check failed: {error}"),
                    }
                });
            }
            // Tray icon: "minimize" really means "park in the notification
            // area", where a right-click menu can restore or quit for real.
            {
                use tauri::menu::{Menu, MenuItem};
                use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
                let show_item = MenuItem::with_id(app, "show", "显示主窗口", true, None::<&str>)?;
                let quit_item = MenuItem::with_id(app, "quit", "退出 Infuse", true, None::<&str>)?;
                let menu = Menu::with_items(app, &[&show_item, &quit_item])?;
                let mut tray = TrayIconBuilder::new()
                // Same artwork as the window icon, so the tray does not keep
                // showing the old placeholder.
                .icon(tauri::image::Image::new_owned(
                    include_bytes!("../icons/icon32.rgba").to_vec(),
                    32,
                    32,
                ))
                    .tooltip("Infuse")
                    .menu(&menu)
                    .show_menu_on_left_click(false)
                    .on_menu_event(|app, event| match event.id.as_ref() {
                        "show" => show_main_window(app),
                        "quit" => app.exit(0),
                        _ => (),
                    })
                    .on_tray_icon_event(|tray, event| {
                        if let TrayIconEvent::Click {
                            button: MouseButton::Left,
                            button_state: MouseButtonState::Up,
                            ..
                        } = event
                        {
                            show_main_window(tray.app_handle());
                        }
                    });
                if let Some(icon) = app.default_window_icon() {
                    tray = tray.icon(icon.clone());
                }
                tray.build(app)?;
            }
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            player_ready,
            player_snapshot,
            select_track,
            auto_select_subtitle,
            live_tracks,
            open_log_dir,
            log_location,
            ui_log,
            read_log,
            export_log,
            diagnostics_snapshot,
            diagnostics_export,
            diagnostics_report_text,
            diagnostics_open_dir,
            load_file,
            playlist_step,
            load_files,
            open_url,
            add_subtitle,
            load_danmaku,
            clear_danmaku,
            danmaku_cred_get,
            danmaku_cred_set,
            open_subtitle_dialog,
            screenshot,
            playlist_command,
            toggle_pause,
            seek,
            seek_relative,
            stop_playback,
            set_property,
            send_command,
            open_file_dialog,
            history_list,
            history_record,
            history_update,
            history_remove,
            history_clear,
            history_play,
            bookmark_add,
            bookmark_list,
            bookmark_remove,
            bookmark_clear,
            playlist_save,
            playlist_restore,
            servers::servers_list,
            servers::servers_pick_local_folder,
            servers::servers_open_local_file,
            servers::servers_add,
            servers::servers_update,
            servers::servers_remove,
            servers::servers_browse,
            servers::servers_play,
            servers::servers_play_queue,
            servers::servers_enqueue,
            servers::servers_test,
            servers::servers_test_draft,
            servers::servers_cover,
            servers::servers_search,
            servers::servers_duplicates,
            preload::preload_item,
            preload::preload_path,
            tmdb_poster,
            tmdb_details,
            player_video_bounds,
            player_video_show,
            player_video_hole,
            player_video_hide,
            player_video_park,
            player_embedded,
            set_video_cursor_hidden,
            set_video_clicks_enabled,
            display_info,
            metadata_all,
            metadata_set,
            metadata_remove,
            tmdb_search,
            tmdb_poster_data,
            tmdb_season_poster,
            tmdb_key_get,
            tmdb_key_set,
            shaders_get,
            shaders_apply,
            shaders_enhance,
            playback_metrics,
            seek_thumbnail,
            playback_metrics_reset,
            shaders_pick,
            quit_app,
            close_choice,
            close_choice_reset,
            library_catalog,
            library_scan,
            favorites_list,
            take_pending_open,
            set_window_fullscreen,
            pip_enter,
            pip_exit,
            adapt_startup_size,
            set_window_decorations,
            register_as_player,
            open_default_apps,
            media_probe,
            subtitles_refresh,
            favorites_add,
            favorites_remove,
            openlist_status,
            openlist_start,
            openlist_stop,
            openlist_restart,
            openlist_settings_get,
            openlist_settings_set,
            openlist_update_now,
            openlist_open_web,
            openlist_ensure_server,
        ])
        .build(tauri::generate_context!())
        .expect("error while building Infuse");
    app.run(|handle, event| {
        if let tauri::RunEvent::WindowEvent {
            label,
            event: tauri::WindowEvent::CloseRequested { api, .. },
            ..
        } = &event
        {
            // Closing the window parks the app in the taskbar instead of
            // quitting: playback and the library stay alive. "退出程序" in
            // Settings is the explicit way out.
            if label == "main" {
                // A close request on an already parked window (taskbar icon,
                // minimized) means "really quit": right-click → 关闭窗口 must
                // kill the background process, not park it again.
                let parked = handle
                    .get_webview_window("main")
                    .map(|window| {
                        window.is_minimized().unwrap_or(false) || !window.is_visible().unwrap_or(true)
                    })
                    .unwrap_or(false);
                if parked {
                    handle.exit(0);
                    return;
                }
                let choice = handle
                    .try_state::<CloseChoice>()
                    .and_then(|state| state.get());
                match choice {
                    Some(CloseAction::Minimize) => {
                        api.prevent_close();
                        park_in_tray(handle);
                        return;
                    }
                    Some(CloseAction::Quit) => {}
                    None => {
                        // First close: ask natively (always visible), then
                        // remember the answer. Settings can reset it back.
                        api.prevent_close();
                        #[cfg(target_os = "windows")]
                        let hwnd = handle
                            .get_webview_window("main")
                            .and_then(|window| window.hwnd().ok())
                            .map(|hwnd| hwnd.0 as isize)
                            .unwrap_or(0);
                        #[cfg(not(target_os = "windows"))]
                        let hwnd = 0isize;
                        let Some(answer) = ask_close_choice(hwnd) else {
                            return; // Cancel: keep the window open.
                        };
                        if let Some(state) = handle.try_state::<CloseChoice>() {
                            let _ = state.store(Some(answer));
                        }
                        match answer {
                            CloseAction::Quit => handle.exit(0),
                            CloseAction::Minimize => park_in_tray(handle),
                        }
                        return;
                    }
                }
            }
        }
        if matches!(
            event,
            tauri::RunEvent::ExitRequested { .. } | tauri::RunEvent::Exit
        ) {
            if let Some(openlist) = handle.try_state::<OpenList>() {
                openlist.0.shutdown();
            }
            persist_on_exit(handle);
            if let Some(player) = handle.try_state::<Player>() {
                if let Err(error) = player.0.shutdown() {
                    log::warn!("{error}");
                }
            }
        }
    });
}

/// IINA savePlaybackPosition at app exit: write the mpv watch-later file, then
/// mirror the current playlist and position into library.json/playlist.json
/// before the player is shut down. Best effort; exit proceeds regardless.
fn persist_on_exit(handle: &tauri::AppHandle) {
    let Some(player) = handle.try_state::<Player>() else {
        return;
    };
    let store = handle.try_state::<LibraryStore>();
    let snapshot = player.0.snapshot();
    if snapshot.connected {
        let _ = player
            .0
            .command(&[json!("write-watch-later-config")], false);
    }
    let Some(store) = store else { return };
    // Playlist: filenames in order from the observed "playlist" property.
    if let Some(paths) = snapshot
        .properties
        .get("playlist")
        .and_then(|value| value.as_array())
    {
        let paths: Vec<String> = paths
            .iter()
            .filter_map(|entry| {
                entry
                    .get("filename")
                    .and_then(Value::as_str)
                    .filter(|name| !name.is_empty())
                    .map(str::to_owned)
            })
            .collect();
        if let Err(error) = store.save_playlist(&paths) {
            log::warn!("{error}");
        }
    }
    // Position/duration for the current file (media-title as the title).
    let filename = snapshot
        .properties
        .get("path")
        .and_then(Value::as_str)
        .map(str::to_owned);
    if let Some(path) = filename {
        let position = snapshot
            .properties
            .get("time-pos")
            .and_then(Value::as_f64)
            .unwrap_or(0.0);
        let duration = snapshot
            .properties
            .get("duration")
            .and_then(Value::as_f64)
            .unwrap_or(0.0);
        if let Err(error) = store.update_position(&path, position, duration) {
            log::warn!("{error}");
        }
    }
}

/// IPC waits run off the event/UI thread. No async-runtime dependency added.
async fn command(
    player: Arc<MpvPlayer>,
    args: Vec<Value>,
    reopen: bool,
) -> Result<CommandResult, PlayerError> {
    let fallback = player.clone();
    tauri::async_runtime::spawn_blocking(move || player.command(&args, reopen))
        .await
        .map_err(|e| fallback.error(format!("Player task failed: {e}")))?
}

#[tauri::command]
async fn player_ready(player: tauri::State<'_, Player>) -> Result<StateSnapshot, PlayerError> {
    let player = player.0.clone();
    let fallback = player.clone();
    tauri::async_runtime::spawn_blocking(move || player.ready())
        .await
        .map_err(|e| fallback.error(format!("Player startup failed: {e}")))?
}

/// Choose an audio/subtitle track by id, falling back to its title and then to
/// the first track of that kind. Reading the live `track-list` avoids acting on
/// an id from a stale frontend snapshot (which mpv silently ignores).
#[derive(Clone, Debug, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SelectResult {
    found: bool,
    applied: Option<i64>,
}

/// Live `track-list` for the menu: the last snapshot can be a media change
/// behind, which made the row you clicked point at a different track.
#[tauri::command]
fn live_tracks(player: tauri::State<'_, Player>) -> Value {
    player
        .0
        .command(&[json!("get_property"), json!("track-list")], false)
        .ok()
        .map(|result| result.data)
        .unwrap_or(Value::Array(Vec::new()))
}

/// Pick the best Chinese subtitles automatically: Simplified first (embedded or
/// external), then Traditional, then English. Manual choices are left alone by
/// the caller.
#[tauri::command]
fn auto_select_subtitle(player: tauri::State<'_, Player>) -> Result<Option<i64>, String> {
    let list = player
        .0
        .command(&[json!("get_property"), json!("track-list")], false)
        .ok()
        .map(|result| result.data)
        .unwrap_or(Value::Null);
    let tracks: Vec<Value> = list
        .as_array()
        .map(|values| {
            values
                .iter()
                .filter(|value| value.get("type").and_then(Value::as_str) == Some("sub"))
                .cloned()
                .collect()
        })
        .unwrap_or_default();
    if tracks.is_empty() {
        return Ok(None);
    }
    // Respect a subtitle that is already selected: never override it.
    let current_sid = player
        .0
        .command(&[json!("get_property"), json!("sid")], false)
        .ok()
        .map(|result| result.data)
        .and_then(|value| value.as_i64());
    if let Some(current) = current_sid {
        if tracks.iter().any(|track| track.get("id").and_then(Value::as_i64) == Some(current)) {
            return Ok(Some(current));
        }
    }

    fn score(track: &Value) -> i32 {
        let lang = track
            .get("lang")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_ascii_lowercase();
        let title = track
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_ascii_lowercase();
        let external = track.get("external").and_then(Value::as_bool).unwrap_or(false)
            || track.get("external-filename").is_some();
        let mut value = 0;
        if matches!(lang.as_str(), "zh" | "chi" | "zho" | "zh-hans" | "zh-cn" | "zh-sg" | "chs" | "sc")
            || title.contains("简体")
            || title.contains("简中")
            || title.contains("simplified")
            || title.contains("zh-hans")
        {
            value = 100;
        } else if matches!(lang.as_str(), "zh-hant" | "zh-tw" | "zh-hk" | "cht" | "tc")
            || title.contains("繁体")
            || title.contains("繁體")
            || title.contains("traditional")
        {
            value = 80;
        } else if matches!(lang.as_str(), "en" | "eng") || title.contains("english") {
            value = 60;
        } else if lang.starts_with("zh") || title.contains("中文") || title.contains("chinese") {
            value = 50;
        } else {
            value = 10;
        }
        // Prefer an external sidecar over embedded when both qualify.
        if external && value >= 50 {
            value += 5;
        }
        if track.get("forced").and_then(Value::as_bool).unwrap_or(false) {
            value -= 30;
        }
        value
    }

    // Highest score wins; on a tie prefer the earliest track. Chinese discs
    // usually list Simplified before Traditional.
    let Some(best) = tracks
        .iter()
        .max_by(|left, right| {
            score(left)
                .cmp(&score(right))
                .then_with(|| {
                    let left_id = left.get("id").and_then(Value::as_i64).unwrap_or(i64::MAX);
                    let right_id = right.get("id").and_then(Value::as_i64).unwrap_or(i64::MAX);
                    right_id.cmp(&left_id)
                })
        })
    else {
        return Ok(None);
    };
    if score(best) < 50 {
        return Ok(None);
    }
    let Some(id) = best.get("id").and_then(Value::as_i64) else {
        return Ok(None);
    };
    player
        .0
        .command(&[json!("set_property"), json!("sid"), json!(id)], false)
        .map_err(|error| error.message)?;
    log::info!("subtitles: auto-selected track {} (score {})", id, score(best));
    Ok(Some(id))
}

#[tauri::command]
fn select_track(
    player: tauri::State<'_, Player>,
    kind: String,
    id: Option<i64>,
    title: Option<String>,
    index: Option<usize>,
) -> Result<SelectResult, String> {
    let property = if kind == "audio" { "aid" } else { "sid" };
    let list = player
        .0
        .command(&[json!("get_property"), json!("track-list")], false)
        .ok()
        .map(|result| result.data)
        .unwrap_or(Value::Null);
    let mut tracks: Vec<Value> = list
        .as_array()
        .map(|values| {
            values
                .iter()
                .filter(|value| value.get("type").and_then(Value::as_str) == Some(kind.as_str()))
                .cloned()
                .collect()
        })
        .unwrap_or_default();
    // The menu can be used a moment before mpv publishes the list.
    for _ in 0..8 {
        if !tracks.is_empty() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(120));
        let retry = player
            .0
            .command(&[json!("get_property"), json!("track-list")], false)
            .ok()
            .map(|result| result.data)
            .unwrap_or(Value::Null);
        tracks = retry
            .as_array()
            .map(|values| {
                values
                    .iter()
                    .filter(|value| {
                        value.get("type").and_then(Value::as_str) == Some(kind.as_str())
                    })
                    .cloned()
                    .collect()
            })
            .unwrap_or_default();
    }
    let wanted_title = title.clone().unwrap_or_default();
    let basename = |value: &str| {
        value
            .rsplit(['/', '\\'])
            .next()
            .unwrap_or(value)
            .to_string()
    };
    let chosen = index
        .and_then(|position| tracks.get(position).cloned())
        .or_else(|| {
            tracks
                .iter()
                .find(|track| track.get("id").and_then(Value::as_i64) == id)
                .cloned()
        })
        .or_else(|| {
            tracks
                .iter()
                .find(|track| {
                    track.get("title").and_then(Value::as_str) == Some(wanted_title.as_str())
                })
                .cloned()
        })
        // mpv may keep the external file name instead of our title.
        .or_else(|| {
            tracks
                .iter()
                .find(|track| {
                    track
                        .get("external-filename")
                        .and_then(Value::as_str)
                        .map(|value| basename(value) == wanted_title)
                        .unwrap_or(false)
                })
                .cloned()
        })
        .or_else(|| {
            tracks
                .iter()
                .find(|track| {
                    track
                        .get("external-filename")
                        .and_then(Value::as_str)
                        .map(|value| basename(value).contains(&wanted_title))
                        .unwrap_or(false)
                })
                .cloned()
        });
    // The menu can be one media change behind. Falling back to the first track
    // of that kind is better than doing nothing (the frontend asks again).
    // Never substitute another track: the caller keeps retrying until this one
    // exists, then stops the moment it is applied.
    let Some(chosen) = chosen else {
        return Ok(SelectResult {
            found: false,
            applied: None,
        });
    };
    log::info!(
        "tracks: select kind={} requested id={:?} title={:?} index={:?} -> track {:?} (external={:?})",
        kind,
        id,
        title,
        index,
        chosen.get("id"),
        chosen.get("external")
    );
    let value = chosen
        .get("id")
        .and_then(Value::as_i64)
        .map(|number| number.to_string())
        .unwrap_or_else(|| "no".to_string());
    // Already there? Do nothing: re-setting sid reloads the stream and makes
    // the subtitle flicker away for a moment.
    let current = player
        .0
        .command(&[json!("get_property"), json!(property)], false)
        .ok()
        .map(|result| result.data)
        .and_then(|value| value.as_i64());
    if current.is_some() && current == chosen.get("id").and_then(Value::as_i64) {
        return Ok(SelectResult {
            found: true,
            applied: current,
        });
    }
    player
        .0
        .command(&[json!("set_property"), json!(property), json!(value)], false)
        .map_err(|error| error.message)?;
    let applied = chosen.get("id").and_then(Value::as_i64);
    if kind == "sub" {
        // A reloaded subtitle stream can stay hidden until its first cue; make
        // sure visibility is on and give immediate feedback so the click is
        // never mistaken for "did nothing".
        let _ = player.0.command(&[json!("set_property"), json!("sub-visibility"), json!(true)], false);
        // An embedded bitmap/text track only appears once mpv has decoded the
        // next cue, which can be many seconds away on a slow network stream.
        // Re-seeking to the current position forces an immediate redraw, and a
        // subtitle that never showed up after several clicks now does.
        // Start-only: a full absolute seek would re-buffer a remote file.
        if let Ok(position) = player
            .0
            .command(&[json!("get_property"), json!("time-pos")], false)
        {
            if let Some(seconds) = position.data.as_f64() {
                if seconds > 0.0 {
                    let _ = player.0.command(
                        &[json!("seek"), json!(seconds), json!("absolute+exact")],
                        false,
                    );
                }
            }
        }
        let label = chosen
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or("字幕");
        let message = format!("已切换字幕：{label}");
        let _ = player.0.command(
            &[json!("show-text"), json!(message), json!(1400)],
            false,
        );
        // No seek here: an exact seek on a remote 4K stream stalls playback.
        // mpv draws the new subtitle at the next cue by itself.
    }
    let now = player
        .0
        .command(&[json!("get_property"), json!(property)], false)
        .ok()
        .map(|value| value.data);
    log::info!("tracks: mpv reports {}={:?} after the set", property, now);
    let result = SelectResult {
        found: true,
        applied,
    };
    Ok(result)
}

#[tauri::command]
fn player_snapshot(player: tauri::State<'_, Player>) -> StateSnapshot {
    player.0.snapshot()
}

/// Writes mpv's watch-later file for whatever is playing right now.
///
/// mpv only writes this on its own quit, so switching with Ctrl+Up/Down or from
/// the playlist dropped the position of the outgoing file: every episode started
/// from the beginning again. Calling it before each switch fixes that.
async fn remember_position(player: std::sync::Arc<crate::mpv::controller::MpvPlayer>) {
    let _ = command(
        player,
        vec![json!("write-watch-later-config")],
        false,
    )
    .await;
}

/// Switch to the next / previous file, remembering where the current one was.
#[tauri::command]
async fn playlist_step(
    player: tauri::State<'_, Player>,
    direction: String,
) -> Result<CommandResult, PlayerError> {
    remember_position(player.0.clone()).await;
    let command_name = if direction == "prev" {
        "playlist-prev"
    } else {
        "playlist-next"
    };
    command(
        player.0.clone(),
        vec![json!(command_name), json!("weak")],
        true,
    )
    .await
}

#[tauri::command]
async fn load_file(
    player: tauri::State<'_, Player>,
    path: String,
) -> Result<CommandResult, PlayerError> {
    remember_position(player.0.clone()).await;
    command(
        player.0.clone(),
        vec![json!("loadfile"), json!(path), json!("replace")],
        true,
    )
    .await
}

/// Batch load: the first file replaces, the rest append (IINA addToPlaylist).
#[tauri::command]
async fn load_files(
    player: tauri::State<'_, Player>,
    paths: Vec<String>,
) -> Result<CommandResult, PlayerError> {
    let Some(first) = paths.first() else {
        return Err(player.0.error("load_files requires at least one path"));
    };
    let player = player.0.clone();
    remember_position(player.clone()).await;
    let first_result = command(
        player.clone(),
        vec![json!("loadfile"), json!(first), json!("replace")],
        true,
    )
    .await?;
    for path in &paths[1..] {
        command(
            player.clone(),
            vec![json!("loadfile"), json!(path), json!("append")],
            false,
        )
        .await?;
    }
    Ok(CommandResult {
        generation: first_result.generation,
        data: json!(paths.len()),
    })
}

#[tauri::command]
async fn open_url(
    player: tauri::State<'_, Player>,
    url: String,
) -> Result<CommandResult, PlayerError> {
    remember_position(player.0.clone()).await;
    command(
        player.0.clone(),
        vec![json!("loadfile"), json!(url), json!("replace")],
        true,
    )
    .await
}

/// External subtitle: flags "auto" lets mpv's default selection decide (IINA
/// loadExternalSubFile uses sub-add; "auto" avoids force-switching tracks).
#[tauri::command]
async fn add_subtitle(
    player: tauri::State<'_, Player>,
    path: String,
) -> Result<CommandResult, PlayerError> {
    command(
        player.0.clone(),
        vec![json!("sub-add"), json!(path), json!("auto")],
        false,
    )
    .await
}

/// Read the user's official dandanplay credentials from `<app_data_dir>/danmaku.json`,
/// falling back to `danmaku.json` next to the executable (same layout as `tmdb_key.txt`).
fn read_danmaku_credentials(data_dir: &std::path::Path) -> Option<danmaku::DanmakuCredentials> {
    let mut candidates = vec![data_dir.join("danmaku.json")];
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            candidates.push(dir.join("danmaku.json"));
        }
    }
    for path in candidates {
        if let Ok(text) = std::fs::read_to_string(&path) {
            if let Ok(v) = serde_json::from_str::<Value>(&text) {
                if let (Some(id), Some(secret)) = (
                    v.get("app_id").and_then(Value::as_str),
                    v.get("app_secret").and_then(Value::as_str),
                ) {
                    let cred = danmaku::DanmakuCredentials {
                        app_id: id.trim().to_string(),
                        app_secret: secret.trim().to_string(),
                    };
                    if cred.is_usable() {
                        return Some(cred);
                    }
                }
            }
        }
    }
    None
}

/// Online danmaku: match the current video title against the official
/// dandanplay API (when configured) or a public danmu server, download
/// comments, convert them to a scrolling ASS subtitle and load it into mpv
/// via `sub-add`. Returns a short status message.
#[tauri::command]
async fn load_danmaku(
    player: tauri::State<'_, Player>,
    app: tauri::AppHandle,
    title: String,
    custom_server: Option<String>,
) -> Result<String, String> {
    let data_dir = app
        .path()
        .app_data_dir()
        .unwrap_or_else(|_| std::env::temp_dir().join("brushllm-player"));
    let out_dir = data_dir.join("danmaku");
    let credentials = read_danmaku_credentials(&data_dir);
    let fetched = tauri::async_runtime::spawn_blocking(move || {
        danmaku::fetch(&title, &out_dir, custom_server.as_deref(), credentials.as_ref())
    })
    .await
    .map_err(|e| e.to_string())??;

    // Load the generated ASS into mpv. Use "select" so the danmaku track is
    // turned on immediately; it stacks with the existing subtitle track.
    let path = fetched.path.to_string_lossy().to_string();
    let player = player.0.clone();
    tauri::async_runtime::spawn_blocking(move || {
        player.command(
            &[json!("sub-add"), json!(path), json!("select")],
            false,
        )
    })
    .await
    .map_err(|e| e.to_string())?;

    Ok(format!(
        "已加载 {} 条弹幕（{} {}）",
        fetched.count, fetched.anime, fetched.episode
    )
    .trim()
    .to_string())
}

/// Turn danmaku off by removing the ASS track we added. mpv's `sub-remove`
/// accepts the track id; we ask it to remove the current external track by
/// matching the danmaku file name through a sid lookup.
#[tauri::command]
async fn clear_danmaku(player: tauri::State<'_, Player>) -> Result<(), String> {
    let player = player.0.clone();
    tauri::async_runtime::spawn_blocking(move || {
        // Query track list, find the external sub whose filename contains
        // "danmaku_", then remove it. Fall back to cycling if not found.
        let tracks = player
            .command(&[json!("get_property"), json!("track-list")], false)
            .ok();
        if let Some(tracks) = tracks {
            if let Some(arr) = tracks.data.as_array() {
                for t in arr {
                    let is_sub = t.get("type").and_then(Value::as_str) == Some("sub");
                    let ext = t.get("external-filename").and_then(Value::as_str).unwrap_or("");
                    if is_sub && ext.contains("danmaku_") {
                        if let Some(id) = t.get("id").and_then(Value::as_i64) {
                            let _ = player.command(
                                &[json!("sub-remove"), json!(id)],
                                false,
                            );
                            return;
                        }
                    }
                }
            }
        }
    })
    .await
    .map_err(|e| e.to_string())?;
    Ok(())
}

/// Subtitle picker: a file dialog filtered to subtitle extensions that
/// feeds the chosen file straight to sub-add (IINA's LoadSubtitleView flow).
#[tauri::command]
async fn open_subtitle_dialog(
    player: tauri::State<'_, Player>,
    app: tauri::AppHandle,
) -> Result<Option<CommandResult>, PlayerError> {
    use tauri_plugin_dialog::DialogExt;
    let owner = player.0.clone();
    let _topmost = DialogTopmostGuard::suspend(&app);
    let main = app.get_webview_window("main");
    let dialog = app.dialog().file().add_filter(
        "Subtitles",
        &["srt", "ass", "ssa", "sub", "idx", "vtt", "sup"],
    );
    let file = tauri::async_runtime::spawn_blocking(move || {
        match &main {
            Some(window) => dialog.set_parent(window).blocking_pick_file(),
            None => dialog.blocking_pick_file(),
        }
    })
    .await
    .map_err(|e| owner.error(format!("Subtitle dialog failed: {e}")))?;
    if let Some(file) = file {
        let path = file.into_path().map_err(|e| owner.error(e.to_string()))?;
        command(
            owner,
            vec![
                json!("sub-add"),
                json!(path.to_string_lossy()),
                json!("auto"),
            ],
            false,
        )
        .await
        .map(Some)
    } else {
        Ok(None)
    }
}

#[tauri::command]
async fn screenshot(player: tauri::State<'_, Player>) -> Result<CommandResult, PlayerError> {
    command(player.0.clone(), vec![json!("screenshot")], false).await
}

/// Parameterless playlist maintenance; indexed operations (playlist-move,
/// playlist-remove, playlist-play-index) go through send_command instead.
#[tauri::command]
async fn playlist_command(
    player: tauri::State<'_, Player>,
    op: String,
) -> Result<CommandResult, PlayerError> {
    match op.as_str() {
        "clear" | "shuffle" | "unshuffle" => {
            command(
                player.0.clone(),
                vec![json!(format!("playlist-{op}"))],
                false,
            )
            .await
        }
        _ => Err(player
            .0
            .error("playlist_command supports clear, shuffle, unshuffle")),
    }
}

#[tauri::command]
async fn toggle_pause(player: tauri::State<'_, Player>) -> Result<CommandResult, PlayerError> {
    command(
        player.0.clone(),
        vec![json!("cycle"), json!("pause")],
        false,
    )
    .await
}

/// Jump to a position chosen on the progress bar.
///
/// `absolute+exact` makes mpv decode from the preceding keyframe so the picture
/// lands on the exact requested frame. On a WebDAV stream that means pulling a
/// large range from the server, and seeking felt like the player had frozen.
/// A keyframe seek resumes almost immediately, which is what scrubbing needs;
/// short hops still use an exact seek so fine adjustments stay precise.
#[tauri::command]
async fn seek(
    player: tauri::State<'_, Player>,
    position: f64,
) -> Result<CommandResult, PlayerError> {
    let current = player
        .0
        .snapshot()
        .properties
        .get("time-pos")
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    let distance = (position - current).abs();
    // Preserve the original balance: small corrections use exact frames, while
    // longer scrubs land on the nearest keyframe so playback can resume sooner.
    let precise = distance < 15.0;
    let mode = if precise { "absolute+exact" } else { "absolute+keyframes" };
    log::info!("seek: to {position:.1}s (from {current:.1}s) mode={mode}");
    command(
        player.0.clone(),
        vec![json!("seek"), json!(position), json!(mode)],
        false,
    )
    .await
}

#[tauri::command]
async fn seek_relative(
    player: tauri::State<'_, Player>,
    seconds: f64,
) -> Result<CommandResult, PlayerError> {
    // Keep relative skips exact for correctness. The frontend coalesces rapid
    // taps; keyframe mode can land too far from the requested target and make a
    // remote stream appear stopped after a quick skip.
    command(
        player.0.clone(),
        vec![json!("seek"), json!(seconds), json!("relative+exact")],
        false,
    )
    .await
}

/// IINA savePlaybackPosition pattern: persist the position for resume before
/// the playlist is kept and playback stops.
#[tauri::command]
async fn stop_playback(player: tauri::State<'_, Player>) -> Result<CommandResult, PlayerError> {
    let _ = command(
        player.0.clone(),
        vec![json!("write-watch-later-config")],
        false,
    )
    .await;
    command(
        player.0.clone(),
        vec![json!("stop"), json!("keep-playlist")],
        false,
    )
    .await
}

/// mpv rebuilds its video output on every write of `hwdec`,
/// `video-aspect-override`, `panscan` or `video-rotate`, even when the value is
/// the one it already reports. On a network stream that is a visible stall or a
/// black frame, and a double-clicked toggle used to write the same value dozens
/// of times. Identical writes inside this window are dropped instead.
fn recent_property_writes(
) -> &'static std::sync::Mutex<std::collections::HashMap<String, (String, std::time::Instant)>> {
    static WRITES: std::sync::OnceLock<
        std::sync::Mutex<std::collections::HashMap<String, (String, std::time::Instant)>>,
    > = std::sync::OnceLock::new();
    WRITES.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
}

fn duplicate_property_write(name: &str, value: &str) -> bool {
    const WINDOW: std::time::Duration = std::time::Duration::from_millis(1200);
    let Ok(mut writes) = recent_property_writes().lock() else {
        return false;
    };
    let now = std::time::Instant::now();
    if let Some((last_value, at)) = writes.get(name) {
        if last_value.as_str() == value && now.duration_since(*at) < WINDOW {
            return true;
        }
    }
    writes.insert(name.to_string(), (value.to_string(), now));
    false
}

#[tauri::command]
async fn set_property(
    player: tauri::State<'_, Player>,
    name: String,
    value: String,
) -> Result<CommandResult, PlayerError> {
    if duplicate_property_write(&name, &value) {
        log::info!("property: {name}={value} skipped (unchanged)");
        return Ok(CommandResult {
            generation: player.0.snapshot().generation,
            data: Value::Null,
        });
    }
    let result = command(
        player.0.clone(),
        vec![json!("set_property"), json!(name), json!(value.clone())],
        false,
    )
    .await;
    match &result {
        Ok(_) => log::info!("property: {name}={value} ok"),
        Err(error) => log::warn!("property: {name}={value} failed: {}", error.message),
    }
    result
}

#[tauri::command]
async fn send_command(
    player: tauri::State<'_, Player>,
    args: Vec<Value>,
) -> Result<CommandResult, PlayerError> {
    // Legacy string arrays are still accepted, with typed numbers also allowed.
    let reopen = args.first().and_then(Value::as_str) == Some("loadfile");
    command(player.0.clone(), args, reopen).await
}

#[tauri::command]
async fn open_file_dialog(
    player: tauri::State<'_, Player>,
    app: tauri::AppHandle,
) -> Result<Option<CommandResult>, PlayerError> {
    use tauri_plugin_dialog::DialogExt;
    let owner = player.0.clone();
    // Bind the dialog to the main window and lift the topmost flag while it is
    // open, so the picker is always visible above the player.
    let _topmost = DialogTopmostGuard::suspend(&app);
    let main = app.get_webview_window("main");
    let dialog = app.dialog().file();
    // Multi-select: the first file replaces, the rest append (IINA
    // addToPlaylist batch behavior, same as load_files).
    let files = tauri::async_runtime::spawn_blocking(move || {
        match &main {
            Some(window) => dialog.set_parent(window).blocking_pick_files(),
            None => dialog.blocking_pick_files(),
        }
    })
        .await
        .map_err(|e| owner.error(format!("File dialog failed: {e}")))?;
    let Some(files) = files else { return Ok(None) };
    let mut paths: Vec<String> = Vec::with_capacity(files.len());
    for file in files {
        let path = file.into_path().map_err(|e| owner.error(e.to_string()))?;
        paths.push(path.to_string_lossy().into_owned());
    }
    if paths.is_empty() {
        return Ok(None);
    }
    let Some(first) = paths.first() else {
        return Ok(None);
    };
    let first_result = command(
        owner.clone(),
        vec![json!("loadfile"), json!(first), json!("replace")],
        true,
    )
    .await?;
    for path in &paths[1..] {
        command(
            owner.clone(),
            vec![json!("loadfile"), json!(path), json!("append")],
            false,
        )
        .await?;
    }
    Ok(Some(CommandResult {
        generation: first_result.generation,
        data: json!(paths.len()),
    }))
}

// ---- Media library (history, bookmarks, saved playlist) ----
// Read-only lists stay cheap; transactional disk writes run off the UI thread.
async fn persist_library<T: Send + 'static>(
    store: LibraryStore,
    change: impl FnOnce(LibraryStore) -> Result<T, String> + Send + 'static,
) -> Result<T, String> {
    tauri::async_runtime::spawn_blocking(move || change(store))
        .await
        .map_err(|error| format!("Media library save failed: {error}"))?
}

#[tauri::command]
fn history_list(store: tauri::State<'_, LibraryStore>) -> Vec<HistoryEntry> {
    store.list_history()
}

#[tauri::command]
async fn history_record(
    store: tauri::State<'_, LibraryStore>,
    path: String,
    title: String,
) -> Result<(), String> {
    persist_library(store.inner().clone(), move |store| {
        store.record_play(&path, &title)
    })
    .await
}

#[tauri::command]
async fn history_update(
    store: tauri::State<'_, LibraryStore>,
    path: String,
    position: f64,
    duration: f64,
) -> Result<(), String> {
    persist_library(store.inner().clone(), move |store| {
        store.update_position(&path, position, duration)
    })
    .await
}

#[tauri::command]
async fn history_remove(store: tauri::State<'_, LibraryStore>, path: String) -> Result<(), String> {
    persist_library(store.inner().clone(), move |store| {
        store.remove_history(&path)
    })
    .await
}

#[tauri::command]
async fn history_clear(store: tauri::State<'_, LibraryStore>) -> Result<(), String> {
    persist_library(store.inner().clone(), move |store| store.clear_history()).await
}

/// Load-time options apply the saved position to this exact media load, so
/// rapid switches cannot send a late seek to a different file. Library
/// checkpoints also work when no mpv watch-later file exists yet.
fn history_load_command(path: &str, entry: Option<&HistoryEntry>) -> Vec<Value> {
    let start = entry
        .map(|entry| {
            let position = entry.position;
            if position.is_finite()
                && position > 0.0
                && (entry.duration <= 0.0
                    || position < entry.duration - (entry.duration * 0.05).min(2.0))
            {
                position
            } else {
                0.0
            }
        })
        .unwrap_or(0.0);
    vec![
        json!("loadfile"),
        json!(path),
        json!("replace"),
        json!(-1),
        json!({"start": start.to_string()}),
    ]
}

#[tauri::command]
async fn history_play(
    player: tauri::State<'_, Player>,
    store: tauri::State<'_, LibraryStore>,
    servers: tauri::State<'_, servers::model::ServerStore>,
    path: String,
) -> Result<CommandResult, PlayerError> {
    let entries = store.list_history();
    let entry = entries.iter().find(|entry| entry.path == path);
    let result = command(player.0.clone(), history_load_command(&path, entry), true).await?;
    // Resuming must play, never stay paused from a previous stop.
    let _ = player
        .0
        .command(&[json!("set_property"), json!("pause"), json!(false)], false);
    // Resume with the rest of the folder queued, like a normal episode click.
    if path.starts_with("http") {
        let sources = servers.list();
        let player = player.0.clone();
        let url = path.clone();
        tauri::async_runtime::spawn_blocking(move || {
            // Playback URLs carry the credentials inline
            // (http://user:pass@host:port/dav/...), so compare the path part
            // against each server's WebDAV base instead of the raw prefix.
            let path_only = url
                .find("://")
                .and_then(|scheme| {
                    let rest = &url[scheme + 3..];
                    rest.find('/').map(|slash| rest[slash..].to_string())
                })
                .unwrap_or_default();
            for source in sources {
                if source.kind != "webdav" {
                    continue;
                }
                let base = servers::dav::base_path(&source);
                let base = base.trim_matches('/');
                if base.is_empty() || path_only.trim_start_matches('/').starts_with(base) {
                    servers::append_sibling_queue(&player, &source, &url);
                    break;
                }
            }
        });
    }
    Ok(result)
}

#[tauri::command]
async fn bookmark_add(
    store: tauri::State<'_, LibraryStore>,
    path: String,
    time: f64,
    title: String,
) -> Result<Bookmark, String> {
    persist_library(store.inner().clone(), move |store| {
        store.add_bookmark(&path, time, &title)
    })
    .await
}

#[tauri::command]
fn bookmark_list(store: tauri::State<'_, LibraryStore>, path: String) -> Vec<Bookmark> {
    store.list_bookmarks(&path)
}

#[tauri::command]
async fn bookmark_remove(store: tauri::State<'_, LibraryStore>, id: u64) -> Result<(), String> {
    persist_library(store.inner().clone(), move |store| {
        store.remove_bookmark(id)
    })
    .await
}

#[tauri::command]
async fn bookmark_clear(store: tauri::State<'_, LibraryStore>, path: String) -> Result<(), String> {
    persist_library(store.inner().clone(), move |store| {
        store.clear_bookmarks(&path)
    })
    .await
}

#[tauri::command]
async fn playlist_save(
    store: tauri::State<'_, LibraryStore>,
    paths: Vec<String>,
) -> Result<(), String> {
    persist_library(store.inner().clone(), move |store| {
        store.save_playlist(&paths)
    })
    .await
}

/// Rebuild the saved playlist with loadfile append; mpv stays idle (verified:
/// appending to an idle player does not start playback), so the frontend
/// decides when to start. An empty list is a successful no-op.
#[tauri::command]
async fn playlist_restore(
    player: tauri::State<'_, Player>,
    store: tauri::State<'_, LibraryStore>,
) -> Result<CommandResult, PlayerError> {
    let paths = store.load_playlist();
    let Some(first) = paths.first() else {
        return Ok(CommandResult {
            generation: player.0.snapshot().generation,
            data: json!(0),
        });
    };
    let first_result = command(
        player.0.clone(),
        vec![json!("loadfile"), json!(first), json!("append")],
        true,
    )
    .await?;
    for path in &paths[1..] {
        command(
            player.0.clone(),
            vec![json!("loadfile"), json!(path), json!("append")],
            false,
        )
        .await?;
    }
    Ok(CommandResult {
        generation: first_result.generation,
        data: json!(paths.len()),
    })
}


/// Poster lookup for the library grid. The API key is read from the build-time
/// env (`BRUSHLLM_TMDB_KEY`), runtime env, or `tmdb_key.txt` next to the exe.
#[tauri::command]
async fn tmdb_poster(name: String, context: String, is_directory: bool) -> Option<String> {
    tauri::async_runtime::spawn_blocking(move || tmdb::poster_for(&name, &context, is_directory))
        .await
        .ok()
        .flatten()
}

/// The TMDB key the user typed in Settings (empty/None = use the built-in one).
#[tauri::command]
fn tmdb_key_get() -> Option<String> {
    tmdb::get_user_key()
}

/// Save (or clear, with an empty string) the TMDB key entered in Settings.
/// Persisted to `<app_data_dir>/tmdb_key.txt` and applied immediately.
#[tauri::command]
fn tmdb_key_set(app: tauri::AppHandle, key: String) -> Result<(), String> {
    use tauri::Manager;
    let key = key.trim().to_string();
    let dir = app
        .path()
        .app_data_dir()
        .map_err(|error| format!("Cannot locate the settings directory: {error}"))?;
    std::fs::create_dir_all(&dir)
        .map_err(|error| format!("Cannot create {}: {error}", dir.display()))?;
    let path = dir.join("tmdb_key.txt");
    if key.is_empty() {
        let _ = std::fs::remove_file(&path);
        tmdb::set_user_key(None);
    } else {
        // Atomic replace so a crash mid-write cannot leave a broken key file.
        let temp = dir.join(format!(".tmdb_key.{}.tmp", std::process::id()));
        std::fs::write(&temp, key.as_bytes())
            .map_err(|error| format!("Cannot save the TMDB key: {error}"))?;
        if path.exists() {
            let _ = std::fs::remove_file(&path);
        }
        std::fs::rename(&temp, &path).map_err(|error| {
            let _ = std::fs::remove_file(&temp);
            format!("Cannot save the TMDB key: {error}")
        })?;
        tmdb::set_user_key(Some(key));
    }
    // Forget anything looked up with the previous key.
    tmdb::clear_caches();
    Ok(())
}

/// Return the user's saved dandanplay AppId / AppSecret (empty strings if unset).
#[tauri::command]
fn danmaku_cred_get(app: tauri::AppHandle) -> Result<Value, String> {
    use tauri::Manager;
    let dir = app
        .path()
        .app_data_dir()
        .map_err(|error| format!("Cannot locate the settings directory: {error}"))?;
    let cred = read_danmaku_credentials(&dir);
    Ok(match cred {
        Some(c) => json!({ "app_id": c.app_id, "app_secret": c.app_secret }),
        None => json!({ "app_id": "", "app_secret": "" }),
    })
}

/// Save (or clear, with empty strings) the dandanplay API credentials entered
/// in Settings. Persisted to `<app_data_dir>/danmaku.json` on this machine only.
#[tauri::command]
fn danmaku_cred_set(app: tauri::AppHandle, app_id: String, app_secret: String) -> Result<(), String> {
    use tauri::Manager;
    let dir = app
        .path()
        .app_data_dir()
        .map_err(|error| format!("Cannot locate the settings directory: {error}"))?;
    std::fs::create_dir_all(&dir)
        .map_err(|error| format!("Cannot create {}: {error}", dir.display()))?;
    let path = dir.join("danmaku.json");
    let id = app_id.trim().to_string();
    let secret = app_secret.trim().to_string();
    if id.is_empty() && secret.is_empty() {
        let _ = std::fs::remove_file(&path);
    } else {
        let payload = json!({ "app_id": id, "app_secret": secret }).to_string();
        let temp = dir.join(format!(".danmaku.{}.tmp", std::process::id()));
        std::fs::write(&temp, payload.as_bytes())
            .map_err(|error| format!("Cannot save the danmaku credentials: {error}"))?;
        if path.exists() {
            let _ = std::fs::remove_file(&path);
        }
        std::fs::rename(&temp, &path).map_err(|error| {
            let _ = std::fs::remove_file(&temp);
            format!("Cannot save the danmaku credentials: {error}")
        })?;
    }
    Ok(())
}

/// Current picture-quality shader choice and the files it resolves to.
#[tauri::command]
fn shaders_get() -> shaders::ShaderStatus {
    shaders::status()
}

/// Short Chinese name for the on-screen confirmation.
fn shader_label(mode: &str) -> &'static str {
    match mode {
        "scalers" => "高清缩放",
        "anime2d_light" => "2D 动漫 · 轻度",
        "anime2d_mid" => "2D 动漫 · 中度（还原+超分）",
        "anime2d_heavy" => "2D 动漫 · 重度（还原+超分）",
        "anime3d_aa" => "3D 动漫 · 轻度（抗锯齿）",
        "anime3d" => "3D 动漫 · 中度",
        "live_light" => "真人影视 · 轻度",
        "live_heavy" => "真人影视 · 中度",
        "fsrcnnx8" => "高配 · 重度",
        "fsrcnnx16" => "高配 · 极重",
        "custom" => "自定义着色器",
        _ => "已关闭",
    }
}

/// Whether the current file is actually being upscaled on screen.
///
/// Anime4K's Restore pass has no `//!WHEN` guard, so it convolves every frame at
/// the *source* resolution whether or not the picture is enlarged. For a 1080p
/// file in a 1080p window that is a large, permanent GPU cost for no visible
/// gain — it was the difference between smooth playback and a few hundred
/// dropped frames per minute. Comparing the decoded size with the on-screen size
/// lets the app drop the pointless pass instead of asking the user to know this.
fn needs_upscaling(player: &crate::mpv::controller::MpvPlayer) -> bool {
    let snapshot = player.snapshot();
    let get = |name: &str| {
        snapshot
            .properties
            .get(name)
            .and_then(|value| value.as_f64())
            .filter(|value| *value > 0.0)
    };
    let (Some(width), Some(height)) = (get("dwidth"), get("dheight")) else {
        // Unknown size: stay conservative and keep the user's choice.
        return true;
    };
    // mpv reports the display size of the video in `dwidth`/`dheight`; the
    // window's own size is what the picture is fitted into.
    let (Some(window_width), Some(window_height)) = (get("osd-width"), get("osd-height")) else {
        return true;
    };
    // 20% slack matches the `//!WHEN ... 1.200 >` guard the upscale shaders use.
    width < window_width / 1.2 || height < window_height / 1.2
}

/// Locates the mpv runtime for helper processes (seek previews).
///
/// It mirrors the launch lookup: a `bin/mpv.exe` beside the install, otherwise
/// the unpacked runtime the player itself uses.
fn preview_mpv_path() -> Option<std::path::PathBuf> {
    let name = if cfg!(target_os = "windows") { "mpv.exe" } else { "mpv" };
    if let Ok(exe) = std::env::current_exe() {
        for ancestor in exe.ancestors().skip(1) {
            let candidate = ancestor.join("bin").join(name);
            if candidate.is_file() {
                return Some(candidate);
            }
            let sibling = ancestor.join(name);
            if sibling.is_file() {
                return Some(sibling);
            }
        }
    }
    if let Ok(local) = std::env::var("LOCALAPPDATA") {
        let candidate = std::path::Path::new(&local)
            .join("BrushLLM Player")
            .join("runtime")
            .join(name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

/// Directory holding seek-preview frames.
static THUMB_DIR: std::sync::Mutex<Option<std::path::PathBuf>> =
    std::sync::Mutex::new(None);

/// A seek preview is a single frame grabbed by a *second*, hidden mpv instance.
///
/// The playing instance cannot be asked for a frame at an arbitrary time without
/// disturbing playback, so a short-lived helper is spawned instead. Frames are
/// cached on disk per file and per second, which keeps repeated hovers instant.
#[tauri::command]
async fn seek_thumbnail(player: tauri::State<'_, Player>, seconds: f64) -> Result<String, String> {
    let Some(dir) = THUMB_DIR
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .clone()
    else {
        return Err("thumbnail cache directory is not ready".into());
    };
    let snapshot = player.0.snapshot();
    let url = snapshot
        .properties
        .get("path")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    if url.is_empty() {
        return Err("nothing is playing".into());
    }
    // Whole seconds are plenty for a hover preview and give a usable cache.
    let at = seconds.max(0.0).floor();
    let key = {
        let mut hash = 0xcbf29ce484222325u64;
        for byte in url.as_bytes().iter().chain(format!("|{at}").as_bytes()) {
            hash ^= u64::from(*byte);
            hash = hash.wrapping_mul(0x100000001b3);
        }
        format!("{hash:016x}.png")
    };
    let target = dir.join(&key);
    if target.is_file() {
        return Ok(target.to_string_lossy().into_owned());
    }
    let Some(mpv) = preview_mpv_path() else {
        return Err("mpv is missing".into());
    };
    let staging = dir.join(format!("{key}.tmp"));
    let _ = std::fs::create_dir_all(&staging);

    let mut command = std::process::Command::new(mpv);
    command
        .arg("--no-config")
        .arg("--no-audio")
        .arg("--no-osc")
        .arg("--no-input-default-bindings")
        .arg("--frames=1")
        .arg(format!("--start={at}"))
        .arg("--vo=image")
        .arg("--vo-image-format=png")
        .arg(format!("--vo-image-outdir={}", staging.display()))
        .arg("--hwdec=auto-safe")
        .arg(&url);
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x08000000); // CREATE_NO_WINDOW
    }
    let status = command.output().map_err(|error| format!("{error}"))?;
    let _ = status;

    // The VO writes 00000001.png; move it into place so the cache is atomic.
    let Ok(entries) = std::fs::read_dir(&staging) else {
        return Err("preview frame was not produced".into());
    };
    let mut produced: Option<std::path::PathBuf> = None;
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|value| value.to_str()) == Some("png") {
            produced = Some(path);
            break;
        }
    }
    let _ = std::fs::remove_dir_all(&staging);
    let Some(frame) = produced else {
        return Err("preview frame was not produced".into());
    };
    std::fs::rename(&frame, &target).map_err(|error| format!("{error}"))?;
    Ok(target.to_string_lossy().into_owned())
}

/// Live playback health for the frame-rate read-out.
#[derive(Clone, Debug, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PlaybackMetrics {
    /// Frames actually shown per second in the last window. Derived from the
    /// file's own rate minus the frames the video output lost, so it can never
    /// exceed the container rate (a 25 fps file cannot display 29).
    pub fps: f64,
    /// Frames dropped by the video output during the last window.
    pub dropped: u64,
    /// Frames lost in the decoder during the last window.
    pub decoder_dropped: u64,
    /// The rate the file declares, for reference.
    pub container_fps: f64,
    /// False until a second has been observed (the first call has no baseline).
    pub sampled: bool,
}

/// Previous sample: (drop count, decoder drop count, instant).
static LAST_FRAME_SAMPLE: std::sync::Mutex<Option<(u64, u64, std::time::Instant)>> =
    std::sync::Mutex::new(None);

/// Real-time frame statistics.
///
/// Two tempting sources are both wrong for a "is it smooth right now" read-out:
/// `estimated-vf-fps` is smoothed so it barely moves, and `estimated-frame-number`
/// is an *estimate* derived from the playback clock — it jumps around buffer
/// boundaries and produced impossible values such as "29 fps" for a 25 fps file.
///
/// The play clock advances at the file's rate regardless of rendering, so the
/// frames actually shown in a window are exactly the declared rate minus the
/// frames the video output had to drop in that window. That is bounded by the
/// container rate by construction and reacts within one sample.
#[tauri::command]
fn playback_metrics(player: tauri::State<'_, Player>) -> PlaybackMetrics {
    let read = |name: &str| {
        player
            .0
            .command(&[json!("get_property"), json!(name)], false)
            .ok()
            .and_then(|result| result.data.as_f64())
    };
    let dropped = read("frame-drop-count").unwrap_or(0.0).max(0.0) as u64;
    let decoder_dropped = read("decoder-frame-drop-count").unwrap_or(0.0).max(0.0) as u64;
    let container_fps = read("container-fps").unwrap_or(0.0);
    let now = std::time::Instant::now();
    let mut last = LAST_FRAME_SAMPLE
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    let metrics = match *last {
        Some((last_dropped, last_decoder, at)) => {
            let seconds = now.duration_since(at).as_secs_f64();
            // Counters only grow; a decrease means a new file or a reset, so the
            // window is treated as unusable rather than reported as negative.
            let usable = dropped >= last_dropped
                && decoder_dropped >= last_decoder
                && seconds > 0.2;
            if !usable {
                PlaybackMetrics {
                    fps: 0.0,
                    dropped: 0,
                    decoder_dropped: 0,
                    container_fps,
                    sampled: false,
                }
            } else {
                let lost = (dropped - last_dropped) + (decoder_dropped - last_decoder);
                let per_second = lost as f64 / seconds;
                let fps = if container_fps > 0.0 {
                    (container_fps - per_second).clamp(0.0, container_fps)
                } else {
                    0.0
                };
                PlaybackMetrics {
                    fps: (fps * 10.0).round() / 10.0,
                    dropped: (dropped - last_dropped),
                    decoder_dropped: (decoder_dropped - last_decoder),
                    container_fps,
                    sampled: true,
                }
            }
        }
        None => PlaybackMetrics {
            fps: 0.0,
            dropped: 0,
            decoder_dropped: 0,
            container_fps,
            sampled: false,
        },
    };
    *last = Some((dropped, decoder_dropped, now));
    metrics
}

/// Resets the frame-statistics baseline, so a new file does not inherit the
/// previous episode's counters.
#[tauri::command]
fn playback_metrics_reset() {
    *LAST_FRAME_SAMPLE
        .lock()
        .unwrap_or_else(|error| error.into_inner()) = None;
}

/// Applies the extra quality options (scaler profile, deband, denoise,
/// interpolation) to a running mpv. Kept separate from the shader file list
/// because these are properties, not `glsl-shaders` entries.
fn apply_enhance_live(player: &crate::mpv::controller::MpvPlayer, status: &shaders::ShaderStatus) {
    // Scalers: the preset's own profile wins, otherwise fall back to mpv's
    // defaults so turning a preset off really does restore the old picture.
    let mut scale: Option<String> = None;
    let mut cscale: Option<String> = None;
    let mut dscale: Option<String> = None;
    for arg in &status.profile {
        let Some((name, value)) = arg.split_once('=') else {
            continue;
        };
        let value = value.to_string();
        match name {
            "--scale" => scale = Some(value),
            "--cscale" => cscale = Some(value),
            "--dscale" => dscale = Some(value),
            _ => {}
        }
    }
    for (name, value) in [
        ("scale", scale.unwrap_or_else(|| "bilinear".into())),
        ("cscale", cscale.unwrap_or_else(|| "bilinear".into())),
        ("dscale", dscale.unwrap_or_else(|| "mitchell".into())),
    ] {
        let _ = player.command(&[json!("set_property"), json!(name), json!(value)], false);
    }
    // Deband: mpv's defaults are tuned for compression artifacts and are cheap.
    let _ = player.command(
        &[
            json!("set_property"),
            json!("deband"),
            json!(if status.deband { "yes" } else { "no" }),
        ],
        false,
    );
    // Filters: one property, rebuilt from the current toggles.
    let filters = shaders::active_filters();
    let _ = player.command(
        &[
            json!("set_property"),
            json!("vf"),
            match &filters {
                Some(chain) => json!(chain),
                None => json!(""),
            },
        ],
        false,
    );
    log::info!(
        "shaders: enhance deband={} denoise={} interpolate={} vf={:?}",
        status.deband,
        status.denoise,
        status.interpolate,
        filters
    );
}

/// Applies the deband / denoise / interpolation toggles to the running player.
#[tauri::command]
async fn shaders_enhance(
    player: tauri::State<'_, Player>,
    deband: Option<bool>,
    denoise: Option<u8>,
    interpolate: Option<bool>,
) -> Result<shaders::ShaderStatus, String> {
    let status = shaders::set_enhance(deband, denoise, interpolate);
    let owner = player.0.clone();
    let for_log = status.clone();
    tauri::async_runtime::spawn_blocking(move || {
        apply_enhance_live(&owner, &for_log);
    })
    .await
    .map_err(|error| format!("着线程异常：{error}"))?;
    Ok(status)
}

/// Pick a shader preset (or "off"/"custom"): downloads it when needed, saves
/// the choice, applies it to the running mpv and shows an on-screen
/// confirmation, so a click always has visible feedback.
#[tauri::command]
async fn shaders_apply(
    player: tauri::State<'_, Player>,
    mode: String,
    custom: Option<Vec<String>>,
) -> Result<Vec<String>, String> {
    let requested = mode.clone();
    let owner = player.0.clone();
    log::info!("shaders: request mode={mode}");
    let result = tauri::async_runtime::spawn_blocking(move || {
        shaders::apply(&requested, custom.unwrap_or_default())
    })
    .await
    .unwrap_or_else(|error| {
        log::warn!("shaders: worker failed: {error}");
        Err(format!("着色器线程异常：{error}"))
    });

    match &result {
        Ok(files) => {
            // Apply to the mpv that is already running: clear the old chain and
            // append the new one (a fresh mpv launch reads the saved choice).
            //
            // Verified against the bundled mpv: `change-list glsl-shaders clear`
            // and `... remove-index N` both answer "invalid parameter"; only
            // setting the list property to "" actually replaces the chain. mpv
            // then reports `[""]` — an empty path the shader loader ignores —
            // which is why the old code looked like it cleared but the reported
            // list still contained the previous files.
            let cleared = owner
                .command(
                    &[json!("set_property"), json!("glsl-shaders"), json!("")],
                    false,
                )
                .is_ok();
            if !cleared {
                log::warn!("shaders: could not clear the running chain");
            }
            for file in files {
                if let Err(error) = owner.command(
                    &[
                        json!("change-list"),
                        json!("glsl-shaders"),
                        json!("append"),
                        json!(file),
                    ],
                    false,
                ) {
                    log::warn!("shaders: appending {file} failed: {error:?}");
                }
            }
            // Record what mpv really holds, so a stale chain is visible in the
            // log instead of being guessed at.
            if let Ok(list) = owner.command(&[json!("get_property"), json!("glsl-shaders")], false) {
                log::info!("shaders: mpv now reports glsl-shaders={:?}", list.data);
            }
            log::info!("shaders: applied mode={mode}");
            // The preset may also carry scaler options and the deband/denoise
            // toggles; apply them in the same click so the picture changes as
            // one action instead of two.
            let status = shaders::status();
            // A file that is not being enlarged gets no benefit from the
            // upscaling chain, but the Restore pass would still run every frame.
            // Drop it and say so, instead of silently burning the GPU.
            if !shaders::active_files().is_empty() && !needs_upscaling(&owner) {
                log::info!(
                    "shaders: source already fills the window; skipping the upscale chain to keep playback smooth"
                );
                let _ = owner.command(
                    &[json!("set_property"), json!("glsl-shaders"), json!("")],
                    false,
                );
                let dyn_status = shaders::status();
                apply_enhance_live(&owner, &dyn_status);
                let _ = owner.command(
                    &[
                        json!("show-text"),
                        json!("画质：片源已够大，跳过放大处理"),
                        json!(2500),
                    ],
                    false,
                );
            } else {
                apply_enhance_live(&owner, &status);
            }
            let text = format!("画质加强：{}", shader_label(&mode));
            let _ = owner.command(&[json!("show-text"), json!(text), json!(2500)], false);
        }
        Err(error) => {
            log::warn!("shaders: applying mode={mode} failed: {error}");
            let text = format!("画质加强失败：{error}");
            let _ = owner.command(&[json!("show-text"), json!(text), json!(4000)], false);
        }
    }
    result
}

/// Pick one or more custom `.glsl` / `.hook` shader files.
#[tauri::command]
async fn shaders_pick(app: tauri::AppHandle) -> Result<Option<Vec<String>>, String> {
    use tauri_plugin_dialog::DialogExt;
    let _topmost = DialogTopmostGuard::suspend(&app);
    let main = app.get_webview_window("main");
    let dialog = app.dialog().file().add_filter("Shaders", &["glsl", "hook"]);
    let files = tauri::async_runtime::spawn_blocking(move || {
        match &main {
            Some(window) => dialog.set_parent(window).blocking_pick_files(),
            None => dialog.blocking_pick_files(),
        }
    })
    .await
    .map_err(|error| error.to_string())?;
    Ok(files.map(|list| {
        list.into_iter()
            .filter_map(|file| file.into_path().ok())
            .map(|path| path.to_string_lossy().into_owned())
            .collect()
    }))
}


/// Height (physical px) of the Windows title bar, measured once while the
/// window is still decorated. Used to keep the native picture at the exact
/// same screen position when the OS title bar is toggled off for borderless
/// idle: hiding decorations moves the webview client origin up by this amount,
/// so the picture's client-relative y must grow by it to stay put.
#[cfg(target_os = "windows")]
fn caption_height_px(window: &tauri::WebviewWindow) -> i32 {
    use std::sync::atomic::{AtomicI32, Ordering};
    static CAPTION_H: AtomicI32 = AtomicI32::new(0);
    let cached = CAPTION_H.load(Ordering::SeqCst);
    if cached > 0 {
        return cached;
    }
    if let (Ok(outer), Ok(handle)) = (window.outer_position(), window.hwnd()) {
        use windows::Win32::Foundation::POINT;
        use windows::Win32::Graphics::Gdi::ClientToScreen;
        let hwnd = windows::Win32::Foundation::HWND(handle.0 as *mut core::ffi::c_void);
        let mut origin = POINT { x: 0, y: 0 };
        if unsafe { ClientToScreen(hwnd, &mut origin) }.as_bool() {
            let h = origin.y - outer.y;
            if (10..=80).contains(&h) {
                CAPTION_H.store(h, Ordering::SeqCst);
                return h;
            }
        }
    }
    0
}

#[tauri::command]
fn player_video_bounds(
    window: tauri::WebviewWindow,
    host: tauri::State<'_, video_host::VideoHostState>,
    player: tauri::State<'_, Player>,
    x: i32,
    y: i32,
    width: i32,
    height: i32,
    fill: Option<bool>,
) {
    // Borderless (decorations hidden) compensation: the client area grew upward
    // by the title-bar height, so shift the picture down and shrink it by the
    // same amount. Its screen rectangle stays identical to the decorated state
    // — the video never jumps when the chrome fades in/out. Skipped in
    // fullscreen (already borderless, no title bar to compensate).
    #[cfg(target_os = "windows")]
    let (y, height) = if !window.is_fullscreen().unwrap_or(false)
        && !window.is_decorated().unwrap_or(true)
    {
        let comp = caption_height_px(&window);
        (y + comp, (height - comp).max(1))
    } else {
        (y, height)
    };
    if let Some(host) = &host.0 {
        host.set_bounds(x, y, width, height);
    }
    // Clicks pause/seek only over the picture itself, never on the black
    // letterbox bars: shrink the clickable rectangle to the video's aspect.
    let mut picture = (x, y, width, height);
    if !fill.unwrap_or(false) {
        let snapshot = player.0.snapshot();
        let dimension = |name: &str| {
            snapshot
                .properties
                .get(name)
                .and_then(|value| value.as_f64())
                .filter(|value| *value > 0.0)
        };
        if let (Some(video_width), Some(video_height)) = (dimension("dwidth"), dimension("dheight")) {
            let host_ratio = width as f64 / height as f64;
            let video_ratio = video_width / video_height;
            if video_ratio > host_ratio {
                let picture_height = (width as f64 / video_ratio).round() as i32;
                picture = (x, y + (height - picture_height) / 2, width, picture_height);
            } else {
                let picture_width = (height as f64 * video_ratio).round() as i32;
                picture = (x + (width - picture_width) / 2, y, picture_width, height);
            }
        }
    }
    let (px, py, pw, ph) = picture;
    {
        // Rate-limited geometry log: shows why bars appear (host vs picture).
        static LAST: std::sync::Mutex<Option<std::time::Instant>> =
            std::sync::Mutex::new(None);
        let now = std::time::Instant::now();
        let mut guard = LAST.lock().unwrap_or_else(|error| error.into_inner());
        let due = guard.map(|last| now.duration_since(last).as_secs_f32() > 10.0).unwrap_or(true);
        if due {
            *guard = Some(now);
            log::info!(
                "video: host {width}x{height} at ({x},{y}) picture {pw}x{ph} at ({px},{py}) fill={:?}",
                fill
            );
        }
    }
    #[cfg(target_os = "windows")]
    {
        // Client origin in screen pixels, so the mouse hook can tell whether a
        // click landed on the picture.
        if let (Ok(position), Ok(handle)) = (window.outer_position(), window.hwnd()) {
            use windows::Win32::Foundation::{HWND, POINT, RECT};
            use windows::Win32::Graphics::Gdi::ClientToScreen;
            let hwnd = HWND(handle.0 as *mut core::ffi::c_void);
            let mut origin = POINT { x: 0, y: 0 };
            if unsafe { ClientToScreen(hwnd, &mut origin) }.as_bool() {
                *video_host::VIDEO_SCREEN_RECT.lock() = Some((
                    origin.x + px,
                    origin.y + py,
                    pw,
                    ph,
                ));
                // The native picture window itself, needed to convert a
                // window-relative popup hole into screen space for the hook.
                *video_host::VIDEO_ORIGIN_SCREEN.lock() = Some((origin.x + x, origin.y + y));
                // Remember the picture's insets relative to the client area so
                // a PiP drag-driven resize can reposition the native picture in
                // the same mouse event (no frontend IPC round-trip / lag).
                if let Ok(inner) = window.inner_size() {
                    let right = inner.width as i32 - x - width;
                    let bottom = inner.height as i32 - y - height;
                    video_host::set_video_margins(x, y, right.max(0), bottom.max(0));
                }
                // Whole window, not just the picture: the playlist panel is
                // summoned by reaching the window's right edge, and the picture
                // shrinks to make room for that panel, so the trigger must not
                // depend on the picture's own right edge.
                let mut client = RECT::default();
                if unsafe {
                    windows::Win32::UI::WindowsAndMessaging::GetClientRect(hwnd, &mut client)
                }
                .is_ok()
                {
                    *video_host::WINDOW_SCREEN_RECT.lock() = Some((
                        origin.x,
                        origin.y,
                        client.right - client.left,
                        client.bottom - client.top,
                    ));
                }
            } else {
                let _ = position;
            }
        }
    }
}

/// Hole (device px, relative to the video window) through which webview menus
/// stay visible while the picture keeps its size.
#[tauri::command]
fn player_video_hole(
    host: tauri::State<'_, video_host::VideoHostState>,
    x: i32,
    y: i32,
    width: i32,
    height: i32,
    enabled: bool,
) {
    if let Some(host) = &host.0 {
        host.set_hole(if enabled { Some((x, y, width, height)) } else { None });
    }
    // The mouse hook needs the same rectangle in screen space so a click on a
    // menu row is not mistaken for a click on the video.
    #[cfg(target_os = "windows")]
    {
        let origin = *video_host::VIDEO_ORIGIN_SCREEN.lock();
        *video_host::HOLE_SCREEN_RECT.lock() = if enabled {
            origin.map(|(ox, oy)| (ox + x, oy + y, width, height))
        } else {
            None
        };
    }
}

#[tauri::command]
fn player_video_show(host: tauri::State<'_, video_host::VideoHostState>) {
    if let Some(host) = &host.0 {
        host.show();
    }
}

#[tauri::command]
fn player_video_hide(host: tauri::State<'_, video_host::VideoHostState>) {
    if let Some(host) = &host.0 {
        host.hide();
    }
    // A hidden picture must not keep a clickable rectangle: clicking a library
    // card where the video used to be would otherwise pause playback.
    #[cfg(target_os = "windows")]
    {
        *video_host::VIDEO_SCREEN_RECT.lock() = None;
    }
}

/// Move the native picture off-screen so a webview dialog (the Settings panel)
/// becomes visible. Unlike `player_video_hide`, the window is not hidden and the
/// gpu-next swap chain stays alive.
#[tauri::command]
fn player_video_park(host: tauri::State<'_, video_host::VideoHostState>) {
    if let Some(host) = &host.0 {
        host.park();
    }
    #[cfg(target_os = "windows")]
    {
        *video_host::VIDEO_SCREEN_RECT.lock() = None;
    }
}

/// True when mpv draws into the native child window. The frontend only
/// pre-starts mpv in that mode: a separate mpv process would otherwise show
/// an empty player window while the user is still browsing.
/// Hide the mouse cursor over the video while fullscreen controls are idle.
/// The monitor the window is on, for the Settings panel: fullscreen always
/// covers exactly this pixel rectangle (no guessing at inches).
#[tauri::command]
fn display_info(window: tauri::WebviewWindow) -> Option<String> {
    let monitor = window.current_monitor().ok().flatten()?;
    let size = *monitor.size();
    let scale = monitor.scale_factor();
    Some(format!(
        "{} × {} @ {:.0}%",
        size.width,
        size.height,
        scale * 100.0
    ))
}

/// Video clicks are ignored while a webview menu is open (the menu sits inside
/// the video rectangle, so a click there is not a pause request).
#[tauri::command]
fn set_video_clicks_enabled(enabled: bool) {
    #[cfg(target_os = "windows")]
    video_host::set_clicks_enabled(enabled);
    #[cfg(not(target_os = "windows"))]
    let _ = enabled;
}

#[tauri::command]
fn set_video_cursor_hidden(hidden: bool) {
    #[cfg(target_os = "windows")]
    video_host::set_cursor_hidden(hidden);
    #[cfg(not(target_os = "windows"))]
    let _ = hidden;
}

#[tauri::command]
fn player_embedded(host: tauri::State<'_, video_host::VideoHostState>) -> bool {
    host.0.is_some()
}


#[tauri::command]
async fn tmdb_season_poster(name: String, context: String, season: u32) -> Option<String> {
    tauri::async_runtime::spawn_blocking(move || tmdb::season_poster(&name, &context, season))
        .await
        .ok()
        .flatten()
}

/// Technical details of one item (container/codecs/bitrates). Runs a silent
/// mpv in the background; the frontend shows a spinner meanwhile.
#[derive(Clone, Debug, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RefreshResult {
    /// False when mpv has no file yet: the caller should retry.
    ready: bool,
    attached: usize,
}

/// Re-attach sidecar subtitles for whatever file mpv is playing right now.
/// The frontend calls this on every media change, so an auto-advanced episode
/// never depends on the queue watcher having kept its bookkeeping straight.
///
/// `ready` means "mpv has a path, the CC menu can be opened now". The sidecar
/// download runs on a blocking thread and may finish later: it adds tracks to
/// mpv as they arrive, and the menu re-reads the live track list each time it
/// opens. The old code made `ready` wait for that download (which itself waited
/// up to 30 s for the buffer), so the CC button stayed disabled for the whole
/// start of every episode even though mpv already knew its embedded subtitles.
#[tauri::command]
async fn subtitles_refresh(
    player: tauri::State<'_, Player>,
    servers: tauri::State<'_, servers::model::ServerStore>,
    app: tauri::AppHandle,
) -> Result<RefreshResult, String> {
    let snapshot = player.0.snapshot();
    let path = snapshot
        .properties
        .get("path")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    if path.is_empty() {
        log::info!("subtitles: refresh skipped, no path yet");
        return Ok(RefreshResult {
            ready: false,
            attached: 0,
        });
    }
    let sources = servers.list();
    let player = player.0.clone();
    let cache_dir = {
        use tauri::Manager;
        app.path()
            .app_data_dir()
            .unwrap_or_else(|_| std::env::temp_dir().join("brushllm-player"))
            .join("subtitles")
    };
    // Do not await the download: the caller only needs to know that the menu can
    // open. The tracks land in mpv a few seconds later and show up on the next
    // menu open (or via the automatic pick, which retries).
    tauri::async_runtime::spawn_blocking(move || {
        let attached = servers::refresh_current_subtitles(&player, &sources, &path, &cache_dir);
        log::info!("subtitles: refresh attached {attached} track(s)");
    });
    Ok(RefreshResult {
        ready: true,
        attached: 0,
    })
}

#[tauri::command]
async fn media_probe(
    servers: tauri::State<'_, servers::model::ServerStore>,
    server_id: String,
    item_id: String,
) -> Result<Option<probe::MediaInfo>, String> {
    let source = servers
        .source(&server_id)
        .map_err(|error| format!("Unknown server: {error}"))?;
    let url =
        servers::playback_url(&source, &item_id).map_err(|error| error.to_string())?;
    Ok(tauri::async_runtime::spawn_blocking(move || probe::probe(&url))
        .await
        .ok()
        .flatten())
}

#[tauri::command]
fn favorites_list(store: tauri::State<'_, favorites::FavoritesStore>) -> Vec<favorites::Favorite> {
    store.all()
}

#[tauri::command]
fn favorites_add(
    store: tauri::State<'_, favorites::FavoritesStore>,
    server_id: String,
    server_name: String,
    path: String,
    name: String,
    trail: Vec<favorites::Crumb>,
) -> Result<favorites::Favorite, String> {
    store.add(favorites::Favorite {
        id: 0,
        server_id,
        server_name,
        path,
        name,
        trail,
        created_at: 0,
    })
}

#[tauri::command]
fn favorites_remove(store: tauri::State<'_, favorites::FavoritesStore>, id: u64) -> Result<(), String> {
    store.remove(id)
}

#[tauri::command]
fn library_catalog(
    store: tauri::State<'_, catalog::CatalogStore>,
    servers: tauri::State<'_, servers::model::ServerStore>,
) -> Result<Vec<catalog::CatalogEntry>, String> {
    let configured = servers.list();
    store.retain_configured_servers(&configured)?;
    Ok(store.all())
}

/// Scan one server into the home catalog. Runs off the UI thread; the
/// frontend shows a spinner and refreshes the catalog when it returns.
#[tauri::command]
async fn library_scan(
    servers: tauri::State<'_, servers::model::ServerStore>,
    store: tauri::State<'_, catalog::CatalogStore>,
    server_id: String,
) -> Result<Vec<catalog::CatalogEntry>, String> {
    let source = servers.source(&server_id)?;
    let catalog = store.inner().clone();
    tauri::async_runtime::spawn_blocking(move || catalog::scan_and_store(&catalog, &source))
        .await
        .map_err(|error| format!("Scan failed: {error}"))?
}

/// "Minimize to the taskbar" = stop the video, hide the window and leave a
/// tray icon (right-click → quit). Leaving audio running invisibly is worse.
fn park_in_tray(app: &tauri::AppHandle) {
    use tauri::Manager;
    if let Some(player) = app.try_state::<Player>() {
        let _ = player.0.command(&[json!("stop")], false);
    }
    let _ = app.emit("player-parked", ());
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.hide();
    }
}

/// A video path the app was launched with (double-click / "open with").
pub struct PendingOpen(pub parking_lot::Mutex<Option<String>>);

fn apply_window_fullscreen(window: &tauri::WebviewWindow, on: bool) {
    let state = window.state::<FullscreenState>();
    set_window_fullscreen_state(window.clone(), state, on);
}

fn toggle_window_fullscreen(app: &tauri::AppHandle) {
    use tauri::Manager;
    let Some(window) = app.get_webview_window("main") else {
        return;
    };
    let on = window
        .state::<FullscreenState>()
        .0
        .lock()
        .is_none();
    let fullscreen = window.state::<FullscreenState>();
    set_window_fullscreen_state(window.clone(), fullscreen, on);
    let _ = app.emit("fullscreen-changed", on);
}

/// Only the maximized flag is needed: native fullscreen restores the frame.
#[derive(Clone, Copy)]
struct WindowSnapshot {
    maximized: bool,
}

#[derive(Default)]
pub struct FullscreenState(parking_lot::Mutex<Option<WindowSnapshot>>);

/// Geometry captured when entering picture-in-picture so it can be restored
/// exactly when the user leaves it (or drags the little window back to full
/// size). `was_fullscreen` remembers the mode the user came from.
#[derive(Default)]
pub struct PipState {
    inner: parking_lot::Mutex<PipSnapshot>,
}

#[derive(Default)]
struct PipSnapshot {
    active: bool,
    was_fullscreen: bool,
    /// Topmost state before PiP, restored on exit so a user who turned always-
    /// on-top off stays off (PiP itself forces topmost while it is active).
    was_topmost: bool,
    /// Normal (non-fullscreen) window position and size before PiP.
    position: Option<(i32, i32)>,
    size: Option<(u32, u32)>,
    maximized: bool,
}

/// Native fullscreen. Windows removes the frame itself and keeps the webview
/// correctly sized; manual style surgery left white strips and a blank page.
#[tauri::command]
fn set_window_fullscreen(
    window: tauri::WebviewWindow,
    state: tauri::State<'_, FullscreenState>,
    on: bool,
) -> Result<(), String> {
    let app = window.app_handle().clone();
    set_window_fullscreen_state(window, state, on);
    let _ = app.emit("fullscreen-changed", on);
    Ok(())
}

fn set_window_fullscreen_state(
    window: tauri::WebviewWindow,
    state: tauri::State<'_, FullscreenState>,
    on: bool,
) {
    if on {
        let maximized = window.is_maximized().unwrap_or(false);
        *state.0.lock() = Some(WindowSnapshot { maximized });
        if maximized {
            let _ = window.unmaximize();
        }
        let _ = window.set_fullscreen(true);
        let _ = window.set_focus();
        start_activity_watch(window.app_handle().clone());
        return;
    }

    stop_activity_watch();
    let saved = state.0.lock().take();
    let _ = window.set_fullscreen(false);
    if saved.map(|value| value.maximized).unwrap_or(false) {
        let _ = window.maximize();
    }
}

/// Called by the Ctrl++ hotkey when the window has grown close to the screen:
/// switch to real fullscreen and tell the frontend so its UI state stays in sync.
pub(crate) fn enter_fullscreen_from_hotkey(app: &tauri::AppHandle) {
    use tauri::Manager;
    let Some(window) = app.get_webview_window("main") else { return; };
    if window.is_fullscreen().unwrap_or(false) {
        return;
    }
    let state = app.state::<FullscreenState>();
    set_window_fullscreen_state(window, state, true);
    let _ = app.emit("fullscreen-changed", true);
    log::info!("hotkey: entered fullscreen from window resize");
}

/// Show or hide the OS window decorations. Hidden while the player is idle so
/// the video sits truly borderless (no minimize/maximize/close bar); restored
/// the instant the pointer moves so the window stays fully controllable.
#[tauri::command]
fn set_window_decorations(window: tauri::WebviewWindow, visible: bool) {
    if window.is_fullscreen().unwrap_or(false) {
        return;
    }
    // Measure/cache the title-bar height while decorations are still on, so the
    // borderless compensation in player_video_bounds has a value to use.
    #[cfg(target_os = "windows")]
    if window.is_decorated().unwrap_or(false) {
        let _ = caption_height_px(&window);
    }
    let _ = window.set_decorations(visible);
}

/// Enter picture-in-picture. The main window becomes a small, always-on-top,
/// freely resizable window that still hosts the full player UI (control bar,
/// click/double-click and hotkeys keep working). The picture-in-picture window
/// *is* the main window reshaped — a separate native HWND could not draw the
/// webview control bar the user expects to see on mouse move.
///
/// The mode the user came from (fullscreen or normal) and the normal window
/// geometry are remembered so leaving PiP restores them exactly.
/// Pick a window size from the monitor's resolution. Physical inch size is not
/// exposed to apps, so the resolution's long edge is the proxy. Common desktop
/// sizes map to these long edges:
///   13-14"   -> 1280/1366   (0.80)
///   15.6"    -> 1600/1920   (0.90)
///   16-17"   -> 1920        (1.00)
///   21.5-24" -> 1920/2560   (1.10)
///   27"      -> 2560        (1.22)
///   32"      -> 2560/3840   (1.38)
///   34"      -> 3440/3840   (1.55)
/// Note: 15.6" and 24" can both be 1920x1080; resolution alone cannot tell
/// them apart, so the closest reasonable tier is used. Returns physical pixels;
/// callers apply it with set_size. `pip=true` gives the compact PiP footprint.
fn size_for_screen(pip: bool, monitor_w: u32, monitor_h: u32) -> (u32, u32) {
    let (w, h) = (monitor_w, monitor_h);
    let longest = w.max(h);
    let scale = if longest <= 1366 {
        0.80 // 13-14"
    } else if longest <= 1700 {
        0.90 // 15.6"
    } else if longest <= 2000 {
        1.00 // 16-17" (1920 FHD)
    } else if longest <= 2560 {
        1.10 // 21.5-24" (FHD/QHD)
    } else if longest <= 3000 {
        1.22 // 27"
    } else if longest <= 3500 {
        1.38 // 32"
    } else {
        1.55 // 34" / 4K ultrawide
    };
    if pip {
        ((900.0 * scale) as u32, (560.0 * scale) as u32)
    } else {
        ((1200.0 * scale) as u32, (780.0 * scale) as u32)
    }
}

/// Called once by the frontend after the WebView is fully ready. Resizing the
/// window during early setup made WebView2 render blank, so screen-adaptive
/// startup sizing happens here instead. No-op if the user already resized or
/// playback started.
#[tauri::command]
fn adapt_startup_size(window: tauri::WebviewWindow) {
    use std::sync::atomic::{AtomicBool, Ordering};
    static DONE: AtomicBool = AtomicBool::new(false);
    if DONE.swap(true, Ordering::SeqCst) {
        return;
    }
    let (mon_w, mon_h) = window
        .current_monitor().ok().flatten()
        .map(|m| { let s = *m.size(); (s.width, s.height) })
        .unwrap_or((1920, 1080));
    let (nw, nh) = size_for_screen(false, mon_w, mon_h);
    let _ = window.set_size(tauri::Size::Physical(tauri::PhysicalSize {
        width: nw,
        height: nh,
    }));
    log::info!("startup size for screen {}x{}: {}x{}", mon_w, mon_h, nw, nh);
}

#[tauri::command]
fn pip_enter(
    window: tauri::WebviewWindow,
    pip: tauri::State<'_, PipState>,
    fullscreen_state: tauri::State<'_, FullscreenState>,
) -> Result<(), String> {
    let app = window.app_handle().clone();
    let mut snap = pip.inner.lock();
    if snap.active {
        return Ok(());
    }
    let was_fullscreen = fullscreen_state.0.lock().is_some();
    if was_fullscreen {
        // Leave native fullscreen first so we can capture the real geometry.
        set_window_fullscreen_state(window.clone(), fullscreen_state, false);
    }
    let maximized = window.is_maximized().unwrap_or(false);
    if maximized {
        let _ = window.unmaximize();
    }
    let position = window.outer_position().ok().map(|p| (p.x, p.y));
    let size = window.inner_size().ok().map(|s| (s.width, s.height));
    // Read topmost BEFORE PiP forces it on, so exit can restore the user's
    // own preference (default on, or off if they pressed the button).
    let was_topmost = window.is_always_on_top().unwrap_or(true);
    *snap = PipSnapshot {
        active: true,
        was_fullscreen,
        was_topmost,
        position,
        size,
        maximized,
    };
    // PiP size adapts to the screen: small on a laptop, larger on a big monitor.
    let (mon_w, mon_h) = window
        .current_monitor().ok().flatten()
        .map(|m| { let s = *m.size(); (s.width, s.height) })
        .unwrap_or((1920, 1080));
    let (pw, ph) = size_for_screen(true, mon_w, mon_h);
    let _ = window.set_min_size(Some(tauri::Size::Physical(tauri::PhysicalSize {
        width: pw,
        height: ph,
    })));
    let _ = window.set_size(tauri::Size::Physical(tauri::PhysicalSize {
        width: pw,
        height: ph,
    }));
    log::info!("pip size for screen {}x{}: {}x{}", mon_w, mon_h, pw, ph);
    let _ = window.set_always_on_top(true);
    let _ = window.set_focus();
    // Let the native mouse/keyboard hooks know dragging/resizing is enabled.
    video_host::set_pip_active(true);
    let _ = app.emit("pip-changed", true);
    Ok(())
}

/// Leave picture-in-picture and restore the exact mode/geometry from before.
/// Called both by the on-window ◀ button and automatically when the little
/// window is dragged back up to roughly full screen.
#[tauri::command]
fn pip_exit(
    window: tauri::WebviewWindow,
    pip: tauri::State<'_, PipState>,
    fullscreen_state: tauri::State<'_, FullscreenState>,
) -> Result<(), String> {
    let app = window.app_handle().clone();
    let snap = {
        let mut guard = pip.inner.lock();
        if !guard.active {
            return Ok(());
        }
        std::mem::replace(&mut *guard, PipSnapshot::default())
    };
    // Restore the topmost state the user had before PiP. Default is on, but a
    // user who switched it off must stay off after a PiP round-trip.
    let _ = window.set_always_on_top(snap.was_topmost);
    // Disable PiP drag/resize hooks and let the frontend re-measure the video.
    video_host::set_pip_active(false);
    *video_host::VIDEO_MARGINS.lock() = None;
    // Restore the normal window's minimum size *before* resizing back. Doing
    // it after would let a normal-size window be dragged below its intended
    // 900x560 floor for the rest of the session.
    let _ = window.set_min_size(Some(tauri::Size::Physical(tauri::PhysicalSize {
        width: 900,
        height: 560,
    })));
    if let Some((w, h)) = snap.size {
        let _ = window.set_size(tauri::Size::Physical(tauri::PhysicalSize { width: w, height: h }));
    }
    if let Some((x, y)) = snap.position {
        let _ = window.set_position(tauri::Position::Physical(tauri::PhysicalPosition { x, y }));
    }
    if snap.maximized {
        let _ = window.maximize();
    }
    if snap.was_fullscreen {
        set_window_fullscreen_state(window.clone(), fullscreen_state, true);
        // Keep the frontend's fullscreen flag in sync. Without this the UI still
        // believes it is in normal mode after leaving PiP, so the next double
        // click calls set_fullscreen(true) on an already-fullscreen window and
        // appears to do nothing.
        let _ = app.emit("fullscreen-changed", true);
    }
    let _ = app.emit("pip-changed", false);
    Ok(())
}

/// Watch the system cursor while fullscreen: whichever child window is under
/// it, a moved mouse must wake the controls.
static WATCHING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn start_activity_watch(app: tauri::AppHandle) {
    if WATCHING.swap(true, std::sync::atomic::Ordering::SeqCst) {
        return;
    }
    std::thread::spawn(move || {
        use tauri::Emitter;
        let mut last = (0i32, 0i32);
        // Right-edge playlist panel, PotPlayer style: reaching the window's right
        // edge pulls the panel in, and it stays while the pointer is over the
        // panel area so its rows remain clickable. The band uses hysteresis so a
        // pointer resting on the boundary cannot flicker the panel.
        const EDGE_TRIGGER: i32 = 28;
        const PANEL_WIDTH: i32 = 280;
        let mut panel_open = false;
        #[cfg(target_os = "windows")]
        unsafe {
            let mut point = windows::Win32::Foundation::POINT::default();
            if windows::Win32::UI::WindowsAndMessaging::GetCursorPos(&mut point).is_ok() {
                last = (point.x, point.y);
            }
        }
        while WATCHING.load(std::sync::atomic::Ordering::SeqCst) {
            #[cfg(target_os = "windows")]
            unsafe {
                let mut current = windows::Win32::Foundation::POINT::default();
                if windows::Win32::UI::WindowsAndMessaging::GetCursorPos(&mut current).is_ok() {
                    if (current.x, current.y) != last {
                        last = (current.x, current.y);
                        let _ = app.emit("video-activity", ());
                    }
                    // Hysteresis: enter near the very edge, leave only once the
                    // pointer is past the panel's own width.
                    let hover = match *video_host::WINDOW_SCREEN_RECT.lock() {
                        Some((x, y, width, height)) => {
                            let right = x + width;
                            let inside_vertically = current.y >= y && current.y <= y + height;
                            if !inside_vertically {
                                false
                            } else if current.x >= right - EDGE_TRIGGER {
                                true
                            } else if current.x < right - PANEL_WIDTH + EDGE_TRIGGER {
                                false
                            } else {
                                panel_open
                            }
                        }
                        None => false,
                    };
                    if hover != panel_open {
                        panel_open = hover;
                        let _ = app.emit("video-right-hover", hover);
                    }
                }
            }
            std::thread::sleep(std::time::Duration::from_millis(120));
        }
    });
}

/// Every five seconds while a file plays, log the numbers that explain a
/// stutter: how much is buffered ahead, how fast the server is feeding the
/// demuxer, dropped frames (decoder and VO) and the audio/video clock gap.
/// Without this a "it lags" report is guesswork.
fn start_playback_stats(app: tauri::AppHandle) {
    static RUNNING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    if RUNNING.swap(true, std::sync::atomic::Ordering::SeqCst) {
        return;
    }
    std::thread::spawn(move || {
        loop {
            std::thread::sleep(std::time::Duration::from_secs(5));
            let Some(player) = app.try_state::<Player>().map(|state| state.0.clone()) else {
                continue;
            };
            let snapshot = player.snapshot();
            let idle = snapshot.properties.get("idle-active") == Some(&Value::Bool(true));
            if !snapshot.connected || idle {
                continue;
            }
            let mut parts: Vec<String> = Vec::new();
            for name in [
                "cache-buffering-state",
                "cache-speed",
                "demuxer-cache-duration",
                "frame-drop-count",
                "decoder-frame-drop-count",
                "estimated-vf-fps",
                "avsync",
                "hwdec-current",
            ] {
                if let Ok(result) = player.command(&[json!("get_property"), json!(name)], false)
                {
                    parts.push(format!("{name}={}", result.data));
                }
            }
            log::info!("stats: {}", parts.join(" "));
        }
    });
}

fn stop_activity_watch() {
    WATCHING.store(false, std::sync::atomic::Ordering::SeqCst);
}

#[tauri::command]
fn take_pending_open(state: tauri::State<'_, PendingOpen>) -> Option<String> {
    state.0.lock().take()
}

#[tauri::command]
fn open_default_apps() -> Result<(), String> {
    associations::open_default_apps()
}

/// Register the portable exe as a video player (per-user, no installer).
#[tauri::command]
fn register_as_player() -> Result<String, String> {
    associations::register()
}

fn show_main_window(app: &tauri::AppHandle) {
    use tauri::Manager;
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.show();
        let _ = window.unminimize();
        let _ = window.set_focus();
    }
}

/// What the window's X button does. `None` means "ask every time": the
/// frontend shows a dialog with a "remember my choice" checkbox.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CloseAction {
    Minimize,
    Quit,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct CloseSettings {
    #[serde(default)]
    close_action: Option<CloseAction>,
}

pub struct CloseChoice {
    path: std::path::PathBuf,
    choice: parking_lot::Mutex<Option<CloseAction>>,
}

impl CloseChoice {
    fn open(app: &tauri::AppHandle) -> Self {
        use tauri::Manager;
        let dir = app
            .path()
            .app_data_dir()
            .unwrap_or_else(|_| std::env::temp_dir().join("brushllm-player-settings"));
        let path = dir.join("settings.json");
        let choice = std::fs::read_to_string(&path)
            .ok()
            .and_then(|text| serde_json::from_str::<CloseSettings>(&text).ok())
            .and_then(|settings| settings.close_action);
        Self {
            path,
            choice: parking_lot::Mutex::new(choice),
        }
    }

    fn get(&self) -> Option<CloseAction> {
        *self.choice.lock()
    }

    fn store(&self, value: Option<CloseAction>) -> Result<(), String> {
        let mut choice = self.choice.lock();
        crate::library::atomic_json_write(
            &self.path,
            &CloseSettings {
                close_action: value,
            },
        )
        .map_err(|error| format!("Cannot save the close setting: {error}"))?;
        *choice = value;
        Ok(())
    }
}

#[tauri::command]
fn close_choice(app: tauri::AppHandle) -> Option<String> {
    use tauri::Manager;
    app.try_state::<CloseChoice>().and_then(|state| state.get()).map(|action| {
        match action {
            CloseAction::Minimize => "minimize",
            CloseAction::Quit => "quit",
        }
        .to_string()
    })
}

#[tauri::command]
fn close_choice_reset(app: tauri::AppHandle) -> Result<(), String> {
    use tauri::Manager;
    match app.try_state::<CloseChoice>() {
        Some(state) => state.store(None),
        None => Ok(()),
    }
}

#[cfg(not(target_os = "windows"))]
fn ask_close_choice(_hwnd: isize) -> Option<CloseAction> {
    // No native prompt off Windows (the mac build is a dev shell).
    Some(CloseAction::Minimize)
}

#[cfg(target_os = "windows")]
fn ask_close_choice(hwnd: isize) -> Option<CloseAction> {
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::HWND;
    use windows::Win32::UI::WindowsAndMessaging::{
        MessageBoxW, IDNO, IDYES, MB_ICONQUESTION, MB_YESNO,
    };
    let text = "关闭窗口时要怎么做？\n\n「是」：退出程序\n「否」：停止播放，缩到右下角托盘（右键托盘图标可退出）\n\n选择后会记住，可在「设置 → 窗口」改回每次询问。";
    let caption = "Infuse";
    let text: Vec<u16> = text.encode_utf16().chain(Some(0)).collect();
    let caption: Vec<u16> = caption.encode_utf16().chain(Some(0)).collect();
    let answer = unsafe {
        MessageBoxW(
            HWND(hwnd as *mut core::ffi::c_void),
            PCWSTR(text.as_ptr()),
            PCWSTR(caption.as_ptr()),
            MB_YESNO | MB_ICONQUESTION,
        )
    };
    if answer.0 == IDYES.0 {
        Some(CloseAction::Quit)
    } else if answer.0 == IDNO.0 {
        Some(CloseAction::Minimize)
    } else {
        None
    }
}

/// The window's X button minimizes; this is the only real exit.
#[tauri::command]
fn quit_app(app: tauri::AppHandle) {
    app.exit(0);
}

#[tauri::command]
async fn tmdb_search(query: String) -> Vec<Value> {
    tauri::async_runtime::spawn_blocking(move || tmdb::search_candidates(&query))
        .await
        .unwrap_or_default()
}

#[tauri::command]
async fn tmdb_poster_data(poster_path: String) -> Option<String> {
    tauri::async_runtime::spawn_blocking(move || tmdb::poster_data(&poster_path))
        .await
        .ok()
        .flatten()
}

#[tauri::command]
fn metadata_all(store: tauri::State<'_, metadata::MetaStore>) -> metadata::MetaMap {
    store.all()
}

#[tauri::command]
fn metadata_set(
    store: tauri::State<'_, metadata::MetaStore>,
    key: String,
    meta: metadata::MetaOverride,
) -> Result<(), String> {
    store.set(key, meta)
}

#[tauri::command]
fn metadata_remove(store: tauri::State<'_, metadata::MetaStore>, key: String) -> Result<(), String> {
    store.remove(&key)
}

#[tauri::command]
async fn tmdb_details(
    name: String,
    context: String,
    is_directory: bool,
    media_type: Option<String>,
) -> Option<Value> {
    tauri::async_runtime::spawn_blocking(move || {
        tmdb::details_for(&name, &context, is_directory, media_type.as_deref())
    })
        .await
        .ok()
        .flatten()
}
