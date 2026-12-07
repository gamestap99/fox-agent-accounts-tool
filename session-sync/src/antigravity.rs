use crate::sync;
use std::collections::{BTreeSet, HashSet};
use std::fs;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

pub const WHITELIST: &[&str] = &[
    "conversations",
    "brain",
    "annotations",
    "conversation_summaries.db",
    "conversation_summaries.db-wal",
    "conversation_summaries.db-shm",
    "agyhub_summaries_proto.pb",
    "antigravity_state.pbtxt",
];

const APP_OPEN: &str = "App Antigravity đang mở. Thoát hẳn app (⌘Q) rồi thử lại.";
static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Default, Debug)]
pub struct Status {
    pub exists: bool,
    pub sessions: usize,
    pub brain_dirs: usize,
    pub annotations: usize,
    pub total_bytes: u64,
    pub present: Vec<String>,
}

#[derive(Clone, Debug)]
pub struct BackupEntry {
    pub name: String,
    pub path: PathBuf,
    pub size: u64,
    pub modified: String,
}

#[derive(Debug)]
pub struct BackupDone {
    pub archive: PathBuf,
    pub items: Vec<String>,
    pub size: u64,
}

#[derive(Debug)]
pub struct RestorePlan {
    pub archive: PathBuf,
    pub items: Vec<String>,
    pub file_count: usize,
}

#[derive(Debug)]
pub struct RestoreDone {
    pub items: Vec<String>,
    pub pre_backup: Option<PathBuf>,
}

struct TempDirGuard(PathBuf);

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

pub fn default_root() -> PathBuf {
    sync::home().join(".gemini/antigravity")
}

pub fn default_backup_dir() -> PathBuf {
    sync::home().join(".antigravity-session-backups")
}

pub fn antigravity_listed(ps_output: &str) -> Result<bool, String> {
    if ps_output.trim().is_empty() {
        return Err("Lệnh ps kiểm tra app Antigravity không trả về dòng nào, coi như app đang mở.".into());
    }
    Ok(ps_output.lines().any(|line| {
        let t = line.trim();
        t == "Antigravity" || t.ends_with("/Antigravity") || t.contains("/Antigravity.app/")
    }))
}

pub fn app_running() -> Result<bool, String> {
    let out = Command::new("/bin/ps")
        .args(["-Ao", "comm="])
        .output()
        .map_err(|e| format!("Không chạy được lệnh ps để kiểm tra app Antigravity ({e}), coi như app đang mở."))?;
    if !out.status.success() {
        return Err(format!(
            "Lệnh ps kiểm tra app Antigravity thất bại ({}), coi như app đang mở.",
            out.status
        ));
    }
    antigravity_listed(&String::from_utf8_lossy(&out.stdout))
}

fn ensure_closed() -> Result<(), String> {
    if app_running()? {
        return Err(APP_OPEN.into());
    }
    Ok(())
}

fn present_items(root: &Path) -> Vec<String> {
    WHITELIST
        .iter()
        .filter(|name| fs::symlink_metadata(root.join(name)).is_ok())
        .map(|s| (*s).to_string())
        .collect()
}

fn dir_size(path: &Path) -> u64 {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return 0;
    };
    if meta.is_symlink() {
        return 0;
    }
    if !meta.is_dir() {
        return meta.len();
    }
    let Ok(rd) = fs::read_dir(path) else {
        return 0;
    };
    rd.flatten().map(|e| dir_size(&e.path())).sum()
}

pub fn status(root: &Path) -> Status {
    let exists = root.is_dir();
    if !exists {
        return Status::default();
    }
    let present = present_items(root);
    let mut stems = HashSet::new();
    if let Ok(rd) = fs::read_dir(root.join("conversations")) {
        for entry in rd.flatten() {
            if let Some(name) = entry.file_name().to_str() {
                if let Some(stem) = name.strip_suffix(".db").or_else(|| name.strip_suffix(".pb")) {
                    stems.insert(stem.to_string());
                }
            }
        }
    }
    let brain_dirs = fs::read_dir(root.join("brain"))
        .map(|rd| rd.flatten().filter(|e| e.path().is_dir()).count())
        .unwrap_or(0);
    let annotations = fs::read_dir(root.join("annotations"))
        .map(|rd| rd.flatten().filter(|e| e.path().is_file()).count())
        .unwrap_or(0);
    let total_bytes = present.iter().map(|name| dir_size(&root.join(name))).sum();
    Status {
        exists,
        sessions: stems.len(),
        brain_dirs,
        annotations,
        total_bytes,
        present,
    }
}

