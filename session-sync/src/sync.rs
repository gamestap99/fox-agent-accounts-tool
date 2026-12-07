//! Chép / đồng bộ dữ liệu tab Code giữa các account.
//! Mỗi phiên: <ROOT>/<accountId>/<orgId>/local_<id>.json. Nội dung hội thoại nằm ở
//! ~/.claude/projects, dùng chung mọi account, nên chỉ cần chép file metadata.
//! Kèm theo (chỉ hợp, không ghi đè): tác vụ hẹn giờ và backlog trong thư mục account,
//! nhóm / mục sidebar trong claude_desktop_config.json, preset trong ccd-session-presets.json
//! (hai file này nằm ngay trên ROOT), phiên Cowork (cả json lẫn thư mục) trong local-agent-mode-sessions.

use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs;
use std::io::{ErrorKind, Read, Seek, SeekFrom, Write as _};
use std::os::unix::fs::{symlink, DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

/// Trường gắn với account / org cũ, bỏ khi chép sang.
const ACCOUNT_BOUND: &[&str] = &[
    "bridgeSessionIds", "remoteControlAutoEligible", "remoteControlUserEnabled",
    "sendToProjectRemoteControlOffer", "startedFromEnvironmentId", "envScopeId",
    "scheduledTaskId", "connectorKeyHolders", "remoteMcpServersConfig",
    "error", "errorAt", "errorCategory", "errorRows", "priorErrorMark",
];

const COWORK: &str = "local-agent-mode-sessions";

const COWORK_ACCOUNT_BOUND: &[&str] = &["accountName", "emailAddress", "remoteMcpServersConfig"];

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Copy,
    Sync,
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub enum Kind {
    NewToDst,
    UpdToDst,
    NewToSrc,
    UpdToSrc,
}

impl Kind {
    pub fn label(self) -> &'static str {
        match self {
            Kind::NewToDst => "chép mới sang đích",
            Kind::UpdToDst => "cập nhật ở đích",
            Kind::NewToSrc => "chép mới về nguồn",
            Kind::UpdToSrc => "cập nhật ở nguồn",
        }
    }
}

pub struct Op {
    dir: PathBuf,
    name: String,
    data: Map<String, Value>,
    pub kind: Kind,
}

#[derive(Default, Debug, PartialEq, Eq)]
pub struct Extras {
    tasks_dst: usize,
    tasks_src: usize,
    backlog_dst: usize,
    backlog_src: usize,
    groups: usize,
    assignments: usize,
    sections: usize,
    presets: usize,
    cowork_dst: usize,
    cowork_src: usize,
}

impl Extras {
    fn is_zero(&self) -> bool {
        *self == Extras::default()
    }

    pub fn lines(&self) -> Vec<String> {
        [
            (self.tasks_dst, "tác vụ hẹn giờ sang đích"),
            (self.tasks_src, "tác vụ hẹn giờ về nguồn"),
            (self.backlog_dst, "mục backlog sang đích"),
            (self.backlog_src, "mục backlog về nguồn"),
            (self.groups, "nhóm sidebar"),
            (self.assignments, "gán nhóm sidebar"),
            (self.sections, "mục sidebar"),
            (self.presets, "preset"),
            (self.cowork_dst, "phiên Cowork sang đích"),
            (self.cowork_src, "phiên Cowork về nguồn"),
        ]
        .into_iter()
        .filter(|(n, _)| *n > 0)
        .map(|(n, label)| format!("{n} {label}"))
        .collect()
    }
}

struct Write {
    path: PathBuf,
    bytes: Vec<u8>,
}

struct Cowork {
    from: PathBuf,
    to_dir: PathBuf,
    id: String,
    slugs: Option<(String, String)>,
    json: Vec<u8>,
}

enum Job<'a> {
    Write(PathBuf, Vec<u8>),
    Cowork(&'a Cowork),
}

pub struct Plan {
    pub ops: Vec<Op>,
    pub extras: Extras,
    cowork: Vec<Cowork>,
    archived: Vec<Write>,
    writes: Vec<Write>,
}

impl Plan {
    pub fn is_empty(&self) -> bool {
        self.ops.is_empty() && self.extras.is_zero()
    }
}

struct Scope {
    list: &'static str,
    keyed: &'static [&'static str],
}

const GROUPS: Scope = Scope { list: "groups", keyed: &["assignments", "order"] };
const SECTIONS: Scope = Scope { list: "sections", keyed: &[] };
const PRESETS: Scope = Scope { list: "presets", keyed: &[] };

#[derive(Clone)]
pub struct Account {
    pub id: String,
    pub count: usize,
    pub newest: String,
    pub samples: Vec<String>,
}

pub fn home() -> PathBuf {
    PathBuf::from(std::env::var("HOME").unwrap_or_default())
}

pub fn default_root() -> PathBuf {
    home().join("Library/Application Support/Claude/claude-code-sessions")
}

pub fn backup_dir() -> PathBuf {
    home().join(".claude-session-sync-backups")
}

fn session_files(dir: &Path) -> Vec<PathBuf> {
    let Ok(rd) = fs::read_dir(dir) else { return vec![] };
    rd.flatten()
        .map(|e| e.path())
        .filter(|p| {
            let n = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
            n.starts_with("local_") && n.ends_with(".json")
        })
        .collect()
}

fn mtime(p: &Path) -> u64 {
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
        .unwrap_or_default()
}

fn read_obj(p: &Path) -> Option<Map<String, Value>> {
    match serde_json::from_slice::<Value>(&fs::read(p).ok()?).ok()? {
        Value::Object(m) => Some(m),
        _ => None,
    }
}

pub fn accounts(root: &Path) -> Vec<Account> {
    let mut out: Vec<(u64, Account)> = vec![];
    let Ok(accts) = fs::read_dir(root) else { return vec![] };
    for a in accts.flatten().filter(|e| e.path().is_dir()) {
        let Ok(orgs) = fs::read_dir(a.path()) else { continue };
        for o in orgs.flatten().filter(|e| e.path().is_dir()) {
            let mut files: Vec<(u64, PathBuf)> =
                session_files(&o.path()).into_iter().map(|p| (mtime(&p), p)).collect();
            files.sort_by_key(|x| std::cmp::Reverse(x.0));
            let newest = files.first().map(|f| f.0).unwrap_or(0);
            let samples = files
                .iter()
                .take(3)
                .filter_map(|(_, p)| read_obj(p)?.get("title")?.as_str().map(String::from))
                .filter(|t| !t.is_empty())
                .collect();
            out.push((
                newest,
                Account {
                    id: format!(
                        "{}/{}",
                        a.file_name().to_string_lossy(),
                        o.file_name().to_string_lossy()
                    ),
                    count: files.len(),
                    newest: fmt_time(newest),
                    samples,
                },
            ));
        }
    }
    out.sort_by_key(|x| std::cmp::Reverse(x.0));
    out.into_iter().map(|x| x.1).collect()
}

struct Dir {
    sessions: HashMap<String, Map<String, Value>>,
    deleted: HashSet<String>,
}

fn load_dir(d: &Path) -> Dir {
    let sessions = session_files(d)
        .into_iter()
        .filter_map(|p| {
            let name = p.file_name()?.to_str()?.to_string();
            Some((name, read_obj(&p)?))
        })
        .collect();
    let deleted = fs::read_dir(d)
        .map(|rd| {
            rd.flatten()
                .filter_map(|e| {
                    e.file_name().to_str()?.strip_prefix("deleted_").map(String::from)
                })
                .collect()
        })
        .unwrap_or_default();
    Dir { sessions, deleted }
}

fn is_deleted(name: &str, deleted: &HashSet<String>) -> bool {
    let id = name.trim_start_matches("local_").trim_end_matches(".json");
    deleted.contains(id)
}

fn stamp(s: &Map<String, Value>) -> i64 {
    ["lastActivityAt", "lastFocusedAt", "createdAt"]
        .iter()
        .filter_map(|k| s.get(*k)?.as_f64())
        .fold(0f64, f64::max) as i64
}

fn clean(s: &Map<String, Value>) -> Map<String, Value> {
    s.iter()
        .filter(|(k, _)| !ACCOUNT_BOUND.contains(&k.as_str()))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect()
}

fn merged(base: &Map<String, Value>, newer: &Map<String, Value>) -> Map<String, Value> {
    let mut m = base.clone();
    for (k, v) in clean(newer) {
        m.insert(k, v);
    }
    m
}

/// Một chiều: những gì cần ghi vào `to` từ `from`.
fn one_way(from: &Dir, to: &Dir, to_dir: &Path, update: bool, new_k: Kind, upd_k: Kind, ops: &mut Vec<Op>) {
    for (name, s) in &from.sessions {
        if is_deleted(name, &to.deleted) {
            continue;
        }
        match to.sessions.get(name) {
            None => ops.push(Op { dir: to_dir.into(), name: name.clone(), data: clean(s), kind: new_k }),
            Some(t) if update && stamp(s) > stamp(t) => {
                ops.push(Op { dir: to_dir.into(), name: name.clone(), data: merged(t, s), kind: upd_k })
            }
            _ => {}
        }
    }
}

fn valid_id(id: &str) -> bool {
    let mut parts = Path::new(id).components();
    matches!(
        (parts.next(), parts.next(), parts.next()),
        (Some(Component::Normal(_)), Some(Component::Normal(_)), None)
    ) && id.split('/').count() == 2
}

pub fn plan(root: &Path, src_id: &str, dst_id: &str, mode: Mode) -> Result<Plan, String> {
    for id in [src_id, dst_id] {
        if !valid_id(id) {
            return Err(format!("Mã account không hợp lệ: `{id}` (phải có dạng <accountId>/<orgId>)."));
        }
    }
    if src_id == dst_id {
        return Err("Nguồn và đích trùng nhau.".into());
    }
    let (src, dst) = (root.join(src_id), root.join(dst_id));
    for d in [&src, &dst] {
        if !d.is_dir() {
            return Err(format!("Không thấy thư mục account {}", d.display()));
        }
    }
    let (s, d) = (load_dir(&src), load_dir(&dst));
    let mut ops = vec![];
    one_way(&s, &d, &dst, mode == Mode::Sync, Kind::NewToDst, Kind::UpdToDst, &mut ops);
    if mode == Mode::Sync {
        one_way(&d, &s, &src, true, Kind::NewToSrc, Kind::UpdToSrc, &mut ops);
    }
    let (mut extras, writes) = plan_extras(root, src_id, dst_id, mode)?;
    let mut cowork = cowork_ops(root, src_id, dst_id);
    extras.cowork_dst = cowork.len();
    if mode == Mode::Sync {
        let back = cowork_ops(root, dst_id, src_id);
        extras.cowork_src = back.len();
        cowork.extend(back);
    }
    let archived = archived_writes(&ops)?;
    Ok(Plan { ops, extras, cowork, archived, writes })
}

fn slug(path: &str) -> String {
    path.chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '-' }).collect()
}

fn rebase(v: Value, from: &str, to: &str) -> Value {
    match v {
        Value::String(s) => Value::String(s.replace(from, to)),
        Value::Array(a) => Value::Array(a.into_iter().map(|x| rebase(x, from, to)).collect()),
        Value::Object(m) => Value::Object(rebase_map(m, from, to)),
        other => other,
    }
}

fn rebase_map(m: Map<String, Value>, from: &str, to: &str) -> Map<String, Value> {
    m.into_iter().map(|(k, v)| (k.replace(from, to), rebase(v, from, to))).collect()
}

fn cowork_ops(root: &Path, from_id: &str, to_id: &str) -> Vec<Cowork> {
    let Some(app) = root.parent() else { return vec![] };
    let (from_dir, to_dir) = (app.join(COWORK).join(from_id), app.join(COWORK).join(to_id));
    let prefix = |id: &str| format!("{}/{COWORK}/{id}/", app.to_string_lossy());
    let (from_prefix, to_prefix) = (prefix(from_id), prefix(to_id));
    let mut files = session_files(&from_dir);
    files.sort();
    files
        .into_iter()
        .filter_map(|p| {
            let id = p.file_name()?.to_str()?.strip_suffix(".json")?.to_string();
            if fs::symlink_metadata(to_dir.join(format!("{id}.json"))).is_ok() {
                return None;
            }
            let raw = fs::read(&p).ok()?;
            let Value::Object(mut meta) = serde_json::from_slice(&raw).ok()? else { return None };
            for key in COWORK_ACCOUNT_BOUND {
                meta.shift_remove(*key);
            }
            let cwd = |m: &Map<String, Value>| m.get("cwd").and_then(Value::as_str).map(slug);
            let old_slug = cwd(&meta);
            let meta = rebase_map(meta, &from_prefix, &to_prefix);
            let slugs = old_slug.zip(cwd(&meta)).filter(|(old, new)| old != new);
            Some(Cowork { from: from_dir.clone(), to_dir: to_dir.clone(), id, slugs, json: render(meta, &raw) })
        })
        .collect()
}

