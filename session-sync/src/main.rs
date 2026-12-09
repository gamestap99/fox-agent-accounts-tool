mod accounts;
mod accounts_ui;
mod antigravity;
mod quota;
mod sync;

use eframe::egui;
use std::path::PathBuf;
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};
use sync::{Account, Mode};

fn main() -> eframe::Result<()> {
    let args: Vec<String> = std::env::args().collect();
    // Chế độ kiểm thử không GUI: fox-accounts-tool --cli <root> <copy|sync> <src> <dst> [--apply]
    if args.get(1).map(String::as_str) == Some("--cli") {
        cli(&args[2..]);
        return Ok(());
    }
    // Nhập phiên CLI/IDE vào một account: fox-accounts-tool --import-cli <root> <account> [projects] [--apply]
    if args.get(1).map(String::as_str) == Some("--import-cli") {
        import_cli(&args[2..]);
        return Ok(());
    }
    if let Some(flag) = args.get(1).map(String::as_str) {
        if matches!(
            flag,
            "--antigravity-status"
                | "--antigravity-list"
                | "--antigravity-backup"
                | "--antigravity-restore"
                | "--accounts-save"
                | "--accounts-list"
                | "--accounts-refresh"
                | "--accounts-history"
                | "--accounts-path"
        ) {
            if flag.starts_with("--accounts-") {
                accounts_cli(flag, &args[2..]);
            } else {
                antigravity_cli(flag, &args[2..]);
            }
            return Ok(());
        }
    }
    let initial_tab = parse_initial_tab(&args[1..]);
    let opts = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([640.0, 580.0])
            .with_min_inner_size([480.0, 440.0])
            .with_title("fox-accounts-tool"),
        ..Default::default()
    };
    eframe::run_native("fox-accounts-tool", opts, Box::new(move |cc| {
        setup_fonts(&cc.egui_ctx);
        Ok(Box::new(App::new(sync::default_root(), initial_tab)))
    }))
}

fn parse_initial_tab(args: &[String]) -> Tab {
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        let value = if let Some(v) = arg.strip_prefix("--tab=") {
            Some(v)
        } else if arg == "--tab" {
            iter.next().map(String::as_str)
        } else {
            None
        };
        if let Some(tab_name) = value {
            match tab_name.to_ascii_lowercase().as_str() {
                "claude" => return Tab::Claude,
                "antigravity" => return Tab::Antigravity,
                "accounts" => return Tab::Accounts,
                _ => {}
            }
        }
    }
    Tab::Claude
}

fn cli(a: &[String]) {
    let root = PathBuf::from(&a[0]);
    let mode = if a[1] == "sync" { Mode::Sync } else { Mode::Copy };
    match sync::plan(&root, &a[2], &a[3], mode) {
        Ok(p) => {
            println!("plan {:?}", sync::summary(&p.ops));
            for l in p.extras.lines() {
                println!("plan + {l}");
            }
        }
        Err(e) => return println!("error {e}"),
    }
    if a.iter().any(|x| x == "--apply") {
        match sync::apply(&root, &a[2], &a[3], mode, true, &sync::backup_dir()) {
            Ok(d) => println!("done {:?} {:?} backup {:?}", d.summary, d.extras.lines(), d.backup),
            Err(e) => println!("error {e}"),
        }
    }
}

fn import_cli(a: &[String]) {
    let (Some(root), Some(account)) = (a.first(), a.get(1)) else {
        return println!("usage: --import-cli <root> <accountId/orgId> [projects] [--apply]");
    };
    let projects = a
        .get(2)
        .filter(|x| !x.starts_with("--"))
        .map(PathBuf::from)
        .unwrap_or_else(sync::default_projects);
    let root = PathBuf::from(root);
    match sync::import_plan(&root, account, &projects) {
        Ok(p) => {
            println!("plan {} phiên mới ({} đã có)", p.sessions.len(), p.already);
            for s in p.sessions.iter().take(20) {
                println!("  + {} {}", &s.id[..s.id.len().min(8)], s.title);
            }
        }
        Err(e) => return println!("error {e}"),
    }
    if a.iter().any(|x| x == "--apply") {
        match sync::import_apply(&root, account, &projects, &sync::backup_dir()) {
            Ok(d) => println!("done {} phiên backup {:?}", d.count, d.backup),
            Err(e) => println!("error {e}"),
        }
    }
}

fn antigravity_usage(flag: &str) -> &'static str {
    match flag {
        "--antigravity-status" => "usage: --antigravity-status [root]",
        "--antigravity-list" => "usage: --antigravity-list [backup_dir]",
        "--antigravity-backup" => "usage: --antigravity-backup [root] [backup_dir] [--apply]",
        "--antigravity-restore" => {
            "usage: --antigravity-restore <archive> [root] [backup_dir] [--apply]"
        }
        _ => "",
    }
}

