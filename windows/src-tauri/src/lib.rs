//! TokenStep Windows app — Tauri 2 entry point.
//!
//! Provides:
//!   - a system-tray icon showing today's progress ring + token count
//!   - a dashboard window (Today / History / Stats / Privacy)
//!   - Tauri commands the frontend calls to fetch data & update settings
//!   - a background refresh timer driven by the user's refresh interval

mod agent_sources;
mod claude_quota;
mod codex_quota;
mod collector;
pub mod cursor_safe;
mod cursor_usage;
mod energy;
mod freshness;
mod github;
mod models;
mod net;
mod paths;
mod pricing;
mod quota;
mod settings;
mod sqlite_readonly;
mod token_rank;
mod trae;
mod update;

use models::{TokenStepSettings, UsageSnapshot};
use parking_lot::Mutex;
use std::sync::Arc;
use tauri::{
    menu::{Menu, MenuItem, PredefinedMenuItem},
    tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent},
    Emitter, Manager, WebviewWindowBuilder,
};
use tauri_plugin_shell::ShellExt;

/// Shared state holding the latest snapshot + settings, refreshed by the timer
/// and read by the frontend via commands.
#[derive(Default)]
struct AppState {
    snapshot: Mutex<Option<UsageSnapshot>>,
    settings: Mutex<TokenStepSettings>,
    refreshing: Mutex<bool>,
    #[allow(dead_code)]
    last_error: Mutex<Option<String>>,
}

#[tauri::command]
fn get_snapshot(state: tauri::State<'_, Arc<AppState>>) -> UsageSnapshot {
    state
        .snapshot
        .lock()
        .clone()
        .unwrap_or_else(UsageSnapshot::empty)
}

#[tauri::command]
fn get_settings(_state: tauri::State<'_, Arc<AppState>>) -> TokenStepSettings {
    settings::load()
}

#[tauri::command]
fn set_daily_goal(tokens: i64) -> Result<TokenStepSettings, String> {
    let mut s = settings::load();
    s.daily_goal_tokens = tokens.max(1_000_000);
    settings::save(&s).map_err(|e| e.to_string())?;
    Ok(settings::load())
}

#[tauri::command]
fn set_refresh_interval(seconds: i64) -> Result<TokenStepSettings, String> {
    let mut s = settings::load();
    s.refresh_interval_seconds = match seconds {
        0 | 60 | 300 | 900 => seconds,
        _ => 60,
    };
    settings::save(&s).map_err(|e| e.to_string())?;
    Ok(settings::load())
}

#[tauri::command]
fn is_refreshing(state: tauri::State<'_, Arc<AppState>>) -> bool {
    *state.refreshing.lock()
}

/// Read the Codex rate-limit quota (5h + 7d windows) via the app-server.
#[tauri::command]
fn read_codex_quota() -> codex_quota::CodexQuotaSnapshot {
    codex_quota::read()
}

#[tauri::command]
fn set_close_to_tray(enabled: bool) -> Result<TokenStepSettings, String> {
    let mut s = settings::load();
    s.close_to_tray = enabled;
    settings::save(&s).map_err(|e| e.to_string())?;
    Ok(settings::load())
}

/// Reset all settings to defaults (port of macOS "restore defaults" footer).
#[tauri::command]
fn reset_settings() -> Result<TokenStepSettings, String> {
    // Upstream parity: after a reset the launch-at-login behavior stays ON
    // (macOS re-installs its LaunchAgent). Mirror that by keeping the HKCU
    // Run entry in sync instead of leaving a stale registry value behind.
    let previous_autostart = settings::load().autostart;
    let s = TokenStepSettings {
        autostart: previous_autostart,
        ..Default::default()
    };
    settings::save(&s).map_err(|e| e.to_string())?;
    // Sync the registry with the persisted setting (no orphan entries).
    let _ = set_autostart(s.autostart);
    Ok(settings::load())
}

/// Toggle whether updates are checked automatically on launch.
#[tauri::command]
fn set_auto_update_enabled(enabled: bool) -> Result<TokenStepSettings, String> {
    let mut s = settings::load();
    s.auto_update_enabled = enabled;
    settings::save(&s).map_err(|e| e.to_string())?;
    Ok(settings::load())
}

/// Toggle whether to prompt before downloading an update.
#[tauri::command]
fn set_ask_before_downloading_updates(enabled: bool) -> Result<TokenStepSettings, String> {
    let mut s = settings::load();
    s.ask_before_downloading_updates = enabled;
    settings::save(&s).map_err(|e| e.to_string())?;
    Ok(settings::load())
}

/// Toggle whether to only install verified/signed updates.
#[tauri::command]
fn set_require_verified_updates(enabled: bool) -> Result<TokenStepSettings, String> {
    let mut s = settings::load();
    s.require_verified_updates = enabled;
    settings::save(&s).map_err(|e| e.to_string())?;
    Ok(settings::load())
}

/// Toggle experimental agent sources (ZCode / Hermes / WorkBuddy). Mirrors
/// upstream `setExperimentalAgentSourcesVisible`. When enabled, the next
/// refresh will include those sources in the collection.
#[tauri::command]
fn set_experimental_agent_sources(enabled: bool) -> Result<TokenStepSettings, String> {
    let mut s = settings::load();
    s.show_experimental_agent_sources = enabled;
    settings::save(&s).map_err(|e| e.to_string())?;
    Ok(settings::load())
}

/// Check whether a usage recalibration notice is pending (the marker file
/// exists). Returns true when the user should see the "Token 已重新校准" banner.
#[tauri::command]
fn get_recalibration_notice() -> bool {
    paths::usage_recalibration_notice_marker().exists()
}

/// Dismiss the recalibration notice by deleting the marker file.
#[tauri::command]
fn dismiss_recalibration_notice() -> bool {
    let marker = paths::usage_recalibration_notice_marker();
    if marker.exists() {
        let _ = std::fs::remove_file(&marker);
    }
    true
}

/// Toggle launch-on-startup by writing/removing the HKCU Run key. Uses the
/// current executable path so the entry stays correct after updates.
#[tauri::command]
fn set_autostart(enabled: bool) -> Result<TokenStepSettings, String> {
    use winreg::enums::*;
    use winreg::RegKey;
    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    let run = hkcu
        .open_subkey_with_flags(
            r"Software\Microsoft\Windows\CurrentVersion\Run",
            KEY_SET_VALUE | KEY_READ,
        )
        .map_err(|e| e.to_string())?;
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let value = format!("\"{}\"", exe.display());
    if enabled {
        run.set_value("TokenStep", &value)
            .map_err(|e| e.to_string())?;
    } else {
        // Ignore "value not found" when removing — already off is fine.
        let _ = run.delete_value("TokenStep");
    }
    let mut s = settings::load();
    s.autostart = enabled;
    settings::save(&s).map_err(|e| e.to_string())?;
    Ok(settings::load())
}

#[tauri::command]
fn set_theme(theme: String) -> Result<TokenStepSettings, String> {
    let mut s = settings::load();
    // Upstream v0.2.4 skin packs: picking a classic color also remembers it
    // as the classic-pack selection (restored when switching back from a
    // skin pack). "voyage"/"event_horizon" just switch the active pack and
    // keep the remembered classic color untouched.
    if ["green", "ocean", "violet", "amber", "graphite"].contains(&theme.as_str()) {
        s.classic_theme = theme.clone();
    }
    s.theme = theme;
    settings::save(&s).map_err(|e| e.to_string())?;
    Ok(settings::load())
}

