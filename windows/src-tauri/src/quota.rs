//! Unified quota system — a port of upstream v0.2.2 QuotaModels +
//! GLM/Kimi/Grok quota services + QuotaRefreshCoordinator.
//!
//! Card rule (v0.2.1): `should_display = is_available` — an unconfigured or
//! failed provider renders NOTHING, never 0%. Failures keep the last value.

use crate::net;
use base64::Engine as _;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QuotaProvider {
    Codex,
    Claude,
    Cursor,
    Glm,
    Kimi,
    Grok,
    WorkBuddy,
    Antigravity,
    TraeCN,
    Trae,
}

impl QuotaProvider {
    pub fn id(&self) -> &'static str {
        match self {
            QuotaProvider::Codex => "codex",
            QuotaProvider::Claude => "claude",
            QuotaProvider::Cursor => "cursor",
            QuotaProvider::Glm => "glm",
            QuotaProvider::Kimi => "kimi",
            QuotaProvider::Grok => "grok",
            QuotaProvider::WorkBuddy => "work_buddy",
            QuotaProvider::Antigravity => "antigravity",
            QuotaProvider::TraeCN => "trae_cn",
            QuotaProvider::Trae => "trae",
        }
    }
    #[allow(dead_code)] // upstream-parity API (settings + tray surfaces)
    pub fn display_name(&self) -> &'static str {
        match self {
            QuotaProvider::Codex => "Codex",
            QuotaProvider::Claude => "Claude Code",
            QuotaProvider::Cursor => "Cursor",
            QuotaProvider::Glm => "GLM",
            QuotaProvider::Kimi => "Kimi",
            QuotaProvider::Grok => "Grok",
            QuotaProvider::WorkBuddy => "WorkBuddy",
            QuotaProvider::Antigravity => "Antigravity",
            QuotaProvider::TraeCN => "Trae CN",
            QuotaProvider::Trae => "Trae",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QuotaWindowKind {
    FiveHour,
    SevenDay,
    Session,
    Weekly,
    MonthlyCredits,
    TokenWindow,
    Spend,
    CursorModels,
    OtherModels,
}

impl QuotaWindowKind {
    #[allow(dead_code)] // upstream-parity API (quota card headers)
    pub fn title(&self) -> &'static str {
        use QuotaWindowKind::*;
        match self {
            FiveHour => "5 小时",
            SevenDay => "7 天",
            Session => "会话",
            Weekly => "本周",
            MonthlyCredits => "本月额度",
            TokenWindow => "Token 窗",
            Spend => "花费",
            CursorModels => "Cursor 模型",
            OtherModels => "其他模型",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QuotaStatus {
    Available,
    Unavailable,
    NotLoggedIn,
    WrongKeyType,
    NeedsLogin,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QuotaWindow {
    pub kind: QuotaWindowKind,
    #[serde(default)]
    pub used_percent: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remaining: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resets_at: Option<String>,
}

impl QuotaWindow {
    /// Upstream `remainingPercent`: remaining/total*100 when total>0, else
    /// 100 - used, clamped to 0-100.
    #[allow(dead_code)] // upstream-parity API (T9 low-quota reminder path)
    pub fn remaining_percent(&self) -> f64 {
        let v = if self.total.unwrap_or(0.0) > 0.0 {
            self.remaining.unwrap_or(0.0) / self.total.unwrap() * 100.0
        } else {
            100.0 - self.used_percent
        };
        v.clamp(0.0, 100.0)
    }
    #[allow(dead_code)] // upstream-parity API (T9 low-quota reminder path)
    pub fn is_low(&self) -> bool {
        self.remaining_percent() < 20.0
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProviderQuota {
    pub provider: QuotaProvider,
    pub windows: Vec<QuotaWindow>,
    pub status: QuotaStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

impl ProviderQuota {
    pub fn is_available(&self) -> bool {
        self.status == QuotaStatus::Available && !self.windows.is_empty()
    }
    #[allow(dead_code)] // upstream-parity API (card-layer filter)
    pub fn should_display(&self) -> bool {
        self.is_available()
    }
    #[allow(dead_code)] // upstream-parity API (T9 low-quota reminder path)
    pub fn lowest_remaining_percent(&self) -> Option<f64> {
        self.windows
            .iter()
            .map(|w| w.remaining_percent())
            .reduce(f64::min)
    }
    #[allow(dead_code)] // upstream-parity API (T9 low-quota reminder path)
    pub fn is_low(&self) -> bool {
        self.windows.iter().any(|w| w.is_low())
    }
}

// ── credential storage (Windows Credential Manager ≈ macOS Keychain) ─────

mod secrets {
    use winreg::enums::*;
    use winreg::RegKey;

    // A lightweight stand-in for the Keychain: DPAPI isn't wired here, so the
    // token lives in HKCU under a dedicated app subkey. Scope-local, per-user,
    // not roamable — acceptable for opt-in quota probes.
    const BASE: &str = r"Software\TokenStep\credentials";

    pub fn save(account: &str, secret: &str) -> Result<(), String> {
        let k = RegKey::predef(HKEY_CURRENT_USER)
            .create_subkey(BASE)
            .map_err(|e| e.to_string())?
            .0;
        k.set_value(account, &secret).map_err(|e| e.to_string())
    }

    pub fn load(account: &str) -> Option<String> {
        let k = RegKey::predef(HKEY_CURRENT_USER).open_subkey(BASE).ok()?;
        k.get_value(account).ok()
    }

    pub fn clear(account: &str) -> Result<(), String> {
        let k = RegKey::predef(HKEY_CURRENT_USER)
            .open_subkey_with_flags(BASE, KEY_SET_VALUE)
            .map_err(|e| e.to_string())?;
        let _ = k.delete_value(account);
        Ok(())
    }
}

pub fn save_quota_secret(account: &str, secret: &str) -> Result<(), String> {
    // Upstream guards: kimi rejects sk-, grok rejects plain xai- keys.
    if account.starts_with("kimi") && secret.trim().starts_with("sk-") {
        return Err("不要使用开放平台 key（sk- 前缀），需要 OAuth access_token".into());
    }
    if account.starts_with("grok") && secret.trim().starts_with("xai-") {
        return Err("普通 xAI API key 无效，需要 grok login 的会话 token".into());
    }
    secrets::save(account, secret)
}

pub fn load_quota_secret(account: &str) -> Option<String> {
    secrets::load(account)
}

pub fn clear_quota_secret(account: &str) -> Result<(), String> {
    secrets::clear(account)
}

// ── shared JSON helpers (upstream QuotaJSON.percent) ──────────────────────

fn json_number(v: &serde_json::Value, keys: &[&str]) -> Option<f64> {
    for k in keys {
        if let Some(x) = v.get(*k) {
            if let Some(n) = x.as_f64().or_else(|| x.as_i64().map(|i| i as f64)) {
                return Some(n);
            }
            if let Some(s) = x.as_str() {
                if let Ok(n) = s.parse::<f64>() {
                    return Some(n);
                }
            }
        }
    }
    None
}

fn percent_from(v: &serde_json::Value) -> Option<f64> {
    let used = json_number(
        v,
        &[
            "used",
            "usedPercent",
            "used_percent",
            "percentUsed",
            "autoPercentUsed",
            "apiPercentUsed",
        ],
    )?;
    let total = json_number(v, &["total", "totalLimit", "monthlyLimit"]);
    let remaining = json_number(v, &["remaining", "remainingPercent"]);
    if used <= 1.0 && total.is_none() {
        Some((used * 100.0).clamp(0.0, 100.0)) // ratio
    } else if let Some(t) = total.filter(|t| *t > 0.0) {
        Some((used / t * 100.0).clamp(0.0, 100.0))
    } else if used <= 100.0 {
        Some(used.clamp(0.0, 100.0)) // already percent
    } else if let (Some(t), Some(r)) = (total, remaining) {
        Some(((t - r) / t * 100.0).clamp(0.0, 100.0))
    } else {
        Some(0.0)
    }
}

fn http_json(url: &str, headers: &[(&str, String)]) -> Result<serde_json::Value, String> {
    let client = net::blocking_client()
        .user_agent("Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36")
        .timeout(std::time::Duration::from_secs(8))
        .build()
        .map_err(|e| e.to_string())?;
    let mut req = client.get(url).header("Accept", "application/json");
    for (k, v) in headers {
        req = req.header(*k, v);
    }
    let resp = req.send().map_err(|_| "请求失败".to_string())?;
    if !resp.status().is_success() {
        return Err(format!("HTTP {}", resp.status().as_u16()));
    }
    resp.json().map_err(|_| "解析失败".to_string())
}

// ── GLM ───────────────────────────────────────────────────────────────────

fn glm_token() -> Option<String> {
    for key in ["ZAI_API_KEY", "ZHIPUAI_API_KEY", "GLM_API_KEY"] {
        if let Ok(v) = std::env::var(key) {
            if !v.trim().is_empty() {
                return Some(v);
            }
        }
    }
    secrets::load("glm-api-key")
}

pub fn fetch_glm() -> ProviderQuota {
    let provider = QuotaProvider::Glm;
    let Some(token) = glm_token() else {
        return unavailable(
            provider,
            Some("未配置 GLM API Key"),
            QuotaStatus::Unavailable,
        );
    };
    if token.starts_with("payg") || token.starts_with("sk-pay") {
        return unavailable(
            provider,
            Some("当前 key 非订阅计划"),
            QuotaStatus::WrongKeyType,
        );
    }
    let auth = format!("Bearer {}", token);
    let urls = [
        "https://open.bigmodel.cn/api/paas/v4/usage",
        "https://open.bigmodel.cn/api/biz/v1/subscription/usage",
        "https://api.z.ai/api/coding/usage",
    ];
    for url in urls {
        if let Ok(value) = http_json(url, &[("Authorization", auth.clone())]) {
            let data = value.get("data").unwrap_or(&value).clone();
            let mut windows = Vec::new();
            for (keys, kind) in [
                (
                    vec!["token_window", "tokenWindow"],
                    QuotaWindowKind::TokenWindow,
                ),
                (vec!["daily", "day"], QuotaWindowKind::FiveHour),
                (
                    vec!["monthly", "month", "subscription"],
                    QuotaWindowKind::MonthlyCredits,
                ),
            ] {
                for k in &keys {
                    if let Some(node) = data.get(*k) {
                        if let Some(p) = percent_from(node) {
                            windows.push(QuotaWindow {
                                kind,
                                used_percent: p,
                                remaining: json_number(node, &["remaining"]),
                                total: json_number(node, &["total"]),
                                resets_at: None,
                            });
                        }
                        break;
                    }
                }
            }
            if !windows.is_empty() {
                return ProviderQuota {
                    provider,
                    windows,
                    status: QuotaStatus::Available,
                    message: None,
                };
            }
        }
    }
    unavailable(provider, Some("GLM 额度暂不可用"), QuotaStatus::Unavailable)
}

// ── Kimi ──────────────────────────────────────────────────────────────────

fn kimi_token() -> Option<String> {
    // ~/.kimi/{auth,credentials,oauth,config}.json → access_token-ish fields.
    let base = crate::paths::home_dir().join(".kimi");
    for name in ["auth.json", "credentials.json", "oauth.json", "config.json"] {
        let path = base.join(name);
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue;
        };
        let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) else {
            continue;
        };
        for key in ["access_token", "accessToken", "token", "oauth_token"] {
            if let Some(tok) = v.get(key).and_then(|x| x.as_str()) {
                let tok = tok.trim();
                if !tok.is_empty() && !tok.starts_with("sk-") {
                    return Some(tok.to_string());
                }
            }
        }
    }
    secrets::load("kimi-access-token")
}

pub fn fetch_kimi() -> ProviderQuota {
    let provider = QuotaProvider::Kimi;
    let Some(token) = kimi_token() else {
        return unavailable(provider, Some("未登录 Kimi"), QuotaStatus::NotLoggedIn);
    };
    let auth = format!("Bearer {}", token);
    for url in [
        "https://api.kimi.com/coding/usage",
        "https://www.kimi.com/api/coding/usage",
    ] {
        if let Ok(value) = http_json(url, &[("Authorization", auth.clone())]) {
            let data = value.get("data").unwrap_or(&value).clone();
            let mut windows = Vec::new();
            for (keys, kind) in [
                (vec!["session", "session_usage"], QuotaWindowKind::Session),
                (
                    vec!["weekly", "week", "weekly_usage"],
                    QuotaWindowKind::Weekly,
                ),
            ] {
                for k in &keys {
                    if let Some(node) = data.get(*k) {
                        if let Some(p) = percent_from(node) {
                            windows.push(QuotaWindow {
                                kind,
                                used_percent: p,
                                remaining: json_number(node, &["remaining"]),
                                total: json_number(node, &["total"]),
                                resets_at: None,
                            });
                        }
                        break;
                    }
                }
            }
            if windows.is_empty() {
                if let Some(p) = percent_from(&data) {
                    windows.push(QuotaWindow {
                        kind: QuotaWindowKind::Weekly,
                        used_percent: p,
                        remaining: json_number(&data, &["remaining"]),
                        total: json_number(&data, &["total"]),
                        resets_at: None,
                    });
                }
            }
            if !windows.is_empty() {
                return ProviderQuota {
                    provider,
                    windows,
                    status: QuotaStatus::Available,
                    message: None,
                };
            }
        }
    }
    unavailable(
        provider,
        Some("Kimi 额度暂不可用"),
        QuotaStatus::Unavailable,
    )
}

// ── Grok ──────────────────────────────────────────────────────────────────

fn grok_token_and_user() -> Option<(String, String)> {
    if let Some(tok) = secrets::load("grok-access-token") {
        if !tok.trim().is_empty() {
            let user = find_json_user_id(&crate::paths::home_dir().join(".grok").join("auth.json"))
                .unwrap_or_default();
            return Some((tok, user));
        }
    }
    let path = crate::paths::home_dir().join(".grok").join("auth.json");
    let Ok(text) = std::fs::read_to_string(&path) else {
        return None;
    };
    let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) else {
        return None;
    };
    for key in [
        "access_token",
        "accessToken",
        "sessionToken",
        "token",
        "key",
    ] {
        if let Some(tok) = v.get(key).and_then(|x| x.as_str()) {
            let tok = tok.trim();
            let looks_session =
                !tok.starts_with("xai-") && (tok.starts_with("eyJ") || tok.len() >= 40);
            if looks_session {
                let user = find_json_user_id(&path).unwrap_or_default();
                return Some((tok.to_string(), user));
            }
            if tok.starts_with("xai-") {
                return None; // plain xAI key is explicitly rejected
            }
        }
    }
    None
}

fn find_json_user_id(path: &std::path::Path) -> Option<String> {
    let text = std::fs::read_to_string(path).ok()?;
    let v: serde_json::Value = serde_json::from_str(&text).ok()?;
    fn walk(v: &serde_json::Value) -> Option<String> {
        for key in ["user_id", "userId", "principal_id", "principalId"] {
            if let Some(s) = v.get(key).and_then(|x| x.as_str()) {
                if !s.is_empty() {
                    return Some(s.to_string());
                }
            }
        }
        for (_k, child) in v.as_object()? {
            if let Some(found) = walk(child) {
                return Some(found);
            }
        }
        None
    }
    walk(&v)
}

pub fn fetch_grok() -> ProviderQuota {
    let provider = QuotaProvider::Grok;
    let Some((token, user)) = grok_token_and_user() else {
        return unavailable(provider, Some("需要 grok login"), QuotaStatus::NeedsLogin);
    };
    let auth = format!("Bearer {}", token);
    let mut windows: BTreeMap<QuotaWindowKind, QuotaWindow> = BTreeMap::new();
    for url in [
        "https://cli-chat-proxy.grok.com/v1/billing?format=credits",
        "https://cli-chat-proxy.grok.com/v1/billing",
    ] {
        let headers: Vec<(&str, String)> = vec![
            ("Authorization", auth.clone()),
            ("X-XAI-Token-Auth", "xai-grok-cli".to_string()),
            ("x-userid", user.clone()),
        ];
        let Ok(value) = http_json(url, &headers) else {
            continue;
        };
        let data = value.get("data").unwrap_or(&value);
        if let Some(usage) = data.get("creditUsagePercent").and_then(|v| v.as_f64()) {
            let is_weekly = data
                .get("currentPeriod")
                .and_then(|p| p.get("type"))
                .and_then(|t| t.as_str())
                .map(|s| s.to_uppercase().contains("WEEK"))
                .unwrap_or(false);
            let kind = if is_weekly {
                QuotaWindowKind::Weekly
            } else {
                QuotaWindowKind::MonthlyCredits
            };
            windows.insert(
                kind,
                QuotaWindow {
                    kind,
                    used_percent: usage.clamp(0.0, 100.0),
                    remaining: None,
                    total: None,
                    resets_at: None,
                },
            );
        } else if let (Some(used), Some(limit)) = (
            json_number(data, &["used"]),
            json_number(data, &["monthlyLimit"]),
        ) {
            if limit > 0.0 {
                windows.insert(
                    QuotaWindowKind::MonthlyCredits,
                    QuotaWindow {
                        kind: QuotaWindowKind::MonthlyCredits,
                        used_percent: (used / limit * 100.0).clamp(0.0, 100.0),
                        remaining: Some(limit - used),
                        total: Some(limit),
                        resets_at: None,
                    },
                );
            }
        }
    }
    if windows.is_empty() {
        return unavailable(
            provider,
            Some("Grok 额度暂不可用"),
            QuotaStatus::Unavailable,
        );
    }
    ProviderQuota {
        provider,
        windows: windows.into_values().collect(),
        status: QuotaStatus::Available,
        message: None,
    }
}

// ── Cursor quota (usage-summary two-tier) ────────────────────────────────

pub fn fetch_cursor() -> ProviderQuota {
    let provider = QuotaProvider::Cursor;
    // Cursor rotates accessToken frequently while it runs; a token read from
    // the DB can be already-rotated (401) moments later. Retry with a fresh
    // DB read each time before giving up.
    for attempt in 0..3u32 {
        if attempt > 0 {
            std::thread::sleep(std::time::Duration::from_secs(3 * attempt as u64));
        }
        let result = fetch_cursor_once(&provider);
        match &result.status {
            QuotaStatus::Available => return result,
            QuotaStatus::NotLoggedIn if attempt == 2 => return result,
            QuotaStatus::Unavailable if attempt == 2 => return result,
            _ => continue,
        }
    }
    unreachable!("retry ladder always returns on attempt 2")
}

fn fetch_cursor_once(provider: &QuotaProvider) -> ProviderQuota {
    let provider = *provider;
    let Some(blob) = crate::cursor_usage::read_cursor_auth_blob() else {
        return unavailable(provider, Some("未登录 Cursor"), QuotaStatus::NotLoggedIn);
    };
    let Some(token) = crate::cursor_safe::decrypt_safe_storage(&blob) else {
        return unavailable(
            provider,
            Some("无法解密 Cursor 凭据（safeStorage）"),
            QuotaStatus::Unavailable,
        );
    };
    let client = match net::blocking_client_direct()
        .user_agent("Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36")
        .timeout(std::time::Duration::from_secs(20))
        .build()
    {
        Ok(c) => c,
        Err(_) => return unavailable(provider, Some("Cursor 额度暂不可用"), QuotaStatus::Unavailable),
    };
    // GetCurrentPeriodUsage is the RPC the Cursor client itself uses for its
    // usage banner: plan usage percent for the included-usage window plus the
    // on-demand spend limit. (The usage-events route lists individual
    // requests but carries no quota totals; the legacy cookie route needs a
    // browser session.)
    let parsed: serde_json::Value = match client
        .post("https://api2.cursor.sh/aiserver.v1.DashboardService/GetCurrentPeriodUsage")
        .header("Content-Type", "application/json")
        .header("Connect-Protocol-Version", "1")
        .header("Authorization", format!("Bearer {}", token))
        .body(serde_json::json!({}).to_string())
        .send()
    {
        Ok(r) if r.status().is_success() => r.json().unwrap_or_default(),
        Ok(r) if r.status().as_u16() == 401 => {
            return unavailable(
                provider,
                Some(
                    "Cursor 登录态已过期，请打开 Cursor 应用重新登录后重试"
                        .to_string()
                        .as_str(),
                ),
                QuotaStatus::NeedsLogin,
            )
        }
        Ok(r) => {
            return unavailable(
                provider,
                Some(
                    format!(
                        "Cursor 额度暂不可用（dashboard HTTP {}）",
                        r.status().as_u16()
                    )
                    .as_str(),
                ),
                QuotaStatus::Unavailable,
            )
        }
        Err(e) => {
            return unavailable(
                provider,
                Some(format!("Cursor 额度暂不可用（网络错误: {e}）").as_str()),
                QuotaStatus::Unavailable,
            )
        }
    };

    // plan_usage.total_percent_used drives the included-usage window; the
    // on-demand spend limit is a second window when a limit is configured.
    let plan = parsed.pointer("/planUsage");
    let display = parsed
        .get("displayMessage")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(String::from);
    let reset_iso = parsed
        .pointer("/billingCycleEnd")
        .and_then(|v| v.as_i64())
        .map(|ms| {
            chrono::DateTime::from_timestamp_millis(ms)
                .map(|dt| {
                    dt.with_timezone(&chrono::FixedOffset::east_opt(8 * 3600).unwrap())
                        .format("%Y-%m-%dT%H:%M:%S%:z")
                        .to_string()
                })
                .unwrap_or_default()
        });
    let mut windows: Vec<QuotaWindow> = Vec::new();
    if let Some(plan) = plan {
        // total_percent_used is the plan's included-usage share. When the
        // provider hides per-bucket numbers (bonus spend etc.), fall back to
        // total_percent_used alone — measured: auto == total == 100 while
        // api is absent on weekly-included plans.
        let auto = plan
            .get("autoPercentUsed")
            .and_then(|v| v.as_f64())
            .unwrap_or(0.0);
        let api = plan
            .get("apiPercentUsed")
            .and_then(|v| v.as_f64())
            .unwrap_or(0.0);
        let total_used = plan
            .get("totalPercentUsed")
            .and_then(|v| v.as_f64())
            .unwrap_or_else(|| auto.max(api));
        if total_used > 0.0 || auto > 0.0 || api > 0.0 {
            windows.push(QuotaWindow {
                kind: QuotaWindowKind::Weekly,
                used_percent: total_used.clamp(0.0, 100.0),
                remaining: None,
                total: None,
                resets_at: reset_iso.clone(),
            });
        }
    }
    if let Some(spend) = parsed.pointer("/spendLimitUsage") {
        let limit = spend.get("individualLimit").and_then(|v| v.as_f64());
        let used = spend.get("individualUsed").and_then(|v| v.as_f64());
        if let (Some(limit), Some(used)) = (limit, used) {
            if limit > 0.0 {
                windows.push(QuotaWindow {
                    kind: QuotaWindowKind::Spend,
                    used_percent: (used / limit * 100.0).clamp(0.0, 100.0),
                    remaining: Some((limit - used).max(0.0)),
                    total: Some(limit),
                    resets_at: None,
                });
            }
        }
    }
    if windows.is_empty() {
        // The provider answered but reported no usage at all (nothing used,
        // or usage display disabled): surface the provider's own message.
        return ProviderQuota {
            provider,
            windows: vec![],
            status: QuotaStatus::Available,
            message: Some(display.unwrap_or_else(|| "官方接口未返回用量数据".to_string())),
        };
    }
    let message = display.or_else(|| Some("含套餐内额度与按需消费上限".to_string()));
    ProviderQuota {
        provider,
        windows,
        status: QuotaStatus::Available,
        message,
    }
}

pub fn fetch_workbuddy() -> ProviderQuota {
    let provider = QuotaProvider::WorkBuddy;
    let db = crate::paths::home_dir()
        .join(".workbuddy")
        .join("workbuddy.db");
    if !db.is_file() {
        return unavailable(provider, Some("未安装 WorkBuddy"), QuotaStatus::NotLoggedIn);
    }
    let Some(conn) = crate::sqlite_readonly::open_readonly(&db) else {
        return unavailable(
            provider,
            Some("WorkBuddy 数据库暂不可用"),
            QuotaStatus::Unavailable,
        );
    };
    // The most recently updated session_usage row is the live quota pool
    // (used / size in credits); older rows are past sessions.
    let pool = conn
        .query_row(
            "select used, size from session_usage where size > 0 order by updated_at desc limit 1",
            [],
            |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)),
        )
        .ok();
    let Some((used, size)) = pool else {
        return unavailable(
            provider,
            Some("暂无 WorkBuddy 用量记录"),
            QuotaStatus::Unavailable,
        );
    };
    if size <= 0 {
        return unavailable(
            provider,
            Some("WorkBuddy 配额池无效"),
            QuotaStatus::Unavailable,
        );
    }
    let used_percent = (used as f64 / size as f64 * 100.0).clamp(0.0, 100.0);
    let credit_spent: f64 = {
        let mut stmt = match conn
            .prepare("select credit_json from session_usage where credit_json is not null")
        {
            Ok(s) => s,
            Err(_) => {
                return unavailable(
                    provider,
                    Some("WorkBuddy 数据库暂不可用"),
                    QuotaStatus::Unavailable,
                )
            }
        };
        let mut total = 0.0;
        let _ = stmt.query_map([], |r| r.get::<_, String>(0)).map(|rows| {
            for row in rows.flatten() {
                if let Ok(serde_json::Value::Object(map)) =
                    serde_json::from_str::<serde_json::Value>(&row)
                {
                    for v in map.values() {
                        if let Some(n) = v.as_f64() {
                            total += n;
                        }
                    }
                }
            }
        });
        total
    };
    ProviderQuota {
        provider,
        windows: vec![QuotaWindow {
            kind: QuotaWindowKind::Spend,
            used_percent,
            remaining: Some((size - used).max(0) as f64),
            total: Some(size as f64),
            resets_at: None,
        }],
        status: QuotaStatus::Available,
        message: Some(format!("积分消耗合计 {:.0}", credit_spent)),
    }
}

/// Antigravity subscription quota (0.1.12): Google's official quota summary
/// RPC (`/v1internal:retrieveUserQuotaSummary` on cloudcode-pa.googleapis
/// .com) — the same surface the third-party cockpit extension renders.
///
/// Credentials: the cockpit extension seals the signed-in account's OAuth
/// client + refresh token into the Antigravity app's VS Code secret storage
/// (`Roaming/Antigravity/User/globalStorage/state.vscdb`, ItemTable key
/// `secret://{"extensionId":"jlcodes.antigravity-cockpit","key":"antigravity
/// .autoTrigger.credential"}`), Electron-safeStorage v10 with the app key
/// DPAPI-wrapped in `Roaming/Antigravity/Local State` (same recipe as
/// Cursor's credential chain). The access token is refreshed in memory when
/// expired; tokens are never persisted by TokenStep.
pub fn fetch_antigravity() -> ProviderQuota {
    let provider = QuotaProvider::Antigravity;
    let db = crate::paths::antigravity_secret_db();
    let Some(conn) = crate::sqlite_readonly::open_readonly(&db) else {
        return unavailable(
            provider,
            Some("未安装 Antigravity"),
            QuotaStatus::NotLoggedIn,
        );
    };
    let key_prefix = r#"secret://{"extensionId":"jlcodes.antigravity-cockpit","key":"antigravity.autoTrigger.credential""#;
    let raw_value = conn
        .query_row(
            "select value from ItemTable where key = ?1",
            [[key_prefix, "\"}"].concat()],
            |r| r.get::<_, String>(0),
        )
        .ok()
        .or_else(|| {
            // Fall back to a prefix scan if the exact key serialization differs.
            let mut stmt = conn
                .prepare("select value from ItemTable where key like ?1 || '%'")
                .ok()?;
            stmt.query_row([format!("{key_prefix}%")], |r| r.get::<_, String>(0))
                .ok()
        });
    let Some(raw_value) = raw_value else {
        return unavailable(
            provider,
            Some("未登录 Antigravity（未找到账号凭据）"),
            QuotaStatus::NotLoggedIn,
        );
    };
    // The secret value is either a JSON Buffer wrapper or raw base64.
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
        })
        .or_else(|| {
            base64::engine::general_purpose::STANDARD
                .decode(&raw_value)
                .ok()
        });
    let Some(cipher) = cipher else {
        return unavailable(provider, Some("凭据格式暂不支持"), QuotaStatus::Unavailable);
    };
    let Some(plain) = crate::cursor_safe::decrypt_v10_with_antigravity(&cipher) else {
        return unavailable(provider, Some("凭据解密失败"), QuotaStatus::Unavailable);
    };
    let Some(cred) = serde_json::from_str::<serde_json::Value>(&plain).ok() else {
        return unavailable(provider, Some("凭据内容暂不支持"), QuotaStatus::Unavailable);
    };
    let email = cred
        .get("email")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let client_id = cred
        .get("clientId")
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_string();
    let client_secret = cred
        .get("clientSecret")
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_string();
    // Use the cached access token while it still covers the next minute;
    // otherwise exchange the refresh token for a fresh one (in memory only).
    let expires_at_ms = cred.get("expiresAt").and_then(|v| v.as_i64()).unwrap_or(0);
    let mut access_token = cred
        .get("accessToken")
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_string();
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0);
    if access_token.is_empty() || expires_at_ms - now_ms < 60_000 {
        let refresh_token = cred
            .get("refreshToken")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_string();
        if refresh_token.is_empty() || client_id.is_empty() || client_secret.is_empty() {
            return unavailable(
                provider,
                Some("登录态已过期，请打开 Antigravity 重新登录"),
                QuotaStatus::NeedsLogin,
            );
        }
        let client = match crate::net::blocking_client()
            .timeout(std::time::Duration::from_secs(30))
            .build()
        {
            Ok(c) => c,
            Err(_) => {
                return unavailable(
                    provider,
                    Some("网络客户端初始化失败"),
                    QuotaStatus::Unavailable,
                )
            }
        };
        let params = [
            ("client_id", client_id.as_str()),
            ("client_secret", client_secret.as_str()),
            ("refresh_token", refresh_token.as_str()),
            ("grant_type", "refresh_token"),
        ];
        let Ok(resp) = client
            .post("https://oauth2.googleapis.com/token")
            .form(&params)
            .send()
        else {
            return unavailable(
                provider,
                Some("刷新登录态失败（网络）"),
                QuotaStatus::Unavailable,
            );
        };
        let Ok(value) = resp.json::<serde_json::Value>() else {
            return unavailable(
                provider,
                Some("刷新登录态失败（响应异常）"),
                QuotaStatus::Unavailable,
            );
        };
        match value.get("access_token").and_then(|v| v.as_str()) {
            Some(t) => access_token = t.to_string(),
            None => {
                return unavailable(
                    provider,
                    Some("登录态已过期，请打开 Antigravity 重新登录"),
                    QuotaStatus::NeedsLogin,
                )
            }
        }
    }
    // Official quota summary: groups[] → buckets[] with remainingFraction.
    // Google-served: the system proxy is REQUIRED on this network (unlike
    // Cursor's api2, which rejects proxy paths).
    let client = match crate::net::blocking_client()
        .timeout(std::time::Duration::from_secs(30))
        .build()
    {
        Ok(c) => c,
        Err(_) => {
            return unavailable(
                provider,
                Some("网络客户端初始化失败"),
                QuotaStatus::Unavailable,
            )
        }
    };
    let project_id = cred
        .get("projectId")
        .and_then(|v| v.as_str())
        .unwrap_or_default();
    let body = if project_id.is_empty() {
        "{}".to_string()
    } else {
        serde_json::json!({ "project": project_id }).to_string()
    };
    let Ok(resp) = client
        .post("https://cloudcode-pa.googleapis.com/v1internal:retrieveUserQuotaSummary")
        .header("Authorization", format!("Bearer {access_token}"))
        .header("Content-Type", "application/json")
        .body(body)
        .send()
    else {
        return unavailable(
            provider,
            Some("配额请求失败（网络）"),
            QuotaStatus::Unavailable,
        );
    };
    if !resp.status().is_success() {
        let status = resp.status();
        if status.as_u16() == 401 {
            return unavailable(
                provider,
                Some("登录态已过期，请打开 Antigravity 重新登录"),
                QuotaStatus::NeedsLogin,
            );
        }
        if status.as_u16() == 403 {
            // Google returns 403 "no valid license" for trial-pool accounts
            // whose trial has been exhausted — the account itself is fine.
            return unavailable(
                provider,
                Some("当前账号无有效订阅许可（账号池请切换账号后再试）"),
                QuotaStatus::NeedsLogin,
            );
        }
        return unavailable(
            provider,
            Some(&format!("配额请求失败（HTTP {status}）")),
            QuotaStatus::Unavailable,
        );
    }
    let Ok(value) = resp.json::<serde_json::Value>() else {
        return unavailable(provider, Some("配额响应解析失败"), QuotaStatus::Unavailable);
    };
    let mut windows = Vec::new();
    if let Some(groups) = value.get("groups").and_then(|v| v.as_array()) {
        for group in groups {
            if let Some(buckets) = group.get("buckets").and_then(|v| v.as_array()) {
                for bucket in buckets {
                    let frac = bucket
                        .get("remainingFraction")
                        .and_then(|v| v.as_f64())
                        .unwrap_or(1.0);
                    let window_id = bucket.get("window").and_then(|v| v.as_str()).unwrap_or("");
                    let bucket_id = bucket
                        .get("bucketId")
                        .and_then(|v| v.as_str())
                        .unwrap_or("");
                    let kind = if bucket_id.contains("5h") || window_id.contains("5") {
                        QuotaWindowKind::FiveHour
                    } else if bucket_id.contains("weekly") || window_id.contains("week") {
                        QuotaWindowKind::SevenDay
                    } else {
                        QuotaWindowKind::OtherModels
                    };
                    windows.push(QuotaWindow {
                        kind,
                        used_percent: (1.0 - frac).clamp(0.0, 1.0) * 100.0,
                        remaining: None,
                        total: None,
                        resets_at: bucket
                            .get("resetTime")
                            .and_then(|v| v.as_str())
                            .map(String::from),
                    });
                }
            }
        }
    }
    if windows.is_empty() {
        return unavailable(provider, Some("暂无配额分组数据"), QuotaStatus::Unavailable);
    }
    let account_note = if email.is_empty() {
        String::new()
    } else {
        format!(" · {email}")
    };
    ProviderQuota {
        provider,
        windows,
        status: QuotaStatus::Available,
        message: Some(format!("官方配额{account_note}")),
    }
}

