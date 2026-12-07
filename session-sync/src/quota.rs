use chrono::{DateTime, Duration, SecondsFormat, Utc};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::fmt;
use std::fs;
use std::io::{self, Read};
use std::path::PathBuf;

use crate::accounts::{
    credential_access_token, credential_auth_method, credential_expiry, credential_project_id,
    credential_refresh_token, QuotaBucket, QuotaSnapshot,
};

pub const DEFAULT_CLOUDCODE_BASE: &str = "https://daily-cloudcode-pa.googleapis.com/v1internal";
pub const DEFAULT_TOKEN_URL: &str = "https://oauth2.googleapis.com/token";
const SANDBOX_CLOUDCODE_BASE: &str = "https://daily-cloudcode-pa.sandbox.googleapis.com/v1internal";
const PROD_CLOUDCODE_BASE: &str = "https://cloudcode-pa.googleapis.com/v1internal";
const FALLBACK_PROJECT_ID: &str = "default-cli-project";

// Antigravity embeds its installed-application OAuth client in the agy binary.
// Only SHA-256 fingerprints are kept here; the client pair itself is discovered locally.
const ANTIGRAVITY_CLIENT_ID_HASH: &str =
    "bf00c418024ba6bf606ccdc37120976e41bc429dd1d46ecf16a729aa532626ea";
const ANTIGRAVITY_CLIENT_SECRET_HASHES: [&str; 2] = [
    "1d2f041093fd95aa8995a038c711d50a7960da09a505381c09a745d6ad0ecc60",
    "23d89fc5fbce73ed5b9e0cf0ca786bd0eb1bcdff8f65d03dc022d299ad2234b6",
];
const ANTIGRAVITY_GCP_CLIENT_ID_HASH: &str =
    "69dee430c4e956f6b672b99a846566d6a86814999fc3b3b050697c0d65ea80c3";
const ANTIGRAVITY_GCP_CLIENT_SECRET_HASH: &str =
    "a2ddedc84850a9c48b7e01d61700848083bf0e10fb8d6c99c496803e8b48ced0";
const CLIENT_ID_SUFFIX: &[u8] = b".apps.googleusercontent.com";
const CLIENT_SECRET_PREFIX: &[u8] = b"GOCSPX-";
const DISCOVERY_CARRY: usize = 128;
const MIN_CLIENT_ID_LENGTH: usize = 40;
const MIN_CLIENT_SECRET_LENGTH: usize = 20;

#[derive(Clone)]
pub struct ClientPair {
    pub id: String,
    pub secret: String,
}

impl fmt::Debug for ClientPair {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ClientPair(<redacted>)")
    }
}

#[derive(Clone, Default)]
pub struct DiscoveredClients {
    pub consumer: Option<ClientPair>,
    pub gcp: Option<ClientPair>,
}

impl fmt::Debug for DiscoveredClients {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DiscoveredClients")
            .field("consumer", &self.consumer.as_ref().map(|_| "<redacted>"))
            .field("gcp", &self.gcp.as_ref().map(|_| "<redacted>"))
            .finish()
    }
}

#[derive(Clone, Debug)]
pub struct NetworkConfig {
    pub token_url: String,
    pub cloudcode_base: String,
    pub project_id: Option<String>,
    pub agy_binary: Option<PathBuf>,
    pub consumer_client: Option<ClientPair>,
    pub gcp_client: Option<ClientPair>,
}

impl Default for NetworkConfig {
    fn default() -> Self {
        Self::from_env()
    }
}