fn mtime_secs(p: &Path) -> u64 {
    fs::metadata(p)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn fmt_time(secs: u64) -> String {
    if secs == 0 {
        return "—".into();
    }
    Command::new("date")
        .args(["-r", &secs.to_string(), "+%Y-%m-%d %H:%M"])
        .output()
        .ok()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "—".into())
}

fn timestamp_slug() -> String {
    Command::new("date")
        .arg("+%Y%m%d-%H%M%S")
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| {
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_secs().to_string())
                .unwrap_or_else(|_| "0".into())
        })
}

pub fn format_bytes(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = KB * 1024.0;
    const GB: f64 = MB * 1024.0;
    let b = bytes as f64;
    if b >= GB {
        format!("{:.1} GB", b / GB)
    } else if b >= MB {
        format!("{:.1} MB", b / MB)
    } else if b >= KB {
        format!("{:.1} KB", b / KB)
    } else {
        format!("{bytes} B")
    }
}

pub fn list_backups(backup_dir: &Path) -> Vec<BackupEntry> {
    let Ok(rd) = fs::read_dir(backup_dir) else {
        return vec![];
    };
    let mut entries: Vec<(u64, BackupEntry)> = rd
        .flatten()
        .filter_map(|e| {
            let path = e.path();
            let meta = fs::metadata(&path).ok()?;
            if !meta.is_file() {
                return None;
            }
            let name = e.file_name().to_str()?.to_string();
            if !name.starts_with("antigravity-") || !name.ends_with(".tar.gz") {
                return None;
            }
            let secs = mtime_secs(&path);
            Some((
                secs,
                BackupEntry {
                    name,
                    path,
                    size: meta.len(),
                    modified: fmt_time(secs),
                },
            ))
        })
        .collect();
    entries.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.name.cmp(&a.1.name)));
    entries.into_iter().map(|(_, e)| e).collect()
}

fn next_archive_path(backup_dir: &Path, prefix: &str) -> PathBuf {
    let ts = timestamp_slug();
    let first = backup_dir.join(format!("{prefix}-{ts}.tar.gz"));
    if fs::symlink_metadata(&first).is_err() {
        return first;
    }
    (1..)
        .map(|n| backup_dir.join(format!("{prefix}-{ts}-{n}.tar.gz")))
        .find(|p| fs::symlink_metadata(p).is_err())
        .unwrap()
}

fn create_archive(
    root: &Path,
    items: &[String],
    backup_dir: &Path,
    prefix: &str,
    guard: &dyn Fn() -> Result<(), String>,
) -> Result<(PathBuf, u64), String> {
    guard()?;
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(backup_dir)
        .map_err(|e| format!("{}: {e}", backup_dir.display()))?;
    let final_path = next_archive_path(backup_dir, prefix);
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_path = backup_dir.join(format!(".{prefix}-{}-{seq}.tar.gz.tmp", std::process::id()));
    let status = Command::new("tar")
        .env("COPYFILE_DISABLE", "1")
        .arg("-czf")
        .arg(&tmp_path)
        .arg("-C")
        .arg(root)
        .args(items)
        .status()
        .map_err(|e| {
            let _ = fs::remove_file(&tmp_path);
            format!("Không chạy được lệnh tar: {e}")
        })?;
    if !status.success() {
        let _ = fs::remove_file(&tmp_path);
        return Err("Sao lưu Antigravity thất bại.".into());
    }
    if let Err(e) = fs::set_permissions(&tmp_path, fs::Permissions::from_mode(0o600)) {
        let _ = fs::remove_file(&tmp_path);
        return Err(format!("{}: {e}", tmp_path.display()));
    }
    if let Err(e) = guard() {
        let _ = fs::remove_file(&tmp_path);
        return Err(e);
    }
    let size = fs::metadata(&tmp_path).map(|m| m.len()).unwrap_or(0);
    if let Err(e) = fs::rename(&tmp_path, &final_path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(format!("{}: {e}", final_path.display()));
    }
    Ok((final_path, size))
}

