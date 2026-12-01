// Prisma Desktop — десктопный клиент Prisma на Tauri.
// Copyright (C) 2026 Sheinices
//
// SPDX-License-Identifier: AGPL-3.0-only
// This file is part of Prisma Desktop, licensed under the GNU Affero General
// Public License v3.0. See the LICENSE file in the project root for details.

use serde_json::{json, Value};
use std::fs;
use std::io::{BufRead, BufReader};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tauri::{Emitter, Manager, RunEvent, WindowEvent};

#[path = "../shared/models/mod.rs"]
mod models;
#[path = "../shared/services/mod.rs"]
mod services;

use models::{AppState, ChildProcessSpawnRequest, CommandResult};
use services::{http, media_audio, player, proxy, store, torrserver};

const BRIDGE_JS: &str = include_str!("../module/bridge.js");
const PLUGIN_JS: &str = include_str!("../module/client-inject.js");
const MIRROR_MODAL_JS: &str = include_str!("../module/mirror-modal.js");
const MEDIA_AUDIO_JS: &str = include_str!("../module/media-audio.js");
const DEFAULT_PRISMA_URL: &str = "http://prisma.ws";
#[cfg(target_os = "macos")]
const MIRROR_MENU_ID: &str = "prisma-mirror";
const MIN_WINDOW_WIDTH: u32 = 800;
const MIN_WINDOW_HEIGHT: u32 = 600;

fn store_path(app: &tauri::AppHandle) -> Result<PathBuf, String> {
    let base = app
        .path()
        .app_data_dir()
        .map_err(|e| format!("failed to resolve app data dir: {e}"))?;

    Ok(base.join("store.json"))
}

fn get_store_value(state: &tauri::State<'_, AppState>, key: &str) -> Option<Value> {
    let store = state.store.lock().expect("store poisoned");
    store.get(key)
}

fn sanitize_prisma_url(url: &str) -> String {
    let trimmed = url.trim();

    if trimmed.is_empty() {
        return DEFAULT_PRISMA_URL.to_string();
    }

    #[cfg(not(debug_assertions))]
    {
        let lowered = trimmed.to_ascii_lowercase();
        if lowered.contains("localhost:3000") || lowered.contains("127.0.0.1:3000") {
            return DEFAULT_PRISMA_URL.to_string();
        }
    }

    trimmed.to_string()
}

/// Плееры, которые клиент Prisma может запускать через `child_process.spawn`.
const ALLOWED_PLAYER_COMMANDS: &[&str] = &[
    "vlc",
    "kmplayer",
    "kmplayer64",
    "potplayer",
    "potplayermini",
    "potplayermini64",
    "mpv",
    "smplayer",
    "kodi",
    "gom",
    "gom64",
    "mpc-hc",
    "mpc-hc64",
    "mpc-be",
    "mpc-be64",
    "quicktime player",
    "wmplayer",
    "iina",
    "elmedia player",
    "movist",
    "infuse",
    "celluloid",
    "haruna",
    "dragon",
    "parole",
    "5kplayer",
    "zplayer",
];

fn is_allowed_player_name(path: &str) -> bool {
    let name = std::path::Path::new(path)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or_default()
        .to_lowercase();

    ALLOWED_PLAYER_COMMANDS.contains(&name.as_str())
}

fn is_whitelisted_command(cmd: &str, resolved: &str) -> bool {
    is_allowed_player_name(cmd) || is_allowed_player_name(resolved)
}

#[tauri::command]
fn get_app_version(app: tauri::AppHandle) -> String {
    app.package_info().version.to_string()
}

#[tauri::command]
fn get_platform_version() -> Option<String> {
    #[cfg(target_os = "macos")]
    {
        let version = objc2_foundation::NSProcessInfo::processInfo().operatingSystemVersion();
        let mut number = format!("{}.{}", version.majorVersion, version.minorVersion);
        if version.patchVersion != 0 {
            number.push_str(&format!(".{}", version.patchVersion));
        }
        Some(number)
    }
    #[cfg(not(target_os = "macos"))]
    {
        None
    }
}

#[tauri::command]
async fn media_audio_probe(
    app: tauri::AppHandle,
    url: String,
) -> Result<Vec<media_audio::AudioTrack>, String> {
    let resource_dir = app.path().resource_dir().map_err(|e| e.to_string())?;
    let tool = media_audio::executable(&resource_dir, "ffprobe")?;
    tauri::async_runtime::spawn_blocking(move || media_audio::probe(&tool, &url))
        .await
        .map_err(|_| "Ошибка определения аудиодорожек".to_string())?
}

#[tauri::command]
async fn media_audio_start(
    app: tauri::AppHandle,
    state: tauri::State<'_, AppState>,
    url: String,
    stream: u32,
    start: f64,
    channels: usize,
    rate: f64,
) -> Result<u64, String> {
    let resource_dir = app.path().resource_dir().map_err(|e| e.to_string())?;
    let tool = media_audio::executable(&resource_dir, "ffmpeg")?;
    let decoder = state.media_audio.clone();
    tauri::async_runtime::spawn_blocking(move || {
        decoder.start(&tool, &url, stream, start, channels, rate)
    })
    .await
    .map_err(|_| "Ошибка запуска аудио".to_string())?
}

#[tauri::command]
async fn media_audio_read(
    state: tauri::State<'_, AppState>,
    id: u64,
) -> Result<tauri::ipc::Response, String> {
    let decoder = state.media_audio.clone();
    let pcm = tauri::async_runtime::spawn_blocking(move || decoder.read(id))
        .await
        .map_err(|_| "Ошибка чтения аудио".to_string())??;
    Ok(tauri::ipc::Response::new(pcm))
}

#[tauri::command]
fn media_audio_stop(state: tauri::State<'_, AppState>, id: u64) {
    state.media_audio.stop(Some(id));
}

#[tauri::command]
async fn media_video_info(
    app: tauri::AppHandle,
    url: String,
) -> Result<media_audio::VideoInfo, String> {
    let resource_dir = app.path().resource_dir().map_err(|e| e.to_string())?;
    let tool = media_audio::executable(&resource_dir, "ffprobe")?;
    tauri::async_runtime::spawn_blocking(move || media_audio::video_info(&tool, &url))
        .await
        .map_err(|_| "Ошибка метаданных видео".to_string())?
}

#[tauri::command]
async fn media_video_start(
    app: tauri::AppHandle,
    state: tauri::State<'_, AppState>,
    url: String,
    start: f64,
) -> Result<media_audio::VideoSession, String> {
    let resource_dir = app.path().resource_dir().map_err(|e| e.to_string())?;
    let tool = media_audio::executable(&resource_dir, "ffmpeg")?;
    let probe = media_audio::executable(&resource_dir, "ffprobe")?;
    let decoder = state.media_video.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let offset = media_audio::video_offset(&probe, &url, start)?;
        let id = decoder.start_video(&tool, &url, start)?;
        Ok(media_audio::VideoSession { id, offset })
    })
    .await
    .map_err(|_| "Ошибка запуска видео".to_string())?
}

