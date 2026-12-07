mod antigravity;
mod sync;

use eframe::egui;
use std::path::PathBuf;
use std::time::{Duration, Instant};
use sync::{Account, Mode};

fn main() -> eframe::Result<()> {
    let args: Vec<String> = std::env::args().collect();
    // Chế độ kiểm thử không GUI: session-sync --cli <root> <copy|sync> <src> <dst> [--apply]
    if args.get(1).map(String::as_str) == Some("--cli") {
        cli(&args[2..]);
        return Ok(());
    }
    // Nhập phiên CLI/IDE vào một account: session-sync --import-cli <root> <account> [projects] [--apply]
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
        ) {
            antigravity_cli(flag, &args[2..]);
            return Ok(());
        }
    }
    let opts = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([520.0, 470.0])
            .with_min_inner_size([420.0, 400.0])
            .with_title("Session Sync"),
        ..Default::default()
    };
    eframe::run_native("Session Sync", opts, Box::new(|cc| {
        setup_fonts(&cc.egui_ctx);
        Ok(Box::new(App::new(sync::default_root())))
    }))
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
    last_refresh: Instant,
    pending: Option<Pending>,
    result: Option<(bool, String)>,
}

impl App {
    fn new(root: PathBuf) -> Self {
        let mut a = App {
            tab: Tab::Claude,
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
            last_refresh: Instant::now() - Duration::from_secs(60),
            pending: None,
            result: None,
        };
        a.refresh();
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
        if self.pending.is_none() && self.last_refresh.elapsed() > Duration::from_secs(3) {
            self.refresh();
        }
        ctx.request_repaint_after(Duration::from_secs(3));

        egui::CentralPanel::default().show(ctx, |ui| {
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                ui.heading(egui::RichText::new("Session Sync").size(24.0).strong());
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let prev = self.tab;
                    ui.add_enabled_ui(self.pending.is_none(), |ui| {
                        ui.selectable_value(&mut self.tab, Tab::Antigravity, "Antigravity");
                        ui.selectable_value(&mut self.tab, Tab::Claude, "Claude");
                    });
                    if self.tab != prev {
                        self.result = None;
                        if self.tab == Tab::Antigravity {
                            self.refresh_ag();
                        }
                    }
                });
            });

            match self.tab {
                Tab::Claude => self.ui_claude(ui),
                Tab::Antigravity => self.ui_antigravity(ui),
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
