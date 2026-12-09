use aes_gcm::{
    aead::{Aead, AeadCore, KeyInit, OsRng},
    Aes256Gcm, Key, Nonce,
};
use base64::{
    engine::general_purpose::STANDARD as B64, engine::general_purpose::URL_SAFE_NO_PAD, Engine as _,
};
use chrono::{DateTime, SecondsFormat, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::quota::{self, NetworkConfig};

pub const STORE_VERSION: u32 = 1;
const ENCRYPTED_PREFIX: &str = "fox-agy-encrypted:v1";
const KEYCHAIN_SERVICE: &str = "gemini";
const KEYCHAIN_ACCOUNT: &str = "antigravity";
const KEYCHAIN_BASE64_PREFIX: &str = "go-keyring-base64:";

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct QuotaBucket {
    pub group_key: String,
    pub group_name: String,
    pub window: String,
    pub remaining_percent: Option<u8>,
    #[serde(default)]
    pub reset_time: Option<String>,
    #[serde(default)]
    pub disabled: bool,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct QuotaSnapshot {
    pub tier: String,
    #[serde(default)]
    pub project_id: Option<String>,
    pub fetched_at: String,
    #[serde(default)]
    pub buckets: Vec<QuotaBucket>,
}

impl QuotaSnapshot {
    pub fn bucket(&self, group: &str, window: &str) -> Option<&QuotaBucket> {
        self.buckets
            .iter()
            .filter(|b| b.group_key == group && b.window == window)
            .min_by_key(|b| b.remaining_percent.unwrap_or(100))
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ProfileMeta {
    pub name: String,
    pub email: String,
    #[serde(default)]
    pub subject: String,
    #[serde(default)]
    pub fingerprint: String,
    #[serde(default)]
    pub auth_method: String,
    #[serde(default)]
    pub project_id: Option<String>,
    pub added_at: String,
    pub updated_at: String,
    #[serde(default)]
    pub quota: Option<QuotaSnapshot>,
    #[serde(default)]
    pub quota_error: Option<String>,
}

#[derive(Clone, Debug)]
pub struct ProfileSummary {
    pub meta: ProfileMeta,
    pub active: bool,
    pub credential_present: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct QuotaHistoryEntry {
    pub at: String,
    #[serde(default)]
    pub quota: Option<QuotaSnapshot>,
    #[serde(default)]
    pub error: Option<String>,
}

#[derive(Clone, Debug)]
pub struct RefreshOutcome {
    pub name: String,
    pub email: String,
    pub ok: bool,
    pub token_refreshed: bool,
    pub quota: Option<QuotaSnapshot>,
    pub error: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct StoreMeta {
    version: u32,
    #[serde(default)]
    profiles: BTreeMap<String, ProfileMeta>,
}

impl Default for StoreMeta {
    fn default() -> Self {
        Self {
            version: STORE_VERSION,
            profiles: BTreeMap::new(),
        }
    }
}

pub fn default_store_dir() -> PathBuf {
    if let Ok(dir) = std::env::var("FOX_ACCOUNTS_STORE") {
        if !dir.trim().is_empty() {
            return PathBuf::from(dir);
        }
    }
    if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME") {
        if !xdg.trim().is_empty() {
            return PathBuf::from(xdg)
                .join("fox-agent-accounts-tool")
                .join("antigravity");
        }
    }
    dirs_home()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".config")
        .join("fox-agent-accounts-tool")
        .join("antigravity")
}

fn dirs_home() -> Option<PathBuf> {
    std::env::var_os("HOME").map(PathBuf::from)
}

pub fn utc_now() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true)
}

pub fn validate_profile_name(name: &str) -> Result<String, String> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return Err("Tên profile không được để trống".into());
    }
    if trimmed.len() > 80 {
        return Err("Tên profile quá dài (tối đa 80 ký tự)".into());
    }
    if trimmed == "." || trimmed == ".." || trimmed.contains('/') || trimmed.contains('\\') {
        return Err("Tên profile không được chứa dấu phân cách thư mục".into());
    }
    if !trimmed
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | '+' | '@'))
    {
        return Err("Tên profile chỉ nên gồm chữ, số và . _ - + @".into());
    }
    Ok(trimmed.to_string())
}

fn meta_path(store: &Path) -> PathBuf {
    store.join("meta.json")
}

fn key_path(store: &Path) -> PathBuf {
    store.join("encryption.key")
}

fn profiles_dir(store: &Path) -> PathBuf {
    store.join("profiles")
}

fn history_dir(store: &Path) -> PathBuf {
    store.join("history")
}

fn profile_path(store: &Path, name: &str) -> PathBuf {
    profiles_dir(store).join(format!("{name}.cred"))
}

fn history_path(store: &Path, name: &str) -> PathBuf {
    history_dir(store).join(format!("{name}.jsonl"))
}

fn ensure_private_dir(path: &Path) -> Result<(), String> {
    fs::create_dir_all(path)
        .map_err(|e| format!("Không tạo được thư mục {}: {e}", path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))
            .map_err(|e| format!("Không đặt được quyền thư mục {}: {e}", path.display()))?;
    }
    Ok(())
}