#[tauri::command]
async fn media_video_read(
    state: tauri::State<'_, AppState>,
    id: u64,
) -> Result<tauri::ipc::Response, String> {
    let decoder = state.media_video.clone();
    let data = tauri::async_runtime::spawn_blocking(move || decoder.read(id))
        .await
        .map_err(|_| "Ошибка чтения видео".to_string())??;
    Ok(tauri::ipc::Response::new(data))
}

#[tauri::command]
fn media_video_keep_alive(state: tauri::State<'_, AppState>, id: u64) -> Result<(), String> {
    state.media_video.keep_alive(id)
}

#[tauri::command]
fn media_video_stop(state: tauri::State<'_, AppState>, id: u64) {
    state.media_video.stop(Some(id));
}

#[tauri::command]
async fn media_subtitle_tracks(
    app: tauri::AppHandle,
    url: String,
) -> Result<Vec<media_audio::AudioTrack>, String> {
    let resource_dir = app.path().resource_dir().map_err(|e| e.to_string())?;
    let tool = media_audio::executable(&resource_dir, "ffprobe")?;
    tauri::async_runtime::spawn_blocking(move || media_audio::subtitle_tracks(&tool, &url))
        .await
        .map_err(|_| "Ошибка метаданных субтитров".to_string())?
}

#[tauri::command]
async fn media_subtitle_start(
    app: tauri::AppHandle,
    state: tauri::State<'_, AppState>,
    url: String,
    stream: u32,
    start: f64,
) -> Result<u64, String> {
    let resource_dir = app.path().resource_dir().map_err(|e| e.to_string())?;
    let tool = media_audio::executable(&resource_dir, "ffmpeg")?;
    let decoder = state.media_subtitles.clone();
    tauri::async_runtime::spawn_blocking(move || {
        decoder.start_subtitles(&tool, &url, stream, start)
    })
    .await
    .map_err(|_| "Ошибка запуска субтитров".to_string())?
}

#[tauri::command]
async fn media_subtitle_read(
    state: tauri::State<'_, AppState>,
    id: u64,
) -> Result<tauri::ipc::Response, String> {
    let decoder = state.media_subtitles.clone();
    let data = tauri::async_runtime::spawn_blocking(move || decoder.read(id))
        .await
        .map_err(|_| "Ошибка чтения субтитров".to_string())??;
    Ok(tauri::ipc::Response::new(data))
}

#[tauri::command]
fn media_subtitle_stop(state: tauri::State<'_, AppState>, id: u64) {
    state.media_subtitles.stop(Some(id));
}

#[tauri::command]
fn app_installation_info() -> Value {
    #[cfg(target_os = "windows")]
    {
        let exe_path = std::env::current_exe().ok();

        if let Some(exe) = exe_path {
            let dir = exe.parent().map(PathBuf::from).unwrap_or_default();
            let has_uninstaller = dir.join("uninstall.exe").exists();

            let in_program_files = {
                let mut result = false;

                if let Ok(pf) = std::env::var("ProgramFiles") {
                    result = result || exe.starts_with(std::path::Path::new(&pf));
                }

                if let Ok(pf86) = std::env::var("ProgramFiles(x86)") {
                    result = result || exe.starts_with(std::path::Path::new(&pf86));
                }

                result
            };

            let portable = !has_uninstaller && !in_program_files;

            return json!({
                "portable": portable,
                "hasUninstaller": has_uninstaller,
                "inProgramFiles": in_program_files,
                "path": exe.to_string_lossy().to_string()
            });
        }

        json!({
            "portable": true,
            "path": null
        })
    }

    #[cfg(not(target_os = "windows"))]
    {
        json!({
            "portable": false
        })
    }
}

#[tauri::command]
async fn app_check_update(app: tauri::AppHandle) -> Result<Value, String> {
    use tauri_plugin_updater::UpdaterExt;

    let updater = app
        .updater()
        .map_err(|e| format!("failed to create updater: {e}"))?;

    let update = updater
        .check()
        .await
        .map_err(|e| format!("failed to check updates: {e}"))?;

    if let Some(update) = update {
        Ok(json!({
            "available": true,
            "currentVersion": update.current_version,
            "version": update.version,
            "date": update.date.map(|d| d.to_string()),
            "body": update.body
        }))
    } else {
        Ok(json!({
            "available": false
        }))
    }
}

#[tauri::command]
async fn app_install_update(app: tauri::AppHandle) -> Result<Value, String> {
    use tauri_plugin_updater::UpdaterExt;

    let updater = app
        .updater()
        .map_err(|e| format!("failed to create updater: {e}"))?;

    let update = updater
        .check()
        .await
        .map_err(|e| format!("failed to check updates: {e}"))?;

    let Some(update) = update else {
        return Ok(json!({
            "success": true,
            "updated": false,
            "message": "No updates available"
        }));
    };

    update
        .download_and_install(
            |chunk_length, content_length| {
                println!(
                    "App update download progress: {chunk_length} / {:?}",
                    content_length
                );
            },
            || {
                println!("App update download finished, installing...");
            },
        )
        .await
        .map_err(|e| format!("failed to install update: {e}"))?;

    Ok(json!({
        "success": true,
        "updated": true,
        "message": "Update installed, restarting..."
    }))
}

#[tauri::command]
fn store_get(key: String, state: tauri::State<'_, AppState>) -> Option<Value> {
    let store = state.store.lock().expect("store poisoned");
    store.get(&key)
}

#[tauri::command]
fn store_set(
    app: tauri::AppHandle,
    key: String,
    value: Value,
    state: tauri::State<'_, AppState>,
) -> Result<bool, String> {
    {
        let mut store = state.store.lock().expect("store poisoned");
        store.set(key.clone(), value)?;
    }

    if key == "prismaUrl" {
        if let Some(Value::String(url)) = get_store_value(&state, "prismaUrl") {
            let sanitized = sanitize_prisma_url(&url);

            if sanitized != url {
                let mut store = state.store.lock().expect("store poisoned");
                let _ = store.set("prismaUrl".into(), Value::String(sanitized.clone()));
            }

            if let Some(window) = app.get_webview_window("main") {
                let _ = navigate_window(&window, &sanitized);
            }
        }
    }

    Ok(true)
}

#[tauri::command]
fn store_has(key: String, state: tauri::State<'_, AppState>) -> bool {
    let store = state.store.lock().expect("store poisoned");
    store.has(&key)
}

#[tauri::command]
fn store_delete(key: String, state: tauri::State<'_, AppState>) -> Result<bool, String> {
    let mut store = state.store.lock().expect("store poisoned");
    store.delete(&key)
}

#[tauri::command]
fn store_all(state: tauri::State<'_, AppState>) -> Value {
    let store = state.store.lock().expect("store poisoned");
    store.snapshot()
}

#[tauri::command]
fn toggle_fullscreen(
    window: tauri::WebviewWindow,
    state: tauri::State<'_, AppState>,
) -> Result<(), String> {
    let current = window
        .is_fullscreen()
        .map_err(|e| format!("failed to read fullscreen state: {e}"))?;

    window
        .set_fullscreen(!current)
        .map_err(|e| format!("failed to toggle fullscreen: {e}"))?;

    let mut store = state.store.lock().expect("store poisoned");
    store.set("fullscreen".into(), Value::Bool(!current))
}