impl NetworkConfig {
    pub fn from_env() -> Self {
        Self {
            token_url: env_non_empty("FOX_AGY_TOKEN_URL")
                .unwrap_or_else(|| DEFAULT_TOKEN_URL.into()),
            cloudcode_base: env_non_empty("FOX_AGY_CLOUDCODE_BASE")
                .unwrap_or_else(|| DEFAULT_CLOUDCODE_BASE.into()),
            project_id: env_non_empty("FOX_ANTIGRAVITY_PROJECT_ID")
                .or_else(|| env_non_empty("ANTIGRAVITY_PROJECT_ID"))
                .or_else(|| env_non_empty("GEMINI_DEFAULT_PROJECT")),
            agy_binary: env_non_empty("FOX_AGY_BINARY").map(PathBuf::from),
            consumer_client: client_pair_from_env(
                &["FOX_AGY_CLIENT_ID", "AGY_AUTH_CLIENT_ID"],
                &["FOX_AGY_CLIENT_SECRET", "AGY_AUTH_CLIENT_SECRET"],
            ),
            gcp_client: client_pair_from_env(
                &["FOX_AGY_GCP_CLIENT_ID", "AGY_AUTH_GCP_CLIENT_ID"],
                &["FOX_AGY_GCP_CLIENT_SECRET", "AGY_AUTH_GCP_CLIENT_SECRET"],
            ),
        }
    }

    #[cfg(test)]
    pub fn local_test(token_url: String, cloudcode_base: String, client: ClientPair) -> Self {
        Self {
            token_url,
            cloudcode_base,
            project_id: Some("test-project".into()),
            agy_binary: None,
            consumer_client: Some(client),
            gcp_client: None,
        }
    }
}