fn atomic_write(path: &Path, bytes: &[u8], mode: u32) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        ensure_private_dir(parent)?;
    }
    let file_name = path
        .file_name()
        .and_then(|s| s.to_str())
        .ok_or_else(|| format!("Đường dẫn không hợp lệ: {}", path.display()))?;
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let tmp = path.with_file_name(format!(".{file_name}.tmp-{}-{nonce}", std::process::id()));
    let write_result = (|| -> Result<(), String> {
        let mut options = fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(mode);
        }
        let mut file = options
            .open(&tmp)
            .map_err(|e| format!("Không tạo được file tạm {}: {e}", tmp.display()))?;
        file.write_all(bytes)
            .and_then(|_| file.sync_all())
            .map_err(|e| format!("Không ghi được file tạm {}: {e}", tmp.display()))?;
        drop(file);
        fs::rename(&tmp, path)
            .map_err(|e| format!("Không thay thế được {}: {e}", path.display()))?;
        Ok(())
    })();
    if write_result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    write_result
}

fn load_or_create_key(store: &Path) -> Result<[u8; 32], String> {
    ensure_private_dir(store)?;
    let path = key_path(store);
    if path.exists() {
        let raw =
            fs::read(&path).map_err(|e| format!("Không đọc được khoá mã hoá profile: {e}"))?;
        if raw.len() != 32 {
            return Err("Khoá mã hoá profile không hợp lệ".into());
        }
        let mut key = [0u8; 32];
        key.copy_from_slice(&raw);
        return Ok(key);
    }
    let generated = Aes256Gcm::generate_key(OsRng);
    let raw: &[u8] = generated.as_slice();
    atomic_write(&path, raw, 0o600)?;
    let mut key = [0u8; 32];
    key.copy_from_slice(raw);
    Ok(key)
}

fn encrypt_bytes(store: &Path, plaintext: &[u8]) -> Result<Vec<u8>, String> {
    let key_bytes = load_or_create_key(store)?;
    let key = Key::<Aes256Gcm>::from_slice(&key_bytes);
    let cipher = Aes256Gcm::new(key);
    let nonce = Aes256Gcm::generate_nonce(&mut OsRng);
    let ciphertext = cipher
        .encrypt(&nonce, plaintext)
        .map_err(|_| "Không mã hoá được profile credential".to_string())?;
    let encoded = format!(
        "{}:{}:{}",
        ENCRYPTED_PREFIX,
        B64.encode(nonce.as_slice()),
        B64.encode(ciphertext)
    );
    Ok(encoded.into_bytes())
}

fn decrypt_bytes(store: &Path, encrypted: &[u8]) -> Result<Vec<u8>, String> {
    let text = String::from_utf8_lossy(encrypted);
    if !text.starts_with(ENCRYPTED_PREFIX) {
        return Err("Profile credential không ở định dạng mã hoá của Fox".into());
    }
    let encoded = text
        .trim()
        .strip_prefix(ENCRYPTED_PREFIX)
        .and_then(|rest| rest.strip_prefix(':'))
        .ok_or_else(|| "Profile credential mã hoá không đúng định dạng".to_string())?;
    let parts: Vec<&str> = encoded.splitn(2, ':').collect();
    if parts.len() != 2 {
        return Err("Profile credential mã hoá không đúng định dạng".into());
    }
    let nonce_bytes = B64
        .decode(parts[0])
        .map_err(|_| "Nonce của profile credential không hợp lệ".to_string())?;
    let ciphertext = B64
        .decode(parts[1])
        .map_err(|_| "Ciphertext của profile credential không hợp lệ".to_string())?;
    if nonce_bytes.len() != 12 {
        return Err("Nonce của profile credential không hợp lệ".into());
    }
    let key_bytes = load_or_create_key(store)?;
    let key = Key::<Aes256Gcm>::from_slice(&key_bytes);
    let cipher = Aes256Gcm::new(key);
    let nonce = Nonce::from_slice(&nonce_bytes);
    cipher
        .decrypt(nonce, ciphertext.as_ref())
        .map_err(|_| "Không giải mã được profile credential (sai khoá hoặc file hỏng)".into())
}

fn parse_json_value(raw: &[u8], what: &str) -> Result<Value, String> {
    serde_json::from_slice(raw).map_err(|e| format!("JSON {what} không hợp lệ: {e}"))
}

fn epoch_timestamp_seconds(value: i64) -> Option<i64> {
    let magnitude = value.checked_abs()?;
    if magnitude >= 100_000_000_000_000_000 {
        Some(value / 1_000_000_000)
    } else if magnitude >= 100_000_000_000_000 {
        Some(value / 1_000_000)
    } else if magnitude >= 100_000_000_000 {
        Some(value / 1_000)
    } else {
        Some(value)
    }
}

fn expiry_from_flat_value(value: &Value) -> Option<Value> {
    match value {
        Value::Number(n) => {
            let timestamp = n.as_i64()?;
            let secs = epoch_timestamp_seconds(timestamp)?;
            let dt = DateTime::<Utc>::from_timestamp(secs, 0)?;
            Some(Value::String(dt.to_rfc3339_opts(SecondsFormat::Secs, true)))
        }
        Value::String(s) => Some(Value::String(s.clone())),
        _ => None,
    }
}

pub fn canonicalize_credential(raw: Value) -> Result<Value, String> {
    let has_nested = raw
        .get("token")
        .and_then(Value::as_object)
        .map(|token| token.contains_key("access_token") || token.contains_key("refresh_token"))
        .unwrap_or(false);
    if has_nested {
        return Ok(raw);
    }

    let has_flat = raw.get("access_token").is_some() || raw.get("refresh_token").is_some();
    if !has_flat {
        return Err("Credential không có access_token hoặc refresh_token".into());
    }

    let mut out = raw.clone();
    let object = out
        .as_object_mut()
        .ok_or_else(|| "Credential không phải JSON object".to_string())?;
    let mut token = Map::new();
    for key in ["access_token", "token_type", "refresh_token", "expiry"] {
        if let Some(value) = object.remove(key) {
            token.insert(key.to_string(), value);
        }
    }
    if let Some(value) = object.remove("expiry_date") {
        if let Some(expiry) = expiry_from_flat_value(&value) {
            token.insert("expiry".to_string(), expiry);
        }
    }
    if !token.contains_key("token_type") {
        token.insert("token_type".to_string(), Value::String("Bearer".into()));
    }
    object.insert("token".to_string(), Value::Object(token));
    if !object.contains_key("auth_method") {
        object.insert("auth_method".to_string(), Value::String("consumer".into()));
    }
    canonicalize_credential(out)
}