fn antigravity_cli(flag: &str, a: &[String]) {
    let mut apply = false;
    let mut pos: Vec<&str> = Vec::new();
    for arg in a {
        if arg == "--apply" {
            apply = true;
        } else if arg.starts_with("--") {
            eprintln!("error: tham số không hợp lệ: {arg}\n{}", antigravity_usage(flag));
            std::process::exit(1);
        } else {
            pos.push(arg.as_str());
        }
    }
    match flag {
        "--antigravity-status" => {
            if apply || pos.len() > 1 {
                eprintln!("{}", antigravity_usage(flag));
                std::process::exit(1);
            }
            let root = pos.first().map(PathBuf::from).unwrap_or_else(antigravity::default_root);
            let st = antigravity::status(&root);
            let running = match antigravity::app_running() {
                Ok(true) => "đang mở",
                Ok(false) => "đã đóng",
                Err(_) => "không rõ (coi như đang mở)",
            };
            println!("root: {}", root.display());
            println!("app: {running}");
            if !st.exists {
                println!("status: chưa có thư mục dữ liệu");
                return;
            }
            println!(
                "sessions: {} | brain: {} | annotations: {} | size: {}",
                st.sessions,
                st.brain_dirs,
                st.annotations,
                antigravity::format_bytes(st.total_bytes)
            );
            println!("items: {}", if st.present.is_empty() { "—".into() } else { st.present.join(", ") });
        }
        "--antigravity-list" => {
            if apply || pos.len() > 1 {
                eprintln!("{}", antigravity_usage(flag));
                std::process::exit(1);
            }
            let dir = pos.first().map(PathBuf::from).unwrap_or_else(antigravity::default_backup_dir);
            let list = antigravity::list_backups(&dir);
            if list.is_empty() {
                println!("Chưa có bản sao lưu Antigravity nào trong {}.", dir.display());
                return;
            }
            for b in list {
                println!("{}  {}  {:>9}", b.name, b.modified, antigravity::format_bytes(b.size));
            }
        }
        "--antigravity-backup" => {
            if pos.len() > 2 {
                eprintln!("{}", antigravity_usage(flag));
                std::process::exit(1);
            }
            let root = pos.first().map(PathBuf::from).unwrap_or_else(antigravity::default_root);
            let dir = pos.get(1).map(PathBuf::from).unwrap_or_else(antigravity::default_backup_dir);
            let st = antigravity::status(&root);
            if st.present.is_empty() {
                println!("error Không có dữ liệu phiên Antigravity nào trong {}.", root.display());
                return;
            }
            println!(
                "plan sao lưu {} mục ({}, {} phiên) -> {}",
                st.present.len(),
                antigravity::format_bytes(st.total_bytes),
                st.sessions,
                dir.display()
            );
            println!("  items: {}", st.present.join(", "));
            if apply {
                match antigravity::backup(&root, &dir) {
                    Ok(d) => println!(
                        "done {} ({})",
                        d.archive.display(),
                        antigravity::format_bytes(d.size)
                    ),
                    Err(e) => println!("error {e}"),
                }
            }
        }
        "--antigravity-restore" => {
            if pos.is_empty() || pos.len() > 3 {
                eprintln!("{}", antigravity_usage(flag));
                std::process::exit(1);
            }
            let archive = PathBuf::from(pos[0]);
            let root = pos.get(1).map(PathBuf::from).unwrap_or_else(antigravity::default_root);
            let dir = pos.get(2).map(PathBuf::from).unwrap_or_else(antigravity::default_backup_dir);
            match antigravity::restore_plan(&archive, &root) {
                Ok(p) => {
                    println!(
                        "plan khôi phục {} mục ({} file) từ {} -> {}",
                        p.items.len(),
                        p.file_count,
                        p.archive.display(),
                        root.display()
                    );
                    println!("  items: {}", p.items.join(", "));
                }
                Err(e) => return println!("error {e}"),
            }
            if apply {
                match antigravity::restore_apply(&archive, &root, &dir) {
                    Ok(d) => println!(
                        "done {} mục pre_backup {:?}",
                        d.items.len(),
                        d.pre_backup
                    ),
                    Err(e) => println!("error {e}"),
                }
            }
        }
        _ => {}
    }
}

struct AccountCliArgs {
    positional: Vec<String>,
    store: Option<PathBuf>,
    credential: Option<PathBuf>,
    refresh: bool,
    json: bool,
    all: bool,
    force: bool,
}

fn accounts_usage(flag: &str) -> &'static str {
    match flag {
        "--accounts-save" => {
            "usage: --accounts-save <name> [--credential path] [--store dir] [--json] [--force]"
        }
        "--accounts-list" => "usage: --accounts-list [--refresh] [--store dir] [--json]",
        "--accounts-refresh" => "usage: --accounts-refresh [name|--all] [--store dir] [--json]",
        "--accounts-history" => "usage: --accounts-history <name> [--store dir] [--json]",
        "--accounts-path" => "usage: --accounts-path",
        _ => "",
    }
}

fn account_cli_error(message: &str, flag: &str) -> ! {
    eprintln!("error: {message}\n{}", accounts_usage(flag));
    std::process::exit(1);
}

fn parse_account_cli_args(flag: &str, a: &[String]) -> AccountCliArgs {
    let mut out = AccountCliArgs {
        positional: vec![],
        store: None,
        credential: None,
        refresh: false,
        json: false,
        all: false,
        force: false,
    };
    let mut i = 0usize;
    while i < a.len() {
        let arg = a[i].as_str();
        let take_value = |i: &mut usize, what: &str| -> String {
            if let Some((_, value)) = a[*i].split_once('=') {
                return value.to_string();
            }
            *i += 1;
            a.get(*i)
                .filter(|value| !value.starts_with("--"))
                .cloned()
                .unwrap_or_else(|| account_cli_error(&format!("thiếu giá trị cho {what}"), flag))
        };
        match arg {
            "--refresh" => out.refresh = true,
            "--json" => out.json = true,
            "--all" => out.all = true,
            "--force" => {
                if flag != "--accounts-save" {
                    account_cli_error("--force chỉ dùng với --accounts-save", flag);
                }
                out.force = true;
            }
            "--store" => out.store = Some(PathBuf::from(take_value(&mut i, "--store"))),
            "--credential" => {
                out.credential = Some(PathBuf::from(take_value(&mut i, "--credential")))
            }
            _ if arg.starts_with("--store=") => {
                out.store = Some(PathBuf::from(arg.trim_start_matches("--store=")))
            }
            _ if arg.starts_with("--credential=") => {
                out.credential = Some(PathBuf::from(arg.trim_start_matches("--credential=")))
            }
            _ if arg.starts_with("--") => {
                account_cli_error(&format!("tham số không hợp lệ: {arg}"), flag)
            }
            _ => out.positional.push(arg.to_string()),
        }
        i += 1;
    }
    out
}

fn account_store_arg(parsed: &AccountCliArgs) -> PathBuf {
    parsed
        .store
        .clone()
        .unwrap_or_else(accounts::default_store_dir)
}

