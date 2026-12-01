//! Cursor API diagnostics: which DashboardService RPCs answer with the app's
//! own credential chain, and what shape the answers have. The RPC names are
//! taken from the installed Cursor client's own service descriptors.
//!
//! Prints field names, numbers and booleans, plus plan names and user-facing
//! messages. Values of keys that can identify an account or grant a session
//! (token / key / secret / auth / cookie / email / id) are never written out.
//!
//! Every request runs over both routes — the direct client (what the Cursor
//! fetch uses) and the system proxy — so a handshake failure can be told
//! apart from a route problem.
//!
//! Run with: cargo run --example cursor_diag

use base64::Engine as _;
use serde_json::Value;
use std::error::Error as _;

use tokenstep_lib as app;

const UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";
const DASHBOARD: &str = "https://api2.cursor.sh/aiserver.v1.DashboardService/";
/// The dashboard website's own events route — the fallback the usage
/// refresh tries. It needs a browser `Origin` and, beyond that, a web
/// login session rather than the API token.
const FALLBACK: &str = "https://cursor.com/api/dashboard/get-filtered-usage-events";

fn printable(key: &str, value: &Value) -> String {
    match value {
        Value::Number(n) => n.to_string(),
        Value::Bool(b) => b.to_string(),
        Value::String(text) => {
            let secretish = ["token", "key", "secret", "auth", "cookie", "email", "id"]
                .iter()
                .any(|t| key.to_ascii_lowercase().contains(t));
            if secretish {
                format!("<str {}>", text.chars().count())
            } else {
                format!("{text:<.90}")
            }
        }
        Value::Null => "null".to_string(),
        _ => String::new(),
    }
}

fn describe(value: &Value, depth: usize, out: &mut String) {
    let pad = "  ".repeat(depth);
    match value {
        Value::Object(map) => {
            for (key, item) in map {
                match item {
                    Value::Object(_) | Value::Array(_) => {
                        out.push_str(&format!("{pad}{key}:\n"));
                        if depth < 5 {
                            describe(item, depth + 1, out);
                        }
                    }
                    _ => out.push_str(&format!("{pad}{key} = {}\n", printable(key, item))),
                }
            }
        }
        Value::Array(list) => {
            out.push_str(&format!("{pad}[{} items]\n", list.len()));
            if let Some(first) = list.first() {
                describe(first, depth + 1, out);
            }
        }
        other => out.push_str(&format!("{pad}{}\n", printable("", other))),
    }
}

/// Send a request and report its status and (redacted) JSON body, with the
/// full error chain when the request itself fails.
fn outcome(request: reqwest::blocking::RequestBuilder) -> String {
    let response = match request.send() {
        Ok(response) => response,
        Err(error) => {
            let mut chain = String::new();
            let mut source = error.source();
            while let Some(inner) = source {
                chain.push_str(&format!(" <- {inner}"));
                source = inner.source();
            }
            return format!("transport error: {error}{chain}");
        }
    };
    let status = response.status();
    let text = response.text().unwrap_or_default();
    let mut out = format!("{status}");
    if let Ok(value) = serde_json::from_str::<Value>(&text) {
        let mut body = String::new();
        describe(&value, 1, &mut body);
        out.push('\n');
        out.push_str(&body);
    } else if !text.is_empty() {
        out.push_str(&format!(
            " (non-JSON, {} chars, starts {:?})",
            text.chars().count(),
            text.chars().take(60).collect::<String>()
        ));
    }
    out
}

fn post(
    client: &reqwest::blocking::Client,
    url: &str,
    body: &Value,
) -> reqwest::blocking::RequestBuilder {
    client
        .post(url)
        .header("User-Agent", UA)
        .header("Accept", "application/json")
        .header("Content-Type", "application/json")
        .header("Connect-Protocol-Version", "1")
        .body(body.to_string())
}

fn main() {
    let credential = match app::cursor_credential_for_check() {
        Some(credential) => credential,
        None => {
            println!("no credential (Cursor not logged in on this machine)");
            return;
        }
    };
    // Only the expiry of the stored token is reported.
    let expires_in = credential
        .access_token
        .split('.')
        .nth(1)
        .and_then(|segment| {
            base64::engine::general_purpose::URL_SAFE_NO_PAD
                .decode(segment)
                .ok()
        })
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
        .and_then(|value| value.get("exp").and_then(|value| value.as_i64()))
        .map(|exp| (exp - chrono::Utc::now().timestamp()) / 60);
    println!("credential: ok, token expires in {expires_in:?} minutes");

    let proxy = app::system_proxy_for_check();
    println!("system proxy: {}", proxy.as_deref().unwrap_or("none"));
    let direct = reqwest::blocking::Client::builder()
        .no_proxy()
        .timeout(std::time::Duration::from_secs(30))
        .build()
        .expect("direct HTTP client");
    let mut proxied_builder =
        reqwest::blocking::Client::builder().timeout(std::time::Duration::from_secs(30));
    if let Some(address) = proxy.as_deref() {
        proxied_builder = proxied_builder.proxy(reqwest::Proxy::all(address).expect("valid proxy"));
    }
    let proxied = proxied_builder.build().expect("proxied HTTP client");
    let routes = [("direct", &direct), ("system-proxy", &proxied)];
    let token = credential.access_token.as_str();

    let now_ms = chrono::Utc::now().timestamp_millis();
    let month = serde_json::json!({
        "startDate": now_ms - 30 * 86_400_000i64,
        "endDate": now_ms + 86_400_000i64,
    });
    let rpcs: [(&str, Value); 6] = [
        ("GetCurrentPeriodUsage", serde_json::json!({})),
        ("GetUsageLimitStatusAndActiveGrants", serde_json::json!({})),
        ("IsOnNewPricing", serde_json::json!({})),
        ("GetUsageLimitPolicyStatus", serde_json::json!({})),
        ("GetPlanInfo", serde_json::json!({})),
        ("GetFilteredUsageEvents", month.clone()),
    ];
    for (rpc, body) in &rpcs {
        println!("\n== DashboardService/{rpc} ==");
        for (route, client) in routes {
            let report = outcome(
                post(client, &format!("{DASHBOARD}{rpc}"), body)
                    .header("Authorization", format!("Bearer {token}")),
            );
            for line in report
                .lines()
                .take(45)
                .map(|line| format!("   [{route}] {line}"))
            {
                println!("{line}");
            }
        }
    }

    println!("\n== fallback: cursor.com events route with Origin ==");
    for (label, with_bearer) in [("bearer", true), ("session cookie", false)] {
        let mut request = post(&direct, FALLBACK, &month).header("Origin", "https://cursor.com");
        request = if with_bearer {
            request.header("Authorization", format!("Bearer {token}"))
        } else {
            request.header("Cookie", format!("WorkosCursorSessionToken={token}"))
        };
        for line in outcome(request)
            .lines()
            .take(8)
            .map(|line| format!("   [{label}] {line}"))
        {
            println!("{line}");
        }
    }
}