pub fn parse_credential_document(text: &str) -> Result<Value, String> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Err("Credential rỗng".into());
    }
    let payload = if let Some(encoded) = trimmed.strip_prefix(KEYCHAIN_BASE64_PREFIX) {
        let decoded = B64
            .decode(encoded.trim())
            .map_err(|e| format!("Credential keychain base64 không hợp lệ: {e}"))?;
        String::from_utf8(decoded)
            .map_err(|e| format!("Credential keychain không phải UTF-8: {e}"))?
    } else {
        trimmed.to_string()
    };
    let raw = parse_json_value(payload.as_bytes(), "credential")?;
    canonicalize_credential(raw)
}

fn token_object(raw: &Value) -> Option<&Map<String, Value>> {
    raw.get("token").and_then(Value::as_object)
}

pub fn credential_access_token(raw: &Value) -> Option<&str> {
    token_object(raw)?.get("access_token")?.as_str()
}

pub fn credential_refresh_token(raw: &Value) -> Option<&str> {
    token_object(raw)?.get("refresh_token")?.as_str()
}

pub fn credential_expiry(raw: &Value) -> Option<&str> {
    token_object(raw)?.get("expiry")?.as_str()
}

pub fn credential_auth_method(raw: &Value) -> String {
    raw.get("auth_method")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("consumer")
        .to_string()
}

pub fn credential_project_id(raw: &Value) -> Option<String> {
    raw.get("project_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
}

pub fn decode_id_token_claims(id_token: &str) -> Option<Value> {
    let payload = id_token.trim().split('.').nth(1)?;
    let decoded = URL_SAFE_NO_PAD.decode(payload).ok()?;
    serde_json::from_slice(&decoded).ok()
}

pub fn credential_email(raw: &Value) -> String {
    if let Some(id_token) = raw.get("id_token").and_then(Value::as_str) {
        if let Some(claims) = decode_id_token_claims(id_token) {
            if let Some(email) = claims
                .get("email")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                return email.to_string();
            }
        }
    }
    raw.get("id_token_email")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("unknown")
        .to_string()
}

pub fn credential_subject(raw: &Value) -> String {
    raw.get("id_token")
        .and_then(Value::as_str)
        .and_then(decode_id_token_claims)
        .and_then(|claims| {
            claims
                .get("sub")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToString::to_string)
        })
        .unwrap_or_default()
}

fn sha256_hex(value: &str) -> String {
    hex::encode(Sha256::digest(value.as_bytes()))
}

pub fn credential_fingerprint(raw: &Value) -> String {
    // Prefer the stable Google subject so token rotation does not split one account
    // into multiple profiles. GCP PayGo profiles are scoped by project because one
    // Google identity can legitimately use several project-backed Antigravity accounts.
    let subject = credential_subject(raw);
    if !subject.is_empty() {
        let project_scope = if credential_auth_method(raw).eq_ignore_ascii_case("gcp") {
            credential_project_id(raw)
                .map(|project| format!(":gcp:{project}"))
                .unwrap_or_default()
        } else {
            String::new()
        };
        return sha256_hex(&format!("sub:{subject}{project_scope}"))
            .chars()
            .take(16)
            .collect();
    }
    let secret = credential_refresh_token(raw)
        .filter(|s| !s.trim().is_empty())
        .or_else(|| credential_access_token(raw).filter(|s| !s.trim().is_empty()));
    secret
        .map(|s| sha256_hex(s).chars().take(16).collect())
        .unwrap_or_default()
}