fn quota_cell(snapshot: Option<&accounts::QuotaSnapshot>, group: &str, window: &str) -> String {
    snapshot
        .and_then(|quota| quota.bucket(group, window))
        .map(|bucket| accounts::bucket_label(Some(bucket)))
        .unwrap_or_else(|| "—".into())
}

fn print_profile_summary(profile: &accounts::ProfileSummary) {
    let meta = &profile.meta;
    let active = if profile.active {
        " · đang dùng"
    } else {
        ""
    };
    println!("{}  <{}>{}", meta.name, meta.email, active);
    let quota = meta.quota.as_ref();
    println!(
        "  tier: {} | Gemini 5h {} | Gemini weekly {}",
        quota
            .map(|q| q.tier.as_str())
            .filter(|tier| !tier.is_empty())
            .unwrap_or("—"),
        quota_cell(quota, "gemini", "5h"),
        quota_cell(quota, "gemini", "weekly"),
    );
    println!(
        "  Claude/GPT 5h {} | Claude/GPT weekly {}",
        quota_cell(quota, "claude", "5h"),
        quota_cell(quota, "claude", "weekly"),
    );
    if let Some(error) = &meta.quota_error {
        println!("  lỗi quota gần nhất: {error}");
    }
}

fn profile_json(profile: &accounts::ProfileSummary) -> serde_json::Value {
    serde_json::json!({
        "name": profile.meta.name,
        "email": profile.meta.email,
        "subject": profile.meta.subject,
        "fingerprint": profile.meta.fingerprint,
        "auth_method": profile.meta.auth_method,
        "project_id": profile.meta.project_id,
        "added_at": profile.meta.added_at,
        "updated_at": profile.meta.updated_at,
        "quota": profile.meta.quota,
        "quota_error": profile.meta.quota_error,
        "active": profile.active,
        "credential_present": profile.credential_present,
    })
}

fn refresh_outcome_json(outcome: &accounts::RefreshOutcome) -> serde_json::Value {
    serde_json::json!({
        "name": outcome.name,
        "email": outcome.email,
        "ok": outcome.ok,
        "token_refreshed": outcome.token_refreshed,
        "quota": outcome.quota,
        "error": outcome.error,
    })
}

fn emit_refresh_outcomes(outcomes: &[accounts::RefreshOutcome], json_output: bool) -> bool {
    if json_output {
        let rows: Vec<_> = outcomes.iter().map(refresh_outcome_json).collect();
        println!(
            "{}",
            serde_json::to_string_pretty(&rows).unwrap_or_else(|_| "[]".into())
        );
    } else {
        for outcome in outcomes {
            if outcome.ok {
                let quota = outcome.quota.as_ref();
                println!(
                    "ok {} <{}>{} | Gemini 5h {} | Gemini weekly {} | Claude/GPT 5h {} | Claude/GPT weekly {}",
                    outcome.name,
                    outcome.email,
                    if outcome.token_refreshed { " · token mới" } else { "" },
                    quota_cell(quota, "gemini", "5h"),
                    quota_cell(quota, "gemini", "weekly"),
                    quota_cell(quota, "claude", "5h"),
                    quota_cell(quota, "claude", "weekly"),
                );
            } else {
                println!(
                    "error {} <{}>: {}",
                    outcome.name,
                    outcome.email,
                    outcome.error.as_deref().unwrap_or("không rõ lỗi")
                );
            }
        }
    }
    outcomes.iter().all(|outcome| outcome.ok)
}