#[tauri::command]
fn close_app(window: tauri::WebviewWindow) -> Result<(), String> {
    window
        .close()
        .map_err(|e| format!("failed to close window: {e}"))
}

#[tauri::command]
fn load_url(window: tauri::WebviewWindow, url: String) -> Result<(), String> {
    let script = format!(
        "window.location.href = {}",
        serde_json::to_string(&url).map_err(|e| format!("invalid url payload: {e}"))?
    );

    window
        .eval(&script)
        .map_err(|e| format!("failed to navigate: {e}"))
}

fn normalize_mirror_url(url: &str) -> String {
    let trimmed = url.trim().trim_end_matches('/');

    if trimmed.is_empty() {
        return DEFAULT_PRISMA_URL.to_string();
    }

    if trimmed.contains("://") {
        trimmed.to_string()
    } else {
        format!("http://{trimmed}")
    }
}

fn navigate_window(window: &tauri::WebviewWindow, url: &str) -> Result<(), String> {
    let parsed = tauri::Url::parse(url).map_err(|e| format!("некорректный адрес: {e}"))?;

    window
        .navigate(parsed)
        .map_err(|e| format!("не удалось открыть адрес: {e}"))
}

fn mirror_history(state: &tauri::State<'_, AppState>) -> Vec<String> {
    get_store_value(state, "mirrorHistory")
        .and_then(|value| value.as_array().cloned())
        .map(|items| {
            items
                .iter()
                .filter_map(|item| item.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

#[tauri::command]
fn mirror_state(state: tauri::State<'_, AppState>) -> Value {
    let url = get_store_value(&state, "prismaUrl")
        .and_then(|v| v.as_str().map(str::to_string))
        .unwrap_or_else(|| DEFAULT_PRISMA_URL.to_string());

    let confirmed = get_store_value(&state, "mirrorConfirmed")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);

    json!({
        "url": sanitize_prisma_url(&url),
        "confirmed": confirmed,
        "default": DEFAULT_PRISMA_URL,
        "history": mirror_history(&state)
    })
}

#[tauri::command]
async fn mirror_check(url: String) -> Value {
    let target = normalize_mirror_url(&url);

    if tauri::Url::parse(&target).is_err() {
        return json!({ "ok": false, "url": target, "message": "Некорректный адрес" });
    }

    let request_url = target.clone();
    let result = tauri::async_runtime::spawn_blocking(move || {
        http::client()
            .get(&request_url)
            .timeout(Duration::from_secs(8))
            .send()
            .map(|response| response.status().as_u16())
            .map_err(|e| e.to_string())
    })
    .await;

    match result {
        Ok(Ok(status)) if status < 400 => json!({
            "ok": true,
            "url": target,
            "status": status,
            "message": format!("Зеркало доступно ({status})")
        }),
        Ok(Ok(status)) => json!({
            "ok": false,
            "url": target,
            "status": status,
            "message": format!("Зеркало ответило ошибкой {status}")
        }),
        Ok(Err(err)) => json!({
            "ok": false,
            "url": target,
            "message": format!("Зеркало недоступно: {err}")
        }),
        Err(err) => json!({
            "ok": false,
            "url": target,
            "message": format!("Ошибка проверки: {err}")
        }),
    }
}

#[tauri::command]
fn mirror_apply(
    window: tauri::WebviewWindow,
    url: String,
    state: tauri::State<'_, AppState>,
) -> Result<Value, String> {
    let target = sanitize_prisma_url(&normalize_mirror_url(&url));

    let history = store::push_mirror_history(
        &mirror_history(&state),
        &target,
        store::MIRROR_HISTORY_LIMIT,
    );

    {
        let mut store = state.store.lock().expect("store poisoned");
        store.set("prismaUrl".into(), Value::String(target.clone()))?;
        store.set("mirrorConfirmed".into(), Value::Bool(true))?;
        store.set("mirrorHistory".into(), json!(history))?;
    }

    navigate_window(&window, &target)?;

    Ok(json!({ "success": true, "url": target }))
}

#[tauri::command]
fn proxy_status(state: tauri::State<'_, AppState>) -> Value {
    let running = state.proxy.lock().expect("proxy poisoned").is_running();
    let message = state
        .proxy_error
        .lock()
        .expect("proxy_error poisoned")
        .clone();

    json!({
        "running": running,
        "port": proxy::PROXY_PORT,
        "message": message
    })
}

#[tauri::command]
fn proxy_restart(state: tauri::State<'_, AppState>) -> Value {
    let result = {
        let mut proxy = state.proxy.lock().expect("proxy poisoned");
        proxy.stop();
        proxy.start()
    };

    let mut error = state.proxy_error.lock().expect("proxy_error poisoned");
    *error = result.as_ref().err().cloned();

    match result {
        Ok(()) => json!({ "success": true, "port": proxy::PROXY_PORT }),
        Err(message) => json!({ "success": false, "port": proxy::PROXY_PORT, "message": message }),
    }
}

#[tauri::command]
fn fs_exists_sync(path: String) -> bool {
    which::which(path).is_ok()
}

#[cfg(target_os = "macos")]
fn macos_player_app_name(cmd: &str) -> Option<&'static str> {
    let normalized = std::path::Path::new(cmd)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or(cmd)
        .to_lowercase();

    match normalized.as_str() {
        "vlc" => Some("VLC"),
        "iina" => Some("IINA"),
        "infuse" => Some("Infuse"),
        "nplayer" => Some("nPlayer"),
        "tracyplayer" => Some("TracyPlayer"),
        "quicktime player" | "quicktimeplayer" => Some("QuickTime Player"),
        "movist" => Some("Movist"),
        "elmedia player" | "elmediaplayer" => Some("Elmedia Player"),
        _ => None,
    }
}

#[cfg(target_os = "macos")]
fn spawn_macos_app(
    app: tauri::AppHandle,
    req: &ChildProcessSpawnRequest,
    app_name: &str,
) -> Result<bool, String> {
    let mut cmd = Command::new("/usr/bin/open");
    cmd.arg("-a").arg(app_name);

    if !req.args.is_empty() {
        cmd.arg("--args");
        cmd.args(&req.args);
    }

    if let Some(cwd) = req.cwd.as_deref() {
        cmd.current_dir(cwd);
    }

    if let Some(env) = &req.env {
        cmd.envs(env);
    }

    let mut child = cmd
        .spawn()
        .map_err(|e| format!("failed to spawn macOS app '{app_name}': {e}"))?;

    let id_exit = req.id.clone();
    let app_for_thread = app.clone();
    std::thread::spawn(move || match child.wait() {
        Ok(status) => {
            let code = status.code().unwrap_or_default();
            let _ =
                app_for_thread.emit(format!("child-process-spawn-exit-{id_exit}").as_str(), code);
        }
        Err(err) => {
            let _ = app_for_thread.emit(
                format!("child-process-spawn-error-{id_exit}").as_str(),
                err.to_string(),
            );
        }
    });

    Ok(true)
}

fn resolve_spawn_command(cmd: &str) -> Result<PathBuf, String> {
    let path_candidate = PathBuf::from(cmd);

    if cmd.contains(std::path::MAIN_SEPARATOR)
        || path_candidate.is_absolute()
        || cmd.starts_with("./")
        || cmd.starts_with("../")
    {
        if path_candidate.exists() {
            return Ok(path_candidate);
        }
        return Err(format!("command path does not exist: {cmd}"));
    }

    which::which(cmd).map_err(|e| format!("command not found or not allowed: {e}"))
}

#[tauri::command]
fn child_process_spawn(
    app: tauri::AppHandle,
    req: ChildProcessSpawnRequest,
) -> Result<bool, String> {
    #[cfg_attr(not(target_os = "windows"), allow(unused_mut))]
    let mut cmd_sanitized = req
        .cmd
        .trim()
        .trim_matches('"')
        .trim_matches('\'')
        .to_string();

    #[cfg(target_os = "windows")]
    {
        if cmd_sanitized.len() >= 3 {
            let bytes = cmd_sanitized.as_bytes();
            let is_drive_path = bytes[1] == b':';
            if is_drive_path && cmd_sanitized.contains("\\\\") {
                cmd_sanitized = cmd_sanitized.replace("\\\\", "\\");
            }
        }
    }

    #[cfg(target_os = "macos")]
    if let Some(app_name) = macos_player_app_name(&cmd_sanitized) {
        return spawn_macos_app(app, &req, app_name);
    }

    let resolved = resolve_spawn_command(&cmd_sanitized)?;

    let resolved_s = resolved.to_string_lossy().to_string();
    if !is_whitelisted_command(&cmd_sanitized, &resolved_s) {
        return Err(format!(
            "command \"{}\" (resolved to \"{}\") is not allowed by whitelist",
            cmd_sanitized, resolved_s
        ));
    }

    let mut cmd = Command::new(&resolved);
    cmd.args(&req.args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    if let Some(cwd) = req.cwd.as_deref() {
        cmd.current_dir(cwd);
    }

    if let Some(env) = &req.env {
        cmd.envs(env);
    }

    let mut child = cmd
        .spawn()
        .map_err(|e| format!("failed to spawn command: {e}"))?;

    let id_out = req.id.clone();
    if let Some(stdout) = child.stdout.take() {
        let app_clone = app.clone();
        std::thread::spawn(move || {
            let reader = BufReader::new(stdout);
            for line in reader.lines().map_while(Result::ok) {
                let _ = app_clone.emit(
                    format!("child-process-spawn-stdout-{id_out}").as_str(),
                    line,
                );
            }
        });
    }

    let id_err = req.id.clone();
    if let Some(stderr) = child.stderr.take() {
        let app_clone = app.clone();
        std::thread::spawn(move || {
            let reader = BufReader::new(stderr);
            for line in reader.lines().map_while(Result::ok) {
                let _ = app_clone.emit(
                    format!("child-process-spawn-stderr-{id_err}").as_str(),
                    line,
                );
            }
        });
    }

    let id_exit = req.id;
    std::thread::spawn(move || match child.wait() {
        Ok(status) => {
            let code = status.code().unwrap_or_default();
            let _ = app.emit(format!("child-process-spawn-exit-{id_exit}").as_str(), code);
        }
        Err(err) => {
            let _ = app.emit(
                format!("child-process-spawn-error-{id_exit}").as_str(),
                err.to_string(),
            );
        }
    });

    Ok(true)
}
#[tauri::command]
fn open_folder(path: String) -> CommandResult {
    match tauri_plugin_opener::open_path(path, None::<&str>) {
        Ok(_) => CommandResult {
            success: true,
            message: None,
        },
        Err(err) => CommandResult {
            success: false,
            message: Some(err.to_string()),
        },
    }
}

#[tauri::command]
fn open_external_url(url: String) -> CommandResult {
    match tauri_plugin_opener::open_url(url, None::<&str>) {
        Ok(_) => CommandResult {
            success: true,
            message: None,
        },
        Err(err) => CommandResult {
            success: false,
            message: Some(err.to_string()),
        },
    }
}

fn detect_vlc_path() -> Option<PathBuf> {
    #[cfg(target_os = "windows")]
    {
        let program_files =
            std::env::var("ProgramFiles").unwrap_or_else(|_| r"C:\Program Files".into());
        let program_files_x86 =
            std::env::var("ProgramFiles(x86)").unwrap_or_else(|_| r"C:\Program Files (x86)".into());

        let candidates = [
            std::path::Path::new(&program_files)
                .join("VideoLAN")
                .join("VLC")
                .join("vlc.exe"),
            std::path::Path::new(&program_files_x86)
                .join("VideoLAN")
                .join("VLC")
                .join("vlc.exe"),
            PathBuf::from(r"C:\Program Files\VideoLAN\VLC\vlc.exe"),
            PathBuf::from(r"C:\Program Files (x86)\VideoLAN\VLC\vlc.exe"),
        ];

        for p in candidates {
            if p.exists() {
                return Some(p);
            }
        }
    }

    #[cfg(target_os = "macos")]
    {
        let p = PathBuf::from("/Applications/VLC.app/Contents/MacOS/VLC");
        if p.exists() {
            return Some(p);
        }
    }

    #[cfg(target_os = "linux")]
    {
        for p in ["/usr/bin/vlc", "/usr/local/bin/vlc", "/snap/bin/vlc"] {
            let path = PathBuf::from(p);
            if path.exists() {
                return Some(path);
            }
        }
    }

    None
}

#[tauri::command]
fn find_player() -> Value {
    if let Some(path) = detect_vlc_path() {
        return json!({
            "success": true,
            "message": "Найден плеер VLC и установлен как основной",
            "path": path.to_string_lossy()
        });
    }

    json!({"success": false, "message": "Плеер не найден."})
}

#[tauri::command]
fn player_detect(path_hint: Option<String>) -> Value {
    player::detect(path_hint)
}

#[tauri::command]
fn player_choose_path() -> Value {
    player::choose_path()
}

#[tauri::command]
fn player_validate(path: String) -> Value {
    player::validate(path)
}

#[tauri::command]
fn player_start(
    path: String,
    url: String,
    resume_position_sec: Option<f64>,
) -> Result<Value, String> {
    player::start(path, url, resume_position_sec)
}

#[tauri::command]
fn player_read_state(pid: Option<u32>) -> Value {
    player::read_state(pid)
}

#[tauri::command]
fn player_seek(pid: Option<u32>, position_ms: u64) -> Value {
    player::seek(pid, position_ms)
}

#[tauri::command]
fn export_settings_to_file(settings: Value) -> Value {
    let Some(path) = rfd::FileDialog::new()
        .set_title("Экспортировать настройки")
        .set_file_name("prisma-desktop-settings.json")
        .add_filter("JSON файлы", &["json"])
        .save_file()
    else {
        return json!({"success": false, "message": "Операция отменена"});
    };

    match serde_json::to_string_pretty(&settings) {
        Ok(serialized) => match fs::write(&path, serialized) {
            Ok(_) => json!({"success": true, "message": "Настройки успешно экспортированы"}),
            Err(err) => {
                json!({"success": false, "message": format!("Не удалось экспортировать настройки: {err}")})
            }
        },
        Err(err) => {
            json!({"success": false, "message": format!("Не удалось сериализовать настройки: {err}")})
        }
    }
}

#[tauri::command]
fn import_settings_from_file() -> Value {
    let Some(path) = rfd::FileDialog::new()
        .set_title("Импортировать настройки")
        .add_filter("JSON файлы", &["json"])
        .pick_file()
    else {
        return json!({"success": false, "message": "Операция отменена"});
    };

    let data = match fs::read_to_string(path) {
        Ok(v) => v,
        Err(err) => {
            return json!({"success": false, "message": format!("Не удалось прочитать файл: {err}")});
        }
    };

    match serde_json::from_str::<Value>(&data) {
        Ok(settings) => json!({"success": true, "settings": settings}),
        Err(err) => json!({"success": false, "message": format!("Неверный формат файла: {err}")}),
    }
}

/// Все операции с TorrServer блокирующие (сеть, процессы, sleep), поэтому
/// уходят в пул spawn_blocking. Менеджер сам разводит долгие операции
/// и быстрые запросы статуса, внешней блокировки здесь нет.
async fn with_torrserver<F>(state: tauri::State<'_, AppState>, op: F) -> Result<Value, String>
where
    F: FnOnce(&torrserver::TorrServerManager, &Arc<Mutex<store::AppStore>>) -> Value
        + Send
        + 'static,
{
    let store = state.store.clone();
    let torr = state.torrserver.clone();

    match tauri::async_runtime::spawn_blocking(move || op(&torr, &store)).await {
        Ok(v) => Ok(v),
        Err(err) => Ok(json!({ "success": false, "message": format!("Join error: {err}") })),
    }
}

#[tauri::command]
async fn torrserver_start(
    app: tauri::AppHandle,
    state: tauri::State<'_, AppState>,
    args: Option<Vec<String>>,
) -> Result<Value, String> {
    let args = args.unwrap_or_default();
    with_torrserver(state, move |torr, store| torr.start(&app, store, args)).await
}

#[tauri::command]
async fn torrserver_stop(
    app: tauri::AppHandle,
    state: tauri::State<'_, AppState>,
) -> Result<Value, String> {
    with_torrserver(state, move |torr, _| torr.stop(&app)).await
}

#[tauri::command]
async fn torrserver_restart(
    app: tauri::AppHandle,
    state: tauri::State<'_, AppState>,
    args: Option<Vec<String>>,
) -> Result<Value, String> {
    let args = args.unwrap_or_default();
    with_torrserver(state, move |torr, store| torr.restart(&app, store, args)).await
}

#[tauri::command]
async fn torrserver_status(
    app: tauri::AppHandle,
    state: tauri::State<'_, AppState>,
) -> Result<Value, String> {
    with_torrserver(state, move |torr, store| torr.status(&app, store)).await
}

#[tauri::command]
async fn torrserver_download(
    app: tauri::AppHandle,
    state: tauri::State<'_, AppState>,
    version: Option<String>,
) -> Result<Value, String> {
    with_torrserver(state, move |torr, store| {
        torr.download(&app, store, version)
    })
    .await
}

#[tauri::command]
async fn torrserver_check_update(state: tauri::State<'_, AppState>) -> Result<Value, String> {
    let result = with_torrserver(state, |torr, store| torr.check_for_update(store)).await?;

    // Ошибка join для этой команды исторически отдаётся в поле hasUpdate.
    if result.get("hasUpdate").is_none() {
        return Ok(json!({ "hasUpdate": false, "message": result.get("message").cloned() }));
    }

    Ok(result)
}

#[tauri::command]
async fn torrserver_update(
    app: tauri::AppHandle,
    state: tauri::State<'_, AppState>,
) -> Result<Value, String> {
    with_torrserver(state, move |torr, store| torr.update(&app, store)).await
}

#[tauri::command]
async fn torrserver_uninstall(
    app: tauri::AppHandle,
    state: tauri::State<'_, AppState>,
    keep_data: Option<bool>,
) -> Result<Value, String> {
    let keep_data = keep_data.unwrap_or(false);
    with_torrserver(state, move |torr, store| {
        torr.uninstall(&app, store, keep_data)
    })
    .await
}

#[tauri::command]
async fn torrserver_is_installed(
    app: tauri::AppHandle,
    state: tauri::State<'_, AppState>,
) -> Result<Value, String> {
    with_torrserver(state, move |torr, store| torr.is_installed(&app, store)).await
}

fn is_local_page(url: &tauri::Url) -> bool {
    match url.scheme() {
        "tauri" | "asset" | "file" => true,
        _ => matches!(url.host_str(), Some(host) if host.ends_with("tauri.localhost")),
    }
}

fn inject_plugin(window: &tauri::Webview) {
    let plugin_code = match serde_json::to_string(PLUGIN_JS) {
        Ok(v) => v,
        Err(_) => return,
    };

    let script = format!(
        r#"(function() {{
  const pluginCode = {plugin_code};
  const tryInject = () => {{
    try {{
      if (window.Prisma !== undefined) {{
        eval(pluginCode);
        console.log("Prisma plugin injected");
        return;
      }}
    }} catch (e) {{
      console.error("Prisma plugin inject failed", e);
      return;
    }}
    setTimeout(tryInject, 100);
  }};
  tryInject();
}})();"#
    );

    let _ = window.eval(&script);
}

type Rect = (i32, i32, u32, u32);

/// Доля площади окна, которая должна попадать на мониторы, чтобы позицию
/// считать пригодной. Иначе окно откроется за пределами экранов и достать
/// его можно будет только удалением store.json.
const MIN_VISIBLE_FRACTION: f64 = 0.25;

fn overlap_area(a: Rect, b: Rect) -> u64 {
    let (ax, ay, aw, ah) = a;
    let (bx, by, bw, bh) = b;

    let left = ax.max(bx);
    let top = ay.max(by);
    let right = (ax as i64 + aw as i64).min(bx as i64 + bw as i64);
    let bottom = (ay as i64 + ah as i64).min(by as i64 + bh as i64);

    let width = (right - left as i64).max(0) as u64;
    let height = (bottom - top as i64).max(0) as u64;

    width * height
}

fn window_is_on_screen(window: Rect, monitors: &[Rect]) -> bool {
    let area = window.2 as u64 * window.3 as u64;

    if area == 0 || monitors.is_empty() {
        return false;
    }

    let visible: u64 = monitors.iter().map(|m| overlap_area(window, *m)).sum();

    visible as f64 >= area as f64 * MIN_VISIBLE_FRACTION
}

fn normalize_window_size(width: u64, height: u64) -> (u32, u32) {
    (
        width.clamp(MIN_WINDOW_WIDTH as u64, u32::MAX as u64) as u32,
        height.clamp(MIN_WINDOW_HEIGHT as u64, u32::MAX as u64) as u32,
    )
}

/// Пауза между последним событием окна и записью store.json. Без неё каждое
/// событие Moved/Resized (десятки в секунду при перетаскивании) делало
/// полную запись с fsync и держало мьютекс стора на главном потоке.
const WINDOW_STATE_SAVE_DELAY: Duration = Duration::from_millis(500);

fn current_window_rect(window: &tauri::WebviewWindow) -> Option<Rect> {
    let pos = window.outer_position().ok()?;
    let size = window.outer_size().ok()?;
    let (width, height) = normalize_window_size(size.width as u64, size.height as u64);
    Some((pos.x, pos.y, width, height))
}

/// Пишет накопленное состояние окна на диск, если оно есть.
fn flush_window_state(state: &AppState) {
    let pending = state
        .pending_window_state
        .lock()
        .expect("pending_window_state poisoned")
        .take();

    let Some((x, y, width, height)) = pending else {
        return;
    };

    let mut store = state.store.lock().expect("store poisoned");
    let _ = store.set(
        "windowState".into(),
        json!({ "x": x, "y": y, "width": width, "height": height }),
    );
}

/// Запоминает положение окна в памяти и планирует отложенную запись.
/// Каждое новое событие сдвигает запись; на диск попадает только последнее.
fn schedule_window_state_save(app: &tauri::AppHandle, window: &tauri::WebviewWindow) {
    let Some(rect) = current_window_rect(window) else {
        return;
    };

    let state = app.state::<AppState>();
    *state
        .pending_window_state
        .lock()
        .expect("pending_window_state poisoned") = Some(rect);

    let generation = state.window_state_generation.fetch_add(1, Ordering::SeqCst) + 1;
    let handle = app.clone();

    tauri::async_runtime::spawn_blocking(move || {
        std::thread::sleep(WINDOW_STATE_SAVE_DELAY);

        let state = handle.state::<AppState>();
        if state.window_state_generation.load(Ordering::SeqCst) == generation {
            flush_window_state(&state);
        }
    });
}

/// Синхронная запись перед закрытием: откладывать уже некуда.
fn save_window_state_now(app: &tauri::AppHandle, window: &tauri::WebviewWindow) {
    let state = app.state::<AppState>();

    if let Some(rect) = current_window_rect(window) {
        *state
            .pending_window_state
            .lock()
            .expect("pending_window_state poisoned") = Some(rect);
    }

    flush_window_state(&state);
}

fn apply_initial_window_state(
    app: &tauri::AppHandle,
    window: &tauri::WebviewWindow,
    state: &tauri::State<'_, AppState>,
) {
    // Читаем настройки и сразу отпускаем мьютекс: пока setup держит стор,
    // команды из webview ждут его же.
    let (fullscreen, saved_rect) = {
        let store = state.store.lock().expect("store poisoned");

        let fullscreen = match store.get("fullscreen") {
            Some(Value::Bool(value)) => Some(value),
            _ => None,
        };

        let saved_rect = match store.get("windowState") {
            Some(Value::Object(ws)) => {
                let x = ws.get("x").and_then(|v| v.as_i64());
                let y = ws.get("y").and_then(|v| v.as_i64());
                let w = ws.get("width").and_then(|v| v.as_u64());
                let h = ws.get("height").and_then(|v| v.as_u64());

                match (x, y, w, h) {
                    (Some(x), Some(y), Some(w), Some(h)) => Some((x, y, w, h)),
                    _ => None,
                }
            }
            _ => None,
        };

        (fullscreen, saved_rect)
    };

    if let Some(fullscreen) = fullscreen {
        let _ = window.set_fullscreen(fullscreen);
    }

    let Some((x, y, w, h)) = saved_rect else {
        return;
    };

    let (width, height) = normalize_window_size(w, h);
    let _ = window.set_size(tauri::Size::Physical(tauri::PhysicalSize::new(
        width, height,
    )));

    // available_monitors() сам просит главный поток и ждёт ответа, поэтому
    // вызывать его из setup (и вообще из главного потока) нельзя — будет дедлок.
    let handle = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let Some(window) = handle.get_webview_window("main") else {
            return;
        };

        restore_window_position(&window, (x as i32, y as i32, width, height));
    });
}