fn command_output_text(output: std::process::Output) -> Option<String> {
    if !output.status.success() {
        return None;
    }
    String::from_utf8(output.stdout)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn read_system_keychain_payload() -> Result<String, String> {
    #[cfg(target_os = "macos")]
    {
        match Command::new("security")
            .args([
                "find-generic-password",
                "-s",
                KEYCHAIN_SERVICE,
                "-a",
                KEYCHAIN_ACCOUNT,
                "-w",
            ])
            .output()
        {
            Ok(output) => command_output_text(output)
                .ok_or_else(|| "Không đọc được credential trong macOS Keychain".to_string()),
            Err(e) => Err(format!("Không chạy được security: {e}")),
        }
    }
    #[cfg(target_os = "linux")]
    {
        match Command::new("secret-tool")
            .args([
                "lookup",
                "service",
                KEYCHAIN_SERVICE,
                "username",
                KEYCHAIN_ACCOUNT,
            ])
            .output()
        {
            Ok(output) => command_output_text(output)
                .ok_or_else(|| "Không đọc được credential trong Linux Secret Service".to_string()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                Err("Không có secret-tool (libsecret-tools)".into())
            }
            Err(e) => Err(format!("Không chạy được secret-tool: {e}")),
        }
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        Err("Đọc OS keychain chưa hỗ trợ trên hệ điều hành này".into())
    }
}

fn credential_file_candidates(home: &Path) -> Vec<PathBuf> {
    let gemini = home.join(".gemini");
    vec![
        gemini
            .join("antigravity-cli")
            .join("antigravity-oauth-token"),
        gemini.join("jetski-standalone-oauth-token"),
        gemini.join("antigravity").join("antigravity-oauth-token"),
        gemini.join("oauth_creds.json"),
    ]
}

pub fn read_live_credential() -> Result<Value, String> {
    let home = dirs_home().ok_or_else(|| "Không xác định được thư mục HOME".to_string())?;
    read_live_credential_from(&home)
}

pub fn read_live_identity() -> Option<(String, String)> {
    let raw = read_live_credential().ok()?;
    let fingerprint = credential_fingerprint(&raw);
    if fingerprint.is_empty() {
        return None;
    }
    Some((fingerprint, credential_email(&raw)))
}

pub fn read_live_credential_from(home: &Path) -> Result<Value, String> {
    let mut problems = Vec::new();
    match read_system_keychain_payload() {
        Ok(payload) => match parse_credential_document(&payload) {
            Ok(credential) => return Ok(credential),
            Err(e) => problems.push(format!("keychain: {e}")),
        },
        Err(e) => problems.push(format!("keychain: {e}")),
    }

    for path in credential_file_candidates(home) {
        if !path.exists() {
            continue;
        }
        match fs::read_to_string(&path) {
            Ok(text) => match parse_credential_document(&text) {
                Ok(credential) => return Ok(credential),
                Err(e) => problems.push(format!("{}: {e}", path.display())),
            },
            Err(e) => problems.push(format!("{}: {e}", path.display())),
        }
    }

    if problems.is_empty() {
        Err(
            "Chưa thấy credential Antigravity. Đăng nhập Antigravity/agy trên máy này trước."
                .into(),
        )
    } else {
        Err(format!(
            "Không đọc được credential Antigravity ({})",
            problems.join("; ")
        ))
    }
}

pub fn read_credential_file(path: &Path) -> Result<Value, String> {
    let text = fs::read_to_string(path)
        .map_err(|e| format!("Không đọc được credential {}: {e}", path.display()))?;
    parse_credential_document(&text)
}

fn write_credential(store: &Path, name: &str, raw: &Value) -> Result<(), String> {
    let plaintext = serde_json::to_vec_pretty(raw)
        .map_err(|e| format!("Không encode được credential JSON: {e}"))?;
    let encrypted = encrypt_bytes(store, &plaintext)?;
    atomic_write(&profile_path(store, name), &encrypted, 0o600)
}

pub fn read_profile_credential(store: &Path, name: &str) -> Result<Value, String> {
    let name = validate_profile_name(name)?;
    let path = profile_path(store, &name);
    let encrypted = fs::read(&path)
        .map_err(|e| format!("Không đọc được profile {name} ({}): {e}", path.display()))?;
    let plaintext = decrypt_bytes(store, &encrypted)?;
    let raw = parse_json_value(&plaintext, "profile credential")?;
    canonicalize_credential(raw)
}

fn load_store_meta(store: &Path) -> Result<StoreMeta, String> {
    let path = meta_path(store);
    if !path.exists() {
        return Ok(StoreMeta::default());
    }
    let raw = fs::read(&path).map_err(|e| format!("Không đọc được metadata profile: {e}"))?;
    let meta: StoreMeta =
        serde_json::from_slice(&raw).map_err(|e| format!("Metadata profile không hợp lệ: {e}"))?;
    if meta.version != STORE_VERSION {
        return Err(format!(
            "Store profile version {} chưa được hỗ trợ (hiện tại {})",
            meta.version, STORE_VERSION
        ));
    }
    Ok(meta)
}

fn write_store_meta(store: &Path, meta: &StoreMeta) -> Result<(), String> {
    let raw = serde_json::to_vec_pretty(meta)
        .map_err(|e| format!("Không encode được metadata profile: {e}"))?;
    atomic_write(&meta_path(store), &raw, 0o600)
}

pub fn save_profile(
    store: &Path,
    name: &str,
    credential_file: Option<&Path>,
) -> Result<ProfileMeta, String> {
    save_profile_with_overwrite(store, name, credential_file, false)
}

pub fn save_profile_with_overwrite(
    store: &Path,
    name: &str,
    credential_file: Option<&Path>,
    overwrite: bool,
) -> Result<ProfileMeta, String> {
    let name = validate_profile_name(name)?;
    let raw = match credential_file {
        Some(path) => read_credential_file(path)?,
        None => read_live_credential()?,
    };
    let fingerprint = credential_fingerprint(&raw);
    if fingerprint.is_empty() {
        return Err("Credential không có token để nhận diện account".into());
    }

    ensure_private_dir(store)?;
    ensure_private_dir(&profiles_dir(store))?;
    ensure_private_dir(&history_dir(store))?;
    let mut store_meta = load_store_meta(store)?;
    if let Some((other, _)) = store_meta
        .profiles
        .iter()
        .find(|(other_name, meta)| *other_name != &name && meta.fingerprint == fingerprint)
    {
        return Err(format!("Account này đã được lưu trong profile '{other}'"));
    }

    let now = utc_now();
    let previous = store_meta.profiles.get(&name);
    let same_account = previous
        .map(|p| p.fingerprint == fingerprint)
        .unwrap_or(false);
    if previous.is_some() && !same_account && !overwrite {
        return Err(format!(
            "Profile '{name}' đang thuộc account khác; chọn tên khác để tránh ghi đè credential"
        ));
    }
    let meta = ProfileMeta {
        name: name.clone(),
        email: credential_email(&raw),
        subject: credential_subject(&raw),
        fingerprint,
        auth_method: credential_auth_method(&raw),
        project_id: credential_project_id(&raw),
        added_at: previous
            .map(|p| p.added_at.clone())
            .unwrap_or_else(|| now.clone()),
        updated_at: now,
        quota: if same_account {
            previous.and_then(|p| p.quota.clone())
        } else {
            None
        },
        quota_error: None,
    };

    write_credential(store, &name, &raw)?;
    store_meta.profiles.insert(name.clone(), meta.clone());
    write_store_meta(store, &store_meta)?;
    Ok(meta)
}

pub fn list_profiles(store: &Path) -> Result<Vec<ProfileSummary>, String> {
    list_profiles_with_live_check(store, true)
}

pub fn list_profiles_with_live_check(
    store: &Path,
    check_live: bool,
) -> Result<Vec<ProfileSummary>, String> {
    let meta = load_store_meta(store)?;
    let live_fingerprint = if check_live {
        read_live_identity().map(|(fingerprint, _)| fingerprint)
    } else {
        None
    };
    Ok(meta
        .profiles
        .values()
        .map(|profile| ProfileSummary {
            active: live_fingerprint
                .as_deref()
                .map(|live| live == profile.fingerprint)
                .unwrap_or(false),
            credential_present: profile_path(store, &profile.name).exists(),
            meta: profile.clone(),
        })
        .collect())
}

pub fn suggested_profile_name(raw: &Value) -> String {
    let email = credential_email(raw);
    let base = if email == "unknown" {
        "antigravity"
    } else {
        email.as_str()
    };
    let sanitized: String = base
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | '+' | '@') {
                c
            } else {
                '-'
            }
        })
        .collect();
    let trimmed = sanitized.trim_matches('-');
    if trimmed.is_empty() {
        "antigravity".into()
    } else {
        trimmed.chars().take(80).collect()
    }
}