fn accounts_cli(flag: &str, a: &[String]) {
    let parsed = parse_account_cli_args(flag, a);
    let store = account_store_arg(&parsed);
    match flag {
        "--accounts-save" => {
            if parsed.positional.len() != 1 || parsed.refresh || parsed.all {
                account_cli_error("cần đúng một tên profile", flag);
            }
            match accounts::save_profile_with_overwrite(
                &store,
                &parsed.positional[0],
                parsed.credential.as_deref(),
                parsed.force,
            ) {
                Ok(meta) => {
                    if parsed.json {
                        println!(
                            "{}",
                            serde_json::to_string_pretty(&serde_json::json!({
                                "ok": true,
                                "store": store.display().to_string(),
                                "profile": {
                                    "name": meta.name,
                                    "email": meta.email,
                                    "auth_method": meta.auth_method,
                                    "project_id": meta.project_id,
                                    "added_at": meta.added_at,
                                    "updated_at": meta.updated_at,
                                }
                            }))
                            .unwrap_or_else(|_| "{}".into())
                        );
                    } else {
                        println!(
                            "ok đã lưu profile '{}' cho <{}> vào {}",
                            meta.name,
                            meta.email,
                            store.display()
                        );
                        println!("Token được mã hoá local; không in token ra output.");
                    }
                }
                Err(e) => account_cli_error(&e, flag),
            }
        }
        "--accounts-list" => {
            if !parsed.positional.is_empty() || parsed.all || parsed.credential.is_some() {
                account_cli_error("lệnh list không nhận tên profile", flag);
            }
            let mut refresh_failed = false;
            if parsed.refresh {
                let config = quota::NetworkConfig::default();
                let outcomes = accounts::refresh_profiles(&store, None, &config);
                for outcome in outcomes.iter().filter(|outcome| !outcome.ok) {
                    refresh_failed = true;
                    eprintln!(
                        "error {} <{}>: {}",
                        outcome.name,
                        outcome.email,
                        outcome.error.as_deref().unwrap_or("không rõ lỗi")
                    );
                }
            }
            match accounts::list_profiles(&store) {
                Ok(profiles) => {
                    if parsed.json {
                        let rows: Vec<_> = profiles.iter().map(profile_json).collect();
                        println!(
                            "{}",
                            serde_json::to_string_pretty(&rows).unwrap_or_else(|_| "[]".into())
                        );
                    } else if profiles.is_empty() {
                        println!("Chưa có profile Antigravity nào trong {}.", store.display());
                        println!("Lưu account hiện tại bằng: fox-accounts-tool --accounts-save <name>");
                    } else {
                        for profile in profiles {
                            print_profile_summary(&profile);
                        }
                    }
                }
                Err(e) => account_cli_error(&e, flag),
            }
            if refresh_failed {
                std::process::exit(1);
            }
        }
        "--accounts-refresh" => {
            if parsed.positional.len() > 1
                || parsed.refresh
                || parsed.credential.is_some()
                || (parsed.all && !parsed.positional.is_empty())
            {
                account_cli_error("cú pháp refresh không hợp lệ", flag);
            }
            let target = if parsed.all {
                None
            } else {
                parsed.positional.first().map(String::as_str)
            };
            let config = quota::NetworkConfig::default();
            let outcomes = accounts::refresh_profiles(&store, target, &config);
            let ok = emit_refresh_outcomes(&outcomes, parsed.json);
            if !ok {
                std::process::exit(1);
            }
        }
        "--accounts-history" => {
            if parsed.positional.len() != 1 || parsed.refresh || parsed.all || parsed.credential.is_some() {
                account_cli_error("cần đúng một tên profile", flag);
            }
            match accounts::read_history(&store, &parsed.positional[0]) {
                Ok(entries) => {
                    if parsed.json {
                        println!(
                            "{}",
                            serde_json::to_string_pretty(&entries).unwrap_or_else(|_| "[]".into())
                        );
                    } else if entries.is_empty() {
                        println!("Chưa có lịch sử quota cho '{}'.", parsed.positional[0]);
                    } else {
                        for entry in entries {
                            if let Some(quota) = &entry.quota {
                                println!(
                                    "{}  Gemini 5h {} | Gemini weekly {} | Claude/GPT 5h {} | Claude/GPT weekly {}",
                                    entry.at,
                                    quota_cell(Some(quota), "gemini", "5h"),
                                    quota_cell(Some(quota), "gemini", "weekly"),
                                    quota_cell(Some(quota), "claude", "5h"),
                                    quota_cell(Some(quota), "claude", "weekly"),
                                );
                            } else {
                                println!(
                                    "{}  error {}",
                                    entry.at,
                                    entry.error.unwrap_or_else(|| "không rõ lỗi".into())
                                );
                            }
                        }
                    }
                }
                Err(e) => account_cli_error(&e, flag),
            }
        }
        "--accounts-path" => {
            if !parsed.positional.is_empty()
                || parsed.refresh
                || parsed.all
                || parsed.credential.is_some()
            {
                account_cli_error("lệnh path không nhận tham số", flag);
            }
            if parsed.json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "path": store.display().to_string()
                    }))
                    .unwrap_or_else(|_| "{}".into())
                );
            } else {
                println!("{}", store.display());
            }
        }
        _ => account_cli_error("lệnh accounts không hợp lệ", flag),
    }
}