fn restore_window_position(window: &tauri::WebviewWindow, rect: Rect) {
    let monitors: Vec<Rect> = window
        .available_monitors()
        .unwrap_or_default()
        .iter()
        .map(|monitor| {
            let position = monitor.position();
            let size = monitor.size();
            (position.x, position.y, size.width, size.height)
        })
        .collect();

    if window_is_on_screen(rect, &monitors) {
        let _ = window.set_position(tauri::Position::Physical(tauri::PhysicalPosition::new(
            rect.0, rect.1,
        )));
    } else {
        // Монитор отключили или сменилось разрешение — возвращаем окно на экран.
        let _ = window.center();
    }
}

/// Если порт VLC-прокси занят, пользователь должен об этом узнать:
/// иначе запуск во внешнем плеере просто молча не работает.
fn warn_about_proxy(window: &tauri::Webview, state: &tauri::State<'_, AppState>) {
    let message = {
        let mut warned = state.proxy_warned.lock().expect("proxy_warned poisoned");
        if *warned {
            return;
        }

        let Some(message) = state
            .proxy_error
            .lock()
            .expect("proxy_error poisoned")
            .clone()
        else {
            return;
        };

        *warned = true;
        message
    };

    let text = format!(
        "{message}. Закройте программу, занявшую порт {}, и перезапустите прокси в настройках.",
        proxy::PROXY_PORT
    );

    let Ok(text_js) = serde_json::to_string(&text) else {
        return;
    };

    let script = format!(
        r#"(function() {{
  const text = {text_js};
  let attempts = 0;
  const show = () => {{
    if (window.Prisma && Prisma.Noty && Prisma.Noty.show) {{
      Prisma.Noty.show(text);
      return;
    }}
    if (attempts++ < 50) setTimeout(show, 200);
    else console.warn(text);
  }};
  show();
}})();"#
    );

    let _ = window.eval(&script);
}