fn env_non_empty(key: &str) -> Option<String> {
    std::env::var(key)
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

fn client_pair_from_env(id_keys: &[&str], secret_keys: &[&str]) -> Option<ClientPair> {
    let id = id_keys.iter().find_map(|key| env_non_empty(key))?;
    let secret = secret_keys.iter().find_map(|key| env_non_empty(key))?;
    Some(ClientPair { id, secret })
}

fn user_agent() -> String {
    format!(
        "antigravity/cli/1.4.5 (fox-agent-accounts-tool; os_type={}; arch={}; auth_method=consumer)",
        std::env::consts::OS,
        std::env::consts::ARCH
    )
}

fn http_agent() -> ureq::Agent {
    ureq::AgentBuilder::new()
        .timeout(std::time::Duration::from_secs(15))
        .build()
}

fn parse_error_message(body: Value) -> Option<String> {
    body.get("error")
        .and_then(|error| {
            error
                .get("message")
                .and_then(Value::as_str)
                .or_else(|| error.as_str())
        })
        .or_else(|| body.get("error_description").and_then(Value::as_str))
        .map(str::trim)
        .filter(|message| !message.is_empty())
        .map(|message| message.chars().take(240).collect())
}

struct ApiError {
    message: String,
    retryable: bool,
}

fn response_error(action: &str, status: u16, response: ureq::Response) -> String {
    let detail = response
        .into_json::<Value>()
        .ok()
        .and_then(parse_error_message)
        .unwrap_or_else(|| "không có chi tiết".into());
    format!("{action} thất bại (HTTP {status}): {detail}")
}

fn post_form(
    agent: &ureq::Agent,
    url: &str,
    form: &[(&str, &str)],
    action: &str,
) -> Result<Value, String> {
    match agent
        .post(url)
        .set("Accept", "application/json")
        .send_form(form)
    {
        Ok(response) => response
            .into_json::<Value>()
            .map_err(|e| format!("{action}: không parse được JSON phản hồi: {e}")),
        Err(ureq::Error::Status(status, response)) => Err(response_error(action, status, response)),
        Err(ureq::Error::Transport(err)) => Err(format!("{action}: lỗi mạng: {err}")),
    }
}

fn retryable_status(status: u16) -> bool {
    matches!(status, 403 | 404 | 408 | 429) || status >= 500
}

fn post_json_once(
    agent: &ureq::Agent,
    url: &str,
    access_token: &str,
    body: Value,
    action: &str,
) -> Result<Value, ApiError> {
    let user_agent = user_agent();
    match agent
        .post(url)
        .set("Authorization", &format!("Bearer {access_token}"))
        .set("Content-Type", "application/json")
        .set("Accept", "application/json")
        .set("User-Agent", &user_agent)
        .send_json(body)
    {
        Ok(response) => response.into_json::<Value>().map_err(|e| ApiError {
            message: format!("{action}: không parse được JSON phản hồi: {e}"),
            retryable: false,
        }),
        Err(ureq::Error::Status(status, response)) => Err(ApiError {
            message: response_error(action, status, response),
            retryable: retryable_status(status),
        }),
        Err(ureq::Error::Transport(err)) => Err(ApiError {
            message: format!("{action}: lỗi mạng: {err}"),
            retryable: true,
        }),
    }
}

fn post_json_with_fallback(
    agent: &ureq::Agent,
    urls: &[String],
    access_token: &str,
    body: Value,
    action: &str,
) -> Result<Value, String> {
    let mut failures = Vec::new();
    for (index, url) in urls.iter().enumerate() {
        match post_json_once(agent, url, access_token, body.clone(), action) {
            Ok(response) => return Ok(response),
            Err(err) => {
                let retry = err.retryable && index + 1 < urls.len();
                failures.push(format!("{}: {}", url, err.message));
                if !retry {
                    return Err(failures.join(" | "));
                }
            }
        }
    }
    Err(failures.join(" | "))
}

fn parse_token_expiry(raw: &str) -> Option<DateTime<Utc>> {
    let value = raw.trim();
    if value.is_empty() {
        return None;
    }
    if let Ok(dt) = DateTime::parse_from_rfc3339(value) {
        return Some(dt.with_timezone(&Utc));
    }
    if let Ok(timestamp) = value.parse::<i64>() {
        let magnitude = timestamp.checked_abs()?;
        let secs = if magnitude >= 100_000_000_000_000_000 {
            timestamp / 1_000_000_000
        } else if magnitude >= 100_000_000_000_000 {
            timestamp / 1_000_000
        } else if magnitude >= 100_000_000_000 {
            timestamp / 1_000
        } else {
            timestamp
        };
        return DateTime::<Utc>::from_timestamp(secs, 0);
    }
    None
}

pub fn ensure_access_token(
    config: &NetworkConfig,
    credential: &Value,
) -> Result<(Value, String, bool), String> {
    let existing = credential_access_token(credential)
        .unwrap_or("")
        .trim()
        .to_string();
    let expiry_valid = credential_expiry(credential)
        .and_then(parse_token_expiry)
        .map(|expiry| expiry > Utc::now() + Duration::seconds(60))
        .unwrap_or(false);
    if !existing.is_empty() && expiry_valid {
        return Ok((credential.clone(), existing, false));
    }

    let refresh_token = credential_refresh_token(credential)
        .map(str::trim)
        .filter(|token| !token.is_empty())
        .ok_or_else(|| "Credential không có refresh_token để làm mới access token".to_string())?;
    let pair = resolve_client_pair(config, credential)?;
    let agent = http_agent();
    let response = post_form(
        &agent,
        &config.token_url,
        &[
            ("client_id", pair.id.as_str()),
            ("client_secret", pair.secret.as_str()),
            ("refresh_token", refresh_token),
            ("grant_type", "refresh_token"),
        ],
        "Refresh OAuth token",
    )?;
    let access_token = response
        .get("access_token")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|token| !token.is_empty())
        .ok_or_else(|| "Refresh OAuth token không trả access_token".to_string())?
        .to_string();
    let expires_in = response
        .get("expires_in")
        .and_then(Value::as_i64)
        .filter(|seconds| *seconds > 0)
        .unwrap_or(3600);
    let expiry =
        (Utc::now() + Duration::seconds(expires_in)).to_rfc3339_opts(SecondsFormat::Secs, true);

    let mut updated = credential.clone();
    let object = updated
        .as_object_mut()
        .ok_or_else(|| "Credential không phải JSON object".to_string())?;
    if !object.contains_key("token") || !object["token"].is_object() {
        object.insert("token".into(), json!({}));
    }
    let token = object
        .get_mut("token")
        .and_then(Value::as_object_mut)
        .ok_or_else(|| "Credential token không phải JSON object".to_string())?;
    token.insert("access_token".into(), Value::String(access_token.clone()));
    token.insert(
        "token_type".into(),
        Value::String(
            response
                .get("token_type")
                .and_then(Value::as_str)
                .filter(|value| !value.trim().is_empty())
                .unwrap_or("Bearer")
                .to_string(),
        ),
    );
    token.insert("expiry".into(), Value::String(expiry));
    if let Some(new_refresh) = response
        .get("refresh_token")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|token| !token.is_empty())
    {
        token.insert(
            "refresh_token".into(),
            Value::String(new_refresh.to_string()),
        );
    }
    if let Some(id_token) = response
        .get("id_token")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|token| !token.is_empty())
    {
        object.insert("id_token".into(), Value::String(id_token.to_string()));
    }

    Ok((updated, access_token, true))
}