/// Font mặc định của egui thiếu dấu tiếng Việt chồng (ệ, ộ…): nạp Arial của macOS.
fn setup_fonts(ctx: &egui::Context) {
    let mut fonts = egui::FontDefinitions::default();
    for (name, path) in [
        ("arial", "/System/Library/Fonts/Supplemental/Arial.ttf"),
        ("arial-uni", "/System/Library/Fonts/Supplemental/Arial Unicode.ttf"),
    ] {
        if let Ok(bytes) = std::fs::read(path) {
            fonts.font_data.insert(name.into(), egui::FontData::from_owned(bytes).into());
            let fam = fonts.families.entry(egui::FontFamily::Proportional).or_default();
            let pos = if name == "arial" { 0 } else { 1 };
            fam.insert(pos.min(fam.len()), name.into());
        }
    }
    ctx.set_fonts(fonts);
    ctx.style_mut(|s| {
        s.spacing.item_spacing = egui::vec2(8.0, 8.0);
        s.spacing.button_padding = egui::vec2(14.0, 10.0);
    });
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Tab {
    Claude,
    Antigravity,
    Accounts,
}

#[derive(Clone)]
enum Action {
    Transfer(Mode),
    Import,
    AgBackup,
    AgRestore(PathBuf),
}

struct Pending {
    action: Action,
    lines: Vec<String>,
}

struct App {
    tab: Tab,
    root: PathBuf,
    accounts: Vec<Account>,
    src: usize,
    dst: usize,
    app_running: bool,
    ag_root: PathBuf,
    ag_backup_dir: PathBuf,
    ag_status: antigravity::Status,
    ag_backups: Vec<antigravity::BackupEntry>,
    ag_selected: usize,
    ag_running: bool,
    acct_store: PathBuf,
    acct_profiles: Vec<accounts::ProfileSummary>,
    acct_name: String,
    acct_scheduler: accounts_ui::RefreshScheduler,
    acct_rx: Option<mpsc::Receiver<(accounts_ui::RefreshJobKind, Vec<accounts::RefreshOutcome>)>>,
    live_poller: accounts_ui::LiveBadgePoller,
    live_rx: Option<mpsc::Receiver<Option<accounts_ui::LiveIdentity>>>,
    last_refresh: Instant,
    pending: Option<Pending>,
    result: Option<(bool, String)>,
}

impl App {
    fn new(root: PathBuf, initial_tab: Tab) -> Self {
        let now = Instant::now();
        let mut a = App {
            tab: initial_tab,
            root,
            accounts: vec![],
            src: 0,
            dst: 1,
            app_running: false,
            ag_root: antigravity::default_root(),
            ag_backup_dir: antigravity::default_backup_dir(),
            ag_status: antigravity::Status::default(),
            ag_backups: vec![],
            ag_selected: 0,
            ag_running: false,
            acct_store: accounts::default_store_dir(),
            acct_profiles: vec![],
            acct_name: String::new(),
            acct_scheduler: accounts_ui::RefreshScheduler::new(now),
            acct_rx: None,
            live_poller: accounts_ui::LiveBadgePoller::new(),
            live_rx: None,
            last_refresh: now - Duration::from_secs(60),
            pending: None,
            result: None,
        };
        a.refresh();
        if initial_tab == Tab::Accounts {
            a.trigger_live_badge_check();
        }
        a
    }

    fn refresh_ag(&mut self) {
        let keep_ag = self.ag_backups.get(self.ag_selected).map(|b| b.name.clone());
        self.ag_status = antigravity::status(&self.ag_root);
        self.ag_backups = antigravity::list_backups(&self.ag_backup_dir);
        self.ag_selected = keep_ag
            .and_then(|name| self.ag_backups.iter().position(|b| b.name == name))
            .unwrap_or(0);
        self.ag_running = antigravity::app_running().unwrap_or(true);
    }

    fn refresh_account_list(&mut self) {
        match accounts::list_profiles_with_live_check(&self.acct_store, false) {
            Ok(mut profiles) => {
                self.live_poller.apply_to_profiles(&mut profiles);
                self.acct_profiles = profiles;
            }
            Err(e) => {
                if self.result.is_none() {
                    self.result = Some((false, e));
                }
            }
        }
    }

    fn trigger_live_badge_check(&mut self) {
        if !self.live_poller.mark_started() {
            return;
        }
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            let identity = accounts::read_live_identity().map(|(fingerprint, email)| {
                accounts_ui::LiveIdentity { fingerprint, email }
            });
            let _ = tx.send(identity);
        });
        self.live_rx = Some(rx);
    }

    fn poll_live_badge(&mut self) {
        let mut received = None;
        let mut disconnected = false;
        if let Some(rx) = &self.live_rx {
            match rx.try_recv() {
                Ok(identity) => received = Some(identity),
                Err(mpsc::TryRecvError::Empty) => {}
                Err(mpsc::TryRecvError::Disconnected) => disconnected = true,
            }
        }
        if disconnected {
            self.live_rx = None;
            self.live_poller.in_flight = false;
            self.live_poller.last_checked = Some(Instant::now());
        }
        if let Some(identity) = received {
            self.live_rx = None;
            self.live_poller.mark_finished(Instant::now(), identity);
            self.live_poller.apply_to_profiles(&mut self.acct_profiles);
        }
    }

    fn start_account_refresh(&mut self, kind: accounts_ui::RefreshJobKind) {
        if !self.acct_scheduler.mark_started(kind.clone(), Instant::now()) {
            return;
        }
        let target = match &kind {
            accounts_ui::RefreshJobKind::ManualOne(name) => Some(name.clone()),
            accounts_ui::RefreshJobKind::ManualAll | accounts_ui::RefreshJobKind::AutoAll => None,
        };
        let store = self.acct_store.clone();
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            let config = quota::NetworkConfig::default();
            let outcomes = accounts::refresh_profiles(&store, target.as_deref(), &config);
            let _ = tx.send((kind, outcomes));
        });
        self.acct_rx = Some(rx);
    }

    fn poll_account_refresh(&mut self) {
        let mut received = None;
        let mut disconnected = false;
        if let Some(rx) = &self.acct_rx {
            match rx.try_recv() {
                Ok(payload) => received = Some(payload),
                Err(mpsc::TryRecvError::Empty) => {}
                Err(mpsc::TryRecvError::Disconnected) => disconnected = true,
            }
        }
        if disconnected {
            self.acct_rx = None;
            let wall = chrono::Local::now().format("%H:%M").to_string();
            self.acct_scheduler.mark_finished(Instant::now(), wall, true);
            self.result = Some((false, "Luồng làm mới quota kết thúc bất thường.".into()));
        }
        if let Some((kind, outcomes)) = received {
            self.acct_rx = None;
            let errors = outcomes.iter().filter(|outcome| !outcome.ok).count();
            let refreshed = outcomes
                .iter()
                .filter(|outcome| outcome.token_refreshed)
                .count();
            let had_error = errors > 0;
            let wall = chrono::Local::now().format("%H:%M").to_string();
            self.acct_scheduler
                .mark_finished(Instant::now(), wall, had_error);
            let is_auto = matches!(kind, accounts_ui::RefreshJobKind::AutoAll);
            if had_error {
                let first = outcomes
                    .iter()
                    .find(|outcome| !outcome.ok)
                    .and_then(|outcome| outcome.error.clone())
                    .unwrap_or_else(|| "không rõ lỗi".into());
                self.result = Some((
                    false,
                    format!(
                        "{errors} profile lỗi khi làm mới quota. Lỗi đầu tiên: {first}"
                    ),
                ));
            } else if !is_auto {
                self.result = Some((
                    true,
                    format!(
                        "Đã làm mới quota cho {} profile{}.",
                        outcomes.len(),
                        if refreshed > 0 {
                            format!("; refresh token cho {refreshed} profile")
                        } else {
                            String::new()
                        }
                    ),
                ));
            }
            self.refresh_account_list();
            self.trigger_live_badge_check();
        }
    }

    fn save_account_profile(&mut self) {
        let typed = self.acct_name.trim().to_string();
        let name = if typed.is_empty() {
            accounts::read_live_credential()
                .map(|raw| accounts::suggested_profile_name(&raw))
                .unwrap_or_else(|_| "antigravity".into())
        } else {
            typed
        };
        match accounts::save_profile(&self.acct_store, &name, None) {
            Ok(meta) => {
                self.acct_name.clear();
                self.result = Some((
                    true,
                    format!(
                        "Đã lưu profile '{}' cho <{}>. Token được mã hoá local.",
                        meta.name, meta.email
                    ),
                ));
                self.refresh_account_list();
                self.trigger_live_badge_check();
            }
            Err(e) => self.result = Some((false, e)),
        }
    }

    fn refresh(&mut self) {
        let keep = |list: &[Account], i: usize| list.get(i).map(|a| a.id.clone());
        let (s, d) = (keep(&self.accounts, self.src), keep(&self.accounts, self.dst));
        self.accounts = sync::accounts(&self.root);
        let find = |id: Option<String>, dflt: usize| {
            id.and_then(|id| self.accounts.iter().position(|a| a.id == id)).unwrap_or(dflt)
        };
        self.src = find(s, 0);
        self.dst = find(d, 1.min(self.accounts.len().saturating_sub(1)));
        self.app_running = sync::app_running();

        if self.tab == Tab::Antigravity {
            self.refresh_ag();
        } else if self.tab == Tab::Accounts {
            self.refresh_account_list();
        }

        self.last_refresh = Instant::now();
    }

    fn ids(&self) -> Option<(String, String)> {
        Some((self.accounts.get(self.src)?.id.clone(), self.accounts.get(self.dst)?.id.clone()))
    }

    fn start(&mut self, mode: Mode) {
        self.result = None;
        let Some((s, d)) = self.ids() else { return };
        match sync::plan(&self.root, &s, &d, mode) {
            Err(e) => self.result = Some((false, e)),
            Ok(plan) if plan.is_empty() => {
                self.result = Some((true, "Không có gì cần làm, hai bên đã khớp.".into()))
            }
            Ok(plan) => {
                let mut lines: Vec<String> = sync::summary(&plan.ops)
                    .into_iter()
                    .map(|(k, n)| format!("{n} phiên {}", k.label()))
                    .collect();
                lines.extend(plan.extras.lines());
                self.pending = Some(Pending { action: Action::Transfer(mode), lines });
            }
        }
    }

    fn start_import(&mut self) {
        self.result = None;
        let Some((_, d)) = self.ids() else { return };
        match sync::import_plan(&self.root, &d, &sync::default_projects()) {
            Err(e) => self.result = Some((false, e)),
            Ok(p) if p.sessions.is_empty() => {
                self.result = Some((true, format!("Không có phiên CLI/IDE nào cần nhập ({} đã có).", p.already)))
            }
            Ok(p) => {
                let mut lines = vec![format!("{} phiên CLI/IDE chưa có trong account đích", p.sessions.len())];
                for s in p.sessions.iter().take(6) {
                    lines.push(format!("  + {}", s.title));
                }
                if p.sessions.len() > 6 {
                    lines.push(format!("  … và {} phiên nữa", p.sessions.len() - 6));
                }
                self.pending = Some(Pending { action: Action::Import, lines });
            }
        }
    }

    fn start_ag_backup(&mut self) {
        self.result = None;
        let st = antigravity::status(&self.ag_root);
        if st.present.is_empty() {
            self.result = Some((false, "Không có dữ liệu phiên Antigravity nào để sao lưu.".into()));
            return;
        }
        let lines = vec![
            format!(
                "Đóng gói {} mục ({}, {} phiên)",
                st.present.len(),
                antigravity::format_bytes(st.total_bytes),
                st.sessions
            ),
            format!("  Mục: {}", st.present.join(", ")),
            format!("  Lưu tại: {}", self.ag_backup_dir.display()),
        ];
        self.pending = Some(Pending {
            action: Action::AgBackup,
            lines,
        });
    }

    fn start_ag_restore(&mut self) {
        self.result = None;
        let Some(entry) = self.ag_backups.get(self.ag_selected).cloned() else {
            return;
        };
        match antigravity::restore_plan(&entry.path, &self.ag_root) {
            Err(e) => self.result = Some((false, e)),
            Ok(plan) => {
                let lines = vec![
                    format!("Khôi phục {} mục ({} file) từ {}", plan.items.len(), plan.file_count, entry.name),
                    format!("  Mục: {}", plan.items.join(", ")),
                    "  Tự sao lưu dữ liệu hiện tại trước khi ghi đè.".into(),
                ];
                self.pending = Some(Pending {
                    action: Action::AgRestore(entry.path),
                    lines,
                });
            }
        }
    }

    fn confirm(&mut self) {
        let Some(p) = self.pending.take() else { return };
        let result = match p.action {
            Action::Transfer(mode) => {
                let Some((s, d)) = self.ids() else { return };
                match sync::apply(&self.root, &s, &d, mode, true, &sync::backup_dir()) {
                    Err(e) => (false, e),
                    Ok(done) => {
                        let sessions = done.summary.values().sum::<usize>();
                        let mut t = if sessions == 0 { "Xong.\n".to_string() } else { format!("Xong: {sessions} phiên.\n") };
                        for (k, n) in &done.summary {
                            t += &format!("  {n} {}\n", k.label());
                        }
                        for l in done.extras.lines() {
                            t += &format!("  {l}\n");
                        }
                        if let Some(b) = done.backup {
                            t += &format!("Sao lưu: {}\n", b.display());
                        }
                        t += "\nMở lại app Claude để thấy phiên.";
                        (true, t)
                    }
                }
            }
            Action::Import => {
                let Some((_, d)) = self.ids() else { return };
                match sync::import_apply(&self.root, &d, &sync::default_projects(), &sync::backup_dir()) {
                    Err(e) => (false, e),
                    Ok(done) => {
                        let mut t = format!("Xong: nhập {} phiên CLI/IDE.\n", done.count);
                        if let Some(b) = done.backup {
                            t += &format!("Sao lưu: {}\n", b.display());
                        }
                        t += "\nMở lại app Claude để thấy phiên.";
                        (true, t)
                    }
                }
            }
            Action::AgBackup => match antigravity::backup(&self.ag_root, &self.ag_backup_dir) {
                Err(e) => (false, e),
                Ok(done) => (
                    true,
                    format!(
                        "Xong: đã sao lưu {} mục ({}).\nFile: {}",
                        done.items.len(),
                        antigravity::format_bytes(done.size),
                        done.archive.display()
                    ),
                ),
            },
            Action::AgRestore(archive) => {
                match antigravity::restore_apply(&archive, &self.ag_root, &self.ag_backup_dir) {
                    Err(e) => (false, e),
                    Ok(done) => {
                        let mut t = format!("Xong: đã khôi phục {} mục.\n", done.items.len());
                        if let Some(b) = done.pre_backup {
                            t += &format!("Bản dự phòng trước khi ghi đè: {}\n", b.display());
                        }
                        t += "\nMở lại app Antigravity để thấy phiên.";
                        (true, t)
                    }
                }
            }
        };
        self.result = Some(result);
        self.refresh();
    }
}