fn append_history(store: &Path, name: &str, entry: &QuotaHistoryEntry) -> Result<(), String> {
    ensure_private_dir(&history_dir(store))?;
    let path = history_path(store, name);
    let mut line =
        serde_json::to_vec(entry).map_err(|e| format!("Không encode được lịch sử quota: {e}"))?;
    line.push(b'\n');
    let mut file = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .map_err(|e| format!("Không ghi được lịch sử quota {}: {e}", path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600))
            .map_err(|e| format!("Không đặt được quyền lịch sử quota: {e}"))?;
    }
    file.write_all(&line)
        .map_err(|e| format!("Không ghi được lịch sử quota {}: {e}", path.display()))
}

pub fn read_history(store: &Path, name: &str) -> Result<Vec<QuotaHistoryEntry>, String> {
    let name = validate_profile_name(name)?;
    let path = history_path(store, &name);
    if !path.exists() {
        return Ok(vec![]);
    }
    let text = fs::read_to_string(&path)
        .map_err(|e| format!("Không đọc được lịch sử quota {}: {e}", path.display()))?;
    let mut entries = Vec::new();
    for (line_number, line) in text.lines().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        let entry = serde_json::from_str(line)
            .map_err(|e| format!("Lịch sử quota dòng {} không hợp lệ: {e}", line_number + 1))?;
        entries.push(entry);
    }
    Ok(entries)
}

fn record_refresh(
    store: &Path,
    name: &str,
    raw: &Value,
    token_refreshed: bool,
    quota_result: Result<QuotaSnapshot, String>,
) -> RefreshOutcome {
    let mut outcome = RefreshOutcome {
        name: name.to_string(),
        email: credential_email(raw),
        ok: quota_result.is_ok(),
        token_refreshed,
        quota: quota_result.as_ref().ok().cloned(),
        error: quota_result.as_ref().err().cloned(),
    };

    if let Err(e) = write_credential(store, name, raw) {
        outcome.ok = false;
        outcome.error = Some(match outcome.error {
            Some(existing) => format!("{existing}; không ghi lại credential: {e}"),
            None => format!("Không ghi lại credential: {e}"),
        });
        return outcome;
    }

    let history_entry = QuotaHistoryEntry {
        at: utc_now(),
        quota: outcome.quota.clone(),
        error: outcome.error.clone(),
    };
    if let Err(e) = append_history(store, name, &history_entry) {
        outcome.ok = false;
        outcome.error = Some(match outcome.error {
            Some(existing) => format!("{existing}; {e}"),
            None => e,
        });
    }

    match load_store_meta(store) {
        Ok(mut store_meta) => {
            if let Some(meta) = store_meta.profiles.get_mut(name) {
                meta.email = outcome.email.clone();
                meta.subject = credential_subject(raw);
                meta.fingerprint = credential_fingerprint(raw);
                meta.auth_method = credential_auth_method(raw);
                meta.project_id = credential_project_id(raw);
                meta.updated_at = utc_now();
                if let Some(q) = &outcome.quota {
                    meta.quota = Some(q.clone());
                    meta.quota_error = None;
                } else {
                    meta.quota_error = outcome.error.clone();
                }
                if let Err(e) = write_store_meta(store, &store_meta) {
                    outcome.ok = false;
                    outcome.error = Some(match outcome.error {
                        Some(existing) => format!("{existing}; {e}"),
                        None => e,
                    });
                }
            }
        }
        Err(e) => {
            outcome.ok = false;
            outcome.error = Some(match outcome.error {
                Some(existing) => format!("{existing}; {e}"),
                None => e,
            });
        }
    }
    outcome
}