fn resolve_client_pair(config: &NetworkConfig, credential: &Value) -> Result<ClientPair, String> {
    let wants_gcp = credential_auth_method(credential).eq_ignore_ascii_case("gcp");
    if wants_gcp {
        if let Some(pair) = &config.gcp_client {
            return Ok(pair.clone());
        }
    } else if let Some(pair) = &config.consumer_client {
        return Ok(pair.clone());
    }

    let discovered = discover_oauth_clients(config)?;
    let pair = if wants_gcp {
        discovered.gcp
    } else {
        discovered.consumer
    };
    pair.ok_or_else(|| {
        if wants_gcp {
            "Không tìm thấy OAuth client GCP của Antigravity trong binary agy".into()
        } else {
            "Không tìm thấy OAuth client Antigravity trong binary agy".into()
        }
    })
}

fn sha256_hex(value: &str) -> String {
    hex::encode(Sha256::digest(value.as_bytes()))
}

fn is_secret_char(value: u8) -> bool {
    value.is_ascii_alphanumeric() || value == b'-' || value == b'_'
}

fn is_client_id_char(value: u8) -> bool {
    value.is_ascii_lowercase() || value.is_ascii_digit() || value == b'-'
}

fn collect_candidates(chunk: &[u8], ids: &mut HashSet<String>, secrets: &mut HashSet<String>) {
    let mut offset = 0usize;
    while let Some(index) = chunk[offset..]
        .windows(CLIENT_SECRET_PREFIX.len())
        .position(|window| window == CLIENT_SECRET_PREFIX)
    {
        let start = offset + index;
        let mut end = start + CLIENT_SECRET_PREFIX.len();
        while end < chunk.len() && is_secret_char(chunk[end]) {
            end += 1;
        }
        let run = &chunk[start..end];
        let run = if run.len() > DISCOVERY_CARRY {
            &run[..DISCOVERY_CARRY]
        } else {
            run
        };
        for length in MIN_CLIENT_SECRET_LENGTH..=run.len() {
            if let Ok(candidate) = std::str::from_utf8(&run[..length]) {
                secrets.insert(candidate.to_string());
            }
        }
        offset = end;
    }

    let mut offset = 0usize;
    while let Some(index) = chunk[offset..]
        .windows(CLIENT_ID_SUFFIX.len())
        .position(|window| window == CLIENT_ID_SUFFIX)
    {
        let suffix_start = offset + index;
        let mut start = suffix_start;
        while start > 0 && is_client_id_char(chunk[start - 1]) {
            start -= 1;
        }
        let mut run = &chunk[start..suffix_start];
        if run.len() > DISCOVERY_CARRY {
            run = &run[run.len() - DISCOVERY_CARRY..];
        }
        for length in MIN_CLIENT_ID_LENGTH..=run.len() {
            if let Ok(prefix) = std::str::from_utf8(&run[run.len() - length..]) {
                ids.insert(format!(
                    "{prefix}{}",
                    std::str::from_utf8(CLIENT_ID_SUFFIX).unwrap_or(".apps.googleusercontent.com")
                ));
            }
        }
        offset = suffix_start + CLIENT_ID_SUFFIX.len();
    }
}