fn short(id: &str) -> String {
    let mut p = id.split('/');
    let a: String = p.next().unwrap_or("").chars().take(8).collect();
    let o: String = p.next().unwrap_or("").chars().take(8).collect();
    format!("{a}… / {o}…")
}

fn account_picker(ui: &mut egui::Ui, label: &str, id: &str, accounts: &[Account], sel: &mut usize) {
    ui.label(egui::RichText::new(label).weak());
    egui::ComboBox::from_id_salt(id)
        .width(ui.available_width())
        .selected_text(accounts.get(*sel).map(|a| format!("{}  ({} phiên)", short(&a.id), a.count)).unwrap_or_default())
        .show_ui(ui, |ui| {
            for (i, a) in accounts.iter().enumerate() {
                ui.selectable_value(sel, i, format!("{}  ({} phiên, mới nhất {})", short(&a.id), a.count, a.newest));
            }
        });
    if let Some(a) = accounts.get(*sel) {
        let mut t = format!("{} phiên · mới nhất {}", a.count, a.newest);
        if !a.samples.is_empty() {
            t += &format!(" · “{}”", a.samples.iter().take(2).cloned().collect::<Vec<_>>().join("”, “"));
        }
        ui.add(egui::Label::new(egui::RichText::new(t).small().weak()).truncate());
    }
    ui.add_space(6.0);
}