pub fn refresh_profile(store: &Path, name: &str, config: &NetworkConfig) -> RefreshOutcome {
    let validated = match validate_profile_name(name) {
        Ok(name) => name,
        Err(e) => {
            return RefreshOutcome {
                name: name.to_string(),
                email: "unknown".into(),
                ok: false,
                token_refreshed: false,
                quota: None,
                error: Some(e),
            }
        }
    };
    let raw = match read_profile_credential(store, &validated) {
        Ok(raw) => raw,
        Err(e) => {
            return RefreshOutcome {
                name: validated,
                email: "unknown".into(),
                ok: false,
                token_refreshed: false,
                quota: None,
                error: Some(e),
            }
        }
    };

    let (raw, access_token, token_refreshed) = match quota::ensure_access_token(config, &raw) {
        Ok(result) => result,
        Err(e) => return record_refresh(store, &validated, &raw, false, Err(e)),
    };
    let quota_result = quota::fetch_quota(config, &raw, &access_token);
    record_refresh(store, &validated, &raw, token_refreshed, quota_result)
}

pub fn refresh_profiles(
    store: &Path,
    target: Option<&str>,
    config: &NetworkConfig,
) -> Vec<RefreshOutcome> {
    let names = match target {
        Some(name) => vec![name.to_string()],
        None => match load_store_meta(store) {
            Ok(meta) => meta.profiles.keys().cloned().collect(),
            Err(e) => {
                return vec![RefreshOutcome {
                    name: "store".into(),
                    email: "unknown".into(),
                    ok: false,
                    token_refreshed: false,
                    quota: None,
                    error: Some(e),
                }]
            }
        },
    };
    names
        .iter()
        .map(|name| refresh_profile(store, name, config))
        .collect()
}

pub fn format_reset_time(value: Option<&str>) -> String {
    let Some(value) = value.map(str::trim).filter(|s| !s.is_empty()) else {
        return "—".into();
    };
    match DateTime::parse_from_rfc3339(value) {
        Ok(dt) => dt
            .with_timezone(&chrono::Local)
            .format("%H:%M %d/%m")
            .to_string(),
        Err(_) => value.to_string(),
    }
}