/// Pick an Odyssey chapter (upstream `setOdysseyChapter`): activating a
/// chapter switches the active theme to the Odyssey pack ("voyage") and
/// remembers the chapter for future switches back into the pack.
#[tauri::command]
fn set_odyssey_chapter(chapter: String) -> Result<TokenStepSettings, String> {
    let valid = [
        "directors_cut",
        "aegean_mist",
        "trojan_inferno",
        "ash_marble",
    ];
    if !valid.contains(&chapter.as_str()) {
        return Err(format!("unknown odyssey chapter: {chapter}"));
    }
    let mut s = settings::load();
    s.theme = "voyage".to_string();
    s.odyssey_chapter = chapter;
    settings::save(&s).map_err(|e| e.to_string())?;
    Ok(settings::load())
}

/// Interstellar motion mode (upstream v0.2.14 `InterstellarMotionMode`,
/// InterstellarMotionLab.swift:4-69): "quiet" / "orbit" / "gravity_tide".
/// Mirrors set_theme's clamp-on-save pattern — settings::save runs
/// normalize(), so an unknown mode round-trips back as the "orbit" default
/// in the returned settings.
#[tauri::command]
fn set_skin_motion_mode(mode: String) -> Result<TokenStepSettings, String> {
    let mut s = settings::load();
    s.skin_motion_mode = mode;
    settings::save(&s).map_err(|e| e.to_string())?;
    Ok(settings::load())
}

#[tauri::command]
fn set_language(app: tauri::AppHandle, language: String) -> Result<TokenStepSettings, String> {
    let mut s = settings::load();
    s.language = language;
    settings::save(&s).map_err(|e| e.to_string())?;
    // Rebuild the tray menu so the new language takes effect immediately.
    rebuild_tray_menu(&app);
    Ok(settings::load())
}

/// Toggle whether the Codex quota card is shown on the Today view. Mirrors
/// the upstream `showCodexQuota` setting.
#[tauri::command]
fn set_show_codex_quota(enabled: bool) -> Result<TokenStepSettings, String> {
    let mut s = settings::load();
    s.show_codex_quota = enabled;
    settings::save(&s).map_err(|e| e.to_string())?;
    Ok(settings::load())
}

/// Read the Claude Code usage quota (5h + 7d windows) via Anthropic's OAuth
/// usage API. Requires the user to have signed in to Claude Code.
#[tauri::command]
fn read_claude_quota() -> codex_quota::CodexQuotaSnapshot {
    claude_quota::read()
}

/// Read the Agent-work-rank leaderboard (zhenganhuo.com, upstream v0.2.0).
/// Hidden mode performs ZERO identity reads and ZERO network requests —
/// returns an empty snapshot instead (privacy contract).
#[tauri::command]
fn read_token_rank() -> token_rank::TokenRankSnapshot {
    let s = settings::load();
    let visibility = token_rank::RankVisibility::from_str(&s.agent_work_rank_visibility);
    if !visibility.reads_local_identity() {
        return token_rank::TokenRankSnapshot::default();
    }
    let identity = token_rank::load_local_identity();
    if !visibility.should_show(identity.is_some()) {
        return token_rank::TokenRankSnapshot::default();
    }
    token_rank::read(identity.as_ref())
}

/// Set the Agent-work-rank card visibility ("automatic" / "visible" /
/// "hidden"). Replaces the retired boolean toggle.
#[tauri::command]
fn set_agent_work_rank_visibility(visibility: String) -> Result<TokenStepSettings, String> {
    let v = token_rank::RankVisibility::from_str(&visibility);
    let mut s = settings::load();
    s.agent_work_rank_visibility = v.as_str().to_string();
    settings::save(&s).map_err(|e| e.to_string())?;
    Ok(settings::load())
}

/// Probe agent-source detection statuses for the Settings data-source grid
/// (legacy 3 + T1 7): returns {name: "installed"/"missing"}.
#[tauri::command]
fn agent_source_detection() -> std::collections::BTreeMap<String, String> {
    let mut out = std::collections::BTreeMap::new();
    // Legacy three: ZCode reads a db, Hermes a db, WorkBuddy a directory.
    out.insert(
        "ZCode".into(),
        if paths::zcode_db_path().is_file() {
            "installed".into()
        } else {
            "missing".into()
        },
    );
    out.insert(
        "Hermes Agent".into(),
        if paths::hermes_db_path().is_file() {
            "installed".into()
        } else {
            "missing".into()
        },
    );
    out.insert(
        "WorkBuddy".into(),
        if paths::workbuddy_roots().iter().any(|p| p.is_dir()) {
            "installed".into()
        } else {
            "missing".into()
        },
    );
    for id in agent_sources::ALL_SOURCE_IDS {
        out.insert(
            id.to_string(),
            agent_sources::detector_status(id).to_string(),
        );
    }
    out
}

/// Toggle ONE experimental agent source (upstream materialization logic):
/// first snapshot the currently-effective set (auto-enrolled sources), then
/// add/remove the target, and persist the explicit list.
#[tauri::command]
fn set_experimental_agent_source(
    source_id: String,
    enabled: bool,
) -> Result<TokenStepSettings, String> {
    let mut s = settings::load();
    // Start from the effective set (auto-enroll result when no list saved).
    let mut effective: Vec<String> = agent_sources::enabled_ids(
        s.show_experimental_agent_sources,
        s.experimental_agent_sources.as_ref(),
    );
    // Keep legacy names the settings grid may toggle even though their
    // collection keys off the master switch alone.
    for legacy in agent_sources::LEGACY_SOURCE_IDS {
        if s.show_experimental_agent_sources && !effective.contains(&legacy.to_string()) {
            // Only include legacy ids when they were previously in the list.
            if let Some(list) = &s.experimental_agent_sources {
                if list.contains(&legacy.to_string()) {
                    effective.push(legacy.to_string());
                }
            }
        }
    }
    if enabled {
        if !effective.contains(&source_id) {
            effective.push(source_id);
        }
    } else {
        effective.retain(|x| *x != source_id);
    }
    s.experimental_agent_sources = Some(effective);
    settings::save(&s).map_err(|e| e.to_string())?;
    Ok(settings::load())
}