impl eframe::App for App {
    fn update(&mut self, ctx: &egui::Context, _: &mut eframe::Frame) {
        let now = Instant::now();
        self.poll_live_badge();
        self.poll_account_refresh();
        if self.pending.is_none() && self.last_refresh.elapsed() > Duration::from_secs(3) {
            self.refresh();
        }
        if self.tab == Tab::Accounts {
            if self.live_poller.should_poll(now) {
                self.trigger_live_badge_check();
            }
            if self
                .acct_scheduler
                .should_auto_refresh(now, !self.acct_profiles.is_empty())
            {
                self.start_account_refresh(accounts_ui::RefreshJobKind::AutoAll);
            }
        }
        let wakeup = if self.tab == Tab::Accounts {
            self.acct_scheduler.next_wakeup(now)
        } else if self.acct_scheduler.in_flight.is_some() {
            Duration::from_millis(500)
        } else {
            Duration::from_secs(3)
        };
        ctx.request_repaint_after(wakeup);

        egui::CentralPanel::default().show(ctx, |ui| {
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                ui.heading(egui::RichText::new("fox-accounts-tool").size(24.0).strong());
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let prev = self.tab;
                    ui.add_enabled_ui(self.pending.is_none(), |ui| {
                        ui.selectable_value(&mut self.tab, Tab::Accounts, "Accounts");
                        ui.selectable_value(&mut self.tab, Tab::Antigravity, "Antigravity");
                        ui.selectable_value(&mut self.tab, Tab::Claude, "Claude");
                    });
                    if self.tab != prev {
                        self.result = None;
                        if self.tab == Tab::Antigravity {
                            self.refresh_ag();
                        } else if self.tab == Tab::Accounts {
                            self.refresh_account_list();
                            self.trigger_live_badge_check();
                        }
                    }
                });
            });

            match self.tab {
                Tab::Claude => self.ui_claude(ui),
                Tab::Antigravity => self.ui_antigravity(ui),
                Tab::Accounts => self.ui_accounts(ui),
            }
        });
    }
}