fn initialize_prisma_defaults(window: &tauri::Webview, state: &tauri::State<'_, AppState>) {
    let hostname = std::env::var("HOSTNAME")
        .or_else(|_| std::env::var("COMPUTERNAME"))
        .unwrap_or_else(|_| "Prisma Desktop".to_string());

    let ts_port = {
        let guard = state.store.lock().expect("store poisoned");
        guard.get("tsPort").and_then(|v| v.as_u64()).unwrap_or(8090)
    };

    let defaults = json!({
        "device_name": hostname,
        "platform": "desktop",
        "poster_size": "w500",
        "torrserver_url": format!("http://localhost:{}", ts_port),
        "torrserver_use_link": "one"
    });

    let defaults_js = match serde_json::to_string(&defaults) {
        Ok(v) => v,
        Err(_) => return,
    };

    let vlc_path = detect_vlc_path().map(|p| p.to_string_lossy().to_string());
    let vlc_path_js = match serde_json::to_string(&vlc_path) {
        Ok(v) => v,
        Err(_) => "null".to_string(),
    };
    let pot_player_path = player::detect(None)
        .get("preferred")
        .and_then(|value| value.get("path"))
        .and_then(Value::as_str)
        .map(str::to_string);
    let pot_player_path_js = match serde_json::to_string(&pot_player_path) {
        Ok(v) => v,
        Err(_) => "null".to_string(),
    };

    let script = format!(
        r#"(function() {{
  try {{
    const defaults = {defaults_js};
    Object.entries(defaults).forEach(([key, value]) => {{
      if (localStorage.getItem(key) === null) localStorage.setItem(key, String(value));
    }});

    const vlcPath = {vlc_path_js};
    const potPlayerPath = {pot_player_path_js};
    const existingPath = localStorage.getItem("player_nw_path");

    // Путь к найденному внешнему плееру сохраняем заранее: он пригодится,
    // если пользователь сам переключится на внешний. Сам плеер при этом
    // не выбираем — выбор остаётся за пользователем.
    if (!existingPath || !existingPath.length) {{
      const preferredPath = potPlayerPath || vlcPath;
      if (preferredPath) localStorage.setItem("player_nw_path", preferredPath);
    }}

    const PLAYER_KEYS = ["player", "player_torrent", "player_iptv"];
    const EXTERNAL_IDS = ["other", "vlc"];

    // По умолчанию в десктопе играем встроенным плеером. Раньше здесь
    // автоматически включался найденный PotPlayer или VLC, из-за чего
    // приложение решало за пользователя.
    PLAYER_KEYS.forEach((key) => {{
      if (localStorage.getItem(key) === null) localStorage.setItem(key, "inner");
    }});

    const fallbackToInner = (reason) => {{
      PLAYER_KEYS.forEach((key) => {{
        if (EXTERNAL_IDS.includes(localStorage.getItem(key))) {{
          localStorage.setItem(key, "inner");
          if (window.Prisma && Prisma.Storage) Prisma.Storage.set(key, "inner");
        }}
      }});
      console.warn("Prisma desktop: external player unavailable (" + reason + "), using inner player");
    }};

    // Чиним поломанную комбинацию из старых версий: "внешний плеер" без пути,
    // при которой сайт ждёт внешний запуск и не включает встроенный.
    const savedPath = localStorage.getItem("player_nw_path");
    if (!savedPath) {{
      fallbackToInner("no path");
    }} else if (window.__TAURI__ && window.__TAURI__.core) {{
      // Путь может остаться от удалённого плеера (например, VLC снесли):
      // тогда запуск уходил в несуществующий бинарник, а встроенный не включался.
      window.__TAURI__.core.invoke("fs_exists_sync", {{ path: savedPath }})
        .then((exists) => {{
          if (exists) return;
          localStorage.removeItem("player_nw_path");
          fallbackToInner("missing binary: " + savedPath);
        }})
        .catch(() => {{}});
    }}
  }} catch (e) {{
    console.warn("Prisma defaults init failed", e);
  }}
}})();"#
    );

    let _ = window.eval(&script);
}