pub fn backup_with_guard(
    root: &Path,
    backup_dir: &Path,
    guard: &dyn Fn() -> Result<(), String>,
) -> Result<BackupDone, String> {
    guard()?;
    let items = present_items(root);
    if items.is_empty() {
        return Err(format!("Không có dữ liệu phiên Antigravity nào trong {}.", root.display()));
    }
    let (archive, size) = create_archive(root, &items, backup_dir, "antigravity", guard)?;
    Ok(BackupDone { archive, items, size })
}

pub fn backup(root: &Path, backup_dir: &Path) -> Result<BackupDone, String> {
    backup_with_guard(root, backup_dir, &ensure_closed)
}

fn parse_archive_entry(raw: &str) -> Result<Option<String>, String> {
    let entry = raw.trim();
    if entry.is_empty() {
        return Ok(None);
    }
    if entry.starts_with('/') {
        return Err(format!("Archive chứa đường dẫn tuyệt đối không hợp lệ: {entry}"));
    }
    let mut trimmed = entry;
    while let Some(rest) = trimmed.strip_prefix("./") {
        trimmed = rest;
    }
    if trimmed.is_empty() || trimmed == "." {
        return Ok(None);
    }
    let mut first_normal: Option<String> = None;
    for comp in Path::new(trimmed).components() {
        match comp {
            Component::RootDir | Component::Prefix(_) | Component::ParentDir => {
                return Err(format!("Archive chứa đường dẫn không an toàn: {entry}"));
            }
            Component::CurDir => {}
            Component::Normal(part) => {
                if first_normal.is_none() {
                    let s = part
                        .to_str()
                        .ok_or_else(|| format!("Tên mục không hợp lệ trong archive: {entry}"))?;
                    first_normal = Some(s.to_string());
                }
            }
        }
    }
    let Some(top) = first_normal else {
        return Ok(None);
    };
    if !WHITELIST.contains(&top.as_str()) {
        return Err(format!("Archive chứa mục ngoài danh sách cho phép: {entry}"));
    }
    Ok(Some(top))
}

fn validate_tar_verbose_listing(listing: &str) -> Result<usize, String> {
    let mut count = 0usize;
    for line in listing.lines() {
        let trimmed = line.trim_end();
        if trimmed.is_empty() {
            continue;
        }
        count += 1;
        match trimmed.chars().next() {
            Some('-') | Some('d') => {}
            Some('l') => return Err(format!("Archive chứa symlink không được phép: {trimmed}")),
            Some('h') => return Err(format!("Archive chứa hardlink không được phép: {trimmed}")),
            Some('p') | Some('c') | Some('b') => {
                return Err(format!("Archive chứa mục đặc biệt không được phép: {trimmed}"));
            }
            _ => return Err(format!("Archive chứa mục không hợp lệ: {trimmed}")),
        }
    }
    Ok(count)
}

pub fn restore_plan(archive: &Path, _root: &Path) -> Result<RestorePlan, String> {
    let meta = fs::metadata(archive)
        .map_err(|_| format!("Không tìm thấy file sao lưu {}", archive.display()))?;
    if !meta.is_file() {
        return Err(format!("{} không phải file sao lưu hợp lệ.", archive.display()));
    }
    let verbose = Command::new("tar")
        .arg("-tvzf")
        .arg(archive)
        .output()
        .map_err(|e| format!("Không chạy được lệnh tar: {e}"))?;
    if !verbose.status.success() {
        return Err(format!("Không đọc được archive {}.", archive.display()));
    }
    let verbose_count = validate_tar_verbose_listing(&String::from_utf8_lossy(&verbose.stdout))?;

    let out = Command::new("tar")
        .arg("-tzf")
        .arg(archive)
        .output()
        .map_err(|e| format!("Không chạy được lệnh tar: {e}"))?;
    if !out.status.success() {
        return Err(format!("Không đọc được archive {}.", archive.display()));
    }
    let listing = String::from_utf8_lossy(&out.stdout);
    let mut found = BTreeSet::new();
    let mut file_count = 0usize;
    let mut entry_count = 0usize;
    for line in listing.lines() {
        if line.trim().is_empty() {
            continue;
        }
        entry_count += 1;
        if let Some(top) = parse_archive_entry(line)? {
            found.insert(top);
            if !line.trim_end().ends_with('/') {
                file_count += 1;
            }
        }
    }
    if verbose_count != entry_count {
        return Err("Danh sách mục trong archive không nhất quán.".into());
    }
    if found.is_empty() {
        return Err("Archive không chứa dữ liệu phiên Antigravity nào.".into());
    }
    let items: Vec<String> = WHITELIST
        .iter()
        .filter(|w| found.contains(**w))
        .map(|w| (*w).to_string())
        .collect();
    Ok(RestorePlan {
        archive: archive.to_path_buf(),
        items,
        file_count,
    })
}