/// Read the freshness state of all three channels (collection / codex quota /
/// claude quota) plus the computed six-state classification, for the UI
/// badges (upstream G-V1). Reads the CACHED snapshot — never triggers a
/// collection pass.
#[tauri::command]
fn get_freshness(state: tauri::State<'_, std::sync::Arc<AppState>>) -> serde_json::Value {
    let s = settings::load();
    let fresh = freshness::FreshnessState::load();
    let now_epoch = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let snapshot_sources: Vec<(String, String)> = state
        .snapshot
        .lock()
        .as_ref()
        .map(|snap| {
            snap.sources
                .iter()
                .map(|(k, v)| (k.clone(), v.status.clone().unwrap_or_default()))
                .collect()
        })
        .unwrap_or_default();
    let collection_ttl = energy::automatic_retry_ttl(s.refresh_interval_seconds.max(1));
    let collection = freshness::classify(
        true,
        &fresh.collection,
        &snapshot_sources,
        collection_ttl,
        now_epoch,
    );
    let codex = freshness::classify(
        s.show_codex_quota,
        &fresh.codex_quota,
        &[],
        energy::QUOTA_TTL_SECS,
        now_epoch,
    );
    let claude = freshness::classify(
        s.show_codex_quota,
        &fresh.claude_quota,
        &[],
        energy::QUOTA_TTL_SECS,
        now_epoch,
    );
    serde_json::json!({
        "refreshing": *state.refreshing.lock(),
        "collection": {
            "kind": collection.as_str(),
            "last_attempted_at": fresh.collection.last_attempted_at,
            "last_succeeded_at": fresh.collection.last_succeeded_at,
            "last_error_kind": fresh.collection.last_error_kind.map(|k| k.as_str()),
        },
        "codex_quota": { "kind": codex.as_str() },
        "claude_quota": { "kind": claude.as_str() },
    })
}

/// Save a PNG screenshot SILENTLY (no dialog) to `<exe_dir>/share/` or the
/// configured screenshot_dir. Returns the full saved path.
#[tauri::command]
fn save_screenshot(_app: tauri::AppHandle, data: Vec<u8>) -> Result<String, String> {
    let today = chrono::Utc::now()
        .with_timezone(&chrono::FixedOffset::east_opt(8 * 3600).unwrap())
        .format("%Y-%m-%d")
        .to_string();
    // Resolve the save dir: configured, else <exe_dir>/share.
    let dir = {
        let cfg = settings::load();
        if !cfg.screenshot_dir.is_empty() {
            std::path::PathBuf::from(&cfg.screenshot_dir)
        } else {
            std::env::current_exe()
                .ok()
                .and_then(|p| p.parent().map(|d| d.join("share")))
                .unwrap_or_else(|| std::path::PathBuf::from("share"))
        }
    };
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    // Auto-rename if file exists: TokenStep-today-2026-06-20.png, -2.png, -3.png...
    let mut path = dir.join(format!("TokenStep-today-{}.png", today));
    let mut n = 2;
    while path.exists() {
        path = dir.join(format!("TokenStep-today-{}-{}.png", today, n));
        n += 1;
    }
    std::fs::write(&path, &data).map_err(|e| e.to_string())?;
    Ok(path.to_string_lossy().to_string())
}

/// Set the default screenshot save directory (called from Settings UI).
#[tauri::command]
fn set_screenshot_dir(dir: String) -> Result<TokenStepSettings, String> {
    let mut s = settings::load();
    s.screenshot_dir = dir;
    settings::save(&s).map_err(|e| e.to_string())?;
    Ok(settings::load())
}

/// Pick a folder via native dialog (for the screenshot-dir setting).
#[tauri::command]
fn pick_folder(app: tauri::AppHandle) -> Result<String, String> {
    use tauri_plugin_dialog::DialogExt;
    let path = app.dialog().file().blocking_pick_folder();
    match path {
        Some(p) => {
            let p = p.into_path().map_err(|e| e.to_string())?;
            Ok(p.to_string_lossy().to_string())
        }
        None => Ok(String::new()),
    }
}

/// Check GitHub for a newer release. Always succeeds — on network failure it
/// returns an `UpdateCheck` with `has_update: false` rather than erroring, so
/// the settings-page "check now" button never shows a hard error.
#[tauri::command]
fn check_for_update() -> update::UpdateCheck {
    update::check()
}

/// Manual "check now" entry: same result but with the 10-second cooldown from
/// upstream v0.2.7 — rapid clicks replay the last result instead of hitting
/// the (rate-limited) GitHub API again.
#[tauri::command]
fn check_for_update_manual() -> update::UpdateCheck {
    update::check_manual()
}

// ── Cursor official usage + unified quota system (upstream v0.2.1/v0.2.2) ──

#[tauri::command]
fn set_cursor_quota_enabled(enabled: bool) -> Result<TokenStepSettings, String> {
    let mut s = settings::load();
    s.cursor_quota_enabled = enabled;
    settings::save(&s).map_err(|e| e.to_string())?;
    Ok(settings::load())
}

#[tauri::command]
fn set_cursor_code_signal_enabled(enabled: bool) -> Result<TokenStepSettings, String> {
    let mut s = settings::load();
    s.cursor_code_signal_enabled = enabled;
    settings::save(&s).map_err(|e| e.to_string())?;
    Ok(settings::load())
}

#[tauri::command]
fn set_quota_provider_enabled(
    provider: String,
    enabled: bool,
) -> Result<TokenStepSettings, String> {
    let mut s = settings::load();
    match provider.as_str() {
        "glm" => s.glm_quota_enabled = enabled,
        "kimi" => s.kimi_quota_enabled = enabled,
        "grok" => s.grok_quota_enabled = enabled,
        "work_buddy" => s.workbuddy_quota_enabled = enabled,
        "antigravity" => s.antigravity_quota_enabled = enabled,
        "trae_cn" => s.trae_cn_quota_enabled = enabled,
        "trae" => s.trae_quota_enabled = enabled,
        _ => return Err("unknown provider".into()),
    }
    settings::save(&s).map_err(|e| e.to_string())?;
    Ok(settings::load())
}

#[tauri::command]
fn save_quota_secret(account: String, secret: String) -> Result<(), String> {
    quota::save_quota_secret(&account, &secret)
}

#[tauri::command]
fn clear_quota_secret(account: String) -> Result<(), String> {
    quota::clear_quota_secret(&account)
}

#[tauri::command]
fn has_quota_secret(account: String) -> bool {
    quota::load_quota_secret(&account).is_some()
}