/// Low-quota reminder text (0.1.13 T9): for every provider that is
/// Available AND low (any window below 20% remaining), one line
/// "显示名 · 剩余 N%". Empty string when everything is healthy — the tray
/// tooltip only changes when attention is needed.
pub fn low_quota_warning() -> String {
    let providers = read_quota_providers_cached();
    let mut lines = Vec::new();
    for p in providers {
        let ok = p.get("status").and_then(|v| v.as_str()) == Some("available");
        if !ok {
            continue;
        }
        let display = p.get("displayName").and_then(|v| v.as_str()).unwrap_or("?");
        for w in p
            .get("windows")
            .and_then(|v| v.as_array())
            .unwrap_or(&vec![])
        {
            let used = w
                .get("used_percent")
                .and_then(|v| v.as_f64())
                .unwrap_or(0.0);
            if used >= 80.0 {
                let title = w.get("title").and_then(|v| v.as_str()).unwrap_or("");
                lines.push(format!("{} · {} 已用 {:.0}%", display, title, used));
            }
        }
    }
    lines.join(" | ")
}

fn read_quota_providers_cached() -> Vec<serde_json::Value> {
    let cache_path = crate::paths::app_support_root()
        .join("cache")
        .join("quota-cache.json");
    let Ok(text) = std::fs::read_to_string(&cache_path) else {
        return vec![];
    };
    serde_json::from_str::<serde_json::Value>(&text)
        .ok()
        .and_then(|v| v.get("providers").and_then(|v| v.as_array()).cloned())
        .unwrap_or_default()
}