fn validate_extracted_tree(staging: &Path) -> Result<(), String> {
    for entry in fs::read_dir(staging).map_err(|e| format!("{}: {e}", staging.display()))? {
        let entry = entry.map_err(|e| format!("{}: {e}", staging.display()))?;
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            return Err("Archive chứa mục có tên không hợp lệ.".into());
        };
        if !WHITELIST.contains(&name_str) {
            return Err(format!("Archive chứa mục ngoài danh sách cho phép: {name_str}"));
        }
    }
    fn walk(dir: &Path) -> Result<(), String> {
        for entry in fs::read_dir(dir).map_err(|e| format!("{}: {e}", dir.display()))? {
            let entry = entry.map_err(|e| format!("{}: {e}", dir.display()))?;
            let path = entry.path();
            let meta = fs::symlink_metadata(&path).map_err(|e| format!("{}: {e}", path.display()))?;
            let ft = meta.file_type();
            if ft.is_symlink() {
                return Err(format!("Archive chứa symlink không được phép: {}", path.display()));
            }
            if ft.is_dir() {
                walk(&path)?;
            } else if ft.is_file() {
                if meta.nlink() != 1 {
                    return Err(format!("Archive chứa hardlink không được phép: {}", path.display()));
                }
            } else {
                return Err(format!("Archive chứa mục đặc biệt không được phép: {}", path.display()));
            }
        }
        Ok(())
    }
    walk(staging)
}

fn create_staging_dir(root: &Path) -> Result<TempDirGuard, String> {
    let parent = root.parent().unwrap_or(root);
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(parent)
        .map_err(|e| format!("{}: {e}", parent.display()))?;
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let staging = parent.join(format!(".antigravity-restore-{}-{seq}", std::process::id()));
    fs::DirBuilder::new()
        .mode(0o700)
        .create(&staging)
        .map_err(|e| format!("{}: {e}", staging.display()))?;
    Ok(TempDirGuard(staging))
}

fn rollback_swap(
    swapped: &[(PathBuf, PathBuf)],
    moved_old: &[(PathBuf, PathBuf)],
    rename_fn: &mut dyn FnMut(&Path, &Path) -> std::io::Result<()>,
) -> Vec<String> {
    let mut errs = Vec::new();
    for (dst, src) in swapped.iter().rev() {
        if let Err(e) = rename_fn(dst, src) {
            errs.push(format!("{}: {e}", dst.display()));
        }
    }
    for (old_slot, dst) in moved_old.iter().rev() {
        if let Err(e) = rename_fn(old_slot, dst) {
            errs.push(format!("{}: {e}", dst.display()));
        }
    }
    errs
}

fn format_swap_error(
    target: &Path,
    err: std::io::Error,
    rb_errs: &[String],
    pre_backup: Option<&Path>,
) -> String {
    if rb_errs.is_empty() {
        return format!("Khôi phục thất bại tại {} ({err}); đã hoàn tác về trạng thái cũ.", target.display());
    }
    let joined = rb_errs.join("; ");
    match pre_backup {
        Some(pb) => format!(
            "Khôi phục thất bại tại {} ({err}) và hoàn tác bị lỗi ({joined}). Dùng bản dự phòng tại {} để khôi phục lại.",
            target.display(),
            pb.display()
        ),
        None => format!(
            "Khôi phục thất bại tại {} ({err}) và hoàn tác bị lỗi ({joined}).",
            target.display()
        ),
    }
}