/// Read all enabled quota providers (cursor/glm/kimi/grok + the codex/claude
/// adapters). 15-minute TTL cache in cache/quota-cache.json; `force` refetches.
#[tauri::command]
fn read_quota_providers(force: bool) -> serde_json::Value {
    let s = settings::load();
    let mut enabled: Vec<quota::QuotaProvider> = Vec::new();
    if s.cursor_quota_enabled {
        enabled.push(quota::QuotaProvider::Cursor);
    }
    if s.workbuddy_quota_enabled {
        enabled.push(quota::QuotaProvider::WorkBuddy);
    }
    if s.antigravity_quota_enabled {
        enabled.push(quota::QuotaProvider::Antigravity);
    }
    if s.trae_cn_quota_enabled {
        enabled.push(quota::QuotaProvider::TraeCN);
    }
    if s.trae_quota_enabled {
        enabled.push(quota::QuotaProvider::Trae);
    }
    if s.glm_quota_enabled {
        enabled.push(quota::QuotaProvider::Glm);
    }
    if s.kimi_quota_enabled {
        enabled.push(quota::QuotaProvider::Kimi);
    }
    if s.grok_quota_enabled {
        enabled.push(quota::QuotaProvider::Grok);
    }

    let cache_path = paths::app_support_root()
        .join("cache")
        .join("quota-cache.json");
    if !force {
        if let Ok(text) = std::fs::read_to_string(&cache_path) {
            if let Ok(mut cached) = serde_json::from_str::<serde_json::Value>(&text) {
                let fresh = cached
                    .get("fetched_at_secs")
                    .and_then(|v| v.as_u64())
                    .map(|at| {
                        std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .map(|d| d.as_secs().saturating_sub(at) < 15 * 60)
                            .unwrap_or(false)
                    })
                    .unwrap_or(false)
                    // v2: unavailable codex/claude entries now carry a
                    // status/message. Older caches may hold an empty list
                    // from a failed fetch (rendered as 未配置) — refetch once.
                    && cached.get("v").and_then(|v| v.as_i64()) == Some(2);
                if fresh {
                    if let Some(list) = cached.get_mut("providers") {
                        // filter to currently-enabled providers
                        if let Some(arr) = list.as_array_mut() {
                            arr.retain(|p| {
                                p.get("provider")
                                    .and_then(|v| v.as_str())
                                    .map(|id| {
                                        let legacy_visible = s.show_codex_quota
                                            && (quota::QuotaProvider::Codex.id() == id
                                                || quota::QuotaProvider::Claude.id() == id);
                                        legacy_visible || enabled.iter().any(|e| e.id() == id)
                                    })
                                    .unwrap_or(false)
                            });
                        }
                        return cached;
                    }
                }
            }
        }
    }

    let fetched = quota::fetch_providers(&enabled);
    // Attach codex/claude windows from their existing services when visible.
    let mut providers: Vec<serde_json::Value> = Vec::new();
    if s.show_codex_quota {
        let q = codex_quota::read();
        if q.available {
            providers.push(serde_json::json!({
                "provider": "codex",
                "displayName": "Codex",
                "status": "available",
                "windows": quota_windows_from_codex(&q),
            }));
        } else {
            // Mirrors quota.rs ProviderQuota: failures still surface with a
            // status/message so the card layer can explain WHY (e.g. "未找到
            // codex 命令") instead of an empty list that renders as 未配置.
            providers.push(serde_json::json!({
                "provider": "codex",
                "displayName": "Codex",
                "status": "unavailable",
                "windows": [],
                "message": q.error,
            }));
        }
        let cq = claude_quota::read();
        if cq.available {
            providers.push(serde_json::json!({
                "provider": "claude",
                "displayName": "Claude Code",
                "status": "available",
                "windows": quota_windows_from_codex(&cq),
            }));
        } else {
            providers.push(serde_json::json!({
                "provider": "claude",
                "displayName": "Claude Code",
                "status": "unavailable",
                "windows": [],
                "message": cq.error,
            }));
        }
    }
    for q in fetched.values() {
        if q.is_available() {
            providers.push(serde_json::to_value(q).unwrap_or_default());
        } else {
            // Include with its status so the settings page can explain; the
            // card layer filters by shouldDisplay.
            providers.push(serde_json::to_value(q).unwrap_or_default());
        }
    }
    let now_secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let payload =
        serde_json::json!({ "v": 2, "fetched_at_secs": now_secs, "providers": providers });
    if let Some(parent) = cache_path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let _ = std::fs::write(
        &cache_path,
        serde_json::to_string_pretty(&payload).unwrap_or_default(),
    );
    payload
}

fn quota_windows_from_codex(q: &codex_quota::CodexQuotaSnapshot) -> Vec<serde_json::Value> {
    let mut out = Vec::new();
    if let Some(p) = q.seven_day_used_percent {
        out.push(serde_json::json!({
            "kind": "seven_day",
            "title": "7 天",
            "used_percent": p,
            "resets_at": q.seven_day_resets_at,
        }));
    }
    if let Some(p) = q.five_hour_used_percent {
        out.push(serde_json::json!({
            "kind": "five_hour",
            "title": "5 小时",
            "used_percent": p,
            "resets_at": q.five_hour_resets_at,
        }));
    }
    out
}

#[tauri::command]
fn read_cursor_code_signal() -> serde_json::Value {
    match cursor_usage::read_code_signal() {
        Ok(sig) => serde_json::json!({ "ok": true, "signal": sig }),
        Err(e) => serde_json::json!({ "ok": false, "error": e }),
    }
}

/// Refresh official Cursor usage now (15-min TTL inside the service is
/// skipped when force). Called by run_refresh on its cadence too.
#[tauri::command]
fn refresh_cursor_usage(_force: bool) -> serde_json::Value {
    let s = settings::load();
    if !s.cursor_quota_enabled {
        return serde_json::json!({ "ok": false, "reason": "disabled" });
    }
    match cursor_usage::refresh(s.history_days) {
        Ok(cache) => serde_json::json!({ "ok": true, "days": cache.days.len() }),
        Err(e) => serde_json::json!({ "ok": false, "error": e }),
    }
}

/// The running app version (compile-time), for the About card before any
/// update check has run.
/// Sidebar GitHub row (opencodex pattern): repo info + star via local gh.
#[tauri::command]
fn github_repo_info() -> github::RepoInfo {
    github::repo_info()
}

#[tauri::command]
fn github_star_state() -> github::StarState {
    github::star_state()
}

#[tauri::command]
fn github_star() -> serde_json::Value {
    let (ok, state) = github::star();
    serde_json::json!({ "ok": ok, "state": state })
}

#[tauri::command]
fn github_repo_url() -> String {
    github::REPO_URL.to_string()
}

#[tauri::command]
fn app_version() -> String {
    env!("CARGO_PKG_VERSION").to_string()
}

/// Open a URL in the user's default browser (used by the update badge / tray
/// item and the rank-card shortcuts). Requires the `shell:allow-open`
/// permission, already granted in capabilities/default.json.
#[tauri::command]
fn open_release_page(app: tauri::AppHandle, url: String) {
    // `open` is deprecated in favor of tauri-plugin-opener, but switching plugins
    // would add a dependency for a one-line feature. Keep it until the plugin is
    // removed or the API hard-breaks.
    #[allow(deprecated)]
    let _ = app.shell().open(url, None);
}

/// Download + silently install + restart to the latest release. Triggered by
/// the update dialog's "安装并重启" button.
///
/// The frontend passes the asset metadata it received from `check_for_update`
/// (so we don't re-hit the API). Progress is streamed back via the
/// `update-download-progress` event; on completion this command never returns
/// (the process exits so the installer can replace the exe).
#[tauri::command]
fn download_and_install_update(
    app: tauri::AppHandle,
    asset_url: String,
    asset_name: String,
    asset_size: u64,
    version: String,
) {
    std::thread::spawn(move || {
        // Clear any "skipped" marker for this version now that the user is
        // actively installing it.
        {
            let mut s = settings::load();
            if s.skipped_update_version.as_deref() == Some(version.as_str()) {
                s.skipped_update_version = None;
                let _ = settings::save(&s);
            }
        }
        // Resolve the installed exe path the NSIS installer writes to
        // (installMode: currentUser → %LOCALAPPDATA%\TokenStep\tokenstep.exe).
        // The relaunch helper starts this path after the silent install.
        let installed_exe = installed_exe_path();
        update::run_self_update(
            &asset_url,
            &asset_name,
            asset_size,
            &version,
            &installed_exe,
            |p| {
                let _ = app.emit("update-download-progress", &p);
            },
        );
        // On success run_self_update exits the process and never reaches here.
        // If it returned, the download failed — tell the frontend so it can
        // show a retry button.
        let _ = app.emit("update-download-error", ());
    });
}

