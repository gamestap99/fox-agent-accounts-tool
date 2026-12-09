use eframe::egui;
use std::path::Path;
use std::time::{Duration, Instant};

use crate::accounts;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum AutoRefreshInterval {
    Off,
    Every2m,
    #[default]
    Every5m,
    Every10m,
}

impl AutoRefreshInterval {
    pub const ALL: [Self; 4] = [Self::Off, Self::Every2m, Self::Every5m, Self::Every10m];

    pub fn duration(&self) -> Option<Duration> {
        match self {
            Self::Off => None,
            Self::Every2m => Some(Duration::from_secs(120)),
            Self::Every5m => Some(Duration::from_secs(300)),
            Self::Every10m => Some(Duration::from_secs(600)),
        }
    }

    pub fn label(&self) -> &'static str {
        match self {
            Self::Off => "Tắt",
            Self::Every2m => "2 phút",
            Self::Every5m => "5 phút",
            Self::Every10m => "10 phút",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RefreshJobKind {
    ManualAll,
    ManualOne(String),
    AutoAll,
}

#[derive(Clone, Debug)]
pub struct RefreshScheduler {
    pub interval: AutoRefreshInterval,
    pub min_gap: Duration,
    pub in_flight: Option<RefreshJobKind>,
    pub last_finished_at: Option<Instant>,
    pub last_finished_wall: Option<String>,
    pub next_due_at: Option<Instant>,
    pub consecutive_failures: u32,
}

impl Default for RefreshScheduler {
    fn default() -> Self {
        Self::new(Instant::now())
    }
}

impl RefreshScheduler {
    pub fn new(now: Instant) -> Self {
        let interval = AutoRefreshInterval::Every5m;
        Self {
            interval,
            min_gap: Duration::from_secs(60),
            in_flight: None,
            last_finished_at: None,
            last_finished_wall: None,
            next_due_at: interval.duration().map(|d| now + d),
            consecutive_failures: 0,
        }
    }

    pub fn can_start_manual(&self) -> bool {
        self.in_flight.is_none()
    }

    pub fn should_auto_refresh(&self, now: Instant, has_profiles: bool) -> bool {
        if self.interval.duration().is_none() || !has_profiles || self.in_flight.is_some() {
            return false;
        }
        let Some(due) = self.next_due_at else {
            return false;
        };
        if now < due {
            return false;
        }
        if let Some(last) = self.last_finished_at {
            if now.saturating_duration_since(last) < self.min_gap {
                return false;
            }
        }
        true
    }

    pub fn mark_started(&mut self, kind: RefreshJobKind, _now: Instant) -> bool {
        if self.in_flight.is_some() {
            return false;
        }
        self.in_flight = Some(kind);
        true
    }

    pub fn mark_finished(&mut self, now: Instant, wall_hhmm: String, had_error: bool) {
        self.in_flight = None;
        self.last_finished_at = Some(now);
        self.last_finished_wall = Some(wall_hhmm);
        if had_error {
            self.consecutive_failures = self.consecutive_failures.saturating_add(1);
        } else {
            self.consecutive_failures = 0;
        }
        self.next_due_at = self.interval.duration().map(|base| {
            let effective = if self.consecutive_failures == 0 {
                base
            } else {
                let shift = self.consecutive_failures.min(4);
                let factor = 1u64 << shift;
                let secs = base.as_secs().saturating_mul(factor).min(900);
                Duration::from_secs(secs)
            };
            now + effective.max(self.min_gap)
        });
    }

    pub fn set_interval(&mut self, interval: AutoRefreshInterval, now: Instant) {
        self.interval = interval;
        self.next_due_at = interval.duration().map(|dur| {
            let candidate = now + dur;
            match self.last_finished_at {
                Some(last) => candidate.max(last + self.min_gap),
                None => candidate,
            }
        });
    }

    pub fn countdown_label(&self, now: Instant, has_profiles: bool) -> String {
        if let Some(kind) = &self.in_flight {
            return match kind {
                RefreshJobKind::AutoAll => "Đang tự động làm mới…".into(),
                RefreshJobKind::ManualAll | RefreshJobKind::ManualOne(_) => {
                    "Đang làm mới thủ công…".into()
                }
            };
        }
        if !has_profiles {
            return "Chưa có profile".into();
        }
        if self.interval == AutoRefreshInterval::Off {
            return "Tự động tắt".into();
        }
        let Some(due) = self.next_due_at else {
            return "Tự động tắt".into();
        };
        let remaining = due.saturating_duration_since(now).as_secs();
        if remaining >= 60 {
            format!("Kế tiếp sau {}p {}s", remaining / 60, remaining % 60)
        } else {
            format!("Kế tiếp sau {remaining}s")
        }
    }

    pub fn next_wakeup(&self, _now: Instant) -> Duration {
        if self.in_flight.is_some() {
            Duration::from_millis(500)
        } else {
            Duration::from_secs(1)
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LiveIdentity {
    pub fingerprint: String,
    pub email: String,
}

#[derive(Clone, Debug)]
pub struct LiveBadgePoller {
    pub in_flight: bool,
    pub last_checked: Option<Instant>,
    pub poll_interval: Duration,
    pub current: Option<LiveIdentity>,
}

impl Default for LiveBadgePoller {
    fn default() -> Self {
        Self::new()
    }
}

impl LiveBadgePoller {
    pub fn new() -> Self {
        Self {
            in_flight: false,
            last_checked: None,
            poll_interval: Duration::from_secs(15),
            current: None,
        }
    }

    pub fn should_poll(&self, now: Instant) -> bool {
        if self.in_flight {
            return false;
        }
        match self.last_checked {
            None => true,
            Some(last) => now.saturating_duration_since(last) >= self.poll_interval,
        }
    }

    pub fn mark_started(&mut self) -> bool {
        if self.in_flight {
            return false;
        }
        self.in_flight = true;
        true
    }

    pub fn mark_finished(&mut self, now: Instant, identity: Option<LiveIdentity>) {
        self.in_flight = false;
        self.last_checked = Some(now);
        self.current = identity;
    }

    pub fn apply_to_profiles(&self, profiles: &mut [accounts::ProfileSummary]) {
        let live_fp = self
            .current
            .as_ref()
            .map(|id| id.fingerprint.as_str())
            .filter(|fp| !fp.is_empty());
        for profile in profiles {
            profile.active = live_fp == Some(profile.meta.fingerprint.as_str());
        }
    }
}

pub fn sort_profiles_active_first(profiles: &mut [accounts::ProfileSummary]) {
    profiles.sort_by(|a, b| {
        b.active
            .cmp(&a.active)
            .then_with(|| {
                a.meta
                    .name
                    .to_ascii_lowercase()
                    .cmp(&b.meta.name.to_ascii_lowercase())
            })
            .then_with(|| a.meta.name.cmp(&b.meta.name))
    });
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QuotaHealth {
    Healthy,
    Warning,
    Critical,
    Unknown,
}

impl QuotaHealth {
    pub fn from_bucket(bucket: Option<&accounts::QuotaBucket>) -> Self {
        let Some(bucket) = bucket else {
            return Self::Unknown;
        };
        if bucket.disabled {
            return Self::Unknown;
        }
        match bucket.remaining_percent {
            Some(p) if p >= 50 => Self::Healthy,
            Some(p) if p >= 20 => Self::Warning,
            Some(_) => Self::Critical,
            None => Self::Unknown,
        }
    }

    pub fn color(&self, dark_mode: bool) -> egui::Color32 {
        match (self, dark_mode) {
            (Self::Healthy, true) => egui::Color32::from_rgb(63, 185, 80),
            (Self::Healthy, false) => egui::Color32::from_rgb(26, 127, 55),
            (Self::Warning, true) => egui::Color32::from_rgb(210, 153, 34),
            (Self::Warning, false) => egui::Color32::from_rgb(154, 103, 0),
            (Self::Critical, true) => egui::Color32::from_rgb(248, 81, 73),
            (Self::Critical, false) => egui::Color32::from_rgb(207, 34, 46),
            (Self::Unknown, true) => egui::Color32::from_rgb(139, 148, 158),
            (Self::Unknown, false) => egui::Color32::from_rgb(110, 119, 129),
        }
    }
}

#[derive(Default)]
pub struct AccountsTabActions {
    pub save_clicked: bool,
    pub refresh_all_clicked: bool,
    pub refresh_one: Option<String>,
    pub new_interval: Option<AutoRefreshInterval>,
}

fn render_pill(ui: &mut egui::Ui, text: &str, fg: egui::Color32, bg: egui::Color32) {
    egui::Frame::new()
        .fill(bg)
        .corner_radius(egui::CornerRadius::same(10))
        .inner_margin(egui::Margin::symmetric(7, 2))
        .show(ui, |ui| {
            ui.add(egui::Label::new(egui::RichText::new(text).small().color(fg)).truncate());
        });
}

fn render_quota_tile(ui: &mut egui::Ui, title: &str, bucket: Option<&accounts::QuotaBucket>) {
    let dark_mode = ui.visuals().dark_mode;
    let health = QuotaHealth::from_bucket(bucket);
    let accent = health.color(dark_mode);
    let tile_fill = if dark_mode {
        egui::Color32::from_rgba_unmultiplied(255, 255, 255, 8)
    } else {
        egui::Color32::from_rgba_unmultiplied(0, 0, 0, 6)
    };
    let track_fill = if dark_mode {
        egui::Color32::from_rgba_unmultiplied(255, 255, 255, 22)
    } else {
        egui::Color32::from_rgba_unmultiplied(0, 0, 0, 20)
    };

    let percent_value = bucket
        .filter(|b| !b.disabled)
        .and_then(|b| b.remaining_percent);
    let percent_text = percent_value
        .map(|p| format!("{p}%"))
        .unwrap_or_else(|| "—".into());

    let reset_text = match bucket {
        Some(b) if b.disabled => "Không áp dụng".to_string(),
        Some(b) if b.remaining_percent.is_some() => {
            let formatted = accounts::format_reset_time(b.reset_time.as_deref());
            if formatted == "—" {
                "Không rõ giờ reset".to_string()
            } else {
                format!("Reset {formatted}")
            }
        }
        _ => "Chưa có dữ liệu".to_string(),
    };

    egui::Frame::group(ui.style())
        .fill(tile_fill)
        .inner_margin(egui::Margin::symmetric(8, 6))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            egui::Sides::new().show(
                ui,
                |ui| {
                    ui.label(egui::RichText::new(title).small().weak());
                },
                |ui| {
                    ui.label(
                        egui::RichText::new(&percent_text)
                            .size(15.0)
                            .strong()
                            .color(accent),
                    );
                },
            );
            ui.add_space(3.0);
            let bar_width = ui.available_width().max(24.0);
            let (rect, _) =
                ui.allocate_exact_size(egui::vec2(bar_width, 6.0), egui::Sense::hover());
            let painter = ui.painter();
            painter.rect_filled(rect, 3.0, track_fill);
            if let Some(pct) = percent_value {
                let ratio = (pct.min(100) as f32) / 100.0;
                if ratio > 0.0 {
                    let filled_rect = egui::Rect::from_min_size(
                        rect.min,
                        egui::vec2((rect.width() * ratio).max(4.0), rect.height()),
                    );
                    painter.rect_filled(filled_rect, 3.0, accent);
                }
            }
            ui.add_space(2.0);
            ui.add(egui::Label::new(egui::RichText::new(reset_text).small().weak()).truncate());
        });
}

fn render_toolbar(
    ui: &mut egui::Ui,
    now: Instant,
    profile_name: &mut String,
    has_profiles: bool,
    scheduler: &RefreshScheduler,
    live_poller: &LiveBadgePoller,
    actions: &mut AccountsTabActions,
) {
    let can_manual = scheduler.can_start_manual();
    egui::Frame::group(ui.style())
        .inner_margin(egui::Margin::same(10))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.scope(|ui| {
                ui.style_mut().spacing.button_padding = egui::vec2(8.0, 5.0);
                ui.horizontal_wrapped(|ui| {
                    ui.label(egui::RichText::new("Tên profile").small().weak());
                    let input_width = (ui.available_width() - 268.0).clamp(96.0, 200.0);
                    ui.add(
                        egui::TextEdit::singleline(profile_name)
                            .desired_width(input_width)
                            .hint_text("vd: work, personal"),
                    );
                    if ui
                        .add_enabled(
                            can_manual,
                            egui::Button::new(egui::RichText::new("Lưu account hiện tại").strong()),
                        )
                        .clicked()
                    {
                        actions.save_clicked = true;
                    }
                    if ui
                        .add_enabled(can_manual, egui::Button::new("Làm mới tất cả"))
                        .clicked()
                    {
                        actions.refresh_all_clicked = true;
                    }
                });
            });
            ui.add_space(4.0);
            ui.horizontal_wrapped(|ui| {
                ui.label(egui::RichText::new("Tự động").small().weak());
                let mut selected_interval = scheduler.interval;
                egui::ComboBox::from_id_salt("accounts_auto_refresh")
                    .selected_text(selected_interval.label())
                    .width(82.0)
                    .show_ui(ui, |ui| {
                        for option in AutoRefreshInterval::ALL {
                            ui.selectable_value(&mut selected_interval, option, option.label());
                        }
                    });
                if selected_interval != scheduler.interval {
                    actions.new_interval = Some(selected_interval);
                }
                if scheduler.in_flight.is_some() {
                    ui.add(egui::Spinner::new().size(14.0));
                }
                let countdown = scheduler.countdown_label(now, has_profiles);
                let status_text = match &scheduler.last_finished_wall {
                    Some(wall) if scheduler.in_flight.is_none() => {
                        format!("Cập nhật {wall} · {countdown}")
                    }
                    _ => countdown,
                };
                ui.label(egui::RichText::new(status_text).small().weak());
                let dark_mode = ui.visuals().dark_mode;
                if let Some(live) = &live_poller.current {
                    let fg = if dark_mode {
                        egui::Color32::from_rgb(63, 185, 80)
                    } else {
                        egui::Color32::from_rgb(26, 127, 55)
                    };
                    let bg = if dark_mode {
                        egui::Color32::from_rgba_unmultiplied(46, 160, 67, 36)
                    } else {
                        egui::Color32::from_rgba_unmultiplied(46, 160, 67, 24)
                    };
                    render_pill(ui, &format!("● Đang đăng nhập: {}", live.email), fg, bg);
                } else {
                    render_pill(
                        ui,
                        "Chưa phát hiện account Antigravity",
                        ui.visuals().weak_text_color(),
                        ui.visuals().faint_bg_color,
                    );
                }
            });
        });
}

fn render_profile_card(
    ui: &mut egui::Ui,
    profile: &accounts::ProfileSummary,
    scheduler: &RefreshScheduler,
    actions: &mut AccountsTabActions,
) {
    let dark_mode = ui.visuals().dark_mode;
    let can_manual = scheduler.can_start_manual();
    let active_green = egui::Color32::from_rgb(46, 160, 67);
    let mut card_frame = egui::Frame::group(ui.style()).inner_margin(egui::Margin::same(10));
    if profile.active {
        card_frame = card_frame
            .stroke(egui::Stroke::new(1.5, active_green))
            .fill(if dark_mode {
                egui::Color32::from_rgb(21, 36, 26)
            } else {
                egui::Color32::from_rgb(236, 248, 239)
            });
    }

    card_frame.show(ui, |ui| {
        ui.set_width(ui.available_width());
        let is_refreshing_this = matches!(
            &scheduler.in_flight,
            Some(RefreshJobKind::ManualOne(target)) if target == &profile.meta.name
        );

        egui::Sides::new().show(
            ui,
            |ui| {
                ui.horizontal_wrapped(|ui| {
                    ui.label(egui::RichText::new(&profile.meta.name).size(15.0).strong());
                    if profile.active {
                        render_pill(
                            ui,
                            "● Đang đăng nhập",
                            active_green,
                            if dark_mode {
                                egui::Color32::from_rgba_unmultiplied(46, 160, 67, 45)
                            } else {
                                egui::Color32::from_rgba_unmultiplied(46, 160, 67, 32)
                            },
                        );
                    }
                    if let Some(tier) = profile
                        .meta
                        .quota
                        .as_ref()
                        .map(|q| q.tier.trim())
                        .filter(|t| !t.is_empty() && *t != "—")
                    {
                        render_pill(
                            ui,
                            tier,
                            ui.visuals().text_color(),
                            ui.visuals().faint_bg_color,
                        );
                    }
                    if !profile.credential_present {
                        let err_fg = if dark_mode {
                            egui::Color32::from_rgb(248, 81, 73)
                        } else {
                            egui::Color32::from_rgb(207, 34, 46)
                        };
                        render_pill(
                            ui,
                            "Thiếu credential",
                            err_fg,
                            if dark_mode {
                                egui::Color32::from_rgba_unmultiplied(248, 81, 73, 40)
                            } else {
                                egui::Color32::from_rgba_unmultiplied(207, 34, 46, 28)
                            },
                        );
                    }
                });
            },
            |ui| {
                ui.scope(|ui| {
                    ui.style_mut().spacing.button_padding = egui::vec2(8.0, 4.0);
                    ui.horizontal(|ui| {
                        if is_refreshing_this {
                            ui.add(egui::Spinner::new().size(14.0));
                        }
                        if ui
                            .add_enabled(can_manual, egui::Button::new("Làm mới").small())
                            .clicked()
                        {
                            actions.refresh_one = Some(profile.meta.name.clone());
                        }
                    });
                });
            },
        );

        let quota = profile.meta.quota.as_ref();
        let updated = quota
            .map(|q| accounts::format_reset_time(Some(q.fetched_at.as_str())))
            .unwrap_or_else(|| "—".into());
        let project = quota
            .and_then(|q| q.project_id.as_deref())
            .or(profile.meta.project_id.as_deref())
            .unwrap_or("—");
        let subheader = format!(
            "{} · project {} · cập nhật {}",
            profile.meta.email, project, updated
        );
        ui.add(egui::Label::new(egui::RichText::new(subheader).small().weak()).truncate());

        ui.add_space(4.0);
        ui.columns(2, |cols| {
            render_quota_tile(
                &mut cols[0],
                "Gemini · 5h",
                quota.and_then(|q| q.bucket("gemini", "5h")),
            );
            render_quota_tile(
                &mut cols[1],
                "Gemini · Tuần",
                quota.and_then(|q| q.bucket("gemini", "weekly")),
            );
        });
        ui.add_space(4.0);
        ui.columns(2, |cols| {
            render_quota_tile(
                &mut cols[0],
                "Claude/GPT · 5h",
                quota.and_then(|q| q.bucket("claude", "5h")),
            );
            render_quota_tile(
                &mut cols[1],
                "Claude/GPT · Tuần",
                quota.and_then(|q| q.bucket("claude", "weekly")),
            );
        });

        if let Some(error) = &profile.meta.quota_error {
            ui.add_space(4.0);
            let err_color = if dark_mode {
                egui::Color32::from_rgb(248, 81, 73)
            } else {
                egui::Color32::from_rgb(207, 34, 46)
            };
            let err_fill = if dark_mode {
                egui::Color32::from_rgba_unmultiplied(248, 81, 73, 24)
            } else {
                egui::Color32::from_rgba_unmultiplied(207, 34, 46, 18)
            };
            egui::Frame::group(ui.style())
                .fill(err_fill)
                .stroke(egui::Stroke::new(1.0, err_color))
                .inner_margin(egui::Margin::symmetric(8, 5))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.add(
                        egui::Label::new(
                            egui::RichText::new(format!("Lỗi quota: {error}"))
                                .small()
                                .color(err_color),
                        )
                        .wrap(),
                    );
                });
        }
    });
}