fn swap_from_staging_with(
    staging: &Path,
    root: &Path,
    items: &[String],
    pre_backup: Option<&Path>,
    rename_fn: &mut dyn FnMut(&Path, &Path) -> std::io::Result<()>,
) -> Result<(), String> {
    let install_items: Vec<&String> = items
        .iter()
        .filter(|item| fs::symlink_metadata(staging.join(item)).is_ok())
        .collect();

    let mut old_names: Vec<&str> = Vec::new();
    if items.iter().any(|i| i == "conversation_summaries.db") {
        for sidecar in ["conversation_summaries.db-wal", "conversation_summaries.db-shm"] {
            if !items.iter().any(|i| i == sidecar) && fs::symlink_metadata(root.join(sidecar)).is_ok() {
                old_names.push(sidecar);
            }
        }
    }
    for item in &install_items {
        if fs::symlink_metadata(root.join(item)).is_ok() {
            old_names.push(item.as_str());
        }
    }

    let mut moved_old: Vec<(PathBuf, PathBuf)> = Vec::new();
    let mut swapped: Vec<(PathBuf, PathBuf)> = Vec::new();

    for name in old_names {
        let dst = root.join(name);
        let old_slot = staging.join(format!(".old-{name}"));
        if let Err(e) = rename_fn(&dst, &old_slot) {
            let rb_errs = rollback_swap(&swapped, &moved_old, rename_fn);
            return Err(format_swap_error(&dst, e, &rb_errs, pre_backup));
        }
        moved_old.push((old_slot, dst));
    }

    for item in install_items {
        let src = staging.join(item);
        let dst = root.join(item);
        if let Err(e) = rename_fn(&src, &dst) {
            let rb_errs = rollback_swap(&swapped, &moved_old, rename_fn);
            return Err(format_swap_error(&dst, e, &rb_errs, pre_backup));
        }
        swapped.push((dst, src));
    }
    Ok(())
}

fn restore_apply_with_ops(
    archive: &Path,
    root: &Path,
    backup_dir: &Path,
    guard: &dyn Fn() -> Result<(), String>,
    rename_fn: &mut dyn FnMut(&Path, &Path) -> std::io::Result<()>,
) -> Result<RestoreDone, String> {
    guard()?;
    let plan = restore_plan(archive, root)?;
    let existing = present_items(root);
    let pre_backup = if existing.is_empty() {
        None
    } else {
        let (path, _) = create_archive(root, &existing, backup_dir, "antigravity-pre-restore", guard)?;
        Some(path)
    };
    let staging_guard = create_staging_dir(root)?;
    let staging = &staging_guard.0;
    let status = Command::new("tar")
        .arg("-xzf")
        .arg(archive)
        .arg("-C")
        .arg(staging)
        .status()
        .map_err(|e| format!("Không chạy được lệnh tar: {e}"))?;
    if !status.success() {
        return Err("Giải nén bản sao lưu thất bại, chưa thay đổi dữ liệu.".into());
    }
    validate_extracted_tree(staging)?;
    guard()?;
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(root)
        .map_err(|e| format!("{}: {e}", root.display()))?;

    swap_from_staging_with(staging, root, &plan.items, pre_backup.as_deref(), rename_fn)?;
    Ok(RestoreDone {
        items: plan.items,
        pre_backup,
    })
}

pub fn restore_apply_with_guard(
    archive: &Path,
    root: &Path,
    backup_dir: &Path,
    guard: &dyn Fn() -> Result<(), String>,
) -> Result<RestoreDone, String> {
    restore_apply_with_ops(archive, root, backup_dir, guard, &mut |a, b| fs::rename(a, b))
}