impl App {
    fn ui_pending_and_result(&mut self, ui: &mut egui::Ui) {
        if let Some(p) = &self.pending {
            let title = match p.action {
                Action::Transfer(Mode::Copy) => "Sao chép",
                Action::Transfer(Mode::Sync) => "Đồng bộ",
                Action::Import => "Nhập phiên CLI/IDE",
                Action::AgBackup => "Sao lưu Antigravity",
                Action::AgRestore(_) => "Khôi phục Antigravity",
            };
            let lines = p.lines.join("\n");
            let (mut ok, mut cancel) = (false, false);
            egui::Frame::group(ui.style()).show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.label(egui::RichText::new(format!("{title} sẽ:")).strong());
                ui.label(lines);
                ui.horizontal(|ui| {
                    ok = ui.button(egui::RichText::new("Xác nhận").strong()).clicked();
                    cancel = ui.button("Huỷ").clicked();
                });
            });
            if ok {
                self.confirm();
            } else if cancel {
                self.pending = None;
            }
        }

        if let Some((good, t)) = &self.result {
            let color = if *good { ui.visuals().text_color() } else { egui::Color32::from_rgb(220, 60, 50) };
            egui::Frame::group(ui.style()).show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.colored_label(color, t);
            });
        }
    }

    fn ui_claude(&mut self, ui: &mut egui::Ui) {
        ui.label(egui::RichText::new("Chuyển lịch sử phiên tab Code sang account khác.").weak());
        ui.add_space(8.0);

        if self.app_running {
            ui.colored_label(
                egui::Color32::from_rgb(230, 140, 20),
                "App Claude đang mở. Thoát hẳn app (⌘Q) trước khi chạy.",
            );
        }
        if self.accounts.len() < 2 {
            ui.label("Cần ít nhất 2 account trên máy. Đăng nhập account mới trong app Claude một lần rồi quay lại.");
            return;
        }

        let accounts = self.accounts.clone();
        ui.add_enabled_ui(self.pending.is_none(), |ui| {
            account_picker(ui, "Từ account", "src", &accounts, &mut self.src);
            account_picker(ui, "Sang account", "dst", &accounts, &mut self.dst);

            ui.columns(2, |c| {
                let w = c[0].available_width();
                if c[0].add_sized([w, 40.0], egui::Button::new(egui::RichText::new("Sao chép").strong())).clicked() {
                    self.start(Mode::Copy);
                }
                if c[1].add_sized([w, 40.0], egui::Button::new(egui::RichText::new("Đồng bộ").strong())).clicked() {
                    self.start(Mode::Sync);
                }
            });
            ui.add_space(4.0);
            let w = ui.available_width();
            if ui
                .add_sized([w, 36.0], egui::Button::new(egui::RichText::new("Nhập phiên CLI/IDE vào account đích").strong()))
                .clicked()
            {
                self.start_import();
            }
        });

        self.ui_pending_and_result(ui);

        ui.add_space(4.0);
        ui.label(
            egui::RichText::new(
                "Sao chép: chép phiên account đích chưa có, không đụng phiên đã có.\n\
                 Đồng bộ: hai chiều, bên thiếu thì chép sang, có cả hai thì lấy bản mới hơn.\n\
                 Nhập phiên CLI/IDE: lấy các phiên tạo bằng `claude` trong terminal hoặc IDE (nằm ở ~/.claude/projects) chưa có trong account đích, thêm vào tab Code.\n\
                 Kèm theo: tác vụ hẹn giờ (sang đích ở trạng thái tắt), backlog, nhóm và mục sidebar, preset, phiên Cowork (chép cả thư mục, phiên đã có thì giữ nguyên).\n\
                 Trước khi ghi, app tự sao lưu vào ~/.claude-session-sync-backups (không gồm thư mục Cowork).",
            )
            .small()
            .weak(),
        );
    }

    fn ui_accounts(&mut self, ui: &mut egui::Ui) {
        let now = Instant::now();
        let actions = accounts_ui::render_accounts_tab(
            ui,
            accounts_ui::AccountsTabView {
                now,
                store_path: &self.acct_store,
                profile_name: &mut self.acct_name,
                profiles: &self.acct_profiles,
                scheduler: &self.acct_scheduler,
                live_poller: &self.live_poller,
                result: self.result.as_ref(),
            },
        );
        if let Some(interval) = actions.new_interval {
            self.acct_scheduler.set_interval(interval, now);
        }
        if actions.save_clicked {
            self.save_account_profile();
        }
        if actions.refresh_all_clicked {
            self.start_account_refresh(accounts_ui::RefreshJobKind::ManualAll);
        }
        if let Some(name) = actions.refresh_one {
            self.start_account_refresh(accounts_ui::RefreshJobKind::ManualOne(name));
        }
    }

    fn ui_antigravity(&mut self, ui: &mut egui::Ui) {
        ui.label(egui::RichText::new("Sao lưu và khôi phục lịch sử phiên Antigravity.").weak());
        ui.add_space(8.0);

        if self.ag_running {
            ui.colored_label(
                egui::Color32::from_rgb(230, 140, 20),
                "App Antigravity đang mở. Thoát hẳn app (⌘Q) trước khi sao lưu hoặc khôi phục.",
            );
        }

        egui::Frame::group(ui.style()).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(egui::RichText::new(format!("Dữ liệu hiện tại ({})", self.ag_root.display())).weak());
            if !self.ag_status.exists || self.ag_status.present.is_empty() {
                ui.label("Chưa thấy dữ liệu phiên Antigravity trên máy.");
            } else {
                ui.label(format!(
                    "{} phiên · {} thư mục brain · {} annotations · {}",
                    self.ag_status.sessions,
                    self.ag_status.brain_dirs,
                    self.ag_status.annotations,
                    antigravity::format_bytes(self.ag_status.total_bytes),
                ));
            }
        });

        ui.add_space(6.0);
        let can_backup = self.pending.is_none() && !self.ag_status.present.is_empty();
        ui.add_enabled_ui(can_backup, |ui| {
            let w = ui.available_width();
            if ui
                .add_sized([w, 38.0], egui::Button::new(egui::RichText::new("Sao lưu dữ liệu Antigravity").strong()))
                .clicked()
            {
                self.start_ag_backup();
            }
        });

        ui.add_space(8.0);
        ui.label(egui::RichText::new("Bản sao lưu đã có").weak());
        let backups = self.ag_backups.clone();
        ui.add_enabled_ui(self.pending.is_none() && !backups.is_empty(), |ui| {
            let selected_text = backups
                .get(self.ag_selected)
                .map(|b| format!("{}  ({}, {})", b.name, b.modified, antigravity::format_bytes(b.size)))
                .unwrap_or_else(|| "Chưa có bản sao lưu nào".into());
            egui::ComboBox::from_id_salt("ag_backup")
                .width(ui.available_width())
                .selected_text(selected_text)
                .show_ui(ui, |ui| {
                    for (i, b) in backups.iter().enumerate() {
                        ui.selectable_value(
                            &mut self.ag_selected,
                            i,
                            format!("{}  ({}, {})", b.name, b.modified, antigravity::format_bytes(b.size)),
                        );
                    }
                });
            ui.add_space(4.0);
            let w = ui.available_width();
            if ui
                .add_sized([w, 36.0], egui::Button::new(egui::RichText::new("Khôi phục bản đã chọn").strong()))
                .clicked()
            {
                self.start_ag_restore();
            }
        });

        self.ui_pending_and_result(ui);

        ui.add_space(4.0);
        ui.label(
            egui::RichText::new(
                "Chỉ sao lưu và khôi phục lịch sử phiên (conversations, brain, annotations, summaries, state), không đụng đăng nhập hay token.\n\
                 Khi khôi phục, app tự tạo bản dự phòng cho dữ liệu hiện tại trước khi ghi đè.\n\
                 Các bản sao lưu nằm tại ~/.antigravity-session-backups.",
            )
            .small()
            .weak(),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_initial_tab_supports_flag_forms_and_defaults_to_claude() {
        assert!(parse_initial_tab(&[]) == Tab::Claude);
        assert!(parse_initial_tab(&["--tab".into(), "accounts".into()]) == Tab::Accounts);
        assert!(parse_initial_tab(&["--tab=Antigravity".into()]) == Tab::Antigravity);
        assert!(parse_initial_tab(&["--tab".into(), "claude".into()]) == Tab::Claude);
        assert!(parse_initial_tab(&["--tab".into(), "unknown".into()]) == Tab::Claude);
    }
}