/// Record that the user wants to skip a specific version. The next
/// `check_for_update` will report no update until an even newer release appears.
#[tauri::command]
fn skip_update_version(version: String) {
    let mut s = settings::load();
    s.skipped_update_version = Some(version);
    let _ = settings::save(&s);
}

/// Clear any previously-skipped version (a "reset" button on the settings card).
#[tauri::command]
fn reset_skipped_update() {
    let mut s = settings::load();
    s.skipped_update_version = None;
    let _ = settings::save(&s);
}

/// Run a single collect pass on a background thread, then refresh shared state.
fn run_refresh(app: &tauri::AppHandle) {
    let app = app.clone();
    // Don't pile up overlapping collect passes.
    // (The timer interval is minutes, so contention is unlikely, but guard anyway.)
    let app_state: tauri::State<'_, Arc<AppState>> = app.state();
    {
        let mut refreshing = app_state.refreshing.lock();
        if *refreshing {
            return;
        }
        *refreshing = true;
    }
    // Emit a refresh-started event so the UI can show the spinner.
    let _ = app.emit("refresh-started", ());

    std::thread::spawn(move || {
        // Freshness: mark the collection attempt before it runs (G-V1).
        let mut fresh = freshness::FreshnessState::load();
        fresh.collection.attempting(freshness::now_iso());
        fresh.save();
        // Official Cursor usage refresh on the quota cadence (15 min), then
        // the ledger collect.
        {
            static LAST_CURSOR_REFRESH: std::sync::atomic::AtomicU64 =
                std::sync::atomic::AtomicU64::new(0);
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0);
            let last = LAST_CURSOR_REFRESH.load(std::sync::atomic::Ordering::Relaxed);
            let s = settings::load();
            if s.cursor_quota_enabled && now.saturating_sub(last) >= 15 * 60 {
                LAST_CURSOR_REFRESH.store(now, std::sync::atomic::Ordering::Relaxed);
                let _ = cursor_usage::refresh(s.history_days);
            }
        }
        let snapshot = {
            let settings = settings::load();
            collector::collect(
                settings.show_experimental_agent_sources,
                settings.experimental_agent_sources.as_ref(),
            )
        };
        // Official Cursor usage overlay (upstream v0.2.1): merge cached
        // official events into the ledger snapshot when the toggle is on.
        let mut snapshot = snapshot;
        if settings::load().cursor_quota_enabled {
            let cache = cursor_usage::read_cache();
            if cache.days.iter().any(|d| d.total_tokens > 0) {
                snapshot = cursor_usage::merge(snapshot, &cache.days);
            }
        }
        // Record success (failures keep the attempt timestamp; the Windows
        // collector degrades per-source instead of erroring wholesale).
        {
            let mut fresh = freshness::FreshnessState::load();
            fresh.collection.succeeding(freshness::now_iso());
            fresh.save();
        }
        // Check for Codex accounting recalibration: if the snapshot's Codex
        // source has a revision below current, write the recalibration notice
        // marker so the UI shows the green banner.
        if let Some(codex) = snapshot.sources.get("Codex") {
            let stored_rev = codex
                .accounting_revision
                .unwrap_or(collector::LEGACY_CODEX_ACCOUNTING_REVISION);
            if stored_rev < collector::CODEX_ACCOUNTING_REVISION && codex.records.unwrap_or(0) > 0 {
                let marker = paths::usage_recalibration_notice_marker();
                if let Some(parent) = marker.parent() {
                    let _ = std::fs::create_dir_all(parent);
                }
                let _ = std::fs::write(&marker, collector::CODEX_ACCOUNTING_REVISION.to_string());
            }
        }
        let state: tauri::State<'_, Arc<AppState>> = app.state();
        *state.snapshot.lock() = Some(snapshot.clone());
        *state.last_error.lock() = None;
        *state.refreshing.lock() = false;
        if let Some(window) = app.get_webview_window("dashboard") {
            let _ = window.emit("snapshot-updated", &snapshot);
        }
        let _ = app.emit("refresh-finished", ());
        // Re-render the tray icon with today's progress.
        let (tokens, progress) = today_progress(state.inner());
        render_tray_icon(&app, tokens, progress, false);
        // Low-quota reminder (0.1.13 T9): when an enabled provider's lowest
        // remaining window drops below 20%, surface it in the tray tooltip —
        // visible without opening the window, no new dependencies.
        let low = quota::low_quota_warning();
        if !low.is_empty() {
            if let Some(tray) = app.tray_by_id("tokenstep-tray") {
                let _ = tray.set_tooltip(Some(format!("⚠ {}", low)));
            }
        }
    });
}

/// Trae browser sign-in (0.1.13 T6): opens the authorization page with a
/// loopback callback listener; blocks up to 240s waiting for the redirect,
/// then persists the returned JWT pair (DPAPI registry).
#[tauri::command]
fn trae_signin(app: tauri::AppHandle, provider: String) -> Result<serde_json::Value, String> {
    let p = match provider.as_str() {
        "trae_cn" => trae::TraeProvider::CN,
        "trae" => trae::TraeProvider::Intl,
        _ => return Err("unknown provider".into()),
    };
    let listener =
        std::net::TcpListener::bind("127.0.0.1:0").map_err(|e| format!("回环端口监听失败：{e}"))?;
    let port = listener
        .local_addr()
        .map_err(|e| format!("回环端口读取失败：{e}"))?
        .port();
    let url = trae::authorization_url(p, port);
    // `open` deprecated in favor of tauri-plugin-opener (same rationale as
    // the update-check call site); keep shell to avoid a new plugin dep.
    #[allow(deprecated)]
    app.shell()
        .open(url, None)
        .map_err(|e| format!("无法打开浏览器：{e:?}"))?;
    let (access, refresh) = trae::wait_loopback_callback(&listener, 240)?;
    trae::save_credentials_pub(p, &access, &refresh);
    Ok(serde_json::json!({ "ok": true, "provider": provider }))
}

/// Trae login state for the settings page.
#[tauri::command]
fn trae_login_state(provider: String) -> serde_json::Value {
    let p = match provider.as_str() {
        "trae_cn" => trae::TraeProvider::CN,
        "trae" => trae::TraeProvider::Intl,
        _ => return serde_json::json!({ "loggedIn": false }),
    };
    let (access, refresh) = trae::load_credentials_pub(p);
    serde_json::json!({ "loggedIn": !access.is_empty() || !refresh.is_empty() })
}

#[tauri::command]
fn refresh(app: tauri::AppHandle) {
    run_refresh(&app);
}

/// Update the tray icon (dynamic progress ring) + tooltip after a collection.
///
/// Update the tray icon (dynamic progress ring) + tooltip after a collection.
/// Uses the `png` crate for encoding (the hand-written DEFLATE was rejected).
/// Initial startup shows the static logo; this replaces it once data is ready.
fn render_tray_icon(app: &tauri::AppHandle, tokens: i64, progress: f64, refreshing: bool) {
    let Some(tray) = app.tray_by_id("tokenstep-tray") else {
        return;
    };
    let png = render_progress_ring_png(progress, refreshing);
    let _ = tray.set_icon(Some(tauri::image::Image::new(&png, TRAY_SIZE, TRAY_SIZE)));

    let pct = (progress.clamp(0.0, 1.0) * 100.0).round() as i64;
    let lang = settings::load().language;
    let today_lbl = tray_text("tip_today", &lang);
    let status = if refreshing {
        tray_text("tip_syncing", &lang)
    } else {
        ""
    };
    let _ = tray.set_tooltip(Some(format!(
        "TokenStep — {} {} ({}){}",
        today_lbl,
        human_tokens(tokens),
        pct,
        status
    )));
}