fn copy_tree(from: &Path, to: &Path) -> Result<(), String> {
    let fail = |p: &Path, e: std::io::Error| format!("{}: {e}", p.display());
    fs::DirBuilder::new().mode(0o700).create(to).map_err(|e| fail(to, e))?;
    for entry in fs::read_dir(from).map_err(|e| fail(from, e))? {
        let entry = entry.map_err(|e| fail(from, e))?;
        let (src, dst) = (entry.path(), to.join(entry.file_name()));
        let kind = entry.file_type().map_err(|e| fail(&src, e))?;
        if kind.is_dir() {
            copy_tree(&src, &dst)?;
        } else if kind.is_symlink() {
            let target = fs::read_link(&src).map_err(|e| fail(&src, e))?;
            symlink(target, &dst).map_err(|e| fail(&dst, e))?;
        } else if kind.is_file() {
            let mut reader = fs::File::open(&src).map_err(|e| fail(&src, e))?;
            let mode = reader.metadata().map_err(|e| fail(&src, e))?.permissions().mode() & 0o7777;
            let mut writer =
                fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&dst).map_err(|e| fail(&dst, e))?;
            std::io::copy(&mut reader, &mut writer).map_err(|e| fail(&dst, e))?;
            writer.set_permissions(fs::Permissions::from_mode(mode)).map_err(|e| fail(&dst, e))?;
        }
    }
    let mode = fs::symlink_metadata(from).map_err(|e| fail(from, e))?.permissions().mode() & 0o7777;
    fs::set_permissions(to, fs::Permissions::from_mode(mode)).map_err(|e| fail(to, e))
}

fn fresh_temp_dir(parent: &Path, id: &str) -> PathBuf {
    let taken = |p: &PathBuf| fs::symlink_metadata(p).is_ok();
    let first = parent.join(format!("{id}.copying"));
    if !taken(&first) {
        return first;
    }
    (1..).map(|n| parent.join(format!("{id}.copying-{n}"))).find(|p| !taken(p)).unwrap()
}

impl Cowork {
    fn install(&self) -> Result<(), String> {
        let fail = |p: &Path, e: std::io::Error| format!("{}: {e}", p.display());
        fs::DirBuilder::new().recursive(true).mode(0o700).create(&self.to_dir).map_err(|e| fail(&self.to_dir, e))?;
        let (src, dir) = (self.from.join(&self.id), self.to_dir.join(&self.id));
        let has_src = fs::symlink_metadata(&src).is_ok_and(|m| m.is_dir());
        if has_src && fs::symlink_metadata(&dir).is_err() {
            let tmp = fresh_temp_dir(&self.to_dir, &self.id);
            copy_tree(&src, &tmp)
                .and_then(|_| self.rename_slug(&tmp))
                .and_then(|_| fs::rename(&tmp, &dir).map_err(|e| fail(&dir, e)))
                .map_err(|e| format!("{e}. Thư mục tạm còn lại, có thể xóa tay: {}", tmp.display()))?;
        }
        write_atomic(&self.to_dir.join(format!("{}.json", self.id)), &self.json)
    }

    fn rename_slug(&self, dir: &Path) -> Result<(), String> {
        let Some((old, new)) = &self.slugs else { return Ok(()) };
        let projects = dir.join(".claude/projects");
        let (from, to) = (projects.join(old), projects.join(new));
        if from.is_dir() && fs::symlink_metadata(&to).is_err() {
            fs::rename(&from, &to).map_err(|e| format!("{}: {e}", from.display()))?;
        }
        Ok(())
    }
}

impl Job<'_> {
    fn run(&self) -> Result<(), String> {
        match self {
            Job::Write(path, bytes) => write_atomic(path, bytes),
            Job::Cowork(c) => c.install(),
        }
    }
}

fn load(p: &Path) -> Result<Option<Map<String, Value>>, String> {
    let bytes = match fs::read(p) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("Không đọc được {}: {e}", p.display())),
    };
    match serde_json::from_slice(&bytes) {
        Ok(Value::Object(m)) => Ok(Some(m)),
        _ => Err(format!("{} không phải JSON object, chưa ghi gì.", p.display())),
    }
}

fn id_of(v: &Value) -> Option<&str> {
    v.get("id")?.as_str()
}

fn wrong_type(key: &str, want: &str) -> String {
    format!("`{key}` không phải {want}")
}

fn union_by_id(to: &mut Map<String, Value>, from: &Map<String, Value>, key: &str, tweak: fn(&mut Value)) -> Result<usize, String> {
    let Some(src) = from.get(key).and_then(Value::as_array) else { return Ok(0) };
    let list = to.entry(key).or_insert_with(|| json!([])).as_array_mut().ok_or_else(|| wrong_type(key, "mảng"))?;
    let mut seen: HashSet<String> = list.iter().filter_map(|v| id_of(v).map(String::from)).collect();
    let mut added = 0;
    for item in src {
        if id_of(item).is_some_and(|id| seen.insert(id.into())) {
            let mut item = item.clone();
            tweak(&mut item);
            list.push(item);
            added += 1;
        }
    }
    Ok(added)
}

fn union_keys(to: &mut Map<String, Value>, from: &Map<String, Value>, key: &str) -> Result<usize, String> {
    let Some(src) = from.get(key).and_then(Value::as_object) else { return Ok(0) };
    let map = to.entry(key).or_insert_with(|| json!({})).as_object_mut().ok_or_else(|| wrong_type(key, "object"))?;
    let mut added = 0;
    for (k, v) in src {
        if !map.contains_key(k) {
            map.insert(k.clone(), v.clone());
            added += 1;
        }
    }
    Ok(added)
}

fn merge_scope(sc: &Scope, parent: &mut Map<String, Value>, name: &str, from_key: &str, to_key: &str) -> Result<(usize, usize), String> {
    let container = match parent.get_mut(name) {
        None => return Ok((0, 0)),
        Some(Value::Object(c)) => c,
        Some(_) => return Err(wrong_type(name, "object")),
    };
    let Some(from) = container.get(from_key).and_then(Value::as_object).cloned() else { return Ok((0, 0)) };
    let fresh = !container.contains_key(to_key);
    let to = container
        .entry(to_key)
        .or_insert_with(|| json!({}))
        .as_object_mut()
        .ok_or_else(|| wrong_type(&format!("{name}.{to_key}"), "object"))?;
    if fresh {
        for (k, v) in from.iter().filter(|(k, _)| *k != sc.list && !sc.keyed.contains(&k.as_str())) {
            to.insert(k.clone(), v.clone());
        }
    }
    let listed = union_by_id(to, &from, sc.list, |_| {})?;
    let mut keyed = 0;
    for k in sc.keyed {
        keyed += union_keys(to, &from, k)?;
    }
    Ok((listed, keyed))
}

fn render(m: Map<String, Value>, like: &[u8]) -> Vec<u8> {
    let v = Value::Object(m);
    let out = if like.get(1) == Some(&b'\n') { serde_json::to_vec_pretty(&v) } else { serde_json::to_vec(&v) };
    out.unwrap()
}

fn edit_json(
    path: &Path,
    missing: Option<Value>,
    edit: impl FnOnce(&mut Map<String, Value>) -> Result<usize, String>,
) -> Result<(usize, Option<Write>), String> {
    let like = fs::read(path).unwrap_or_default();
    let mut m = match (load(path)?, missing) {
        (Some(m), _) => m,
        (None, Some(Value::Object(m))) => m,
        _ => return Ok((0, None)),
    };
    let added = edit(&mut m).map_err(|e| format!("{}: {e}, chưa ghi gì.", path.display()))?;
    let write = (added > 0).then(|| Write { path: path.into(), bytes: render(m, &like) });
    Ok((added, write))
}

fn disable(task: &mut Value) {
    task["enabled"] = Value::Bool(false);
}

fn epitaxy(cfg: &mut Map<String, Value>) -> Result<Option<&mut Map<String, Value>>, String> {
    let Some(prefs) = cfg.get_mut("preferences") else { return Ok(None) };
    let prefs = prefs.as_object_mut().ok_or_else(|| wrong_type("preferences", "object"))?;
    let Some(epitaxy) = prefs.get_mut("epitaxyPrefs") else { return Ok(None) };
    epitaxy.as_object_mut().map(Some).ok_or_else(|| wrong_type("preferences.epitaxyPrefs", "object"))
}

fn account_of(key: &str) -> &str {
    key.split('/').next().unwrap_or(key)
}

fn plan_extras(root: &Path, src_id: &str, dst_id: &str, mode: Mode) -> Result<(Extras, Vec<Write>), String> {
    let mut ex = Extras::default();
    let mut writes = vec![];
    let mut dirs = vec![(src_id, dst_id, true)];
    if mode == Mode::Sync {
        dirs.push((dst_id, src_id, false));
    }
    for (from, to, forward) in &dirs {
        let (f, t) = (root.join(from), root.join(to));
        let tasks_file = "scheduled-tasks.json";
        let tasks_skeleton = json!({"scheduledTasks": [], "recordedSkips": {}});
        let backlog_file = Path::new("backlog/tasks.json");
        let backlog_skeleton = json!({"version": 1, "items": []});
        if let Some(src) = load(&f.join(tasks_file))? {
            let (n, w) = edit_json(&t.join(tasks_file), Some(tasks_skeleton), |dst| {
                union_by_id(dst, &src, "scheduledTasks", disable)
            })?;
            if *forward { ex.tasks_dst += n } else { ex.tasks_src += n }
            writes.extend(w);
        }
        if let Some(src) = load(&f.join(backlog_file))? {
            let (n, w) = edit_json(&t.join(backlog_file), Some(backlog_skeleton), |dst| {
                union_by_id(dst, &src, "items", |_| {})
            })?;
            if *forward { ex.backlog_dst += n } else { ex.backlog_src += n }
            writes.extend(w);
        }
    }

    let Some(parent) = root.parent() else { return Ok((ex, writes)) };
    let pairs: Vec<(&str, &str)> = dirs.iter().map(|(f, t, _)| (*f, *t)).collect();
    let (_, w) = edit_json(&parent.join("claude_desktop_config.json"), None, |cfg| {
        let Some(prefs) = epitaxy(cfg)? else { return Ok(0) };
        for (from, to) in &pairs {
            let (g, a) = merge_scope(&GROUPS, prefs, "dframe-group-scopes", from, to)?;
            let (s, _) = merge_scope(&SECTIONS, prefs, "dframe-code-sections", from, to)?;
            (ex.groups, ex.assignments, ex.sections) = (ex.groups + g, ex.assignments + a, ex.sections + s);
        }
        Ok(ex.groups + ex.assignments + ex.sections)
    })?;
    writes.extend(w);
    let (_, w) = edit_json(&parent.join("ccd-session-presets.json"), None, |presets| {
        for (from, to) in &pairs {
            ex.presets += merge_scope(&PRESETS, presets, "byAccount", account_of(from), account_of(to))?.0;
        }
        Ok(ex.presets)
    })?;
    writes.extend(w);
    Ok((ex, writes))
}

pub fn summary(ops: &[Op]) -> BTreeMap<Kind, usize> {
    let mut m = BTreeMap::new();
    for o in ops {
        *m.entry(o.kind).or_insert(0) += 1;
    }
    m
}

const APP_OPEN: &str = "App Claude đang mở. Thoát hẳn app (⌘Q) rồi bấm lại.";

fn claude_listed(ps_output: &str) -> bool {
    ps_output.lines().any(|l| l.trim() == "Claude")
}

fn ps_claude_listed(ps_output: &str) -> Result<bool, String> {
    if ps_output.trim().is_empty() {
        return Err("Lệnh ps kiểm tra app Claude không trả về dòng nào, coi như app đang mở. Chưa ghi gì.".into());
    }
    Ok(claude_listed(ps_output))
}

fn app_status() -> Result<bool, String> {
    let out = Command::new("/bin/ps")
        .args(["-axco", "comm"])
        .output()
        .map_err(|e| format!("Không chạy được lệnh ps để kiểm tra app Claude ({e}), coi như app đang mở. Chưa ghi gì."))?;
    if !out.status.success() {
        return Err(format!(
            "Lệnh ps kiểm tra app Claude thất bại ({}), coi như app đang mở. Chưa ghi gì.",
            out.status
        ));
    }
    ps_claude_listed(&String::from_utf8_lossy(&out.stdout))
}

pub fn app_running() -> bool {
    app_status().unwrap_or(true)
}

fn ensure_closed() -> Result<(), String> {
    if app_status()? {
        return Err(APP_OPEN.into());
    }
    Ok(())
}

fn backup(root: &Path, ids: &[&str], globals: &[String], dir: &Path) -> Result<PathBuf, String> {
    fs::DirBuilder::new().recursive(true).mode(0o700).create(dir).map_err(|e| e.to_string())?;
    let ts = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_millis();
    let mut path = dir.join(format!("sessions-{ts}.tar.gz"));
    let mut n = 1;
    while path.exists() {
        path = dir.join(format!("sessions-{ts}-{n}.tar.gz"));
        n += 1;
    }
    let mut tar = Command::new("tar");
    tar.arg("-czhf").arg(&path).arg("-C").arg(root).args(ids);
    if let (false, Some(parent)) = (globals.is_empty(), root.parent()) {
        tar.arg("-C").arg(parent).args(globals);
    }
    let st = tar.status().map_err(|e| e.to_string())?;
    if !st.success() {
        return Err("Sao lưu thất bại, chưa ghi gì.".into());
    }
    fs::set_permissions(&path, std::os::unix::fs::PermissionsExt::from_mode(0o600)).map_err(|e| format!("{}: {e}", path.display()))?;
    Ok(path)
}

fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let target = match fs::canonicalize(path) {
        Ok(p) => p,
        Err(e) if e.kind() == ErrorKind::NotFound && fs::symlink_metadata(path).is_err() => path.to_path_buf(),
        Err(e) => return Err(format!("{}: {e}", path.display())),
    };
    if let Some(dir) = target.parent() {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)
            .map_err(|e| format!("{}: {e}", dir.display()))?;
    }
    let tmp = target.with_extension("tmp");
    let result = (|| {
        let mut f = fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(&tmp)?;
        f.write_all(bytes)?;
        if let Ok(existing) = fs::metadata(&target) {
            f.set_permissions(existing.permissions())?;
        }
        drop(f);
        fs::rename(&tmp, &target)
    })();
    result.map_err(|e| {
        let _ = fs::remove_file(&tmp);
        format!("{}: {e}", target.display())
    })
}

fn merge_archived(idx: &mut Map<String, Value>, ids: &BTreeSet<String>) -> Result<usize, String> {
    let mut all: BTreeSet<String> = match idx.get("archived") {
        None => BTreeSet::new(),
        Some(Value::Array(a)) => a
            .iter()
            .map(|x| x.as_str().map(String::from).ok_or_else(|| "`archived` có phần tử không phải chuỗi".to_string()))
            .collect::<Result<_, _>>()?,
        Some(_) => return Err(wrong_type("archived", "mảng")),
    };
    let before = all.len();
    all.extend(ids.iter().cloned());
    let added = all.len() - before;
    if added > 0 {
        idx.insert("archived".into(), Value::from(all.into_iter().collect::<Vec<_>>()));
    }
    Ok(added)
}

fn archived_id(o: &Op) -> Option<String> {
    (o.data.get("isArchived").and_then(Value::as_bool) == Some(true)).then(|| {
        o.data
            .get("sessionId")
            .and_then(Value::as_str)
            .map(String::from)
            .unwrap_or_else(|| o.name.trim_end_matches(".json").into())
    })
}

fn archived_writes(ops: &[Op]) -> Result<Vec<Write>, String> {
    let mut by_dir: BTreeMap<&Path, BTreeSet<String>> = BTreeMap::new();
    for o in ops {
        if let Some(id) = archived_id(o) {
            by_dir.entry(o.dir.as_path()).or_default().insert(id);
        }
    }
    let mut writes = vec![];
    for (dir, ids) in by_dir {
        let (_, w) = edit_json(&dir.join("archived-sessions.idx"), Some(json!({"v": 1})), |idx| merge_archived(idx, &ids))?;
        writes.extend(w);
    }
    Ok(writes)
}

// ---------- phiên CLI / IDE ----------
//
// CLI và IDE (VS Code, JetBrains…) chạy chung một bản `claude`, nên hội thoại nằm ở
// ~/.claude/projects/<slug-cwd>/<uuid>.jsonl và dùng chung mọi account. Tab Code của
// App chỉ hiện phiên có file metadata local_<uuid>.json trong thư mục account, nên
// những phiên tạo từ CLI/IDE không tự xuất hiện. Phần này nhập chúng vào một account.

const PROJECTS: &str = ".claude/projects";

pub fn default_projects() -> PathBuf {
    home().join(PROJECTS)
}

pub struct CliSession {
    pub id: String,
    pub cwd: String,
    pub title: String,
    pub created_at: i64,
    pub last_at: i64,
}

pub struct ImportPlan {
    pub sessions: Vec<CliSession>,
    pub already: usize,
}

pub struct ImportDone {
    pub count: usize,
    pub backup: Option<PathBuf>,
}

#[derive(Default)]
struct Scan {
    first: Option<i64>,
    last: Option<i64>,
    cwd: Option<String>,
    title: Option<String>,
    first_user: Option<String>,
}