pub fn restore_apply(archive: &Path, root: &Path, backup_dir: &Path) -> Result<RestoreDone, String> {
    restore_apply_with_guard(archive, root, backup_dir, &ensure_closed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    use std::os::unix::fs::symlink;

    struct Fx {
        base: PathBuf,
        root: PathBuf,
        backups: PathBuf,
    }

    impl Fx {
        fn new(name: &str) -> Self {
            let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
            let base = std::env::temp_dir().join(format!(
                "ag-sync-test-{}-{name}-{seq}",
                std::process::id()
            ));
            let _ = fs::remove_dir_all(&base);
            let root = base.join("antigravity");
            let backups = base.join("backups");
            fs::create_dir_all(&root).unwrap();
            Self { base, root, backups }
        }

        fn put(&self, rel: &str, data: &[u8]) {
            let p = self.root.join(rel);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, data).unwrap();
        }

        fn read(&self, rel: &str) -> Vec<u8> {
            fs::read(self.root.join(rel)).unwrap()
        }

        fn exists(&self, rel: &str) -> bool {
            fs::symlink_metadata(self.root.join(rel)).is_ok()
        }
    }

    impl Drop for Fx {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.base);
        }
    }

    fn ok_guard() -> Result<(), String> {
        Ok(())
    }

    #[test]
    fn antigravity_listed_matches_app_and_bundle_binaries_only() {
        assert_eq!(antigravity_listed("zsh\nAntigravity\nFinder\n"), Ok(true));
        assert_eq!(
            antigravity_listed("/Applications/Antigravity.app/Contents/MacOS/Antigravity\n"),
            Ok(true)
        );
        assert_eq!(
            antigravity_listed(
                "/Applications/Antigravity.app/Contents/Resources/bin/language_server\n"
            ),
            Ok(true)
        );
        assert_eq!(antigravity_listed("zsh\nClaude\nAntigravityHelper\n"), Ok(false));
        assert!(antigravity_listed("   \n\t").is_err());
    }

    #[test]
    fn backup_includes_only_whitelist_sets_permissions_and_blocks_when_running() {
        let fx = Fx::new("backup-wl");
        fx.put("conversations/s1.db", b"db1");
        fx.put("conversations/s1.pb", b"pb1");
        fx.put("conversations/s2.pb", b"pb2");
        fx.put("brain/s1/note.md", b"brain");
        fx.put("annotations/a1.json", b"{}");
        fx.put("conversation_summaries.db", b"sqlite");
        fx.put("antigravity_state.pbtxt", b"state");
        fx.put("daemon/sock", b"secret-daemon");
        fx.put("oauth_creds.json", b"secret-token");
        fx.put("cache/tmp.bin", b"cache");

        let st = status(&fx.root);
        assert!(st.exists);
        assert_eq!(st.sessions, 2);
        assert_eq!(st.brain_dirs, 1);
        assert_eq!(st.annotations, 1);
        assert_eq!(st.present.len(), 5);

        let err = backup_with_guard(&fx.root, &fx.backups, &|| Err(APP_OPEN.into())).unwrap_err();
        assert!(err.contains("Antigravity"));
        assert!(!fx.backups.exists());

        let done = backup_with_guard(&fx.root, &fx.backups, &ok_guard).unwrap();
        let dir_mode = fs::metadata(&fx.backups).unwrap().permissions().mode() & 0o777;
        let file_mode = fs::metadata(&done.archive).unwrap().permissions().mode() & 0o777;
        assert_eq!(dir_mode, 0o700);
        assert_eq!(file_mode, 0o600);

        let out = Command::new("tar").arg("-tzf").arg(&done.archive).output().unwrap();
        let listing = String::from_utf8_lossy(&out.stdout);
        assert!(listing.contains("conversations/s1.db"));
        assert!(listing.contains("brain/s1/note.md"));
        assert!(listing.contains("conversation_summaries.db"));
        assert!(!listing.contains("daemon"));
        assert!(!listing.contains("oauth_creds.json"));
        assert!(!listing.contains("cache"));

        let listed = list_backups(&fx.backups);
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].path, done.archive);
    }

    #[test]
    fn backup_removes_temp_file_if_app_opens_mid_archive() {
        let fx = Fx::new("backup-mid-open");
        fx.put("conversations/s1.pb", b"pb1");
        let calls = Cell::new(0usize);
        let guard = || {
            let n = calls.get() + 1;
            calls.set(n);
            if n >= 3 {
                Err(APP_OPEN.into())
            } else {
                Ok(())
            }
        };
        assert!(backup_with_guard(&fx.root, &fx.backups, &guard).is_err());
        let remaining: Vec<_> = fs::read_dir(&fx.backups).unwrap().flatten().collect();
        assert!(remaining.is_empty());
    }

    #[test]
    fn restore_plan_rejects_traversal_absolute_and_non_whitelist_entries() {
        let fx = Fx::new("plan-reject");
        let work = fx.base.join("evil");
        fs::create_dir_all(&work).unwrap();

        fs::write(work.join("oauth_creds.json"), b"secret").unwrap();
        let non_wl = fx.base.join("non-wl.tar.gz");
        assert!(Command::new("tar")
            .args(["-czf"])
            .arg(&non_wl)
            .arg("-C")
            .arg(&work)
            .arg("oauth_creds.json")
            .status()
            .unwrap()
            .success());
        assert!(restore_plan(&non_wl, &fx.root).is_err());

        assert!(parse_archive_entry("../evil.txt").is_err());
        assert!(parse_archive_entry("conversations/../../evil.txt").is_err());
        assert!(parse_archive_entry("/etc/passwd").is_err());
        assert!(parse_archive_entry("oauth_creds.json").is_err());
        assert_eq!(
            parse_archive_entry("./conversations/a.pb"),
            Ok(Some("conversations".into()))
        );
    }

    #[test]
    fn restore_apply_creates_pre_backup_cleans_stale_wal_and_is_idempotent() {
        let fx = Fx::new("restore-flow");
        fx.put("conversations/s1.pb", b"v1");
        fx.put("brain/s1/plan.md", b"plan-v1");
        fx.put("conversation_summaries.db", b"db-v1");
        fx.put("oauth_creds.json", b"keep-me");

        let bk = backup_with_guard(&fx.root, &fx.backups, &ok_guard).unwrap();

        fx.put("conversations/s1.pb", b"v2-mutated");
        fx.put("conversations/s2.pb", b"extra");
        fx.put("conversation_summaries.db", b"db-v2");
        fx.put("conversation_summaries.db-wal", b"stale-wal");
        fx.put("conversation_summaries.db-shm", b"stale-shm");
        fs::remove_dir_all(fx.root.join("brain")).unwrap();

        assert!(restore_apply_with_guard(&bk.archive, &fx.root, &fx.backups, &|| {
            Err(APP_OPEN.into())
        })
        .is_err());
        assert_eq!(fx.read("conversations/s1.pb"), b"v2-mutated");

        let plan = restore_plan(&bk.archive, &fx.root).unwrap();
        assert_eq!(
            plan.items,
            vec!["conversations", "brain", "conversation_summaries.db"]
        );
        assert!(plan.file_count >= 3);

        let done = restore_apply_with_guard(&bk.archive, &fx.root, &fx.backups, &ok_guard).unwrap();
        let pre = done.pre_backup.expect("pre-restore backup expected");
        assert!(pre.file_name().unwrap().to_str().unwrap().starts_with("antigravity-pre-restore-"));
        assert!(pre.is_file());

        assert_eq!(fx.read("conversations/s1.pb"), b"v1");
        assert!(!fx.exists("conversations/s2.pb"));
        assert_eq!(fx.read("brain/s1/plan.md"), b"plan-v1");
        assert_eq!(fx.read("conversation_summaries.db"), b"db-v1");
        assert!(!fx.exists("conversation_summaries.db-wal"));
        assert!(!fx.exists("conversation_summaries.db-shm"));
        assert_eq!(fx.read("oauth_creds.json"), b"keep-me");

        let done2 = restore_apply_with_guard(&bk.archive, &fx.root, &fx.backups, &ok_guard).unwrap();
        assert!(done2.pre_backup.is_some());
        assert_eq!(fx.read("conversations/s1.pb"), b"v1");
        assert_eq!(fx.read("conversation_summaries.db"), b"db-v1");
        assert_eq!(fx.read("oauth_creds.json"), b"keep-me");
    }

    #[test]
    fn restore_apply_rejects_escaping_symlink_without_touching_root() {
        let fx = Fx::new("restore-symlink");
        fx.put("conversations/good.pb", b"original");

        let evil_src = fx.base.join("evil-src");
        fs::create_dir_all(evil_src.join("conversations")).unwrap();
        symlink("../../outside.txt", evil_src.join("conversations/escape.pb")).unwrap();
        let bad_archive = fx.base.join("bad-symlink.tar.gz");
        assert!(Command::new("tar")
            .args(["-czf"])
            .arg(&bad_archive)
            .arg("-C")
            .arg(&evil_src)
            .arg("conversations")
            .status()
            .unwrap()
            .success());

        let err = restore_apply_with_guard(&bad_archive, &fx.root, &fx.backups, &ok_guard)
            .unwrap_err();
        assert!(err.contains("symlink"));
        assert_eq!(fx.read("conversations/good.pb"), b"original");
    }

    #[test]
    fn restore_plan_rejects_symlinks_dangling_chain_hardlinks_and_fifos() {
        let fx = Fx::new("plan-special");

        let mk_tar = |name: &str, dir: &Path, entry: &str| -> PathBuf {
            let arch = fx.base.join(name);
            assert!(Command::new("tar")
                .args(["-czf"])
                .arg(&arch)
                .arg("-C")
                .arg(dir)
                .arg(entry)
                .status()
                .unwrap()
                .success());
            arch
        };

        let sym_dir = fx.base.join("sym-src");
        fs::create_dir_all(sym_dir.join("conversations")).unwrap();
        fs::write(sym_dir.join("conversations/a.pb"), b"ok").unwrap();
        symlink("a.pb", sym_dir.join("conversations/s.pb")).unwrap();
        let sym_arch = mk_tar("sym.tar.gz", &sym_dir, "conversations");
        let err = restore_plan(&sym_arch, &fx.root).unwrap_err();
        assert!(err.contains("symlink"), "unexpected err: {err}");

        let chain_dir = fx.base.join("chain-src");
        fs::create_dir_all(chain_dir.join("conversations")).unwrap();
        symlink(".", chain_dir.join("conversations/a")).unwrap();
        symlink("a/../../outside", chain_dir.join("conversations/b")).unwrap();
        let chain_arch = mk_tar("chain.tar.gz", &chain_dir, "conversations");
        let err = restore_plan(&chain_arch, &fx.root).unwrap_err();
        assert!(err.contains("symlink"), "unexpected err: {err}");

        let hl_dir = fx.base.join("hl-src");
        fs::create_dir_all(hl_dir.join("conversations")).unwrap();
        fs::write(hl_dir.join("conversations/a.pb"), b"data").unwrap();
        fs::hard_link(
            hl_dir.join("conversations/a.pb"),
            hl_dir.join("conversations/b.pb"),
        )
        .unwrap();
        let hl_arch = mk_tar("hl.tar.gz", &hl_dir, "conversations");
        let err = restore_plan(&hl_arch, &fx.root).unwrap_err();
        assert!(err.contains("hardlink"), "unexpected err: {err}");

        let fifo_dir = fx.base.join("fifo-src");
        fs::create_dir_all(fifo_dir.join("conversations")).unwrap();
        assert!(Command::new("mkfifo")
            .arg(fifo_dir.join("conversations/pipe"))
            .status()
            .unwrap()
            .success());
        let fifo_arch = mk_tar("fifo.tar.gz", &fifo_dir, "conversations");
        let err = restore_plan(&fifo_arch, &fx.root).unwrap_err();
        assert!(err.contains("đặc biệt"), "unexpected err: {err}");
    }

    #[test]
    fn restore_apply_rolls_back_all_items_and_wal_when_second_swap_fails() {
        let fx = Fx::new("restore-rollback");
        fx.put("conversations/s1.pb", b"v1");
        fx.put("brain/s1/plan.md", b"brain-v1");
        fx.put("conversation_summaries.db", b"db-v1");

        let bk = backup_with_guard(&fx.root, &fx.backups, &ok_guard).unwrap();

        fx.put("conversations/s1.pb", b"v2-old");
        fx.put("brain/s1/plan.md", b"brain-v2-old");
        fx.put("conversation_summaries.db", b"db-v2-old");
        fx.put("conversation_summaries.db-wal", b"wal-v2-old");
        fx.put("conversation_summaries.db-shm", b"shm-v2-old");

        let target_second = fx.root.join("brain");
        let mut failed_once = false;
        let err = restore_apply_with_ops(
            &bk.archive,
            &fx.root,
            &fx.backups,
            &ok_guard,
            &mut |src, dst| {
                if !failed_once && dst == target_second && !src.starts_with(&fx.root) {
                    failed_once = true;
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::PermissionDenied,
                        "injected swap failure",
                    ));
                }
                fs::rename(src, dst)
            },
        )
        .unwrap_err();

        assert!(failed_once);
        assert!(err.contains("hoàn tác"), "unexpected err: {err}");
        assert_eq!(fx.read("conversations/s1.pb"), b"v2-old");
        assert_eq!(fx.read("brain/s1/plan.md"), b"brain-v2-old");
        assert_eq!(fx.read("conversation_summaries.db"), b"db-v2-old");
        assert_eq!(fx.read("conversation_summaries.db-wal"), b"wal-v2-old");
        assert_eq!(fx.read("conversation_summaries.db-shm"), b"shm-v2-old");
    }
}