fn scan_candidates(mut reader: impl Read) -> io::Result<(HashSet<String>, HashSet<String>)> {
    let mut ids = HashSet::new();
    let mut secrets = HashSet::new();
    let mut buf = vec![0u8; 1 << 20];
    let mut carry: Vec<u8> = Vec::with_capacity(DISCOVERY_CARRY);
    loop {
        let n = reader.read(&mut buf)?;
        if n == 0 {
            return Ok((ids, secrets));
        }
        let mut chunk = Vec::with_capacity(carry.len() + n);
        chunk.extend_from_slice(&carry);
        chunk.extend_from_slice(&buf[..n]);
        collect_candidates(&chunk, &mut ids, &mut secrets);
        if chunk.len() > DISCOVERY_CARRY {
            carry.clear();
            carry.extend_from_slice(&chunk[chunk.len() - DISCOVERY_CARRY..]);
        } else {
            carry = chunk;
        }
    }
}

fn find_matching_pair(
    ids: &HashSet<String>,
    secrets: &HashSet<String>,
    wanted_id_hash: &str,
    wanted_secret_hashes: &[&str],
) -> Option<ClientPair> {
    let id = ids
        .iter()
        .find(|candidate| sha256_hex(candidate) == wanted_id_hash)?
        .clone();
    let secret = secrets
        .iter()
        .find(|candidate| {
            wanted_secret_hashes
                .iter()
                .any(|wanted| sha256_hex(candidate) == *wanted)
        })?
        .clone();
    Some(ClientPair { id, secret })
}

fn find_matching_clients(ids: &HashSet<String>, secrets: &HashSet<String>) -> DiscoveredClients {
    DiscoveredClients {
        consumer: find_matching_pair(
            ids,
            secrets,
            ANTIGRAVITY_CLIENT_ID_HASH,
            &ANTIGRAVITY_CLIENT_SECRET_HASHES,
        ),
        gcp: find_matching_pair(
            ids,
            secrets,
            ANTIGRAVITY_GCP_CLIENT_ID_HASH,
            &[ANTIGRAVITY_GCP_CLIENT_SECRET_HASH],
        ),
    }
}