// Меню только для macOS: там оно общесистемное и места в окне не занимает.
// На Windows/Linux полоса меню съедала бы верх окна, поэтому зеркало там
// меняется на стартовом экране (он же появляется, если зеркало недоступно)
// и в настройках Prisma.
#[cfg(target_os = "macos")]
fn build_app_menu(app: &tauri::AppHandle) -> tauri::Result<tauri::menu::Menu<tauri::Wry>> {
    use tauri::menu::{Menu, MenuItem, Submenu};

    let mirror_item = MenuItem::with_id(
        app,
        MIRROR_MENU_ID,
        "Сменить зеркало…",
        true,
        Some("CmdOrCtrl+Shift+M"),
    )?;

    let menu = Menu::default(app)?;
    menu.append(&Submenu::with_items(app, "Зеркало", true, &[&mirror_item])?)?;

    Ok(menu)
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
/// WebKitGTK с проприетарным драйвером NVIDIA и рендерером DMA-BUF часто даёт
/// белое окно или падение при старте. Отключаем DMA-BUF только там, где есть
/// драйвер NVIDIA, и только если пользователь не задал переменную сам.
#[cfg(target_os = "linux")]
fn apply_linux_webkit_workarounds() {
    const DMABUF_VAR: &str = "WEBKIT_DISABLE_DMABUF_RENDERER";

    let nvidia_driver = std::path::Path::new("/proc/driver/nvidia/version").exists();

    if nvidia_driver && std::env::var_os(DMABUF_VAR).is_none() {
        std::env::set_var(DMABUF_VAR, "1");
    }
}

pub fn run() {
    // Переменные окружения WebKit читаются при создании первого webview,
    // поэтому выставляем их до сборки приложения.
    #[cfg(target_os = "linux")]
    apply_linux_webkit_workarounds();

    // До первого HTTPS-запроса из любого места: наш клиент, updater, прокси.
    http::install_crypto_provider();

    let builder = tauri::Builder::default();

    #[cfg(target_os = "macos")]
    let builder = builder.menu(build_app_menu);

    builder
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_updater::Builder::new().build())
        .plugin(tauri_plugin_single_instance::init(|app, _argv, _cwd| {
            if let Some(window) = app.get_webview_window("main") {
                let _ = window.unminimize();
                let _ = window.set_focus();
            }
        }))
        .on_menu_event(|app, event| {
            #[cfg(target_os = "macos")]
            if event.id() == MIRROR_MENU_ID {
                if let Some(window) = app.get_webview_window("main") {
                    let _ = window.eval("window.__prismaMirror && window.__prismaMirror.open()");
                }
            }

            let _ = (app, event);
        })
        .setup(|app| {
            let path = store_path(app.handle())?;
            let store = store::AppStore::load(path);

            let mut proxy = proxy::ProxyServerManager::new();
            let proxy_error = proxy.start().err();

            if let Some(message) = &proxy_error {
                eprintln!("VLC proxy: {message}");
            }

            app.manage(AppState {
                media_audio: Arc::new(media_audio::AudioDecoder::default()),
                media_video: Arc::new(media_audio::AudioDecoder::default()),
                media_subtitles: Arc::new(media_audio::AudioDecoder::default()),
                store: Arc::new(Mutex::new(store)),
                torrserver: Arc::new(torrserver::TorrServerManager::new()),
                proxy: Arc::new(Mutex::new(proxy)),
                autostart_done: Arc::new(Mutex::new(false)),
                proxy_error: Arc::new(Mutex::new(proxy_error)),
                proxy_warned: Arc::new(Mutex::new(false)),
                pending_window_state: Arc::new(Mutex::new(None)),
                window_state_generation: Arc::new(AtomicU64::new(0)),
            });

            let window = app
                .get_webview_window("main")
                .ok_or_else(|| "main window is missing".to_string())?;

            let state = app.state::<AppState>();

            apply_initial_window_state(&app.handle().clone(), &window, &state);

            // Стартовая страница: локальный экран выбора зеркала (web/index.html).
            // Он сам проверяет сохранённый адрес и переходит на него, если тот доступен.
            if let Some(Value::String(url)) = get_store_value(&state, "prismaUrl") {
                let sanitized = sanitize_prisma_url(&url);

                if sanitized != url {
                    let mut store = state.store.lock().expect("store poisoned");
                    let _ = store.set("prismaUrl".into(), Value::String(sanitized));
                }
            }

            let app_handle_for_events = app.handle().clone();
            window.on_window_event(move |event| {
                let Some(main_window) = app_handle_for_events.get_webview_window("main") else {
                    return;
                };

                match event {
                    WindowEvent::Moved(_) | WindowEvent::Resized(_) => {
                        schedule_window_state_save(&app_handle_for_events, &main_window);
                    }
                    WindowEvent::CloseRequested { .. } => {
                        save_window_state_now(&app_handle_for_events, &main_window);
                    }
                    _ => {}
                }
            });

            Ok(())
        })
        .on_page_load(|window, payload| {
            let _ = window.eval(BRIDGE_JS);
            let _ = window.eval(MIRROR_MODAL_JS);
            let _ = window.eval(MEDIA_AUDIO_JS);

            // Локальный экран выбора зеркала не нуждается в инжекте клиента Prisma.
            if is_local_page(payload.url()) {
                return;
            }

            let state = window.app_handle().state::<AppState>();
            initialize_prisma_defaults(window, &state);
            warn_about_proxy(window, &state);

            let should_autostart = {
                let mut done = state
                    .autostart_done
                    .lock()
                    .expect("autostart_done poisoned");
                if *done {
                    false
                } else {
                    let enabled = get_store_value(&state, "tsAutoStart")
                        .map(|v| match v {
                            Value::Bool(b) => b,
                            Value::String(s) => matches!(
                                s.trim().to_ascii_lowercase().as_str(),
                                "1" | "true" | "yes" | "on"
                            ),
                            Value::Number(n) => n.as_i64().unwrap_or(0) != 0,
                            _ => false,
                        })
                        .unwrap_or(false);

                    if enabled {
                        *done = true;
                    }

                    enabled
                }
            };

            if should_autostart {
                let app_handle = window.app_handle().clone();
                let store_state = state.store.clone();
                let torr_state = state.torrserver.clone();

                tauri::async_runtime::spawn_blocking(move || {
                    let result = torr_state.start(&app_handle, &store_state, Vec::new());
                    let success = result
                        .get("success")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false);
                    if !success {
                        eprintln!("TorrServer autostart failed: {}", result);
                    }
                });
            }

            inject_plugin(window);
        })
        .invoke_handler(tauri::generate_handler![
            media_subtitle_tracks,
            media_subtitle_start,
            media_subtitle_read,
            media_subtitle_stop,
            media_video_info,
            media_video_start,
            media_video_read,
            media_video_stop,
            media_video_keep_alive,
            media_audio_probe,
            media_audio_start,
            media_audio_read,
            media_audio_stop,
            get_app_version,
            get_platform_version,
            app_installation_info,
            app_check_update,
            app_install_update,
            store_get,
            store_set,
            store_has,
            store_delete,
            store_all,
            toggle_fullscreen,
            close_app,
            load_url,
            mirror_state,
            mirror_check,
            mirror_apply,
            proxy_status,
            proxy_restart,
            fs_exists_sync,
            child_process_spawn,
            open_folder,
            open_external_url,
            find_player,
            player_detect,
            player_choose_path,
            player_validate,
            player_start,
            player_read_state,
            player_seek,
            export_settings_to_file,
            import_settings_from_file,
            torrserver_start,
            torrserver_stop,
            torrserver_restart,
            torrserver_status,
            torrserver_download,
            torrserver_check_update,
            torrserver_update,
            torrserver_uninstall,
            torrserver_is_installed
        ])
        .build(tauri::generate_context!())
        .expect("error while building tauri application")
        .run(|app, event| {
            // Нативный выход macOS может прислать Exit без ExitRequested.
            if let RunEvent::Exit = event {
                let Some(state) = app.try_state::<AppState>() else {
                    return;
                };
                if let Err(err) = state.torrserver.shutdown() {
                    eprintln!("Не удалось завершить TorrServer при выходе: {err}");
                }
                flush_window_state(&state);
                state.media_audio.stop(None);
                state.media_video.stop(None);
                state.media_subtitles.stop(None);
                state.proxy.lock().expect("proxy poisoned").stop();
            }
        });
}