// ── coordinator ───────────────────────────────────────────────────────────

/// Public wrapper for sibling modules (trae.rs builds its own statuses).
pub(crate) fn unavailable_for(
    provider: QuotaProvider,
    message: &str,
    status: QuotaStatus,
) -> ProviderQuota {
    unavailable(provider, Some(message), status)
}

fn unavailable(
    provider: QuotaProvider,
    message: Option<&str>,
    status: QuotaStatus,
) -> ProviderQuota {
    ProviderQuota {
        provider,
        windows: vec![],
        status,
        message: message.map(String::from),
    }
}

/// Fetch all enabled providers concurrently; the whole batch gets a 12s
/// ceiling (upstream QuotaRefreshCoordinator). Each provider failure maps to
/// a classified status via its error text.
pub fn fetch_providers(providers: &[QuotaProvider]) -> BTreeMap<String, ProviderQuota> {
    let mut out = BTreeMap::new();
    let (tx, rx) = std::sync::mpsc::channel::<ProviderQuota>();
    let mut handles = Vec::new();
    for p in providers {
        let tx = tx.clone();
        let p = *p;
        handles.push(std::thread::spawn(move || {
            let quota = match p {
                QuotaProvider::Codex | QuotaProvider::Claude => {
                    // handled by the existing codex/claude services upstream;
                    // on Windows these stay on their dedicated cards.
                    unavailable(p, None, QuotaStatus::Unavailable)
                }
                QuotaProvider::Cursor => fetch_cursor(),
                QuotaProvider::WorkBuddy => fetch_workbuddy(),
                QuotaProvider::Antigravity => fetch_antigravity(),
                QuotaProvider::Glm => fetch_glm(),
                QuotaProvider::Kimi => fetch_kimi(),
                QuotaProvider::Grok => fetch_grok(),
                QuotaProvider::TraeCN => crate::trae::fetch_trae_cn(),
                QuotaProvider::Trae => crate::trae::fetch_trae_intl(),
            };
            let _ = tx.send(quota);
        }));
    }
    drop(tx);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(12);
    while let Ok(quota) =
        rx.recv_timeout(deadline.saturating_duration_since(std::time::Instant::now()))
    {
        out.insert(quota.provider.id().to_string(), quota);
    }
    for p in providers {
        out.entry(p.id().to_string())
            .or_insert_with(|| unavailable(*p, Some("暂不可用"), QuotaStatus::Unavailable));
    }
    out
}