pub fn bucket_label(bucket: Option<&QuotaBucket>) -> String {
    match bucket.and_then(|b| b.remaining_percent) {
        Some(percent) => {
            let reset = format_reset_time(bucket.and_then(|b| b.reset_time.as_deref()));
            if reset == "—" {
                format!("{percent}%")
            } else {
                format!("{percent}% · reset {reset}")
            }
        }
        None => "—".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::io::{Read, Write as IoWrite};
    use std::net::{TcpListener, TcpStream};
    use std::sync::{Arc, Mutex};
    use std::thread::JoinHandle;

    fn temp_dir(name: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "fox-accounts-tool-accounts-test-{}-{name}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();
        path
    }

    fn nested_credential(email: &str) -> Value {
        let header = URL_SAFE_NO_PAD.encode(br#"{"alg":"none"}"#);
        let payload = URL_SAFE_NO_PAD
            .encode(format!(r#"{{"email":"{email}","sub":"subject-1"}}"#).as_bytes());
        json!({
            "token": {
                "access_token": "access-test",
                "token_type": "Bearer",
                "refresh_token": "refresh-test",
                "expiry": "2099-01-01T00:00:00Z"
            },
            "auth_method": "consumer",
            "id_token": format!("{header}.{payload}.sig")
        })
    }

    #[test]
    fn profile_names_reject_paths() {
        assert!(validate_profile_name("work").is_ok());
        assert!(validate_profile_name("me@example.com").is_ok());
        assert!(validate_profile_name("").is_err());
        assert!(validate_profile_name("../x").is_err());
        assert!(validate_profile_name("a/b").is_err());
        assert!(validate_profile_name("..").is_err());
    }

    #[test]
    fn canonicalizes_flat_gemini_credential() {
        let raw = json!({
            "access_token": "flat-access",
            "refresh_token": "flat-refresh",
            "scope": "scope-value",
            "token_type": "Bearer",
            "expiry_date": 4102444800000i64
        });
        let canonical = canonicalize_credential(raw).unwrap();
        assert_eq!(credential_access_token(&canonical), Some("flat-access"));
        assert_eq!(credential_refresh_token(&canonical), Some("flat-refresh"));
        assert_eq!(credential_expiry(&canonical), Some("2100-01-01T00:00:00Z"));
        assert!(canonical.get("access_token").is_none());
        assert_eq!(
            canonical.get("scope").and_then(Value::as_str),
            Some("scope-value")
        );
    }

    #[test]
    fn parses_keychain_base64_envelope() {
        let inner = serde_json::to_string(&nested_credential("user@example.com")).unwrap();
        let wrapped = format!("{}{}", KEYCHAIN_BASE64_PREFIX, B64.encode(inner));
        let parsed = parse_credential_document(&wrapped).unwrap();
        assert_eq!(credential_email(&parsed), "user@example.com");
        assert_eq!(credential_subject(&parsed), "subject-1");
    }

    #[test]
    fn save_list_and_read_profile_roundtrip_encrypted() {
        let dir = temp_dir("roundtrip");
        let fixture = dir.join("fixture.json");
        fs::write(
            &fixture,
            serde_json::to_vec_pretty(&nested_credential("user@example.com")).unwrap(),
        )
        .unwrap();
        let meta = save_profile(&dir, "work", Some(&fixture)).unwrap();
        assert_eq!(meta.email, "user@example.com");
        assert_eq!(meta.fingerprint.len(), 16);

        let stored = fs::read_to_string(profile_path(&dir, "work")).unwrap();
        assert!(stored.starts_with(ENCRYPTED_PREFIX));
        assert!(!stored.contains("refresh-test"));
        assert!(!stored.contains("access-test"));

        let raw = read_profile_credential(&dir, "work").unwrap();
        assert_eq!(credential_refresh_token(&raw), Some("refresh-test"));
        let profiles = list_profiles(&dir).unwrap();
        assert_eq!(profiles.len(), 1);
        assert!(profiles[0].credential_present);
        assert!(!profiles[0].active);
    }

    #[test]
    fn rejects_duplicate_account_under_another_name() {
        let dir = temp_dir("duplicate");
        let fixture = dir.join("fixture.json");
        fs::write(
            &fixture,
            serde_json::to_vec_pretty(&nested_credential("user@example.com")).unwrap(),
        )
        .unwrap();
        save_profile(&dir, "work", Some(&fixture)).unwrap();
        let err = save_profile(&dir, "other", Some(&fixture)).unwrap_err();
        assert!(err.contains("work"));
    }

    #[test]
    fn quota_bucket_lookup_prefers_lowest_remaining() {
        let snapshot = QuotaSnapshot {
            tier: "Pro".into(),
            project_id: None,
            fetched_at: "2026-01-01T00:00:00Z".into(),
            buckets: vec![
                QuotaBucket {
                    group_key: "gemini".into(),
                    group_name: "Gemini".into(),
                    window: "5h".into(),
                    remaining_percent: Some(80),
                    reset_time: None,
                    disabled: false,
                },
                QuotaBucket {
                    group_key: "gemini".into(),
                    group_name: "Gemini".into(),
                    window: "5h".into(),
                    remaining_percent: Some(20),
                    reset_time: None,
                    disabled: false,
                },
            ],
        };
        assert_eq!(
            snapshot.bucket("gemini", "5h").unwrap().remaining_percent,
            Some(20)
        );
    }

    struct MockCloud {
        base: String,
        requests: Arc<Mutex<Vec<(String, String, String)>>>,
        handle: JoinHandle<()>,
    }

    fn read_mock_request(stream: &mut TcpStream) -> (String, String, String) {
        stream
            .set_read_timeout(Some(std::time::Duration::from_secs(5)))
            .unwrap();
        let mut raw = Vec::new();
        let mut buf = [0u8; 2048];
        let header_end = loop {
            if let Some(pos) = raw.windows(4).position(|window| window == b"\r\n\r\n") {
                break pos + 4;
            }
            let n = stream.read(&mut buf).unwrap();
            assert!(n > 0, "mock request ended before headers");
            raw.extend_from_slice(&buf[..n]);
            assert!(raw.len() < 64 * 1024, "mock request headers too large");
        };
        let head = String::from_utf8_lossy(&raw[..header_end]).to_string();
        let mut lines = head.lines();
        let request_line = lines.next().unwrap();
        let path = request_line.split_whitespace().nth(1).unwrap().to_string();
        let mut content_length = 0usize;
        let mut authorization = String::new();
        for line in lines {
            let Some((name, value)) = line.split_once(':') else {
                continue;
            };
            if name.eq_ignore_ascii_case("content-length") {
                content_length = value.trim().parse().unwrap();
            } else if name.eq_ignore_ascii_case("authorization") {
                authorization = value.trim().to_string();
            }
        }
        while raw.len() < header_end + content_length {
            let n = stream.read(&mut buf).unwrap();
            assert!(n > 0, "mock request ended before body");
            raw.extend_from_slice(&buf[..n]);
        }
        let body =
            String::from_utf8_lossy(&raw[header_end..header_end + content_length]).to_string();
        (path, authorization, body)
    }

    fn write_mock_response(stream: &mut TcpStream, body: &str) {
        let response = format!(
            "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
            body.len(),
            body
        );
        stream.write_all(response.as_bytes()).unwrap();
    }

    fn start_mock_cloud(expected_requests: usize) -> MockCloud {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let requests_thread = Arc::clone(&requests);
        let handle = std::thread::spawn(move || {
            for _ in 0..expected_requests {
                let (mut stream, _) = listener.accept().unwrap();
                let (path, authorization, body) = read_mock_request(&mut stream);
                requests_thread
                    .lock()
                    .unwrap()
                    .push((path.clone(), authorization, body));
                let response = match path.as_str() {
                    "/token" => {
                        r#"{"access_token":"new-access","token_type":"Bearer","expires_in":3600}"#
                    }
                    "/v1internal:loadCodeAssist" => {
                        r#"{"cloudaicompanionProject":"resolved-project","paidTier":{"id":"g1-pro-tier","name":"Pro"}}"#
                    }
                    "/v1internal:retrieveUserQuotaSummary" => {
                        r#"{"groups":[{"displayName":"Gemini Models","buckets":[{"bucketId":"gemini-5h","window":"5h","remainingFraction":0.37,"resetTime":"2026-01-01T01:00:00Z"},{"bucketId":"gemini-weekly","window":"weekly","remainingFraction":0.72,"resetTime":"2026-01-08T01:00:00Z"}]},{"displayName":"Claude and GPT models","buckets":[{"bucketId":"3p-5h","window":"5h","remainingFraction":1,"resetTime":"2026-01-01T01:00:00Z"}]}]}"#
                    }
                    other => panic!("unexpected mock path: {other}"),
                };
                write_mock_response(&mut stream, response);
            }
        });
        MockCloud {
            base: format!("http://{addr}"),
            requests,
            handle,
        }
    }

    #[test]
    fn refresh_profile_end_to_end_refreshes_token_fetches_quota_and_writes_history() {
        let dir = temp_dir("refresh-e2e");
        let mut credential = nested_credential("user@example.com");
        if let Some(value) = credential.pointer_mut("/token/expiry") {
            *value = Value::String("2000-01-01T00:00:00Z".into());
        }
        let fixture = dir.join("expired-fixture.json");
        fs::write(&fixture, serde_json::to_vec_pretty(&credential).unwrap()).unwrap();
        save_profile(&dir, "work", Some(&fixture)).unwrap();

        let server = start_mock_cloud(3);
        let config = NetworkConfig::local_test(
            format!("{}/token", server.base),
            format!("{}/v1internal", server.base),
            quota::ClientPair {
                id: "test-client".into(),
                secret: "test-secret".into(),
            },
        );
        let outcome = refresh_profile(&dir, "work", &config);
        assert!(outcome.ok, "refresh failed: {:?}", outcome.error);
        assert!(outcome.token_refreshed);
        let quota = outcome.quota.as_ref().unwrap();
        assert_eq!(quota.tier, "Pro");
        assert_eq!(quota.project_id.as_deref(), Some("resolved-project"));
        assert_eq!(
            quota.bucket("gemini", "5h").unwrap().remaining_percent,
            Some(37)
        );

        server.handle.join().unwrap();
        let requests = server.requests.lock().unwrap();
        assert_eq!(requests.len(), 3);
        assert_eq!(requests[0].0, "/token");
        assert!(requests[0].2.contains("grant_type=refresh_token"));
        assert!(requests[0].2.contains("client_id=test-client"));
        assert!(requests[0].2.contains("client_secret=test-secret"));
        assert!(requests[0].2.contains("refresh_token=refresh-test"));
        assert_eq!(requests[1].0, "/v1internal:loadCodeAssist");
        assert_eq!(requests[1].1, "Bearer new-access");
        assert!(!requests[1].2.contains("resolved-project"));
        assert!(requests[1].2.contains("cloudaicompanionProject"));
        assert_eq!(requests[2].0, "/v1internal:retrieveUserQuotaSummary");
        assert!(requests[2].2.contains("resolved-project"));
        drop(requests);

        let stored_raw = read_profile_credential(&dir, "work").unwrap();
        assert_eq!(credential_access_token(&stored_raw), Some("new-access"));
        assert_eq!(credential_refresh_token(&stored_raw), Some("refresh-test"));

        let stored_text = fs::read_to_string(profile_path(&dir, "work")).unwrap();
        assert!(stored_text.starts_with(ENCRYPTED_PREFIX));
        assert!(!stored_text.contains("new-access"));
        assert!(!stored_text.contains("refresh-test"));
        let meta_text = fs::read_to_string(meta_path(&dir)).unwrap();
        assert!(!meta_text.contains("new-access"));
        assert!(!meta_text.contains("refresh-test"));

        let profiles = list_profiles_with_live_check(&dir, false).unwrap();
        assert_eq!(profiles[0].meta.quota.as_ref().unwrap().tier, "Pro");
        assert!(profiles[0].meta.quota_error.is_none());
        let history = read_history(&dir, "work").unwrap();
        assert_eq!(history.len(), 1);
        assert_eq!(history[0].quota.as_ref().unwrap().tier, "Pro");
        let history_text = fs::read_to_string(history_path(&dir, "work")).unwrap();
        assert!(!history_text.contains("new-access"));
        assert!(!history_text.contains("refresh-test"));
    }
    #[test]
    fn flat_expiry_accepts_epoch_units() {
        for timestamp in [
            serde_json::json!(1_780_000_000),
            serde_json::json!(1_780_000_000_000i64),
            serde_json::json!(1_780_000_000_000_000i64),
        ] {
            let expiry = expiry_from_flat_value(&timestamp).unwrap();
            assert!(expiry.as_str().unwrap().starts_with("2026-"));
        }
    }

    #[test]
    fn fingerprint_scopes_gcp_subject_by_project() {
        let id_token = "x.eyJzdWIiOiJzYW1lLXN1YiJ9.sig";
        let consumer = serde_json::json!({
            "token": {"access_token":"a","refresh_token":"r"},
            "auth_method": "consumer",
            "id_token": id_token
        });
        let gcp_a = serde_json::json!({
            "token": {"access_token":"a","refresh_token":"r"},
            "auth_method": "gcp",
            "project_id": "project-a",
            "id_token": id_token
        });
        let mut gcp_b = gcp_a.clone();
        gcp_b["project_id"] = serde_json::json!("project-b");
        assert_ne!(credential_fingerprint(&consumer), credential_fingerprint(&gcp_a));
        assert_ne!(credential_fingerprint(&gcp_a), credential_fingerprint(&gcp_b));
    }

    #[test]
    fn fingerprint_prefers_stable_subject_over_rotating_tokens() {
        let mut credential = nested_credential("user@example.com");
        let before = credential_fingerprint(&credential);
        if let Some(value) = credential.pointer_mut("/token/refresh_token") {
            *value = Value::String("rotated-refresh".into());
        }
        assert_eq!(credential_fingerprint(&credential), before);
    }

    #[test]
    fn refuses_to_overwrite_profile_with_a_different_account() {
        let dir = temp_dir("overwrite-guard");
        let first_fixture = dir.join("first.json");
        fs::write(
            &first_fixture,
            serde_json::to_vec_pretty(&nested_credential("user@example.com")).unwrap(),
        )
        .unwrap();
        save_profile(&dir, "work", Some(&first_fixture)).unwrap();

        let mut second = nested_credential("other@example.com");
        let header = URL_SAFE_NO_PAD.encode(br#"{"alg":"none"}"#);
        let payload = URL_SAFE_NO_PAD.encode(br#"{"email":"other@example.com","sub":"subject-2"}"#);
        second["id_token"] = Value::String(format!("{header}.{payload}.sig"));
        let second_fixture = dir.join("second.json");
        fs::write(&second_fixture, serde_json::to_vec_pretty(&second).unwrap()).unwrap();
        let err = save_profile(&dir, "work", Some(&second_fixture)).unwrap_err();
        assert!(err.contains("account khác"));
    }
}