const TRAY_SIZE: u32 = 32;

/// Rasterize a progress-ring tray icon (32x32 RGBA) and encode it as a
/// standards-compliant PNG via the `png` crate. Design mirrors the macOS
/// StatusBarIconRenderer: grey track ring + green arc sweeping clockwise from
/// the top, + a center dot (grey while refreshing).
fn render_progress_ring_png(progress: f64, refreshing: bool) -> Vec<u8> {
    let s = TRAY_SIZE as usize;
    let mut rgba = vec![0u8; s * s * 4]; // fully transparent

    let cx = s as f64 / 2.0;
    let cy = s as f64 / 2.0;
    let radius = s as f64 * 0.32;
    let lw = s as f64 * 0.11;
    let p = progress.clamp(0.0, 1.0);

    let track = [180u8, 180, 180, 230];
    let green = [45u8, 164, 78, 255];
    let dot_col = if refreshing {
        [150u8, 150, 150, 200]
    } else {
        [45u8, 164, 78, 255]
    };

    for y in 0..s {
        for x in 0..s {
            let xf = x as f64 + 0.5;
            let yf = y as f64 + 0.5;
            let dx = xf - cx;
            let dy = yf - cy;
            let dist = (dx * dx + dy * dy).sqrt();
            let i = (y * s + x) * 4;

            if (dist - radius).abs() <= lw / 2.0 {
                let angle = (dy.atan2(dx).to_degrees() + 90.0 + 360.0) % 360.0;
                let sweep = p * 360.0;
                let col = if angle <= sweep { green } else { track };
                rgba[i..i + 4].copy_from_slice(&col);
            }
            let dot_r = s as f64 * 0.085;
            if dist <= dot_r {
                rgba[i..i + 4].copy_from_slice(&dot_col);
            }
        }
    }

    // Encode with the standard `png` crate (compliant DEFLATE) — NOT a
    // hand-written encoder, which produced PNGs the image crate rejected.
    let mut out = Vec::with_capacity(4096);
    let mut encoder = png::Encoder::new(&mut out, TRAY_SIZE, TRAY_SIZE);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    let mut writer = encoder.write_header().expect("png header");
    writer.write_image_data(&rgba).expect("png encode");
    writer.finish().expect("png finish");
    out
}

/// Compact Chinese-style token formatting for the tooltip (万 / 亿).
fn human_tokens(tokens: i64) -> String {
    let v = tokens as f64;
    if v >= 100_000_000.0 {
        format!("{:.2}亿", v / 100_000_000.0)
    } else if v >= 10_000.0 {
        format!("{:.1}万", v / 10_000.0)
    } else {
        format!("{}", tokens)
    }
}

// Brand logo, embedded at compile time from icons/128x128.png (used for the
// window icon / about page; the tray uses a dynamic progress ring instead).
#[allow(dead_code)]
const LOGO_PNG: &[u8] = include_bytes!("../icons/128x128.png");

/// Recompute today's tokens/progress from the cached snapshot + settings.
fn today_progress(state: &Arc<AppState>) -> (i64, f64) {
    let snapshot = state
        .snapshot
        .lock()
        .clone()
        .unwrap_or_else(UsageSnapshot::empty);
    let settings = settings::load();
    let tz = chrono::FixedOffset::east_opt(8 * 3600).expect("valid offset");
    let today_key = chrono::Utc::now()
        .with_timezone(&tz)
        .format("%Y-%m-%d")
        .to_string();
    let today = snapshot
        .daily
        .iter()
        .rev()
        .find(|d| d.date == today_key)
        .or_else(|| snapshot.daily.last());
    let tokens = today.map(|d| d.total_tokens).unwrap_or(0);
    let goal = settings.daily_goal_tokens.max(1);
    let progress = tokens as f64 / goal as f64;
    (tokens, progress)
}

/// The absolute path the NSIS installer writes the new exe to.
///
/// `installMode: "currentUser"` (tauri.conf.json) installs to
/// `%LOCALAPPDATA%\<productName>\tokenstep.exe`. This is the path the update
/// relaunch helper must start once the silent install finishes.
///
/// Falls back to the currently-running exe's path if LOCALAPPDATA is unset
/// (e.g. running from a portable copy), so the helper still has a target.
fn installed_exe_path() -> std::path::PathBuf {
    if let Some(local) = std::env::var_os("LOCALAPPDATA") {
        let mut p = std::path::PathBuf::from(local);
        p.push("TokenStep");
        p.push("tokenstep.exe");
        if p.exists() {
            return p;
        }
    }
    // Fallback: the running exe (portable / dev). The installer may not write
    // here, but it's the best guess and the user can still relaunch manually.
    std::env::current_exe().unwrap_or_else(|_| std::path::PathBuf::from("tokenstep.exe"))
}

/// Localized text for the tray menu + tooltip. Rust can't read the JS i18n
/// table, so we keep a tiny mirror here for the 4 menu items + app name +
/// tooltip fragments.
/// Keys: "open", "refresh", "check_update", "quit", "app_name",
///       "tip_today" (e.g. "今日"), "tip_syncing" (e.g. "（同步中）").
fn tray_text(key: &str, lang: &str) -> &'static str {
    // zhHant falls back to zhHans text where it matches, differing only where
    // needed (they're nearly identical for these short labels).
    match (lang, key) {
        ("en", "open") => "Open Dashboard",
        ("en", "refresh") => "Refresh Now",
        ("en", "check_update") => "Check for Updates",
        ("en", "quit") => "Quit TokenStep",
        ("en", "app_name") => "TokenStep",
        ("en", "tip_today") => "Today",
        ("en", "tip_syncing") => " (syncing)",
        ("zhHant", "open") => "開啟儀表板",
        ("zhHant", "refresh") => "立即重新整理",
        ("zhHant", "check_update") => "檢查更新",
        ("zhHant", "quit") => "結束 TokenStep",
        ("zhHant", "app_name") => "TokenStep",
        ("zhHant", "tip_today") => "今日",
        ("zhHant", "tip_syncing") => "（同步中）",
        // zhHans (default) + any unrecognized lang
        (_, "open") => "打开仪表盘",
        (_, "refresh") => "立即刷新",
        (_, "check_update") => "检查更新",
        (_, "quit") => "退出 TokenStep",
        (_, "app_name") => "TokenStep",
        (_, "tip_today") => "今日",
        (_, "tip_syncing") => "（同步中）",
        _ => "",
    }
}