#[cfg(test)]
mod mirror_tests {
    use super::{is_local_page, normalize_mirror_url, sanitize_prisma_url, DEFAULT_PRISMA_URL};

    #[test]
    fn normalizes_user_input_into_url() {
        assert_eq!(normalize_mirror_url("prisma.ws"), "http://prisma.ws");
        assert_eq!(normalize_mirror_url("  prisma.ws/  "), "http://prisma.ws");
        assert_eq!(
            normalize_mirror_url("https://mirror.tld/"),
            "https://mirror.tld"
        );
        assert_eq!(normalize_mirror_url("   "), DEFAULT_PRISMA_URL);
    }

    #[test]
    fn sanitize_falls_back_to_default_on_empty_input() {
        assert_eq!(sanitize_prisma_url("   "), DEFAULT_PRISMA_URL);
        assert_eq!(
            sanitize_prisma_url(" http://mirror.tld "),
            "http://mirror.tld"
        );
    }

    #[test]
    fn local_pages_are_told_apart_from_mirrors() {
        let local = ["tauri://localhost", "http://tauri.localhost/index.html"];
        for url in local {
            assert!(
                is_local_page(&tauri::Url::parse(url).unwrap()),
                "{url} должен считаться локальной страницей"
            );
        }

        let remote = ["http://prisma.ws", "https://mirror.tld/page"];
        for url in remote {
            assert!(
                !is_local_page(&tauri::Url::parse(url).unwrap()),
                "{url} не должен считаться локальной страницей"
            );
        }
    }
}