fn find_in_path(executable: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path) {
        let candidate = dir.join(executable);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

fn resolve_agy_binary(config: &NetworkConfig) -> Result<PathBuf, String> {
    if let Some(path) = &config.agy_binary {
        if path.is_file() {
            return Ok(path.clone());
        }
        return Err(format!("Binary agy không tồn tại: {}", path.display()));
    }
    if let Some(path) = find_in_path("agy") {
        return Ok(path);
    }
    if let Some(home) = std::env::var_os("HOME").map(PathBuf::from) {
        let candidate = home.join(".local/bin/agy");
        if candidate.is_file() {
            return Ok(candidate);
        }
    }
    Err("Không tìm thấy binary agy; cài agy hoặc đặt FOX_AGY_BINARY / FOX_AGY_CLIENT_ID và FOX_AGY_CLIENT_SECRET".into())
}

fn discover_oauth_clients(config: &NetworkConfig) -> Result<DiscoveredClients, String> {
    let path = resolve_agy_binary(config)?;
    let file = fs::File::open(&path)
        .map_err(|e| format!("Không mở được binary agy {}: {e}", path.display()))?;
    let (ids, secrets) = scan_candidates(file)
        .map_err(|e| format!("Không quét được OAuth client trong {}: {e}", path.display()))?;
    let clients = find_matching_clients(&ids, &secrets);
    if clients.consumer.is_none() && clients.gcp.is_none() {
        return Err(format!(
            "Không tìm thấy OAuth client Antigravity đã biết trong {}",
            path.display()
        ));
    }
    Ok(clients)
}

fn cloudcode_urls(config: &NetworkConfig, method: &str) -> Vec<String> {
    let mut bases = vec![config.cloudcode_base.trim_end_matches('/').to_string()];
    if bases[0] == DEFAULT_CLOUDCODE_BASE {
        bases.push(SANDBOX_CLOUDCODE_BASE.into());
        // Prod can return inconsistent grouped quota, so only loadCodeAssist uses it
        // as the final fallback; retrieveUserQuotaSummary stays on Daily/Sandbox.
        if method == "loadCodeAssist" {
            bases.push(PROD_CLOUDCODE_BASE.into());
        }
    }
    bases
        .into_iter()
        .map(|base| format!("{base}:{method}"))
        .collect()
}

fn default_project_id() -> Option<String> {
    let home = std::env::var_os("HOME").map(PathBuf::from)?;
    let raw = fs::read_to_string(
        home.join(".gemini")
            .join("antigravity-cli")
            .join("cache")
            .join("default_project_id.txt"),
    )
    .ok()?;
    let value = raw.trim();
    (!value.is_empty()).then(|| value.to_string())
}

fn project_for_request(config: &NetworkConfig, credential: &Value) -> String {
    credential_project_id(credential)
        .or_else(|| config.project_id.clone())
        .or_else(default_project_id)
        .unwrap_or_else(|| FALLBACK_PROJECT_ID.into())
}

fn tier_label(id: &str) -> Option<&'static str> {
    match id.trim().to_ascii_lowercase().as_str() {
        "free-tier" => Some("Free"),
        "standard-tier" => Some("Standard"),
        "g1-plus-tier" => Some("Plus"),
        "g1-pro-tier" => Some("Pro"),
        "g1-ultra-tier" => Some("Ultra"),
        _ => None,
    }
}