/// Rebuild the tray menu labels from the persisted language setting. Called on
/// startup and whenever `set_language` changes the setting.
fn rebuild_tray_menu(app: &tauri::AppHandle) {
    let lang = settings::load().language;
    let set = |id: &str, text: &str| {
        if let Some(item) = app.menu().and_then(|m| m.get(id)) {
            if let Some(mi) = item.as_menuitem() {
                let _ = mi.set_text(text);
            }
        }
    };
    set("open", tray_text("open", &lang));
    set("refresh", tray_text("refresh", &lang));
    set("check-update", tray_text("check_update", &lang));
    set("quit", tray_text("quit", &lang));
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .plugin(tauri_plugin_shell::init())
        .plugin(tauri_plugin_dialog::init())
        .manage(Arc::new(AppState::default()))
        .setup(|app| {
            // Load settings + run an initial collect so the UI has data.
            let state: tauri::State<'_, Arc<AppState>> = app.state();
            let initial_settings = settings::load();
            let lang = initial_settings.language.clone();
            *state.settings.lock() = initial_settings;

            // Build the tray menu in the user's saved language.
            let open =
                MenuItem::with_id(app, "open", tray_text("open", &lang), true, None::<&str>)?;
            let refresh_item = MenuItem::with_id(
                app,
                "refresh",
                tray_text("refresh", &lang),
                true,
                None::<&str>,
            )?;
            let sep1 = PredefinedMenuItem::separator(app)?;
            let check_update_item = MenuItem::with_id(
                app,
                "check-update",
                tray_text("check_update", &lang),
                true,
                None::<&str>,
            )?;
            let quit =
                MenuItem::with_id(app, "quit", tray_text("quit", &lang), true, None::<&str>)?;
            let menu = Menu::with_items(
                app,
                &[&open, &refresh_item, &sep1, &check_update_item, &quit],
            )?;

            // Tray icon: the bundled app icon (proven to display reliably on
            // Windows). Runtime set_icon with a dynamic ring was unreliable, so
            // we keep the static logo and surface progress via the tooltip.
            let icon = app
                .default_window_icon()
                .cloned()
                .unwrap_or_else(|| tauri::image::Image::new(LOGO_PNG, 128, 128));
            let _tray = TrayIconBuilder::with_id("tokenstep-tray")
                .icon(icon)
                .tooltip("TokenStep")
                .menu(&menu)
                .show_menu_on_left_click(false)
                .on_menu_event(|app, event| match event.id.as_ref() {
                    "open" => {
                        show_dashboard(app);
                    }
                    "refresh" => {
                        run_refresh(app);
                    }
                    "check-update" => {
                        check_update_from_menu(app);
                    }
                    "quit" => {
                        app.exit(0);
                    }
                    _ => {}
                })
                .on_tray_icon_event(|tray, event| {
                    if let TrayIconEvent::Click {
                        button: MouseButton::Left,
                        button_state: MouseButtonState::Up,
                        ..
                    } = event
                    {
                        let app = tray.app_handle();
                        show_dashboard(app);
                    }
                })
                .build(app)?;

            // Kick off the first collection + render the real tray icon.
            run_refresh(app.handle());

            // Background update check (startup). Mirrors macOS UpdateService:
            // probe GitHub once on launch; on a hit, emit an event the UI
            // listens for. Failures are swallowed inside update::check().
            let app_handle = app.handle().clone();
            std::thread::spawn(move || {
                let result = update::check();
                if result.has_update {
                    let _ = app_handle.emit("update-available", &result);
                    // Reflect the finding in the tray menu label, so users who
                    // never open the dashboard still see the new version.
                    if let Some(item) = app_handle.menu().and_then(|m| m.get("check-update")) {
                        if let Some(mi) = item.as_menuitem() {
                            let _ = mi.set_text(format!("发现新版本 v{} →", result.latest_version));
                        }
                    }
                }
            });

            // Background refresh timer (v0.2.0 energy policy): the effective
            // interval never drops below the power-source floor — AC 15 min,
            // battery/battery-saver 30 min — even if the user requests faster.
            // A visible dashboard window counts as foreground: tick at the
            // user's interval capped at 60s so the open window stays live.
            let app_handle = app.handle().clone();
            std::thread::spawn(move || loop {
                let requested = settings::load().refresh_interval_seconds;
                if requested <= 0 {
                    // Refresh disabled: idle-poll cheaply until re-enabled.
                    std::thread::sleep(std::time::Duration::from_secs(60));
                    continue;
                }
                let foreground = app_handle
                    .get_webview_window("dashboard")
                    .map(|w| w.is_visible().unwrap_or(false))
                    .unwrap_or(false);
                let sleep_secs = if foreground {
                    energy::foreground_tick_interval(requested)
                } else {
                    energy::background_interval(requested, energy::power_source())
                };
                std::thread::sleep(std::time::Duration::from_secs(sleep_secs as u64));
                if settings::load().refresh_interval_seconds > 0 {
                    run_refresh(&app_handle);
                    let st: tauri::State<'_, Arc<AppState>> = app_handle.state();
                    let (tokens, progress) = today_progress(st.inner());
                    render_tray_icon(&app_handle, tokens, progress, false);
                }
            });

            Ok(())
        })
        .on_window_event(|window, event| {
            // Respect the "close to tray" setting: if true, hide the window
            // (app keeps running in the tray); if false, actually close/quit.
            if let tauri::WindowEvent::CloseRequested { api, .. } = event {
                let close_to_tray = settings::load().close_to_tray;
                if close_to_tray {
                    let _ = window.hide();
                    api.prevent_close();
                }
                // else: let the window close normally → app exits (no tray
                // window left). The tray icon itself stays until process exit.
            }
            // Upstream refreshForForeground (EnergyRefreshPolicy): when the
            // dashboard regains focus/visibility after sitting in the tray on
            // the slow background cadence (AC 15 min / battery 30 min floor),
            // refresh immediately if the snapshot is older than the requested
            // interval — otherwise the freshness badge would show
            // "同步失败" (stale) for up to a full tick after reopening.
            let foreground_now = matches!(event, tauri::WindowEvent::Focused(true));
            if foreground_now {
                let app = window.app_handle();
                let state: tauri::State<'_, Arc<AppState>> = app.state();
                if !*state.refreshing.lock() {
                    let requested = settings::load().refresh_interval_seconds.max(1);
                    let now_epoch = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|d| d.as_secs() as i64)
                        .unwrap_or(0);
                    let last_generated = state
                        .snapshot
                        .lock()
                        .as_ref()
                        .and_then(|s| s.generated_at.as_deref())
                        .and_then(freshness::iso_to_epoch);
                    if energy::should_refresh_for_foreground(
                        last_generated,
                        None,
                        requested,
                        now_epoch,
                    ) {
                        run_refresh(app);
                    }
                }
            }
        })
        .invoke_handler(tauri::generate_handler![
            get_snapshot,
            get_settings,
            set_daily_goal,
            set_refresh_interval,
            set_close_to_tray,
            set_autostart,
            reset_settings,
            set_auto_update_enabled,
            set_ask_before_downloading_updates,
            set_require_verified_updates,
            set_experimental_agent_sources,
            get_recalibration_notice,
            dismiss_recalibration_notice,
            set_theme,
            set_language,
            set_show_codex_quota,
            save_screenshot,
            set_screenshot_dir,
            pick_folder,
            check_for_update,
            check_for_update_manual,
            set_odyssey_chapter,
            set_skin_motion_mode,
            open_release_page,
            download_and_install_update,
            skip_update_version,
            reset_skipped_update,
            is_refreshing,
            read_codex_quota,
            read_claude_quota,
            read_token_rank,
            set_agent_work_rank_visibility,
            app_version,
            github_repo_info,
            set_cursor_quota_enabled,
            set_cursor_code_signal_enabled,
            set_quota_provider_enabled,
            save_quota_secret,
            clear_quota_secret,
            has_quota_secret,
            read_quota_providers,
            read_cursor_code_signal,
            refresh_cursor_usage,
            trae_signin,
            trae_login_state,
            github_star_state,
            github_star,
            github_repo_url,
            agent_source_detection,
            set_experimental_agent_source,
            get_freshness,
            refresh,
        ])
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}