pub struct AccountsTabView<'a> {
    pub now: Instant,
    pub store_path: &'a Path,
    pub profile_name: &'a mut String,
    pub profiles: &'a [accounts::ProfileSummary],
    pub scheduler: &'a RefreshScheduler,
    pub live_poller: &'a LiveBadgePoller,
    pub result: Option<&'a (bool, String)>,
}

pub fn render_accounts_tab(ui: &mut egui::Ui, view: AccountsTabView<'_>) -> AccountsTabActions {
    let mut actions = AccountsTabActions::default();

    ui.add_space(4.0);
    render_toolbar(
        ui,
        view.now,
        view.profile_name,
        !view.profiles.is_empty(),
        view.scheduler,
        view.live_poller,
        &mut actions,
    );

    egui::TopBottomPanel::bottom("accounts_footer")
        .frame(egui::Frame::NONE)
        .show_inside(ui, |ui| {
            if let Some((good, text)) = view.result {
                ui.add_space(4.0);
                let color = if *good {
                    ui.visuals().text_color()
                } else {
                    egui::Color32::from_rgb(220, 60, 50)
                };
                egui::Frame::group(ui.style())
                    .inner_margin(egui::Margin::symmetric(8, 6))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.add(egui::Label::new(egui::RichText::new(text).color(color)).wrap());
                    });
            }
            ui.add_space(4.0);
            ui.add(
                egui::Label::new(
                    egui::RichText::new(format!(
                        "Store: {} · không chuyển account hay ghi credential vào app đang chạy",
                        view.store_path.display()
                    ))
                    .small()
                    .weak(),
                )
                .truncate(),
            );
            ui.add(
                egui::Label::new(
                    egui::RichText::new(
                        "CLI: --accounts-list --refresh · --accounts-save <name> · --accounts-history <name>",
                    )
                    .small()
                    .weak(),
                )
                .truncate(),
            );
        });

    ui.add_space(6.0);
    let mut sorted = view.profiles.to_vec();
    sort_profiles_active_first(&mut sorted);

    egui::ScrollArea::vertical()
        .auto_shrink([false, false])
        .show(ui, |ui| {
            if sorted.is_empty() {
                egui::Frame::group(ui.style())
                    .inner_margin(egui::Margin::same(12))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.label(egui::RichText::new("Chưa có profile nào.").strong());
                        ui.add_space(2.0);
                        ui.label(
                            egui::RichText::new(
                                "Đăng nhập Antigravity/agy bằng account muốn theo dõi, đặt tên profile rồi bấm “Lưu account hiện tại”. Đổi account trong Antigravity và lưu thêm profile khác khi cần.",
                            )
                            .small()
                            .weak(),
                        );
                    });
            } else {
                for (index, profile) in sorted.iter().enumerate() {
                    if index > 0 {
                        ui.add_space(6.0);
                    }
                    render_profile_card(ui, profile, view.scheduler, &mut actions);
                }
            }
        });

    actions
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_profile(name: &str, fingerprint: &str, active: bool) -> accounts::ProfileSummary {
        accounts::ProfileSummary {
            meta: accounts::ProfileMeta {
                name: name.to_string(),
                email: format!("{name}@example.com"),
                subject: String::new(),
                fingerprint: fingerprint.to_string(),
                auth_method: "consumer".into(),
                project_id: None,
                added_at: "2026-01-01T00:00:00Z".into(),
                updated_at: "2026-01-01T00:00:00Z".into(),
                quota: None,
                quota_error: None,
            },
            active,
            credential_present: true,
        }
    }

    fn sample_bucket(percent: Option<u8>, disabled: bool) -> accounts::QuotaBucket {
        accounts::QuotaBucket {
            group_key: "gemini".into(),
            group_name: "Gemini".into(),
            window: "5h".into(),
            remaining_percent: percent,
            reset_time: None,
            disabled,
        }
    }

    #[test]
    fn interval_durations_and_labels_match_spec() {
        assert_eq!(AutoRefreshInterval::Off.duration(), None);
        assert_eq!(AutoRefreshInterval::Off.label(), "Tắt");
        assert_eq!(
            AutoRefreshInterval::Every2m.duration(),
            Some(Duration::from_secs(120))
        );
        assert_eq!(AutoRefreshInterval::Every2m.label(), "2 phút");
        assert_eq!(
            AutoRefreshInterval::Every5m.duration(),
            Some(Duration::from_secs(300))
        );
        assert_eq!(AutoRefreshInterval::Every5m.label(), "5 phút");
        assert_eq!(
            AutoRefreshInterval::Every10m.duration(),
            Some(Duration::from_secs(600))
        );
        assert_eq!(AutoRefreshInterval::Every10m.label(), "10 phút");
    }

    #[test]
    fn scheduler_prevents_overlapping_jobs() {
        let now = Instant::now();
        let mut scheduler = RefreshScheduler::new(now);
        assert!(scheduler.can_start_manual());
        assert!(scheduler.mark_started(RefreshJobKind::ManualAll, now));
        assert!(!scheduler.can_start_manual());
        assert!(!scheduler.mark_started(RefreshJobKind::AutoAll, now));
        assert!(!scheduler.mark_started(RefreshJobKind::ManualOne("work".into()), now));
        assert!(!scheduler.should_auto_refresh(now + Duration::from_secs(600), true));
        assert_eq!(scheduler.next_wakeup(now), Duration::from_millis(500));

        scheduler.mark_finished(now + Duration::from_secs(2), "10:05".into(), false);
        assert!(scheduler.can_start_manual());
        assert_eq!(scheduler.next_wakeup(now), Duration::from_secs(1));
    }

    #[test]
    fn scheduler_respects_due_time_profiles_interval_and_min_gap() {
        let t0 = Instant::now();
        let mut scheduler = RefreshScheduler::new(t0);
        assert_eq!(scheduler.interval, AutoRefreshInterval::Every5m);
        assert!(!scheduler.should_auto_refresh(t0, true));
        assert!(!scheduler.should_auto_refresh(t0 + Duration::from_secs(299), true));
        assert!(scheduler.should_auto_refresh(t0 + Duration::from_secs(300), true));
        assert!(!scheduler.should_auto_refresh(t0 + Duration::from_secs(300), false));

        scheduler.mark_finished(t0 + Duration::from_secs(300), "10:05".into(), false);
        assert!(!scheduler.should_auto_refresh(t0 + Duration::from_secs(330), true));
        assert!(!scheduler.should_auto_refresh(t0 + Duration::from_secs(599), true));
        assert!(scheduler.should_auto_refresh(t0 + Duration::from_secs(600), true));

        scheduler.min_gap = Duration::from_secs(180);
        scheduler.set_interval(AutoRefreshInterval::Every2m, t0 + Duration::from_secs(310));
        assert!(!scheduler.should_auto_refresh(t0 + Duration::from_secs(450), true));
        assert!(scheduler.should_auto_refresh(t0 + Duration::from_secs(480), true));

        scheduler.set_interval(AutoRefreshInterval::Off, t0 + Duration::from_secs(500));
        assert!(!scheduler.should_auto_refresh(t0 + Duration::from_secs(2000), true));
    }

    #[test]
    fn scheduler_applies_exponential_backoff_capped_at_900s_and_resets_on_success() {
        let t0 = Instant::now();
        let mut scheduler = RefreshScheduler::new(t0);
        scheduler.set_interval(AutoRefreshInterval::Every2m, t0);

        scheduler.mark_finished(t0, "10:00".into(), true);
        assert_eq!(scheduler.consecutive_failures, 1);
        assert_eq!(scheduler.next_due_at, Some(t0 + Duration::from_secs(240)));

        let t1 = t0 + Duration::from_secs(240);
        scheduler.mark_finished(t1, "10:04".into(), true);
        assert_eq!(scheduler.consecutive_failures, 2);
        assert_eq!(scheduler.next_due_at, Some(t1 + Duration::from_secs(480)));

        let t2 = t1 + Duration::from_secs(480);
        scheduler.mark_finished(t2, "10:12".into(), true);
        assert_eq!(scheduler.consecutive_failures, 3);
        assert_eq!(scheduler.next_due_at, Some(t2 + Duration::from_secs(900)));

        let t3 = t2 + Duration::from_secs(900);
        scheduler.mark_finished(t3, "10:27".into(), false);
        assert_eq!(scheduler.consecutive_failures, 0);
        assert_eq!(scheduler.next_due_at, Some(t3 + Duration::from_secs(120)));
    }

    #[test]
    fn scheduler_countdown_labels_cover_all_states() {
        let t0 = Instant::now();
        let mut scheduler = RefreshScheduler::new(t0);
        assert_eq!(scheduler.countdown_label(t0, false), "Chưa có profile");
        assert_eq!(
            scheduler.countdown_label(t0 + Duration::from_secs(30), true),
            "Kế tiếp sau 4p 30s"
        );

        scheduler.mark_started(RefreshJobKind::AutoAll, t0);
        assert_eq!(scheduler.countdown_label(t0, true), "Đang tự động làm mới…");

        scheduler.in_flight = Some(RefreshJobKind::ManualOne("work".into()));
        assert_eq!(scheduler.countdown_label(t0, true), "Đang làm mới thủ công…");

        scheduler.in_flight = None;
        scheduler.set_interval(AutoRefreshInterval::Off, t0);
        assert_eq!(scheduler.countdown_label(t0, true), "Tự động tắt");
    }

    #[test]
    fn live_badge_poller_throttles_and_marks_matching_profile() {
        let t0 = Instant::now();
        let mut poller = LiveBadgePoller::new();
        assert!(poller.should_poll(t0));
        assert!(poller.mark_started());
        assert!(!poller.mark_started());
        assert!(!poller.should_poll(t0));

        poller.mark_finished(
            t0,
            Some(LiveIdentity {
                fingerprint: "fp-b".into(),
                email: "b@example.com".into(),
            }),
        );
        assert!(!poller.should_poll(t0 + Duration::from_secs(14)));
        assert!(poller.should_poll(t0 + Duration::from_secs(15)));

        let mut profiles = vec![
            sample_profile("alpha", "fp-a", true),
            sample_profile("beta", "fp-b", false),
        ];
        poller.apply_to_profiles(&mut profiles);
        assert!(!profiles[0].active);
        assert!(profiles[1].active);
    }

    #[test]
    fn sort_profiles_places_active_first_then_by_name() {
        let mut profiles = vec![
            sample_profile("zeta", "fp-z", false),
            sample_profile("Beta", "fp-b", false),
            sample_profile("work", "fp-w", true),
            sample_profile("alpha", "fp-a", false),
        ];
        sort_profiles_active_first(&mut profiles);
        let names: Vec<&str> = profiles.iter().map(|p| p.meta.name.as_str()).collect();
        assert_eq!(names, vec!["work", "alpha", "Beta", "zeta"]);
    }

    #[test]
    fn quota_health_classifies_thresholds_and_disabled() {
        assert_eq!(
            QuotaHealth::from_bucket(Some(&sample_bucket(Some(100), false))),
            QuotaHealth::Healthy
        );
        assert_eq!(
            QuotaHealth::from_bucket(Some(&sample_bucket(Some(50), false))),
            QuotaHealth::Healthy
        );
        assert_eq!(
            QuotaHealth::from_bucket(Some(&sample_bucket(Some(49), false))),
            QuotaHealth::Warning
        );
        assert_eq!(
            QuotaHealth::from_bucket(Some(&sample_bucket(Some(20), false))),
            QuotaHealth::Warning
        );
        assert_eq!(
            QuotaHealth::from_bucket(Some(&sample_bucket(Some(19), false))),
            QuotaHealth::Critical
        );
        assert_eq!(
            QuotaHealth::from_bucket(Some(&sample_bucket(Some(0), false))),
            QuotaHealth::Critical
        );
        assert_eq!(
            QuotaHealth::from_bucket(Some(&sample_bucket(Some(80), true))),
            QuotaHealth::Unknown
        );
        assert_eq!(
            QuotaHealth::from_bucket(Some(&sample_bucket(None, false))),
            QuotaHealth::Unknown
        );
        assert_eq!(QuotaHealth::from_bucket(None), QuotaHealth::Unknown);
    }

    #[test]
    fn render_accounts_tab_lays_out_cleanly_at_min_and_default_sizes() {
        let now = Instant::now();
        let scheduler = RefreshScheduler::new(now);
        let mut poller = LiveBadgePoller::new();
        poller.current = Some(LiveIdentity {
            fingerprint: "fp-active".into(),
            email: "active.user@example.com".into(),
        });

        let mut active = sample_profile("work", "fp-active", true);
        active.meta.project_id = Some("proj-1".into());
        active.meta.quota = Some(accounts::QuotaSnapshot {
            tier: "Pro".into(),
            project_id: Some("proj-1".into()),
            fetched_at: "2026-01-01T10:00:00Z".into(),
            buckets: vec![
                accounts::QuotaBucket {
                    group_key: "gemini".into(),
                    group_name: "Gemini".into(),
                    window: "5h".into(),
                    remaining_percent: Some(82),
                    reset_time: Some("2026-01-01T15:00:00Z".into()),
                    disabled: false,
                },
                accounts::QuotaBucket {
                    group_key: "gemini".into(),
                    group_name: "Gemini".into(),
                    window: "weekly".into(),
                    remaining_percent: Some(35),
                    reset_time: Some("2026-01-08T10:00:00Z".into()),
                    disabled: false,
                },
                accounts::QuotaBucket {
                    group_key: "claude".into(),
                    group_name: "Claude".into(),
                    window: "5h".into(),
                    remaining_percent: Some(10),
                    reset_time: None,
                    disabled: false,
                },
                accounts::QuotaBucket {
                    group_key: "claude".into(),
                    group_name: "Claude".into(),
                    window: "weekly".into(),
                    remaining_percent: Some(0),
                    reset_time: None,
                    disabled: true,
                },
            ],
        });

        let mut errored = sample_profile("personal", "fp-other", false);
        errored.credential_present = false;
        errored.meta.quota_error = Some("HTTP 401 unauthorized".into());

        let profiles = vec![errored, active];
        let mut name = String::new();
        let store = Path::new("/tmp/test-store");
        let banner = (true, "Đã làm mới quota cho 2 profile.".to_string());

        for (w, h) in [(480.0, 440.0), (640.0, 580.0)] {
            let ctx = egui::Context::default();
            let raw_input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(w, h),
                )),
                ..Default::default()
            };
            let output = ctx.run(raw_input, |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    let actions = render_accounts_tab(
                        ui,
                        AccountsTabView {
                            now,
                            store_path: store,
                            profile_name: &mut name,
                            profiles: &profiles,
                            scheduler: &scheduler,
                            live_poller: &poller,
                            result: Some(&banner),
                        },
                    );
                    assert!(!actions.save_clicked);
                    assert!(!actions.refresh_all_clicked);
                    assert!(actions.refresh_one.is_none());
                    assert!(actions.new_interval.is_none());
                });
            });
            assert!(!output.shapes.is_empty());
        }
    }
}