fn tier_display(tier: Option<&Value>) -> String {
    let Some(tier) = tier else {
        return String::new();
    };
    if let Some(label) = tier.get("id").and_then(Value::as_str).and_then(tier_label) {
        return label.to_string();
    }
    tier.get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .or_else(|| {
            tier.get("id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|id| !id.is_empty())
        })
        .unwrap_or("")
        .to_string()
}

fn plan_label(assist: &Value, credential: &Value) -> String {
    let mut label = tier_display(assist.get("paidTier"));
    if label.is_empty() {
        label = tier_display(assist.get("currentTier"));
    }
    let is_gcp = credential_auth_method(credential).eq_ignore_ascii_case("gcp")
        && credential_project_id(credential).is_some();
    if is_gcp && (label.is_empty() || label.eq_ignore_ascii_case("free")) {
        return "PayGo".into();
    }
    label
}

pub fn percent_from_fraction(fraction: f64) -> u8 {
    (fraction.clamp(0.0, 1.0) * 100.0).round().clamp(0.0, 100.0) as u8
}

pub fn normalize_window(window: &str, bucket_id: &str) -> String {
    match window.trim().to_ascii_lowercase().as_str() {
        "5h" | "5-hour" | "five_hour" | "five-hour" | "300m" => return "5h".into(),
        "weekly" | "week" | "7d" | "168h" => return "weekly".into(),
        "" => {}
        other => return other.to_string(),
    }
    let id = bucket_id.to_ascii_lowercase();
    if id.contains("weekly") || id.contains("week") {
        "weekly".into()
    } else if id.contains("5h") || id.contains("five") {
        "5h".into()
    } else {
        String::new()
    }
}

fn group_key(display_name: &str) -> String {
    let lower = display_name.to_ascii_lowercase();
    if lower.contains("gemini") {
        "gemini".into()
    } else if lower.contains("claude")
        || lower.contains("gpt")
        || lower.contains("anthropic")
        || lower.contains("openai")
    {
        "claude".into()
    } else {
        lower
            .split_whitespace()
            .next()
            .unwrap_or("other")
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
            .collect()
    }
}

pub fn parse_quota_summary(summary: &Value) -> Vec<QuotaBucket> {
    let mut buckets = Vec::new();
    let Some(groups) = summary.get("groups").and_then(Value::as_array) else {
        return buckets;
    };
    for group in groups {
        let display_name = group
            .get("displayName")
            .and_then(Value::as_str)
            .unwrap_or("Unknown")
            .to_string();
        let key = group_key(&display_name);
        let Some(group_buckets) = group.get("buckets").and_then(Value::as_array) else {
            continue;
        };
        for bucket in group_buckets {
            let bucket_id = bucket.get("bucketId").and_then(Value::as_str).unwrap_or("");
            let raw_window = bucket.get("window").and_then(Value::as_str).unwrap_or("");
            let window = normalize_window(raw_window, bucket_id);
            if window.is_empty() {
                continue;
            }
            let reset_time = bucket
                .get("resetTime")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(ToString::to_string);
            // Proto3 JSON omits zero-valued fields: an exhausted bucket often has
            // resetTime/bucketId/window but no remainingFraction. Treat that as 0%,
            // while a bucket with none of those markers remains unknown.
            let remaining_percent = bucket
                .get("remainingFraction")
                .and_then(Value::as_f64)
                .map(percent_from_fraction)
                .or_else(|| {
                    if reset_time.is_some() || (!bucket_id.trim().is_empty() && !raw_window.trim().is_empty()) {
                        Some(0)
                    } else {
                        None
                    }
                });
            let description = bucket
                .get("description")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_ascii_lowercase();
            buckets.push(QuotaBucket {
                group_key: key.clone(),
                group_name: display_name.clone(),
                window,
                remaining_percent,
                reset_time,
                disabled: description.contains("does not currently apply"),
            });
        }
    }
    buckets.sort_by(|a, b| {
        (&a.group_key, &a.window, &a.group_name).cmp(&(&b.group_key, &b.window, &b.group_name))
    });
    buckets
}

pub fn fetch_quota(
    config: &NetworkConfig,
    credential: &Value,
    access_token: &str,
) -> Result<QuotaSnapshot, String> {
    let agent = http_agent();
    let project = project_for_request(config, credential);
    let assist_body = json!({
        "cloudaicompanionProject": project,
        "metadata": {
            "ideType": "IDE_UNSPECIFIED",
            "platform": "PLATFORM_UNSPECIFIED",
            "pluginType": "GEMINI",
            "duetProject": project,
        }
    });
    let assist = post_json_with_fallback(
        &agent,
        &cloudcode_urls(config, "loadCodeAssist"),
        access_token,
        assist_body,
        "loadCodeAssist",
    )?;
    let project = assist
        .get("cloudaicompanionProject")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(ToString::to_string)
        .unwrap_or(project);
    let summary = post_json_with_fallback(
        &agent,
        &cloudcode_urls(config, "retrieveUserQuotaSummary"),
        access_token,
        json!({ "project": project }),
        "retrieveUserQuotaSummary",
    )?;
    Ok(QuotaSnapshot {
        tier: plan_label(&assist, credential),
        project_id: Some(project),
        fetched_at: Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true),
        buckets: parse_quota_summary(&summary),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::io::Cursor;

    fn pair(id: &str, secret: &str) -> ClientPair {
        ClientPair {
            id: id.into(),
            secret: secret.into(),
        }
    }

    #[test]
    fn candidate_scanner_extracts_client_shapes() {
        let id = "123456789012-abcdefghijklmnopqrstuvwxyz123456.apps.googleusercontent.com";
        let secret = "GOCSPX-abcdefghij1234567890";
        let binary = format!("prefix\0{id}\0middle\0{secret}\0suffix");
        let (ids, secrets) = scan_candidates(Cursor::new(binary.into_bytes())).unwrap();
        assert!(ids.contains(id));
        assert!(secrets.contains(secret));
    }

    #[test]
    fn matching_pair_uses_hashes_not_plaintext_constants() {
        let id = "test-client.apps.googleusercontent.com";
        let secret = "GOCSPX-testsecret123456789";
        let ids = HashSet::from([id.to_string()]);
        let secrets = HashSet::from([secret.to_string()]);
        let secret_hash = sha256_hex(secret);
        let found = find_matching_pair(&ids, &secrets, &sha256_hex(id), &[secret_hash.as_str()]);
        assert!(found.is_some());
    }

    #[test]
    fn parses_quota_summary_groups() {
        let summary = json!({
            "groups": [
                {
                    "displayName": "Gemini models",
                    "buckets": [
                        {"bucketId":"gemini-5h","window":"5h","remainingFraction":0.825,"resetTime":"2026-01-01T01:00:00Z"},
                        {"bucketId":"gemini-weekly","window":"weekly","remainingFraction":0.44,"resetTime":"2026-01-08T01:00:00Z"}
                    ]
                },
                {
                    "displayName": "Claude and GPT",
                    "buckets": [
                        {"bucketId":"claude-5h","window":"5h","remainingFraction":0.0,"description":"does not currently apply","resetTime":"2026-01-01T01:00:00Z"}
                    ]
                }
            ]
        });
        let buckets = parse_quota_summary(&summary);
        assert_eq!(buckets.len(), 3);
        let gemini = buckets
            .iter()
            .find(|b| b.group_key == "gemini" && b.window == "5h")
            .unwrap();
        assert_eq!(gemini.remaining_percent, Some(83));
        let claude = buckets.iter().find(|b| b.group_key == "claude").unwrap();
        assert!(claude.disabled);
    }

    #[test]
    fn omitted_remaining_fraction_with_reset_means_exhausted() {
        let summary = json!({
            "groups": [{
                "displayName": "Gemini models",
                "buckets": [
                    {"bucketId":"gemini-weekly","window":"weekly","resetTime":"2026-01-08T01:00:00Z"}
                ]
            }]
        });
        let buckets = parse_quota_summary(&summary);
        assert_eq!(buckets[0].remaining_percent, Some(0));
    }

    #[test]
    fn normalizes_quota_windows() {
        assert_eq!(normalize_window("weekly", ""), "weekly");
        assert_eq!(normalize_window("7d", ""), "weekly");
        assert_eq!(normalize_window("five-hour", ""), "5h");
        assert_eq!(normalize_window("", "abc-weekly"), "weekly");
        assert_eq!(normalize_window("", "other"), "");
    }

    #[test]
    fn percent_clamps_fraction() {
        assert_eq!(percent_from_fraction(-1.0), 0);
        assert_eq!(percent_from_fraction(0.5), 50);
        assert_eq!(percent_from_fraction(2.0), 100);
    }

    #[test]
    fn token_expiry_accepts_epoch_units() {
        for value in ["1780000000", "1780000000000", "1780000000000000"] {
            let parsed = parse_token_expiry(value).unwrap();
            assert_eq!(parsed.format("%Y").to_string(), "2026");
        }
    }

    #[test]
    fn unexpired_access_token_does_not_refresh() {
        let credential = json!({
            "token": {
                "access_token": "still-valid",
                "refresh_token": "refresh",
                "expiry": "2099-01-01T00:00:00Z"
            }
        });
        let config = NetworkConfig::local_test(
            "http://127.0.0.1:1/token".into(),
            "http://127.0.0.1:1/v1internal".into(),
            pair("id", "secret"),
        );
        let (_updated, access, refreshed) = ensure_access_token(&config, &credential).unwrap();
        assert_eq!(access, "still-valid");
        assert!(!refreshed);
    }
}