/// Public shim used by the `check` example to run a collection pass without
/// booting the full Tauri app.
/// Public shim for the cursor_diag example: the decrypted credential.
pub fn cursor_credential_for_check() -> Option<crate::cursor_usage::CursorCredential> {
    crate::cursor_usage::read_credential()
}

/// Public shim for the cursor_diag example: the system HTTP(S) proxy, if any.
pub fn system_proxy_for_check() -> Option<String> {
    net::system_proxy()
}

pub fn collect_for_check() -> models::UsageSnapshot {
    collector::collect(false, None)
}

/// Public shim used by the `quota_diag` example: runs the codex/claude quota
/// readers end-to-end (binary discovery included) without booting the app.
/// Public shim for diagnostics: run the cursor usage refresh for real.
pub fn cursor_refresh_for_check(days: i64) -> serde_json::Value {
    match crate::cursor_usage::refresh(days) {
        Ok(cache) => {
            serde_json::json!({ "ok": true, "days": cache.days.len(), "total": cache.days.iter().map(|d| d.total_tokens).sum::<i64>() })
        }
        Err(e) => serde_json::json!({ "ok": false, "error": e }),
    }
}

pub fn quota_diag_for_check() -> serde_json::Value {
    let q = codex_quota::read();
    let cq = claude_quota::read();
    let ag = quota::fetch_antigravity();
    serde_json::json!({ "codex": q, "claude": cq, "antigravity": ag })
}

/// TEMP-DIAG: decrypt the cockpit credential and report its structure
/// (values masked) to debug the antigravity quota chain.
pub fn antigravity_cred_probe() -> serde_json::Value {
    use rusqlite::OpenFlags;
    let db = crate::paths::antigravity_secret_db();
    let conn = match rusqlite::Connection::open_with_flags(&db, OpenFlags::SQLITE_OPEN_READ_ONLY) {
        Ok(c) => c,
        Err(e) => return serde_json::json!({ "open_error": e.to_string() }),
    };
    let Ok(mut stmt) =
        conn.prepare("select key, length(value) from ItemTable where key like '%autoTrigger%'")
    else {
        return serde_json::json!({ "rows": 0 });
    };
    let rows: Vec<(String, i64)> = stmt
        .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))
        .map(|rows| rows.filter_map(|r| r.ok()).collect())
        .unwrap_or_default();
    let mut out = serde_json::json!({ "rows": rows.len() });
    if let Some((key, _)) = rows.first() {
        let raw_value: String = conn
            .query_row("select value from ItemTable where key = ?1", [key], |r| {
                r.get(0)
            })
            .unwrap_or_default();
        out["value_len"] = serde_json::json!(raw_value.len());
        let cipher = serde_json::from_str::<serde_json::Value>(&raw_value)
            .ok()
            .and_then(|v| {
                let bytes: Option<Vec<u8>> = v
                    .get("data")?
                    .as_array()?
                    .iter()
                    .map(|b| b.as_u64().map(|n| n as u8))
                    .collect::<Option<Vec<u8>>>();
                bytes
            });
        match cipher {
            Some(data) => {
                out["cipher_len"] = serde_json::json!(data.len());
                out["head_hex"] = serde_json::json!(data
                    .iter()
                    .take(6)
                    .map(|b| format!("{b:02x}"))
                    .collect::<String>());
                match cursor_safe::decrypt_v10_with_antigravity(&data) {
                    Some(plain) => {
                        out["plain_len"] = serde_json::json!(plain.len());
                        let v: serde_json::Value =
                            serde_json::from_str(&plain).unwrap_or(serde_json::Value::Null);
                        match &v {
                            serde_json::Value::Object(m) => {
                                let mut fields = serde_json::Map::new();
                                for (k, val) in m {
                                    let masked = matches!(
                                        k.to_lowercase().as_str(),
                                        "accesstoken" | "refreshtoken" | "clientsecret" | "idtoken"
                                    );
                                    fields.insert(
                                        k.clone(),
                                        serde_json::json!(if masked {
                                            format!(
                                                "<masked {}>",
                                                val.as_str().map(|s| s.len()).unwrap_or(0)
                                            )
                                        } else {
                                            val.to_string().chars().take(60).collect::<String>()
                                        }),
                                    );
                                }
                                out["fields"] = serde_json::Value::Object(fields);
                            }
                            other => {
                                out["plaintext_kind"] = serde_json::json!(other
                                    .to_string()
                                    .chars()
                                    .take(60)
                                    .collect::<String>())
                            }
                        }
                    }
                    None => out["decrypt"] = serde_json::json!("FAILED"),
                }
            }
            None => out["cipher"] = serde_json::json!("no Buffer data"),
        }
    }
    out
}

/// Tray-menu "检查更新" handler. Runs the check off the UI thread, then:
/// - on a hit: updates the menu label and opens the dashboard so the update
///   dialog can present the download/install flow (no longer jumps to a
///   browser — the in-app dialog handles everything);
/// - on no update: flashes the label to "已是最新版" briefly, then reverts.
///
/// Menu label edits require finding the item via the app's menu; the menu was
/// built with `Menu::with_items` and the item carries id "check-update".
fn check_update_from_menu(app: &tauri::AppHandle) {
    let app_handle = app.clone();
    std::thread::spawn(move || {
        let result = update::check();
        if let Some(item) = app_handle.menu().and_then(|m| m.get("check-update")) {
            if let Some(mi) = item.as_menuitem() {
                if result.has_update {
                    let _ = mi.set_text(format!("发现新版本 v{} →", result.latest_version));
                    // Bring the dashboard forward so the user sees the update
                    // dialog instead of a browser tab.
                    show_dashboard(&app_handle);
                    // Notify the dashboard so it pops the update dialog + badge.
                    let _ = app_handle.emit("update-available", &result);
                } else {
                    let _ = mi.set_text("已是最新版");
                    // Revert the label after a moment so the next open isn't stale.
                    let app2 = app_handle.clone();
                    std::thread::spawn(move || {
                        std::thread::sleep(std::time::Duration::from_secs(3));
                        if let Some(item) = app2.menu().and_then(|m| m.get("check-update")) {
                            if let Some(mi) = item.as_menuitem() {
                                let _ = mi.set_text("检查更新");
                            }
                        }
                    });
                }
            }
        }
    });
}

/// Show (or create) the dashboard window.
fn show_dashboard(app: &tauri::AppHandle) {
    if let Some(window) = app.get_webview_window("dashboard") {
        let _ = window.show();
        let _ = window.set_focus();
    } else {
        let _ = WebviewWindowBuilder::new(
            app,
            "dashboard",
            tauri::WebviewUrl::App("dashboard/index.html".into()),
        )
        .title("TokenStep")
        .inner_size(1080.0, 740.0)
        .min_inner_size(880.0, 600.0)
        .center()
        .build();
    }
}