/// `2026-12-06T12:07:55.561Z` → mili-giây kể từ epoch. Không cần crate ngày tháng.
fn parse_iso_ms(s: &str) -> Option<i64> {
    let b = s.as_bytes();
    if b.len() < 19 || b[4] != b'-' || b[7] != b'-' || b[10] != b'T' || b[13] != b':' || b[16] != b':' {
        return None;
    }
    let n = |i: usize, len: usize| -> Option<i64> { s.get(i..i + len)?.parse().ok() };
    let (y, mo, d) = (n(0, 4)?, n(5, 2)?, n(8, 2)?);
    let (h, mi, se) = (n(11, 2)?, n(14, 2)?, n(17, 2)?);
    let millis = if b.get(19) == Some(&b'.') { n(20, 3)? } else { 0 };
    let y2 = if mo <= 2 { y - 1 } else { y };
    let era = if y2 >= 0 { y2 } else { y2 - 399 } / 400;
    let yoe = y2 - era * 400;
    let mp = (mo + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    Some(days * 86_400_000 + h * 3_600_000 + mi * 60_000 + se * 1_000 + millis)
}

/// Bỏ thẻ kiểu `<command-name>…</command-name>` để tiêu đề lấy từ câu người dùng.
fn strip_tags(s: &str) -> String {
    let mut out = String::new();
    let mut depth = 0usize;
    for c in s.chars() {
        match c {
            '<' => depth += 1,
            '>' if depth > 0 => depth -= 1,
            _ if depth == 0 => out.push(c),
            _ => {}
        }
    }
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn user_text(v: &Value) -> Option<String> {
    let content = v.get("message")?.get("content")?;
    match content {
        Value::String(s) => Some(s.clone()),
        Value::Array(a) => {
            let parts: Vec<&str> = a.iter().filter_map(|b| b.get("text")?.as_str()).collect();
            (!parts.is_empty()).then(|| parts.join(" "))
        }
        _ => None,
    }
}

fn scan_jsonl(text: &str, scan: &mut Scan) {
    for line in text.lines() {
        let Ok(v) = serde_json::from_str::<Value>(line) else { continue };
        if let Some(ts) = v.get("timestamp").and_then(Value::as_str).and_then(parse_iso_ms) {
            scan.first = Some(scan.first.map_or(ts, |f| f.min(ts)));
            scan.last = Some(scan.last.map_or(ts, |l| l.max(ts)));
        }
        if let Some(cwd) = v.get("cwd").and_then(Value::as_str).filter(|c| !c.is_empty()) {
            scan.cwd = Some(cwd.to_string());
        }
        match v.get("type").and_then(Value::as_str) {
            Some("custom-title") => {
                if let Some(t) = v.get("customTitle").and_then(Value::as_str).map(str::trim).filter(|t| !t.is_empty()) {
                    scan.title = Some(t.to_string());
                }
            }
            Some("user") if scan.first_user.is_none() => {
                if let Some(t) = user_text(&v).map(|t| strip_tags(&t)).filter(|t| !t.is_empty()) {
                    scan.first_user = Some(t);
                }
            }
            _ => {}
        }
    }
}

fn read_window(path: &Path, from_end: bool, n: u64) -> Option<String> {
    let mut f = fs::File::open(path).ok()?;
    if from_end {
        let len = f.metadata().ok()?.len();
        f.seek(SeekFrom::Start(len.saturating_sub(n))).ok()?;
    }
    let mut buf = Vec::new();
    f.take(n).read_to_end(&mut buf).ok()?;
    Some(String::from_utf8_lossy(&buf).into_owned())
}

/// Tiêu đề dài (prompt hệ thống của tác vụ sinh tên…) cắt bớt cho gọn UI.
fn truncate_title(s: &str) -> String {
    let t = s.trim();
    if t.chars().count() <= 80 {
        return t.to_string();
    }
    let mut out: String = t.chars().take(77).collect();
    out.push('…');
    out
}

/// Liệt kê mọi phiên trong ~/.claude/projects (CLI, IDE, SDK…). Bỏ phiên không đọc
/// được `cwd` vì không có cwd thì CLI không tìm lại được file .jsonl để resume.
pub fn cli_sessions(projects: &Path) -> Vec<CliSession> {
    let mut out = vec![];
    let Ok(dirs) = fs::read_dir(projects) else { return out };
    for d in dirs.flatten() {
        if !d.file_type().map(|t| t.is_dir()).unwrap_or(false) {
            continue;
        }
        let Ok(files) = fs::read_dir(d.path()) else { continue };
        for f in files.flatten() {
            let p = f.path();
            let Some(name) = p.file_name().and_then(|n| n.to_str()) else { continue };
            let Some(id) = name.strip_suffix(".jsonl") else { continue };
            if id.is_empty() {
                continue;
            }
            let mut scan = Scan::default();
            if let Some(text) = read_window(&p, false, 64 * 1024) {
                scan_jsonl(&text, &mut scan);
            }
            if let Some(text) = read_window(&p, true, 128 * 1024) {
                scan_jsonl(&text, &mut scan);
            }
            let Some(cwd) = scan.cwd else { continue };
            let mtime_ms = mtime(&p) as i64 * 1000;
            let created_at = scan.first.unwrap_or(mtime_ms);
            let last_at = scan.last.unwrap_or(mtime_ms).max(created_at);
            let title = scan
                .title
                .or(scan.first_user)
                .unwrap_or_else(|| format!("Phiên {}", &id[..id.len().min(8)]));
            out.push(CliSession { id: id.to_string(), cwd, title: truncate_title(&title), created_at, last_at });
        }
    }
    out.sort_by_key(|a| std::cmp::Reverse(a.last_at));
    out
}

fn account_has(dir: &Path) -> (HashSet<String>, HashSet<String>) {
    let existing = load_dir(dir);
    let have = existing
        .sessions
        .iter()
        .map(|(name, s)| {
            s.get("cliSessionId")
                .and_then(Value::as_str)
                .map(String::from)
                .unwrap_or_else(|| name.trim_start_matches("local_").trim_end_matches(".json").to_string())
        })
        .collect();
    (have, existing.deleted)
}

pub fn import_plan(root: &Path, account_id: &str, projects: &Path) -> Result<ImportPlan, String> {
    if !valid_id(account_id) {
        return Err(format!("Mã account không hợp lệ: `{account_id}` (phải có dạng <accountId>/<orgId>)."));
    }
    let dir = root.join(account_id);
    if !dir.is_dir() {
        return Err(format!("Không thấy thư mục account {}", dir.display()));
    }
    let (have, deleted) = account_has(&dir);
    let mut already = 0;
    let mut sessions = vec![];
    for s in cli_sessions(projects) {
        if have.contains(&s.id) || deleted.contains(&s.id) {
            already += 1;
        } else {
            sessions.push(s);
        }
    }
    Ok(ImportPlan { sessions, already })
}

pub fn import_apply(root: &Path, account_id: &str, projects: &Path, backups: &Path) -> Result<ImportDone, String> {
    import_apply_guarded(root, account_id, projects, backups, &|| ensure_closed())
}

fn import_apply_guarded(
    root: &Path,
    account_id: &str,
    projects: &Path,
    backups: &Path,
    guard: &dyn Fn() -> Result<(), String>,
) -> Result<ImportDone, String> {
    guard()?;
    let plan = import_plan(root, account_id, projects)?;
    if plan.sessions.is_empty() {
        return Ok(ImportDone { count: 0, backup: None });
    }
    let dir = root.join(account_id);
    let bk = backup(root, &[account_id], &[], backups)?;
    guard()?;
    let total = plan.sessions.len();
    let mut written = 0;
    for s in &plan.sessions {
        let meta = json!({
            "sessionId": format!("local_{}", s.id),
            "cliSessionId": s.id,
            "cwd": s.cwd,
            "originCwd": s.cwd,
            "createdAt": s.created_at,
            "lastActivityAt": s.last_at,
            "isArchived": false,
            "title": s.title,
            "titleSource": "auto",
            "permissionMode": "default",
            "alwaysAllowedReasons": [],
            "sessionPermissionUpdates": [],
        });
        let path = dir.join(format!("local_{}.json", s.id));
        write_atomic(&path, &serde_json::to_vec(&meta).unwrap()).map_err(|e| {
            if written == 0 {
                format!("{e}. Chưa ghi file nào.")
            } else {
                format!("{e}. Đã nhập {written}/{total} phiên, phần còn lại chưa ghi. Bấm chạy lại để nhập nốt.")
            }
        })?;
        written += 1;
    }
    Ok(ImportDone { count: written, backup: Some(bk) })
}

pub struct Done {
    pub summary: BTreeMap<Kind, usize>,
    pub extras: Extras,
    pub backup: Option<PathBuf>,
}

pub fn apply(root: &Path, src_id: &str, dst_id: &str, mode: Mode, check_app: bool, backups: &Path) -> Result<Done, String> {
    let guard = || if check_app { ensure_closed() } else { Ok(()) };
    apply_guarded(root, src_id, dst_id, mode, backups, &guard)
}

fn apply_guarded(
    root: &Path,
    src_id: &str,
    dst_id: &str,
    mode: Mode,
    backups: &Path,
    guard: &dyn Fn() -> Result<(), String>,
) -> Result<Done, String> {
    guard()?;
    let plan = plan(root, src_id, dst_id, mode)?;
    if plan.is_empty() {
        return Ok(Done { summary: BTreeMap::new(), extras: Extras::default(), backup: None });
    }
    let ids: Vec<&str> = if mode == Mode::Sync { vec![src_id, dst_id] } else { vec![dst_id] };
    let globals: Vec<String> = plan
        .writes
        .iter()
        .filter(|w| w.path.parent() == root.parent())
        .filter_map(|w| Some(w.path.file_name()?.to_str()?.to_string()))
        .collect();
    let needs_backup = !plan.archived.is_empty() || !plan.ops.is_empty() || !plan.writes.is_empty();
    let bk = needs_backup.then(|| backup(root, &ids, &globals, backups)).transpose()?;
    guard()?;
    let note = bk.as_ref().map(|b| format!(" Bản sao lưu: {}", b.display())).unwrap_or_default();
    let total = plan.archived.len() + plan.ops.len() + plan.cowork.len() + plan.writes.len();
    let write_job = |w: &Write| Job::Write(w.path.clone(), w.bytes.clone());
    let jobs = plan
        .archived
        .iter()
        .map(write_job)
        .chain(plan.ops.iter().map(|o| Job::Write(o.dir.join(&o.name), serde_json::to_vec(&o.data).unwrap())))
        .chain(plan.cowork.iter().map(Job::Cowork))
        .chain(plan.writes.iter().map(write_job));
    for (written, job) in jobs.enumerate() {
        job.run().map_err(|e| {
            if written == 0 {
                format!("{e}. Chưa ghi file nào.{note}")
            } else {
                format!(
                    "{e}. Đã ghi {written}/{total} file, phần còn lại chưa ghi. Bấm chạy lại để ghi nốt phần còn thiếu.{note}"
                )
            }
        })?;
    }
    Ok(Done { summary: summary(&plan.ops), extras: plan.extras, backup: bk })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    use std::os::unix::fs::{symlink, PermissionsExt};

    const A: &str = "acctA/orgA";
    const B: &str = "acctB/orgB";

    struct Fx {
        base: PathBuf,
        root: PathBuf,
    }

    impl Fx {
        fn new(name: &str) -> Fx {
            let base = std::env::temp_dir().join(format!("fox-accounts-tool-test-{}-{name}", std::process::id()));
            let _ = fs::remove_dir_all(&base);
            let root = base.join("claude-code-sessions");
            for id in [A, B] {
                fs::create_dir_all(root.join(id)).unwrap();
            }
            Fx { base, root }
        }

        fn put(&self, rel: &str, v: Value) {
            let p = self.base.join(rel);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, serde_json::to_vec_pretty(&v).unwrap()).unwrap();
        }

        fn get(&self, rel: &str) -> Value {
            serde_json::from_slice(&fs::read(self.base.join(rel)).unwrap()).unwrap()
        }

        fn exists(&self, rel: &str) -> bool {
            self.base.join(rel).exists()
        }

        fn run(&self, mode: Mode) -> Done {
            apply(&self.root, A, B, mode, false, &self.base.join("backups")).unwrap()
        }

        fn plan(&self, mode: Mode) -> Plan {
            plan(&self.root, A, B, mode).unwrap()
        }

        fn chmod(&self, rel: &str, mode: u32) {
            fs::set_permissions(self.base.join(rel), fs::Permissions::from_mode(mode)).unwrap();
        }

        fn mode(&self, rel: &str) -> u32 {
            fs::metadata(self.base.join(rel)).unwrap().permissions().mode() & 0o777
        }

        fn snapshot(&self) -> BTreeMap<PathBuf, Vec<u8>> {
            fn walk(dir: &Path, out: &mut BTreeMap<PathBuf, Vec<u8>>) {
                for e in fs::read_dir(dir).unwrap().flatten() {
                    let p = e.path();
                    if p.is_dir() {
                        walk(&p, out);
                    } else {
                        out.insert(p.clone(), fs::read(&p).unwrap());
                    }
                }
            }
            let mut out = BTreeMap::new();
            walk(&self.base, &mut out);
            out
        }

        fn assert_refused(&self, mode: Mode, file: &str) {
            let before = self.snapshot();
            let err = apply(&self.root, A, B, mode, false, &self.base.join("backups")).err().expect("phải từ chối");
            assert!(err.contains(file), "lỗi không nêu {file}: {err}");
            assert_eq!(self.snapshot(), before, "đã ghi gì đó dù từ chối ({file})");
            assert!(!self.exists("backups"), "đã tạo bản sao lưu dù từ chối ({file})");
        }
    }

    impl Drop for Fx {
        fn drop(&mut self) {
            fn unlock_dirs(dir: &Path) {
                let Ok(rd) = fs::read_dir(dir) else { return };
                for e in rd.flatten() {
                    if e.file_type().is_ok_and(|t| t.is_dir()) {
                        let _ = fs::set_permissions(e.path(), fs::Permissions::from_mode(0o755));
                        unlock_dirs(&e.path());
                    }
                }
            }
            unlock_dirs(&self.base);
            let _ = fs::remove_dir_all(&self.base);
        }
    }

    fn ids(v: &Value, list: &str) -> Vec<String> {
        v[list].as_array().unwrap().iter().map(|x| x["id"].as_str().unwrap().into()).collect()
    }

    fn task(id: &str, name: &str) -> Value {
        json!({"id": id, "displayName": name, "enabled": true, "cwd": "/x"})
    }

    fn tasks_file(tasks: Vec<Value>) -> Value {
        json!({"scheduledTasks": tasks, "recordedSkips": {"keep": 1}, "flag": true})
    }

    fn config(group_scopes: Value, sections: Value) -> Value {
        json!({
            "mcpServers": {"z": {"command": "c"}, "a": {"args": ["1"]}},
            "coworkUserFilesPath": "/u",
            "preferences": {
                "sidebarMode": "task",
                "bypassPermissionsGateByAccount": {"acctA": true},
                "epitaxyPrefs": {
                    "starred": ["x"],
                    "epitaxy-auto-mode-consented.acctA": true,
                    "dframe-group-scopes": group_scopes,
                    "fastMode": false,
                    "dframe-code-sections": sections,
                },
                "lastPref": 1,
            }
        })
    }

    fn seed_copy(fx: &Fx) {
        fx.put("claude-code-sessions/acctA/orgA/local_1.json", json!({"sessionId": "local_1", "title": "t", "createdAt": 1}));
        fx.put("claude-code-sessions/acctA/orgA/scheduled-tasks.json", tasks_file(vec![task("t1", "src1"), task("t2", "src2")]));
        fx.put("claude-code-sessions/acctB/orgB/scheduled-tasks.json", tasks_file(vec![task("t2", "dst2")]));
        fx.put(
            "claude-code-sessions/acctA/orgA/backlog/tasks.json",
            json!({"version": 1, "items": [{"id": "b1", "title": "src1"}, {"id": "b2", "title": "src2"}]}),
        );
        fx.put(
            "claude-code-sessions/acctB/orgB/backlog/tasks.json",
            json!({"version": 1, "items": [{"id": "b2", "title": "dst2"}]}),
        );
        fx.put(
            "claude_desktop_config.json",
            config(
                json!({
                    A: {
                        "groups": [{"id": "g1", "name": "src1"}, {"id": "g2", "name": "src2"}],
                        "assignments": {"code:local_1": "g1", "code:local_9": "g1"},
                        "order": {"g1": ["a"]},
                    },
                    B: {
                        "groups": [{"id": "g2", "name": "dst2"}],
                        "assignments": {"code:local_1": "g2"},
                        "order": {},
                    },
                }),
                json!({A: {
                    "sections": [{"id": "s1", "name": "one"}, {"id": "s2", "name": "two"}],
                    "migratedFrom": 1,
                    "prefsSeeded": true,
                }}),
            ),
        );
        fx.put(
            "ccd-session-presets.json",
            json!({"byAccount": {
                "acctA": {"presets": [{"id": "p1", "name": "src1"}, {"id": "p2", "name": "src2"}], "builtIns": {"a": 1}, "seededFromDraft": true},
                "acctB": {"presets": [{"id": "p2", "name": "dst2"}], "builtIns": {"b": 2}},
            }}),
        );
    }

    #[test]
    fn copy_adds_missing_and_keeps_receivers_own() {
        let fx = Fx::new("copy");
        seed_copy(&fx);
        let src_tasks_before = fx.get("claude-code-sessions/acctA/orgA/scheduled-tasks.json");
        let cfg_before = fx.get("claude_desktop_config.json");
        let presets_before = fx.get("ccd-session-presets.json");

        let p = fx.plan(Mode::Copy);
        assert_eq!(
            p.extras,
            Extras { tasks_dst: 1, backlog_dst: 1, groups: 1, assignments: 2, sections: 2, presets: 1, ..Default::default() }
        );
        assert_eq!(
            p.extras.lines(),
            ["1 tác vụ hẹn giờ sang đích", "1 mục backlog sang đích", "1 nhóm sidebar", "2 gán nhóm sidebar", "2 mục sidebar", "1 preset"]
        );

        let done = fx.run(Mode::Copy);
        assert_eq!(done.summary.values().sum::<usize>(), 1);

        let tasks = fx.get("claude-code-sessions/acctB/orgB/scheduled-tasks.json");
        assert_eq!(ids(&tasks, "scheduledTasks"), ["t2", "t1"]);
        assert_eq!(tasks["scheduledTasks"][0]["displayName"], "dst2");
        assert_eq!(tasks["scheduledTasks"][0]["enabled"], true);
        assert_eq!(tasks["scheduledTasks"][1]["displayName"], "src1");
        assert_eq!(tasks["scheduledTasks"][1]["enabled"], false);
        assert_eq!(tasks["recordedSkips"], json!({"keep": 1}));
        assert_eq!(tasks["flag"], true);
        assert_eq!(fx.get("claude-code-sessions/acctA/orgA/scheduled-tasks.json"), src_tasks_before);

        let backlog = fx.get("claude-code-sessions/acctB/orgB/backlog/tasks.json");
        assert_eq!(ids(&backlog, "items"), ["b2", "b1"]);
        assert_eq!(backlog["items"][0]["title"], "dst2");

        let cfg = fx.get("claude_desktop_config.json");
        let scope = &cfg["preferences"]["epitaxyPrefs"]["dframe-group-scopes"][B];
        assert_eq!(ids(scope, "groups"), ["g2", "g1"]);
        assert_eq!(scope["groups"][0]["name"], "dst2");
        assert_eq!(scope["assignments"]["code:local_1"], "g2");
        assert_eq!(scope["assignments"]["code:local_9"], "g1");
        assert_eq!(scope["order"]["g1"], json!(["a"]));
        let sections = &cfg["preferences"]["epitaxyPrefs"]["dframe-code-sections"][B];
        assert_eq!(ids(sections, "sections"), ["s1", "s2"]);
        assert_eq!(sections["migratedFrom"], 1);
        assert_eq!(sections["prefsSeeded"], true);

        let presets = fx.get("ccd-session-presets.json");
        let b = &presets["byAccount"]["acctB"];
        assert_eq!(ids(b, "presets"), ["p2", "p1"]);
        assert_eq!(b["presets"][0]["name"], "dst2");
        assert_eq!(b["builtIns"], json!({"b": 2}));
        assert!(b.get("seededFromDraft").is_none());
        assert_eq!(presets["byAccount"]["acctA"], presets_before["byAccount"]["acctA"]);

        let strip = |v: &Value| {
            let mut v = v.clone();
            let prefs = v["preferences"]["epitaxyPrefs"].as_object_mut().unwrap();
            *prefs = prefs
                .iter()
                .filter(|(k, _)| !["dframe-group-scopes", "dframe-code-sections"].contains(&k.as_str()))
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect();
            serde_json::to_string(&v).unwrap()
        };
        let keys = |v: &Value| -> Vec<Vec<String>> {
            [&v.clone(), &v["preferences"], &v["preferences"]["epitaxyPrefs"]]
                .iter()
                .map(|m| m.as_object().unwrap().keys().cloned().collect())
                .collect()
        };
        assert_eq!(keys(&cfg), keys(&cfg_before));
        assert_eq!(strip(&cfg), strip(&cfg_before));
        assert_eq!(fx.mode("claude-code-sessions/acctB/orgB/local_1.json"), 0o600);

        assert!(fx.plan(Mode::Copy).is_empty());
        assert!(fx.plan(Mode::Sync).extras.is_zero());
    }

    #[test]
    fn backup_holds_the_pre_apply_bytes() {
        let fx = Fx::new("backup");
        seed_copy(&fx);
        let pre: Vec<(&str, Vec<u8>)> = [
            "claude_desktop_config.json",
            "ccd-session-presets.json",
            "claude-code-sessions/acctB/orgB/scheduled-tasks.json",
            "claude-code-sessions/acctB/orgB/backlog/tasks.json",
        ]
        .into_iter()
        .map(|rel| (rel, fs::read(fx.base.join(rel)).unwrap()))
        .collect();
        let done = fx.run(Mode::Copy);
        for (rel, bytes) in &pre {
            assert_ne!(&fs::read(fx.base.join(rel)).unwrap(), bytes, "{rel} chưa được ghi");
        }
        let out = fx.base.join("extract");
        fs::create_dir_all(&out).unwrap();
        let st = Command::new("tar").arg("-xzf").arg(done.backup.unwrap()).arg("-C").arg(&out).status().unwrap();
        assert!(st.success());
        let unpacked = |rel: &str| {
            let rel = rel.strip_prefix("claude-code-sessions/").unwrap_or(rel);
            fs::read(out.join(rel)).unwrap_or_else(|e| panic!("{rel} thiếu trong bản sao lưu: {e}"))
        };
        for (rel, bytes) in &pre {
            assert_eq!(&unpacked(rel), bytes, "{rel} trong bản sao lưu khác bản trước khi ghi");
        }
    }

    #[test]
    fn backup_of_symlinked_config_holds_its_content() {
        let fx = Fx::new("backup-link");
        seed_copy(&fx);
        let real = fx.base.join("elsewhere/real-config.json");
        fs::create_dir_all(real.parent().unwrap()).unwrap();
        fs::rename(fx.base.join("claude_desktop_config.json"), &real).unwrap();
        symlink(&real, fx.base.join("claude_desktop_config.json")).unwrap();
        let pre = fs::read(&real).unwrap();
        let done = fx.run(Mode::Copy);
        let out = fx.base.join("extract");
        fs::create_dir_all(&out).unwrap();
        assert!(Command::new("tar").arg("-xzf").arg(done.backup.unwrap()).arg("-C").arg(&out).status().unwrap().success());
        assert_eq!(fs::read(out.join("claude_desktop_config.json")).unwrap(), pre);
    }

    #[test]
    fn sync_fills_both_directions() {
        let fx = Fx::new("sync");
        fx.put("claude-code-sessions/acctA/orgA/scheduled-tasks.json", tasks_file(vec![task("t1", "a")]));
        fx.put("claude-code-sessions/acctB/orgB/scheduled-tasks.json", tasks_file(vec![task("t3", "b")]));
        fx.put("claude-code-sessions/acctA/orgA/backlog/tasks.json", json!({"version": 1, "items": [{"id": "b1"}]}));
        fx.put("claude-code-sessions/acctB/orgB/backlog/tasks.json", json!({"version": 1, "items": [{"id": "b3"}]}));
        fx.put(
            "claude_desktop_config.json",
            config(
                json!({
                    A: {"groups": [{"id": "gA"}], "assignments": {}, "order": {}},
                    B: {"groups": [{"id": "gB"}], "assignments": {"code:local_5": "gB"}, "order": {}},
                }),
                json!({B: {"sections": [{"id": "sB"}], "migratedFrom": 2}}),
            ),
        );
        fx.put(
            "ccd-session-presets.json",
            json!({"byAccount": {
                "acctA": {"presets": [{"id": "pA"}], "builtIns": {}},
                "acctB": {"presets": [{"id": "pB"}], "builtIns": {}},
            }}),
        );

        let p = fx.plan(Mode::Sync);
        assert_eq!(
            p.extras,
            Extras {
                tasks_dst: 1, tasks_src: 1, backlog_dst: 1, backlog_src: 1,
                groups: 2, assignments: 1, sections: 1, presets: 2,
                ..Default::default()
            }
        );
        fx.run(Mode::Sync);

        let a = fx.get("claude-code-sessions/acctA/orgA/scheduled-tasks.json");
        let b = fx.get("claude-code-sessions/acctB/orgB/scheduled-tasks.json");
        assert_eq!(ids(&a, "scheduledTasks"), ["t1", "t3"]);
        assert_eq!(ids(&b, "scheduledTasks"), ["t3", "t1"]);
        assert_eq!(a["scheduledTasks"][0]["enabled"], true);
        assert_eq!(a["scheduledTasks"][1]["enabled"], false);
        assert_eq!(b["scheduledTasks"][1]["enabled"], false);
        assert_eq!(ids(&fx.get("claude-code-sessions/acctA/orgA/backlog/tasks.json"), "items"), ["b1", "b3"]);
        assert_eq!(ids(&fx.get("claude-code-sessions/acctB/orgB/backlog/tasks.json"), "items"), ["b3", "b1"]);

        let cfg = fx.get("claude_desktop_config.json");
        let scopes = &cfg["preferences"]["epitaxyPrefs"]["dframe-group-scopes"];
        assert_eq!(ids(&scopes[A], "groups"), ["gA", "gB"]);
        assert_eq!(ids(&scopes[B], "groups"), ["gB", "gA"]);
        assert_eq!(scopes[A]["assignments"]["code:local_5"], "gB");
        let sections = &cfg["preferences"]["epitaxyPrefs"]["dframe-code-sections"];
        assert_eq!(ids(&sections[A], "sections"), ["sB"]);
        assert_eq!(sections[A]["migratedFrom"], 2);

        let presets = fx.get("ccd-session-presets.json");
        assert_eq!(ids(&presets["byAccount"]["acctA"], "presets"), ["pA", "pB"]);
        assert_eq!(ids(&presets["byAccount"]["acctB"], "presets"), ["pB", "pA"]);

        assert!(fx.plan(Mode::Sync).is_empty());
        assert!(fx.plan(Mode::Copy).is_empty());
    }

    #[test]
    fn missing_global_and_task_files_are_skipped() {
        let fx = Fx::new("missing");
        let p = fx.plan(Mode::Sync);
        assert!(p.is_empty());
        assert!(p.writes.is_empty());
        let done = fx.run(Mode::Sync);
        assert!(done.backup.is_none());
        assert!(!fx.exists("claude_desktop_config.json"));
        assert!(!fx.exists("ccd-session-presets.json"));
    }

    #[test]
    fn missing_receiver_files_are_created() {
        let fx = Fx::new("create");
        fx.put("claude-code-sessions/acctA/orgA/scheduled-tasks.json", tasks_file(vec![task("t1", "a")]));
        fx.put("claude-code-sessions/acctA/orgA/backlog/tasks.json", json!({"version": 1, "items": [{"id": "b1"}]}));
        fx.put("claude_desktop_config.json", json!({"mcpServers": {}, "preferences": {}}));
        fx.run(Mode::Copy);
        let tasks = fx.get("claude-code-sessions/acctB/orgB/scheduled-tasks.json");
        assert_eq!(ids(&tasks, "scheduledTasks"), ["t1"]);
        assert_eq!(tasks["scheduledTasks"][0]["enabled"], false);
        assert_eq!(tasks["recordedSkips"], json!({}));
        let backlog = fx.get("claude-code-sessions/acctB/orgB/backlog/tasks.json");
        assert_eq!(backlog["version"], 1);
        assert_eq!(ids(&backlog, "items"), ["b1"]);
        assert_eq!(fx.get("claude_desktop_config.json"), json!({"mcpServers": {}, "preferences": {}}));
        assert!(fx.plan(Mode::Sync).is_empty());
        assert_eq!(fx.mode("claude-code-sessions/acctB/orgB/scheduled-tasks.json"), 0o600);
        assert_eq!(fx.mode("claude-code-sessions/acctB/orgB/backlog/tasks.json"), 0o600);
    }

    fn seed_with_archived(fx: &Fx) {
        seed_copy(fx);
        fx.put(
            "claude-code-sessions/acctA/orgA/local_arch.json",
            json!({"sessionId": "local_arch", "isArchived": true, "createdAt": 2}),
        );
    }

    #[test]
    fn corrupt_receiver_file_refuses_without_writing() {
        let cases = [
            "claude-code-sessions/acctB/orgB/scheduled-tasks.json",
            "claude-code-sessions/acctB/orgB/backlog/tasks.json",
            "claude_desktop_config.json",
            "ccd-session-presets.json",
            "claude-code-sessions/acctB/orgB/archived-sessions.idx",
        ];
        for (i, rel) in cases.iter().enumerate() {
            for mode in [Mode::Copy, Mode::Sync] {
                let fx = Fx::new(&format!("corrupt-{i}-{}", mode as u8));
                seed_with_archived(&fx);
                fs::write(fx.base.join(rel), "{oops").unwrap();
                let file = Path::new(rel).file_name().unwrap().to_str().unwrap();
                fx.assert_refused(mode, file);
            }
        }
    }

    #[test]
    fn wrong_type_receiver_key_refuses_without_writing() {
        let groups = json!([{"id": "g1"}]);
        let cases: Vec<(&str, Value, &str)> = vec![
            ("claude-code-sessions/acctB/orgB/scheduled-tasks.json", json!({"scheduledTasks": null}), "scheduled-tasks.json"),
            ("claude-code-sessions/acctB/orgB/backlog/tasks.json", json!({"version": 1, "items": "x"}), "tasks.json"),
            (
                "claude_desktop_config.json",
                config(json!({A: {"groups": groups}, B: "x"}), json!({})),
                "claude_desktop_config.json",
            ),
            (
                "claude_desktop_config.json",
                config(json!({A: {"groups": groups}, B: {"groups": null}}), json!({})),
                "claude_desktop_config.json",
            ),
            ("claude_desktop_config.json", config(json!(null), json!({})), "claude_desktop_config.json"),
            (
                "claude_desktop_config.json",
                config(json!({}), json!({A: {"sections": [{"id": "s1"}]}, B: 5})),
                "claude_desktop_config.json",
            ),
            (
                "claude_desktop_config.json",
                json!({"preferences": {"epitaxyPrefs": null}}),
                "claude_desktop_config.json",
            ),
            ("claude_desktop_config.json", json!({"preferences": []}), "claude_desktop_config.json"),
            (
                "ccd-session-presets.json",
                json!({"byAccount": {"acctA": {"presets": [{"id": "p1"}]}, "acctB": {"presets": {}}}}),
                "ccd-session-presets.json",
            ),
            (
                "ccd-session-presets.json",
                json!({"byAccount": {"acctA": {"presets": [{"id": "p1"}]}, "acctB": null}}),
                "ccd-session-presets.json",
            ),
            ("ccd-session-presets.json", json!({"byAccount": null}), "ccd-session-presets.json"),
            (
                "claude-code-sessions/acctB/orgB/archived-sessions.idx",
                json!({"v": 1, "archived": "x"}),
                "archived-sessions.idx",
            ),
            (
                "claude-code-sessions/acctB/orgB/archived-sessions.idx",
                json!({"v": 1, "archived": [1]}),
                "archived-sessions.idx",
            ),
        ];
        for (i, (rel, bad, file)) in cases.into_iter().enumerate() {
            for mode in [Mode::Copy, Mode::Sync] {
                let fx = Fx::new(&format!("wrongtype-{i}-{}", mode as u8));
                seed_with_archived(&fx);
                fx.put(rel, bad.clone());
                fx.assert_refused(mode, file);
            }
        }
    }

    #[test]
    fn missing_idx_is_created_and_existing_one_is_merged() {
        let fx = Fx::new("idx-new");
        seed_with_archived(&fx);
        fx.run(Mode::Copy);
        let idx = "claude-code-sessions/acctB/orgB/archived-sessions.idx";
        assert_eq!(fx.get(idx), json!({"v": 1, "archived": ["local_arch"]}));
        assert_eq!(fx.mode(idx), 0o600);
        assert!(fx.plan(Mode::Copy).is_empty());

        let fx = Fx::new("idx-merge");
        seed_with_archived(&fx);
        fx.put(idx, json!({"v": 1, "archived": ["local_old"], "extra": true}));
        fx.run(Mode::Copy);
        assert_eq!(fx.get(idx), json!({"v": 1, "archived": ["local_arch", "local_old"], "extra": true}));
    }

    #[test]
    fn permissions_are_preserved() {
        let fx = Fx::new("perm");
        seed_copy(&fx);
        let files = [
            ("claude-code-sessions/acctB/orgB/scheduled-tasks.json", 0o600),
            ("claude-code-sessions/acctB/orgB/backlog/tasks.json", 0o600),
            ("claude_desktop_config.json", 0o600),
            ("ccd-session-presets.json", 0o640),
        ];
        for (rel, mode) in files {
            fx.chmod(rel, mode);
        }
        fx.run(Mode::Copy);
        for (rel, mode) in files {
            assert_eq!(fx.mode(rel), mode, "{rel}");
            assert!(!fx.base.join(rel).with_extension("tmp").exists());
        }
        assert!(fx.get("claude_desktop_config.json")["preferences"]["epitaxyPrefs"]["dframe-group-scopes"][B].is_object());
    }

    #[test]
    fn symlinked_config_stays_a_symlink_and_target_is_updated() {
        let fx = Fx::new("symlink");
        seed_copy(&fx);
        let link = fx.base.join("claude_desktop_config.json");
        let real = fx.base.join("elsewhere/real-config.json");
        fs::create_dir_all(real.parent().unwrap()).unwrap();
        fs::rename(&link, &real).unwrap();
        symlink(&real, &link).unwrap();
        fs::set_permissions(&real, fs::Permissions::from_mode(0o600)).unwrap();

        fx.run(Mode::Copy);

        assert!(fs::symlink_metadata(&link).unwrap().file_type().is_symlink());
        assert_eq!(fs::read_link(&link).unwrap(), real);
        let cfg = fx.get("elsewhere/real-config.json");
        assert_eq!(ids(&cfg["preferences"]["epitaxyPrefs"]["dframe-group-scopes"][B], "groups"), ["g2", "g1"]);
        assert_eq!(fx.mode("elsewhere/real-config.json"), 0o600);
    }

    #[test]
    fn same_account_with_two_orgs_does_not_duplicate_presets() {
        let fx = Fx::new("two-orgs");
        let z = "acctA/orgZ";
        fs::create_dir_all(fx.root.join(z)).unwrap();
        fx.put("claude-code-sessions/acctA/orgA/local_1.json", json!({"sessionId": "local_1", "createdAt": 1}));
        fx.put("claude-code-sessions/acctA/orgA/scheduled-tasks.json", tasks_file(vec![task("t1", "a")]));
        fx.put(
            "ccd-session-presets.json",
            json!({"byAccount": {"acctA": {"presets": [{"id": "p1"}, {"id": "p2"}], "builtIns": {}}}}),
        );
        fx.put(
            "claude_desktop_config.json",
            config(json!({A: {"groups": [{"id": "g1"}], "assignments": {}, "order": {}}}), json!({})),
        );
        let presets_before = fs::read(fx.base.join("ccd-session-presets.json")).unwrap();
        let backups = fx.base.join("backups");

        let p = plan(&fx.root, A, z, Mode::Sync).unwrap();
        assert_eq!(p.extras.presets, 0);
        assert_eq!((p.extras.tasks_dst, p.extras.groups), (1, 1));
        apply(&fx.root, A, z, Mode::Sync, false, &backups).unwrap();

        assert_eq!(fs::read(fx.base.join("ccd-session-presets.json")).unwrap(), presets_before);
        assert_eq!(ids(&fx.get("ccd-session-presets.json")["byAccount"]["acctA"], "presets"), ["p1", "p2"]);
        let scopes = &fx.get("claude_desktop_config.json")["preferences"]["epitaxyPrefs"]["dframe-group-scopes"];
        assert_eq!(ids(&scopes[z], "groups"), ["g1"]);
        assert!(plan(&fx.root, A, z, Mode::Sync).unwrap().is_empty());
    }

    #[test]
    fn receiver_without_preset_entry_gets_the_senders() {
        let fx = Fx::new("fresh-preset");
        fx.put(
            "ccd-session-presets.json",
            json!({"byAccount": {"acctA": {"presets": [{"id": "p1"}, {"id": "p2"}], "builtIns": {"a": 1}, "seededFromDraft": true}}}),
        );
        let p = fx.plan(Mode::Copy);
        assert_eq!(p.extras, Extras { presets: 2, ..Default::default() });
        fx.run(Mode::Copy);
        let presets = fx.get("ccd-session-presets.json");
        let b = &presets["byAccount"]["acctB"];
        assert_eq!(ids(b, "presets"), ["p1", "p2"]);
        assert_eq!(b["builtIns"], json!({"a": 1}));
        assert_eq!(b["seededFromDraft"], true);
        assert!(fx.plan(Mode::Copy).is_empty());
    }

    #[test]
    fn app_open_at_start_or_after_backup_writes_nothing() {
        let fx = Fx::new("guard");
        seed_copy(&fx);
        let before = fx.snapshot();
        let backups = fx.base.join("backups");

        let always_open = || Err(APP_OPEN.to_string());
        let err = apply_guarded(&fx.root, A, B, Mode::Copy, &backups, &always_open).err().unwrap();
        assert_eq!(err, APP_OPEN);
        assert_eq!(fx.snapshot(), before);

        let calls = Cell::new(0);
        let opens_on_second_check = || {
            calls.set(calls.get() + 1);
            if calls.get() == 2 { Err(APP_OPEN.to_string()) } else { Ok(()) }
        };
        let err = apply_guarded(&fx.root, A, B, Mode::Copy, &backups, &opens_on_second_check).err().unwrap();
        assert_eq!((err.as_str(), calls.get()), (APP_OPEN, 2));
        let mut after = fx.snapshot();
        after.retain(|p, _| !p.starts_with(&backups));
        assert_eq!(after, before);
        assert_eq!(fs::read_dir(&backups).unwrap().count(), 1);
    }

    #[test]
    fn partial_failure_reports_progress_and_rerun_completes() {
        let fx = Fx::new("partial");
        seed_copy(&fx);
        let backlog_dir = "claude-code-sessions/acctB/orgB/backlog";
        fx.chmod(backlog_dir, 0o555);
        let result = apply(&fx.root, A, B, Mode::Copy, false, &fx.base.join("backups"));
        fx.chmod(backlog_dir, 0o755);
        let err = result.err().expect("ghi backlog phải lỗi");
        assert!(err.contains("Đã ghi 2/5 file"), "{err}");
        assert!(err.contains("chạy lại"), "{err}");
        let backup = fs::read_dir(fx.base.join("backups")).unwrap().next().unwrap().unwrap().path();
        assert!(err.contains(backup.to_str().unwrap()), "{err}");
        assert!(!fx.plan(Mode::Copy).is_empty());

        fx.run(Mode::Copy);
        assert!(fx.plan(Mode::Copy).is_empty());
        assert_eq!(ids(&fx.get("claude-code-sessions/acctB/orgB/backlog/tasks.json"), "items"), ["b2", "b1"]);
    }

    const B_DIR: &str = "claude-code-sessions/acctB/orgB";

    fn seed_only_archived(fx: &Fx) {
        fx.put(
            "claude-code-sessions/acctA/orgA/local_arch.json",
            json!({"sessionId": "local_arch", "isArchived": true, "createdAt": 2}),
        );
    }

    #[test]
    fn archived_idx_is_written_before_sessions_so_rerun_completes() {
        let fx = Fx::new("idx-first");
        seed_only_archived(&fx);
        let idx = format!("{B_DIR}/archived-sessions.idx");
        let session = format!("{B_DIR}/local_arch.json");
        fs::create_dir_all(fx.base.join(B_DIR).join("local_arch.tmp")).unwrap();

        let err = apply(&fx.root, A, B, Mode::Copy, false, &fx.base.join("backups")).err().expect("ghi phiên phải lỗi");
        assert!(err.contains("Đã ghi 1/2 file"), "{err}");
        assert_eq!(fx.get(&idx), json!({"v": 1, "archived": ["local_arch"]}));
        assert!(!fx.exists(&session));

        fs::remove_dir(fx.base.join(B_DIR).join("local_arch.tmp")).unwrap();
        assert!(!fx.plan(Mode::Copy).is_empty());
        fx.run(Mode::Copy);
        assert_eq!(fx.get(&session)["sessionId"], "local_arch");
        assert_eq!(fx.get(&idx), json!({"v": 1, "archived": ["local_arch"]}));
        assert!(fx.plan(Mode::Copy).is_empty());
    }

    #[test]
    fn later_extras_failure_leaves_idx_and_session_written_and_rerun_completes() {
        let fx = Fx::new("idx-later-fail");
        seed_copy(&fx);
        seed_only_archived(&fx);
        let backlog_dir = format!("{B_DIR}/backlog");
        fx.chmod(&backlog_dir, 0o555);
        let result = apply(&fx.root, A, B, Mode::Copy, false, &fx.base.join("backups"));
        fx.chmod(&backlog_dir, 0o755);
        assert!(result.is_err());
        let idx = format!("{B_DIR}/archived-sessions.idx");
        assert_eq!(fx.get(&idx)["archived"], json!(["local_arch"]));

        fx.run(Mode::Copy);
        assert!(fx.exists(&format!("{B_DIR}/local_arch.json")));
        assert_eq!(ids(&fx.get(&format!("{backlog_dir}/tasks.json")), "items"), ["b2", "b1"]);
        assert!(fx.plan(Mode::Copy).is_empty());
    }

    #[test]
    fn idx_write_failure_writes_nothing_else() {
        let fx = Fx::new("idx-fail");
        seed_copy(&fx);
        seed_only_archived(&fx);
        fs::create_dir_all(fx.base.join(B_DIR).join("archived-sessions.tmp")).unwrap();
        let mut before = fx.snapshot();
        let err = apply(&fx.root, A, B, Mode::Copy, false, &fx.base.join("backups")).err().expect("ghi idx phải lỗi");
        assert!(err.contains("Chưa ghi file nào"), "{err}");
        let mut after = fx.snapshot();
        before.retain(|p, _| !p.starts_with(fx.base.join("backups")));
        after.retain(|p, _| !p.starts_with(fx.base.join("backups")));
        assert_eq!(after, before);
        assert!(!fx.exists(&format!("{B_DIR}/archived-sessions.idx")));
    }

    #[test]
    fn plan_rejects_ids_that_are_not_account_slash_org() {
        let fx = Fx::new("bad-ids");
        seed_copy(&fx);
        let abs = fx.root.join(A).to_string_lossy().into_owned();
        let bad = [
            "claude-code-sessions/acctA/orgA",
            "acctA/orgA/extra",
            "../x/y",
            "acctA/..",
            "acctA/../acctB/orgB",
            &abs,
            "acctA",
            "",
            "acctA//orgA",
            "acctA/orgA/",
            "acctA/./orgA",
        ];
        for id in bad {
            for (src, dst) in [(id, B), (A, id)] {
                let err = plan(&fx.root, src, dst, Mode::Sync).err().unwrap_or_else(|| panic!("`{id}` phải bị từ chối"));
                assert!(err.contains("Mã account không hợp lệ"), "{id}: {err}");
            }
        }
        let before = fx.snapshot();
        let guarded_root = &fx.base;
        let err = apply(guarded_root, "claude-code-sessions/acctA/orgA", "claude-code-sessions/acctB/orgB", Mode::Copy, false, &fx.base.join("backups"))
            .err()
            .expect("phải từ chối");
        assert!(err.contains("Mã account không hợp lệ"), "{err}");
        assert_eq!(fx.snapshot(), before);
        assert!(plan(&fx.root, A, B, Mode::Copy).is_ok());
    }

    #[test]
    fn empty_ps_output_is_an_error_not_app_closed() {
        assert!(ps_claude_listed("").is_err());
        assert!(ps_claude_listed(" \n\t\n").is_err());
        assert_eq!(ps_claude_listed("COMM\nlaunchd\n"), Ok(false));
        assert_eq!(ps_claude_listed("COMM\nClaude\n"), Ok(true));
    }

    #[test]
    fn directories_created_inside_app_data_are_0700() {
        let fx = Fx::new("dir-mode");
        fx.put("claude-code-sessions/acctA/orgA/backlog/tasks.json", json!({"version": 1, "items": [{"id": "b1"}]}));
        fx.run(Mode::Copy);
        assert_eq!(fx.mode(&format!("{B_DIR}/backlog")), 0o700);

        let deep = fx.base.join("new-a/new-b/file.json");
        write_atomic(&deep, b"{}").unwrap();
        assert_eq!(fx.mode("new-a"), 0o700);
        assert_eq!(fx.mode("new-a/new-b"), 0o700);

        fx.chmod(B_DIR, 0o755);
        fx.run(Mode::Copy);
        assert_eq!(fx.mode(B_DIR), 0o755);
    }

    #[test]
    fn backup_dir_is_0700_and_tar_is_0600_but_existing_dir_keeps_its_mode() {
        let fx = Fx::new("backup-mode");
        fx.put("claude-code-sessions/acctA/orgA/backlog/tasks.json", json!({"version": 1, "items": [{"id": "b1"}]}));
        let done = fx.run(Mode::Copy);
        assert_eq!(fx.mode("backups"), 0o700);
        assert_eq!(fs::metadata(done.backup.as_ref().unwrap()).unwrap().permissions().mode() & 0o777, 0o600);

        fx.chmod("backups", 0o755);
        fx.put("claude-code-sessions/acctA/orgA/backlog/tasks.json", json!({"version": 1, "items": [{"id": "b2"}]}));
        fx.run(Mode::Copy);
        assert_eq!(fx.mode("backups"), 0o755);
    }

    #[test]
    fn claude_listed_matches_only_the_exact_process_name() {
        assert!(claude_listed("COMM\nlaunchd\nClaude\nClaude Helper\n"));
        assert!(claude_listed("  Claude  \n"));
        assert!(!claude_listed("COMM\nClaude Helper\nClaude Helper (Renderer)\nclaude\nfox-accounts-tool\nClaude Code\n"));
        assert!(!claude_listed(""));
    }

    #[test]
    fn ps_listing_can_be_read() {
        assert!(app_status().is_ok());
    }

    fn tree(dir: &Path) -> BTreeMap<String, String> {
        fn walk(root: &Path, dir: &Path, out: &mut BTreeMap<String, String>) {
            for e in fs::read_dir(dir).unwrap().flatten() {
                let p = e.path();
                let rel = p.strip_prefix(root).unwrap().to_string_lossy().into_owned();
                let m = fs::symlink_metadata(&p).unwrap();
                let mode = m.permissions().mode() & 0o7777;
                if m.file_type().is_symlink() {
                    out.insert(rel, format!("l {}", fs::read_link(&p).unwrap().display()));
                } else if m.is_dir() {
                    out.insert(rel, format!("d {mode:o}"));
                    walk(root, &p, out);
                } else {
                    out.insert(rel, format!("f {mode:o} {}", String::from_utf8_lossy(&fs::read(&p).unwrap())));
                }
            }
        }
        let mut out = BTreeMap::new();
        walk(dir, dir, &mut out);
        out
    }

    const CW: &str = "local-agent-mode-sessions";

    fn prefix(fx: &Fx, id: &str) -> String {
        format!("{}/{CW}/{id}/", fx.base.display())
    }

    fn host_slug(fx: &Fx, id: &str, sid: &str) -> String {
        slug(&format!("{}{sid}/outputs", prefix(fx, id)))
    }

    fn seed_cowork(fx: &Fx, id: &str, sid: &str) {
        let pre = prefix(fx, id);
        fx.put(
            &format!("{CW}/{id}/{sid}.json"),
            json!({
                "sessionId": sid,
                "accountName": "n",
                "title": "t",
                "emailAddress": "e",
                "cwd": format!("{pre}{sid}/outputs"),
                "remoteMcpServersConfig": [{"url": "u"}],
                "userSelectedFolders": ["/Users/other", format!("{pre}{sid}/uploads")],
                "nested": {"deep": [{"p": format!("see {pre}{sid}/outputs/a and {pre}x")}], format!("{pre}k"): 1, "n": null, "b": true},
                "isArchived": false,
            }),
        );
        let dir = fx.base.join(CW).join(id).join(sid);
        let slug_dir = dir.join(".claude/projects").join(host_slug(fx, id, sid));
        fs::create_dir_all(&slug_dir).unwrap();
        fs::write(slug_dir.join("t.jsonl"), "{}\n").unwrap();
        fs::create_dir_all(dir.join("outputs/a")).unwrap();
        fs::write(dir.join("outputs/a/b.txt"), "hello").unwrap();
        symlink("a/b.txt", dir.join("outputs/link")).unwrap();
        fs::write(dir.join(".audit-key"), "k").unwrap();
        fs::set_permissions(dir.join(".audit-key"), fs::Permissions::from_mode(0o600)).unwrap();
        fs::write(dir.join("run.sh"), "#!/bin/sh").unwrap();
        fs::set_permissions(dir.join("run.sh"), fs::Permissions::from_mode(0o755)).unwrap();
        fs::create_dir_all(dir.join("ro")).unwrap();
        fs::write(dir.join("ro/f"), "f").unwrap();
        fs::set_permissions(dir.join("ro"), fs::Permissions::from_mode(0o555)).unwrap();
    }

    fn unlock(fx: &Fx, id: &str, sid: &str) {
        fx.chmod(&format!("{CW}/{id}/{sid}/ro"), 0o755);
    }

    fn seed_cowork_noise(fx: &Fx, id: &str) {
        fx.put(&format!("{CW}/{id}/spaces.json"), json!({"s": 1}));
        fx.put(&format!("{CW}/{id}/cowork-gb-cache.json"), json!({"c": 1}));
        fx.put(&format!("{CW}/{id}/scheduled-tasks.json"), json!({"scheduledTasks": []}));
        fx.put(&format!("{CW}/{id}/rpm/x.json"), json!({"r": 1}));
    }

    #[test]
    fn cowork_copy_brings_json_and_directory_with_rewrites() {
        let fx = Fx::new("cw-copy");
        let (sa, sb) = (prefix(&fx, A), prefix(&fx, B));
        seed_cowork(&fx, A, "local_c1");
        seed_cowork_noise(&fx, A);
        fx.put(
            &format!("{CW}/{A}/local_vm.json"),
            json!({"sessionId": "local_vm", "cwd": "/sessions/calm-name", "emailAddress": "e"}),
        );
        fs::create_dir_all(fx.base.join(CW).join(A).join("local_vm/.claude/projects/-sessions-calm-name")).unwrap();
        let src_before = tree(&fx.base.join(CW).join(A));

        let p = fx.plan(Mode::Copy);
        assert!(!p.is_empty());
        assert!(p.ops.is_empty());
        assert_eq!(p.extras, Extras { cowork_dst: 2, ..Default::default() });
        assert_eq!(p.extras.lines(), ["2 phiên Cowork sang đích"]);

        let done = fx.run(Mode::Copy);
        assert!(done.backup.is_none());
        assert!(!fx.exists("backups"));
        assert_eq!(tree(&fx.base.join(CW).join(A)), src_before);
        assert_eq!(fx.mode(&format!("{CW}/{B}")), 0o700);
        assert_eq!(fx.mode(&format!("{CW}/{B}/local_c1.json")), 0o600);

        let (src, dst) = (fx.base.join(CW).join(A).join("local_c1"), fx.base.join(CW).join(B).join("local_c1"));
        let (old, new) = (host_slug(&fx, A, "local_c1"), host_slug(&fx, B, "local_c1"));
        assert_ne!(old, new);
        let mut want = tree(&src);
        for (k, v) in want.clone() {
            if let Some(rest) = k.strip_prefix(&format!(".claude/projects/{old}")) {
                want.remove(&k);
                want.insert(format!(".claude/projects/{new}{rest}"), v);
            }
        }
        let got = tree(&dst);
        assert_eq!(got, want);
        assert_eq!(got["outputs/link"], "l a/b.txt");
        assert!(fs::symlink_metadata(dst.join("outputs/link")).unwrap().file_type().is_symlink());
        assert_eq!(got[".audit-key"], "f 600 k");
        assert_eq!(got["run.sh"], "f 755 #!/bin/sh");
        assert_eq!(got["ro"], "d 555");
        assert_eq!(got["outputs/a/b.txt"], "f 644 hello");
        assert!(!dst.join(".claude/projects").join(&old).exists());
        assert!(dst.join(".claude/projects").join(&new).join("t.jsonl").is_file());
        assert!(fx.base.join(CW).join(B).join("local_vm/.claude/projects/-sessions-calm-name").is_dir());

        let meta = fx.get(&format!("{CW}/{B}/local_c1.json"));
        let keys: Vec<&String> = meta.as_object().unwrap().keys().collect();
        assert_eq!(keys, ["sessionId", "title", "cwd", "userSelectedFolders", "nested", "isArchived"]);
        assert_eq!(meta["cwd"], format!("{sb}local_c1/outputs"));
        assert_eq!(meta["userSelectedFolders"], json!(["/Users/other", format!("{sb}local_c1/uploads")]));
        assert_eq!(meta["nested"]["deep"][0]["p"], format!("see {sb}local_c1/outputs/a and {sb}x"));
        assert_eq!(meta["nested"][format!("{sb}k")], 1);
        assert_eq!((meta["nested"]["n"].is_null(), meta["nested"]["b"].clone()), (true, json!(true)));
        let text = fs::read_to_string(fx.base.join(CW).join(B).join("local_c1.json")).unwrap();
        assert!(!text.contains(&sa) && !text.contains("emailAddress") && !text.contains("remoteMcpServersConfig"));
        assert_eq!(fx.get(&format!("{CW}/{B}/local_vm.json")), json!({"sessionId": "local_vm", "cwd": "/sessions/calm-name"}));

        let mut names: Vec<String> =
            fs::read_dir(fx.base.join(CW).join(B)).unwrap().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect();
        names.sort();
        assert_eq!(names, ["local_c1", "local_c1.json", "local_vm", "local_vm.json"]);

        assert!(fx.plan(Mode::Copy).is_empty());
        assert!(fx.plan(Mode::Sync).is_empty());
        unlock(&fx, A, "local_c1");
        unlock(&fx, B, "local_c1");
    }

    #[test]
    fn cowork_receiver_sessions_are_never_touched() {
        let fx = Fx::new("cw-keep");
        seed_cowork(&fx, A, "local_c1");
        seed_cowork(&fx, A, "local_c2");
        seed_cowork(&fx, B, "local_c1");
        fx.put(&format!("{CW}/{B}/local_c1.json"), json!({"sessionId": "local_c1", "title": "receiver's own"}));
        fs::write(fx.base.join(CW).join(B).join("local_c1/outputs/a/b.txt"), "receiver's own").unwrap();
        let before = tree(&fx.base.join(CW).join(B).join("local_c1"));
        let json_before = fs::read(fx.base.join(CW).join(B).join("local_c1.json")).unwrap();

        assert_eq!(fx.plan(Mode::Copy).extras, Extras { cowork_dst: 1, ..Default::default() });
        assert_eq!(fx.plan(Mode::Sync).extras, Extras { cowork_dst: 1, ..Default::default() });
        fx.run(Mode::Sync);

        assert_eq!(tree(&fx.base.join(CW).join(B).join("local_c1")), before);
        assert_eq!(fs::read(fx.base.join(CW).join(B).join("local_c1.json")).unwrap(), json_before);
        assert!(fx.exists(&format!("{CW}/{B}/local_c2.json")));
        assert!(fx.plan(Mode::Sync).is_empty());
        for (id, sid) in [(A, "local_c1"), (A, "local_c2"), (B, "local_c1"), (B, "local_c2")] {
            unlock(&fx, id, sid);
        }
    }

    #[test]
    fn cowork_sync_fills_both_directions_and_copy_only_one() {
        let fx = Fx::new("cw-sync");
        seed_cowork(&fx, A, "local_a1");
        seed_cowork(&fx, B, "local_b1");
        let p = fx.plan(Mode::Copy);
        assert_eq!(p.extras, Extras { cowork_dst: 1, ..Default::default() });

        let p = fx.plan(Mode::Sync);
        assert_eq!(p.extras.lines(), ["1 phiên Cowork sang đích", "1 phiên Cowork về nguồn"]);
        fx.run(Mode::Sync);

        assert!(fx.exists(&format!("{CW}/{B}/local_a1.json")) && fx.exists(&format!("{CW}/{A}/local_b1.json")));
        let back = fx.get(&format!("{CW}/{A}/local_b1.json"));
        assert_eq!(back["cwd"], format!("{}local_b1/outputs", prefix(&fx, A)));
        assert!(fx.base.join(CW).join(A).join("local_b1/.claude/projects").join(host_slug(&fx, A, "local_b1")).is_dir());
        assert!(fx.plan(Mode::Sync).is_empty());
        assert!(fx.plan(Mode::Copy).is_empty());
        for (id, sid) in [(A, "local_a1"), (A, "local_b1"), (B, "local_a1"), (B, "local_b1")] {
            unlock(&fx, id, sid);
        }
    }

    #[test]
    fn cowork_missing_directories_are_skipped_silently() {
        let fx = Fx::new("cw-missing");
        assert!(fx.plan(Mode::Sync).is_empty());
        fx.run(Mode::Sync);
        assert!(!fx.exists(CW));

        seed_cowork(&fx, B, "local_b1");
        assert!(fx.plan(Mode::Copy).is_empty());
        fx.run(Mode::Copy);
        assert!(!fx.exists(&format!("{CW}/{A}")));

        assert_eq!(fx.plan(Mode::Sync).extras, Extras { cowork_src: 1, ..Default::default() });
        fx.run(Mode::Sync);
        assert!(fx.exists(&format!("{CW}/{A}/local_b1.json")));
        assert_eq!(fx.mode(&format!("{CW}/{A}")), 0o700);
        assert!(fx.plan(Mode::Sync).is_empty());
        unlock(&fx, A, "local_b1");
        unlock(&fx, B, "local_b1");
    }

    #[test]
    fn cowork_interrupted_runs_complete_on_rerun() {
        let fx = Fx::new("cw-interrupt");
        seed_cowork(&fx, A, "local_c1");
        seed_cowork(&fx, A, "local_c2");
        seed_cowork(&fx, A, "local_c3");
        let to = fx.base.join(CW).join(B);
        fs::create_dir_all(&to).unwrap();
        let from = fx.base.join(CW).join(A);

        copy_tree(&from.join("local_c1"), &to.join("local_c1")).unwrap();

        fs::create_dir_all(to.join("local_c2.copying/outputs/a")).unwrap();
        fs::write(to.join("local_c2.copying/outputs/a/b.txt"), "stale").unwrap();
        fs::set_permissions(to.join("local_c2.copying/outputs/a/b.txt"), fs::Permissions::from_mode(0o444)).unwrap();
        symlink("elsewhere", to.join("local_c2.copying/outputs/link")).unwrap();

        fs::create_dir_all(to.join("local_c3")).unwrap();
        fs::write(to.join("local_c3/partial"), "p").unwrap();

        let p = fx.plan(Mode::Copy);
        assert_eq!(p.extras.cowork_dst, 3);
        fx.run(Mode::Copy);

        let slug_of = |sid: &str| (host_slug(&fx, A, sid), host_slug(&fx, B, sid));
        let (old, _) = slug_of("local_c1");
        assert!(to.join("local_c1/.claude/projects").join(&old).join("t.jsonl").is_file());
        {
            let (old, new) = slug_of("local_c2");
            let dir = to.join("local_c2");
            assert!(dir.join(".claude/projects").join(&new).join("t.jsonl").is_file());
            assert!(!dir.join(".claude/projects").join(&old).exists());
        }
        for sid in ["local_c1", "local_c2"] {
            let dir = to.join(sid);
            assert_eq!(fs::read_to_string(dir.join("outputs/a/b.txt")).unwrap(), "hello", "{sid}");
            assert_eq!(fs::read_link(dir.join("outputs/link")).unwrap(), Path::new("a/b.txt"), "{sid}");
        }
        assert_eq!(fs::read_to_string(to.join("local_c2.copying/outputs/a/b.txt")).unwrap(), "stale");
        assert!(to.join("local_c2.copying/outputs/link").symlink_metadata().is_ok());
        assert!(to.join("local_c3/partial").is_file());
        assert!(!to.join("local_c3/outputs").exists());
        for sid in ["local_c1", "local_c2", "local_c3"] {
            assert!(to.join(format!("{sid}.json")).is_file(), "{sid}");
        }
        assert!(fx.plan(Mode::Sync).is_empty());
        for sid in ["local_c1", "local_c2", "local_c3"] {
            unlock(&fx, A, sid);
        }
        for sid in ["local_c1", "local_c2"] {
            unlock(&fx, B, sid);
        }
    }

    #[test]
    fn cowork_failure_reports_progress_and_rerun_completes() {
        let fx = Fx::new("cw-partial");
        seed_copy(&fx);
        seed_cowork(&fx, A, "local_c1");
        let to = format!("{CW}/{B}");
        fs::create_dir_all(fx.base.join(&to)).unwrap();
        fx.chmod(&to, 0o555);
        let result = apply(&fx.root, A, B, Mode::Copy, false, &fx.base.join("backups"));
        fx.chmod(&to, 0o755);
        let err = result.err().expect("ghi Cowork phải lỗi");
        assert!(err.contains("Đã ghi 1/6 file"), "{err}");
        assert!(err.contains("chạy lại") && err.contains("backups"), "{err}");
        assert!(!fx.exists(&format!("{to}/local_c1.json")));
        assert!(!fx.plan(Mode::Copy).is_empty());

        fx.run(Mode::Copy);
        assert!(fx.exists(&format!("{to}/local_c1.json")));
        assert!(fx.plan(Mode::Copy).is_empty());
        unlock(&fx, A, "local_c1");
        unlock(&fx, B, "local_c1");
    }

    #[test]
    fn cowork_json_is_written_last_and_rerun_completes() {
        let fx = Fx::new("cw-json-last");
        seed_cowork(&fx, A, "local_c1");
        let unreadable = fx.base.join(CW).join(A).join("local_c1/outputs/a/b.txt");
        fs::set_permissions(&unreadable, fs::Permissions::from_mode(0o000)).unwrap();
        let result = apply(&fx.root, A, B, Mode::Copy, false, &fx.base.join("backups"));
        fs::set_permissions(&unreadable, fs::Permissions::from_mode(0o644)).unwrap();

        let err = result.err().expect("chép thư mục phải lỗi");
        let to = format!("{CW}/{B}");
        assert!(!fx.exists(&format!("{to}/local_c1.json")));
        assert!(!fx.exists(&format!("{to}/local_c1")));
        assert!(err.contains(&fx.base.join(&to).join("local_c1.copying").display().to_string()), "{err}");
        assert!(!fx.plan(Mode::Copy).is_empty());

        fx.run(Mode::Copy);
        assert!(fx.exists(&format!("{to}/local_c1.json")));
        assert_eq!(fs::read_to_string(fx.base.join(&to).join("local_c1/outputs/a/b.txt")).unwrap(), "hello");
        assert!(fx.exists(&format!("{to}/local_c1.copying")));
        assert!(fx.plan(Mode::Sync).is_empty());
    }

    #[test]
    fn cowork_only_run_checks_guard_again_and_creates_nothing_when_it_fails() {
        let fx = Fx::new("cw-only-guard");
        seed_cowork(&fx, A, "local_c1");
        let before = tree(&fx.base);
        let calls = Cell::new(0);
        let guard = || {
            calls.set(calls.get() + 1);
            if calls.get() == 2 { Err(APP_OPEN.to_string()) } else { Ok(()) }
        };
        let err = apply_guarded(&fx.root, A, B, Mode::Copy, &fx.base.join("backups"), &guard).err().unwrap();
        assert_eq!(err, APP_OPEN);
        assert_eq!(calls.get(), 2);
        assert_eq!(tree(&fx.base), before);
        assert!(!fx.exists(&format!("{CW}/{B}")));
        assert!(!fx.exists("backups"));
    }

    #[test]
    fn cowork_rerun_ignores_stale_temp_dirs_of_every_shape() {
        let fx = Fx::new("cw-stale-temp");
        for sid in ["local_c1", "local_c2", "local_c3"] {
            seed_cowork(&fx, A, sid);
        }
        let to = fx.base.join(CW).join(B);
        let from = fx.base.join(CW).join(A);
        fs::create_dir_all(&to).unwrap();

        copy_tree(&from.join("local_c1"), &to.join("local_c1.copying")).unwrap();
        let stale_dir = tree(&to.join("local_c1.copying"));
        assert_eq!(stale_dir["ro"], "d 555");

        fs::write(to.join("local_c2.copying"), "file").unwrap();
        fs::write(to.join("local_c2.copying-1"), "file").unwrap();

        let elsewhere = fx.base.join("elsewhere");
        fs::create_dir_all(&elsewhere).unwrap();
        symlink(&elsewhere, to.join("local_c3.copying")).unwrap();

        assert!(fx.plan(Mode::Copy).cowork.iter().all(|c| !c.id.contains("copying")));
        assert_eq!(fx.plan(Mode::Copy).extras.cowork_dst, 3);
        fx.run(Mode::Copy);

        for sid in ["local_c1", "local_c2", "local_c3"] {
            assert!(to.join(format!("{sid}.json")).is_file(), "{sid}");
            assert_eq!(fx.mode(&format!("{CW}/{B}/{sid}/ro")), 0o555, "{sid}");
            assert_eq!(fs::read_to_string(to.join(sid).join("outputs/a/b.txt")).unwrap(), "hello", "{sid}");
        }
        assert_eq!(tree(&to.join("local_c1.copying")), stale_dir);
        assert_eq!(fs::read_to_string(to.join("local_c2.copying")).unwrap(), "file");
        assert_eq!(fs::read_to_string(to.join("local_c2.copying-1")).unwrap(), "file");
        assert!(fs::symlink_metadata(to.join("local_c3.copying")).unwrap().file_type().is_symlink());
        assert_eq!(fs::read_dir(&elsewhere).unwrap().count(), 0);
        assert!(fx.plan(Mode::Sync).is_empty());
    }

    #[test]
    fn cowork_existing_receiver_directory_is_left_untouched_and_only_json_written() {
        let fx = Fx::new("cw-existing-dir");
        seed_cowork(&fx, A, "local_c1");
        let old = host_slug(&fx, A, "local_c1");
        let dir = format!("{CW}/{B}/local_c1");
        fx.put(&format!("{dir}/.claude/projects/{old}/keep.json"), json!({"k": 1}));
        fs::write(fx.base.join(&dir).join("own.txt"), "mine").unwrap();
        let before = tree(&fx.base.join(&dir));

        fx.run(Mode::Copy);

        assert_eq!(tree(&fx.base.join(&dir)), before);
        assert!(fx.exists(&format!("{dir}/.claude/projects/{old}/keep.json")));
        assert!(!fx.exists(&format!("{dir}/.claude/projects/{}", host_slug(&fx, B, "local_c1"))));
        assert!(fx.exists(&format!("{CW}/{B}/local_c1.json")));
        assert!(fx.plan(Mode::Sync).is_empty());
    }

    #[test]
    fn cowork_guard_and_id_validation_write_nothing() {
        let fx = Fx::new("cw-guard");
        seed_cowork(&fx, A, "local_c1");
        let before = tree(&fx.base);
        let backups = fx.base.join("backups");

        let always_open = || Err(APP_OPEN.to_string());
        let err = apply_guarded(&fx.root, A, B, Mode::Sync, &backups, &always_open).err().unwrap();
        assert_eq!(err, APP_OPEN);
        assert_eq!(tree(&fx.base), before);

        for bad in ["../acctB/orgB", "acctB/..", "acctB"] {
            let err = apply_guarded(&fx.root, A, bad, Mode::Sync, &backups, &|| Ok(())).err().unwrap();
            assert!(err.contains("Mã account không hợp lệ"), "{bad}: {err}");
            assert_eq!(tree(&fx.base), before, "{bad}");
        }
        unlock(&fx, A, "local_c1");
    }

    // ---------- nhập phiên CLI / IDE ----------

    fn write_jsonl(fx: &Fx, rel: &str, lines: &[Value]) {
        let p = fx.base.join(rel);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        let mut s = String::new();
        for l in lines {
            s.push_str(&serde_json::to_string(l).unwrap());
            s.push('\n');
        }
        fs::write(p, s).unwrap();
    }

    fn seed_cli(fx: &Fx) -> PathBuf {
        write_jsonl(
            fx,
            ".claude/projects/-Users-x-proj/s1.jsonl",
            &[
                json!({"type":"user","timestamp":"2026-12-01T10:00:00.000Z","cwd":"/Users/x/proj",
                       "message":{"role":"user","content":"<command-name>/foo</command-name> Làm tính năng A"}}),
                json!({"type":"assistant","timestamp":"2026-12-01T10:05:30.500Z","cwd":"/Users/x/proj",
                       "message":{"role":"assistant","content":[]}}),
                json!({"type":"custom-title","customTitle":"Tính năng A","sessionId":"s1"}),
            ],
        );
        fx.base.join(".claude/projects")
    }

    #[test]
    fn iso_timestamps_parse_to_ms() {
        assert_eq!(parse_iso_ms("1970-01-01T00:00:00.000Z"), Some(0));
        assert_eq!(parse_iso_ms("2026-12-01T10:00:00.000Z"), Some(1796119200000));
        assert_eq!(parse_iso_ms("2026-12-01T10:05:30.500Z"), Some(1796119530500));
        assert_eq!(parse_iso_ms("nope"), None);
        assert_eq!(parse_iso_ms("2026-12-01"), None);
    }

    #[test]
    fn long_titles_are_truncated() {
        let long = "x".repeat(200);
        let t = truncate_title(&long);
        assert_eq!(t.chars().count(), 78);
        assert!(t.ends_with('…'));
        assert_eq!(truncate_title("  ngắn  "), "ngắn");
    }

    #[test]
    fn import_cli_sessions_creates_metadata() {
        let fx = Fx::new("import");
        let projects = seed_cli(&fx);
        let p = import_plan(&fx.root, A, &projects).unwrap();
        assert_eq!(p.sessions.len(), 1);
        assert_eq!(p.already, 0);
        let s = &p.sessions[0];
        assert_eq!(s.id, "s1");
        assert_eq!(s.cwd, "/Users/x/proj");
        assert_eq!(s.title, "Tính năng A");
        assert_eq!(s.created_at, 1796119200000);
        assert_eq!(s.last_at, 1796119530500);

        let done = import_apply_guarded(&fx.root, A, &projects, &fx.base.join("backups"), &|| Ok(())).unwrap();
        assert_eq!(done.count, 1);
        assert!(done.backup.is_some());
        let meta = fx.get("claude-code-sessions/acctA/orgA/local_s1.json");
        assert_eq!(meta["sessionId"], "local_s1");
        assert_eq!(meta["cliSessionId"], "s1");
        assert_eq!(meta["cwd"], "/Users/x/proj");
        assert_eq!(meta["originCwd"], "/Users/x/proj");
        assert_eq!(meta["isArchived"], false);
        assert_eq!(meta["title"], "Tính năng A");
        assert_eq!(meta["titleSource"], "auto");
        assert_eq!(meta["permissionMode"], "default");
        assert_eq!(meta["alwaysAllowedReasons"], json!([]));
        assert_eq!(fx.mode("claude-code-sessions/acctA/orgA/local_s1.json"), 0o600);

        let again = import_plan(&fx.root, A, &projects).unwrap();
        assert!(again.sessions.is_empty());
        assert_eq!(again.already, 1);
    }

    #[test]
    fn import_uses_first_user_text_without_custom_title() {
        let fx = Fx::new("import-title");
        write_jsonl(
            &fx,
            ".claude/projects/-Users-x-proj/s2.jsonl",
            &[json!({"type":"user","timestamp":"2026-12-02T00:00:00.000Z","cwd":"/Users/x/proj",
                     "message":{"role":"user","content":"Giúp tôi sửa lỗi build\ncho nhanh"}})],
        );
        let p = import_plan(&fx.root, A, &fx.base.join(".claude/projects")).unwrap();
        assert_eq!(p.sessions.len(), 1);
        assert_eq!(p.sessions[0].title, "Giúp tôi sửa lỗi build cho nhanh");
    }

    #[test]
    fn import_skips_sessions_without_cwd() {
        let fx = Fx::new("import-nocwd");
        write_jsonl(
            &fx,
            ".claude/projects/-x/s3.jsonl",
            &[json!({"type":"user","timestamp":"2026-12-02T00:00:00.000Z","message":{"role":"user","content":"hi"}})],
        );
        let p = import_plan(&fx.root, A, &fx.base.join(".claude/projects")).unwrap();
        assert!(p.sessions.is_empty());
    }

    #[test]
    fn import_respects_deleted_marker_and_existing_session() {
        let fx = Fx::new("import-deleted");
        let projects = seed_cli(&fx);
        write_jsonl(
            &fx,
            ".claude/projects/-Users-x-proj/s4.jsonl",
            &[json!({"type":"user","timestamp":"2026-12-02T00:00:00.000Z","cwd":"/Users/x/proj",
                     "message":{"role":"user","content":"Bốn"}})],
        );
        fs::write(fx.base.join("claude-code-sessions/acctA/orgA/deleted_s4"), "").unwrap();
        fx.put("claude-code-sessions/acctA/orgA/local_s5.json", json!({"sessionId": "local_s5", "cliSessionId": "s5"}));
        write_jsonl(
            &fx,
            ".claude/projects/-Users-x-proj/s5.jsonl",
            &[json!({"type":"user","timestamp":"2026-12-02T00:00:00.000Z","cwd":"/Users/x/proj",
                     "message":{"role":"user","content":"Năm"}})],
        );
        let p = import_plan(&fx.root, A, &projects).unwrap();
        assert_eq!(p.sessions.iter().map(|s| s.id.as_str()).collect::<Vec<_>>(), ["s1"]);
        assert_eq!(p.already, 2);
    }

    #[test]
    fn import_guard_writes_nothing() {
        let fx = Fx::new("import-guard");
        let projects = seed_cli(&fx);
        let before = tree(&fx.base);
        let err = import_apply_guarded(&fx.root, A, &projects, &fx.base.join("backups"), &|| Err(APP_OPEN.into()))
            .err()
            .unwrap();
        assert_eq!(err, APP_OPEN);
        assert_eq!(tree(&fx.base), before);
        assert!(!fx.exists("backups"));
    }

    #[test]
    fn import_rejects_bad_account() {
        let fx = Fx::new("import-bad");
        let projects = seed_cli(&fx);
        for bad in ["../acctA/orgA", "acctA", "acctA/orgA/extra"] {
            let err = import_plan(&fx.root, bad, &projects).err().unwrap();
            assert!(err.contains("Mã account không hợp lệ"), "{bad}: {err}");
        }
    }
}