#[cfg(test)]
mod window_state_tests {
    use super::{normalize_window_size, window_is_on_screen, MIN_WINDOW_HEIGHT, MIN_WINDOW_WIDTH};

    const LAPTOP: (i32, i32, u32, u32) = (0, 0, 1920, 1080);
    const SECOND_MONITOR: (i32, i32, u32, u32) = (1920, 0, 1920, 1080);

    #[test]
    fn keeps_position_that_is_mostly_visible() {
        assert!(window_is_on_screen((100, 100, 1000, 700), &[LAPTOP]));
    }

    #[test]
    fn rejects_position_on_a_disconnected_monitor() {
        // Окно осталось на втором мониторе, которого больше нет.
        assert!(!window_is_on_screen((2100, 200, 1000, 700), &[LAPTOP]));
        assert!(window_is_on_screen(
            (2100, 200, 1000, 700),
            &[LAPTOP, SECOND_MONITOR]
        ));
    }

    #[test]
    fn rejects_window_hanging_off_the_edge() {
        assert!(!window_is_on_screen((1850, 100, 1000, 700), &[LAPTOP]));
        assert!(!window_is_on_screen((100, 100, 0, 0), &[LAPTOP]));
        assert!(!window_is_on_screen((100, 100, 1000, 700), &[]));
    }

    #[test]
    fn repairs_regression_size_that_made_the_window_invisible() {
        assert_eq!(
            normalize_window_size(176, 67),
            (MIN_WINDOW_WIDTH, MIN_WINDOW_HEIGHT)
        );
    }

    #[test]
    fn preserves_valid_saved_size() {
        assert_eq!(normalize_window_size(1280, 720), (1280, 720));
    }

    #[test]
    fn clamps_dimensions_independently_and_prevents_overflow() {
        assert_eq!(normalize_window_size(640, 900), (MIN_WINDOW_WIDTH, 900));
        assert_eq!(
            normalize_window_size(u64::MAX, 1),
            (u32::MAX, MIN_WINDOW_HEIGHT)
        );
    }
}
