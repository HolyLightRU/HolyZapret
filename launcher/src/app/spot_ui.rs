use super::App;
use super::phone_tab::{muted, paint_qr};
use crate::core::hotspot::{self, Secret, State, View};
use crate::core::ray::{self, AppActivity, HotspotLive};
use crate::core::spotcare::{self, Care, Stage, Why};
use crate::core::{service, settings};
use crate::log::Lvl;
use crate::theme::{self, CYAN, GREEN, RED, YELLOW};
use eframe::egui::{self, Color32, CornerRadius, RichText, Sense, Vec2};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const READ_EVERY: Duration = Duration::from_secs(3);
const WATCH_EVERY: Duration = Duration::from_secs(45);
const LIVE_EVERY: Duration = Duration::from_secs(2);
const FADE: f32 = 0.22;
const COVER: &str = "nmwaneumsuwnae";
const GRAY: Color32 = Color32::from_gray(170);

#[derive(Default)]
struct Edit {
    ssid: String,
    password: Secret,
    error: Option<String>,
}

type Shared = Arc<Mutex<Option<Result<View, String>>>>;

#[derive(Default)]
pub struct SpotState {
    view: Shared,
    at: Option<Instant>,
    reading: Arc<AtomicBool>,
    target: Arc<Mutex<Option<bool>>>,
    saved: Arc<Mutex<Option<Result<(), String>>>>,
    saving: bool,
    live: Option<(bool, Option<HotspotLive>, Vec<AppActivity>)>,
    live_at: Option<Instant>,
    edit: Option<Edit>,
    fold: bool,
    care: Arc<Care>,
    watched: Option<Instant>,
}

impl SpotState {
    pub(super) fn report(&self) -> Vec<String> {
        let view = self.view.lock().map(|v| v.clone()).unwrap_or_default();
        let mut out = hotspot::report_lines(view.as_ref(), self.live.as_ref().and_then(|l| l.1.as_ref()));
        out.extend(self.care.report());
        out
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Fix {
    Protect,
    Here,
    Allow,
}

impl Fix {
    fn label(self) -> &'static str {
        match self {
            Fix::Protect => "Включить защиту",
            Fix::Here => "Установить службу отсюда",
            Fix::Allow => "Включить обход",
        }
    }
}

#[derive(Default)]
struct Facts<'a> {
    foreign: Option<String>,
    installed: bool,
    running: bool,
    allowed: bool,
    live: Option<&'a HotspotLive>,
}

fn problem(f: &Facts) -> Option<(String, Option<Fix>)> {
    if let Some(d) = &f.foreign {
        return Some((format!("Служба защиты установлена из другой папки: {d}. Обход для хот-спота работает только со службой из этой папки."), Some(Fix::Here)));
    }
    if !f.installed || !f.running {
        return Some(("Защита выключена: устройства выходят в интернет без обхода.".into(), Some(Fix::Protect)));
    }
    let Some(l) = f.live.filter(|_| f.allowed) else {
        return Some(("Хот-спот работает, но обход для него выключен.".into(), Some(Fix::Allow)));
    };
    if l.looped {
        return Some(("Сработала защита от зацикливания пакетов, и обход для хот-спота выключился. Интернет на устройствах работает без обхода.".into(), Some(Fix::Allow)));
    }
    if let Some(e) = &l.error {
        return Some((format!("Движок не смог включить обход для хот-спота: {e}"), None));
    }
    (!l.open).then(|| ("Обход подключается к хот-споту. Обычно это занимает пару секунд.".into(), None))
}

fn care_note(stage: Stage) -> Option<(String, Color32, Option<&'static str>)> {
    Some(match stage {
        Stage::Idle => return None,
        Stage::Checking => ("Проверяю, работает ли хот-спот…".into(), GRAY, None),
        Stage::Fixing(n) => (format!("Windows включила хот-спот со сбоем. Исправляю, попытка {n} из {}. Устройства ненадолго отключатся", spotcare::TRIES), GRAY, None),
        Stage::Broken => (
            "Хот-спот включён, но интернет на устройствах может не работать. При починке они отключатся, а сеть Hyper-V и WSL может ненадолго пропасть".into(),
            YELLOW,
            Some("Починить"),
        ),
        Stage::Failed => (
            "Починить хот-спот не получилось. Попробуйте ещё раз, а если не поможет, перезагрузите компьютер".into(),
            YELLOW,
            Some("Попробовать ещё раз"),
        ),
    })
}

struct Tile {
    on: bool,
    switch: Option<bool>,
    text: String,
    color: Color32,
    tip: Option<String>,
}

fn tile(view: Option<&Result<View, String>>, target: Option<bool>, stage: Stage, trouble: bool) -> Tile {
    let make = |on, enabled, text: &str, color| Tile { on, switch: Some(enabled), text: text.into(), color, tip: None };
    if let Some(t) = target {
        return make(t, false, if t { "включается" } else { "выключается" }, GRAY);
    }
    if matches!(stage, Stage::Fixing(_)) {
        return make(true, false, "исправляется", GRAY);
    }
    match view {
        None => make(false, false, "проверяю", GRAY),
        Some(Err(e)) => Tile { switch: None, tip: Some(e.clone()), ..make(false, false, "недоступен", YELLOW) },
        Some(Ok(v)) => match v.state {
            State::Off => make(false, true, "выключен", GRAY),
            State::Changing => make(false, false, "переключается", GRAY),
            State::On if stage == Stage::Checking => make(true, true, "проверяется", GRAY),
            State::On if stage != Stage::Idle => make(true, true, "возможен сбой", YELLOW),
            State::On if trouble => make(true, true, "без обхода", YELLOW),
            State::On if v.max > 0 => Tile { text: format!("работает · {} из {}", v.clients, v.max), ..make(true, true, "", GREEN) },
            State::On => make(true, true, "работает", GREEN),
        },
    }
}

pub(super) struct SpotView {
    read: Option<Result<View, String>>,
    target: Option<bool>,
    stage: Stage,
    problem: Option<(String, Option<Fix>)>,
}

impl SpotView {
    fn on(&self) -> bool {
        matches!(&self.read, Some(Ok(v)) if v.state == State::On) && self.target.is_none()
    }
}

fn soft(p: &egui::Painter, at: egui::Pos2, g: &Arc<egui::Galley>, color: Color32, radius: f32, alpha: f32) {
    if alpha <= 0.01 {
        return;
    }
    if radius < 0.3 {
        p.galley_with_override_text_color(at, g.clone(), color.gamma_multiply(alpha));
        return;
    }
    let tau = std::f32::consts::TAU;
    for (ring, count, weight) in [(0.35f32, 6, 0.085), (0.7, 10, 0.055), (1.0, 14, 0.03)] {
        for i in 0..count {
            let shift = Vec2::angled(tau * (i as f32 + ring) / count as f32) * radius * ring;
            p.galley_with_override_text_color(at + shift, g.clone(), color.gamma_multiply(weight * alpha));
        }
    }
}

fn cover(p: &egui::Painter, at: egui::Pos2, color: Color32, alpha: f32) {
    let g = p.layout_no_wrap(COVER.into(), theme::semibold(14.5), color);
    soft(p, egui::pos2(at.x, at.y - g.size().y / 2.0), &g, color, 6.5, alpha);
}

pub(super) fn hidden_text(ui: &mut egui::Ui, text: &str) {
    let width = (ui.available_width() - 40.0).max(60.0);
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(width, 26.0), Sense::hover());
    let t = ui.ctx().animate_bool_with_time(resp.id.with("show"), resp.hovered(), FADE);
    let p = ui.painter().with_clip_rect(rect.expand2(Vec2::new(8.0, 4.0)).intersect(ui.clip_rect()));
    let at = rect.left_center();
    cover(&p, at, Color32::WHITE, 1.0 - t);
    if t > 0.01 {
        let mut job = egui::text::LayoutJob::simple_singleline(text.into(), theme::semibold(14.5), Color32::WHITE);
        job.wrap = egui::text::TextWrapping::truncate_at_width(width);
        let g = p.layout_job(job);
        soft(&p, egui::pos2(at.x, at.y - g.size().y / 2.0), &g, Color32::WHITE, 3.5 * (1.0 - t), t);
    }
}

fn hidden_input(ui: &mut egui::Ui, value: &mut String, width: f32) -> egui::Response {
    let id = ui.make_persistent_id("hotspot_password");
    let shown = ui.memory(|m| m.has_focus(id)) || ui.ctx().read_response(id).is_some_and(|r| r.hovered());
    let t = ui.ctx().animate_bool_with_time(id.with("show"), shown, FADE);
    let edit = egui::TextEdit::singleline(value).id(id).char_limit(63).desired_width(width);
    let resp = ui.add(edit.text_color(Color32::from_gray(235).gamma_multiply(t)));
    let p = ui.painter().with_clip_rect(resp.rect.shrink(2.0).intersect(ui.clip_rect()));
    cover(&p, resp.rect.left_center() + Vec2::new(16.0, 0.0), Color32::from_gray(225), 1.0 - t);
    resp
}

pub(super) fn hidden_qr(ui: &mut egui::Ui, text: &str, side: f32) {
    let (rect, resp) = ui.allocate_exact_size(Vec2::splat(side), Sense::hover());
    let t = ui.ctx().animate_bool_with_time(resp.id.with("show"), resp.hovered(), FADE);
    ui.painter().rect_filled(rect, CornerRadius::same(12), Color32::WHITE);
    if t < 0.99 {
        let inner = rect.shrink(12.0);
        let n = 11usize;
        let mut mesh = egui::Mesh::default();
        for y in 0..=n {
            for x in 0..=n {
                let edge = x == 0 || y == 0 || x == n || y == n;
                let shade = if edge { 255.0 } else { 95.0 + ((x * 73 + y * 151 + x * y * 37) % 130) as f32 };
                let gray = 255.0 - (255.0 - shade) * (1.0 - t);
                let pos = inner.min + Vec2::new(x as f32, y as f32) * (inner.width() / n as f32);
                mesh.colored_vertex(pos, Color32::from_gray(gray as u8));
            }
        }
        let w = (n + 1) as u32;
        for y in 0..n as u32 {
            for x in 0..n as u32 {
                let i = y * w + x;
                mesh.add_triangle(i, i + 1, i + w);
                mesh.add_triangle(i + 1, i + w + 1, i + w);
            }
        }
        ui.painter().add(egui::Shape::mesh(mesh));
    }
    if t > 0.01 {
        paint_qr(ui.painter(), rect, text, t);
    }
}

fn line(ui: &egui::Ui) {
    ui.painter().hline(ui.max_rect().x_range(), ui.cursor().top(), egui::Stroke::new(1.0, Color32::from_white_alpha(10)));
}

enum Do {
    Copy(String, &'static str),
    Edit,
    Cancel,
    Save,
    Generate,
    Fix(Fix),
    Repair,
}

impl App {
    fn spot_care(&self, ctx: &egui::Context) -> impl Fn(Why) + Send + 'static {
        let (care, tx, ctx) = (self.spot.care.clone(), self.tx.clone(), ctx.clone());
        move |why| {
            let (tx, say_ctx, wake_ctx) = (tx.clone(), ctx.clone(), ctx.clone());
            let say = move |lvl, text: String| {
                super::notify(&tx, lvl, text);
                say_ctx.request_repaint();
            };
            care.run(why, say, move || wake_ctx.request_repaint());
        }
    }

    pub(super) fn spot_view(&mut self, ctx: &egui::Context) -> SpotView {
        let target = self.spot.target.lock().map(|t| *t).unwrap_or_default();
        let busy = target.is_some() || self.spot.saving;
        if !busy && self.spot.at.is_none_or(|t| t.elapsed() > READ_EVERY) && !self.spot.reading.swap(true, Ordering::SeqCst) {
            self.spot.at = Some(Instant::now());
            let (view, reading, ctx2) = (self.spot.view.clone(), self.spot.reading.clone(), ctx.clone());
            std::thread::spawn(move || {
                let now = hotspot::read();
                if let Ok(mut v) = view.lock() {
                    *v = Some(now);
                }
                reading.store(false, Ordering::SeqCst);
                ctx2.request_repaint();
            });
        }
        ctx.request_repaint_after(if busy { Duration::from_millis(300) } else { READ_EVERY });
        let done = self.spot.saved.lock().ok().and_then(|mut s| s.take());
        if let Some(r) = done {
            self.spot.saving = false;
            self.spot.at = None;
            let on = self.spot.view.lock().is_ok_and(|v| matches!(&*v, Some(Ok(v)) if v.state == State::On));
            match (r, self.spot.edit.as_mut().filter(|_| on)) {
                (Ok(()), _) => {
                    self.spot.edit = None;
                    self.toast(ctx, Lvl::Ok, "Имя и пароль хот-спота сохранены. Подключите устройства заново");
                }
                (Err(e), Some(edit)) => edit.error = Some(e),
                (Err(e), None) => self.toast(ctx, Lvl::Err, e),
            }
        }
        let read = self.spot.view.lock().map(|v| v.clone()).unwrap_or_default();
        let stage = self.spot.care.stage();
        let mut view = SpotView { read, target, stage, problem: None };
        if matches!(stage, Stage::Fixing(_)) {
            self.spot.live = None;
            self.spot.live_at = None;
            self.spot.watched = Some(Instant::now());
            self.spot.edit = None;
            ctx.request_repaint_after(Duration::from_millis(300));
            return view;
        }
        if !view.on() {
            self.spot.live = None;
            self.spot.live_at = None;
            if !self.spot.saving && matches!(&view.read, Some(Ok(v)) if v.state == State::Off) {
                self.spot.edit = None;
            }
            if !busy && matches!(&view.read, Some(Ok(v)) if v.state == State::Off) && stage != Stage::Checking {
                self.spot.care.reset();
                self.spot.watched = None;
                view.stage = Stage::Idle;
            }
            return view;
        }
        if !busy && stage != Stage::Checking && self.spot.watched.is_none_or(|t| t.elapsed() > WATCH_EVERY) {
            self.spot.watched = Some(Instant::now());
            self.spot_care(ctx)(Why::Watch);
        }
        if self.spot.live_at.is_none_or(|t| t.elapsed() > LIVE_EVERY) {
            self.spot.live_at = Some(Instant::now());
            self.spot.live = self.paths.as_ref().and_then(ray::read_live).map(|(l, age)| {
                let devices = ray::devices(&l).1;
                (l.running && age.as_secs() < 10, l.hotspot, devices)
            });
        }
        ctx.request_repaint_after(LIVE_EVERY);
        if let Some(status) = &self.status {
            let live = self.spot.live.as_ref();
            view.problem = problem(&Facts {
                foreign: status.foreign_dir().map(|d| d.display().to_string()),
                installed: status.service != service::ServiceState::NotInstalled,
                running: live.is_some_and(|l| l.0),
                allowed: settings::ray_hotspot(),
                live: live.and_then(|l| l.1.as_ref()),
            });
        }
        view
    }

    pub(super) fn spot_tile(&self, ui: &mut egui::Ui, view: &SpotView) -> Option<bool> {
        let t = tile(view.read.as_ref(), view.target, view.stage, view.problem.is_some());
        let tip = t.tip.clone().unwrap_or_else(|| {
            "Компьютер раздаёт интернет по Wi-Fi, и подключённые устройства сразу получают обход. Прокси и шлюз на них настраивать не нужно. Переключатель включает и хот-спот Windows, и обход для него.".into()
        });
        super::phone_tab::mode_tile(ui, theme::icon::WIFI, t.on, "Хот-спот", "Любые устройства по Wi-Fi", (&t.text, t.color), &tip, t.switch.map(|on| on && !self.busy && !self.spot.saving))
    }

    pub(super) fn spot_shown(&self, view: &SpotView) -> bool {
        view.on() || self.spot.saving || matches!(view.stage, Stage::Fixing(_))
    }

    pub(super) fn spot_toggle(&mut self, ctx: &egui::Context, on: bool) {
        let (target, view) = (self.spot.target.clone(), self.spot.view.clone());
        if self.paths.is_none() {
            self.toast(ctx, Lvl::Err, "Не найдена папка HolyZapret");
            return;
        }
        if !self.spot.care.reset() {
            return;
        }
        let care = self.spot_care(ctx);
        let first = on && !settings::ray_hotspot();
        if first {
            settings::set_ray_hotspot(true);
        }
        let variant = self.installed_variant().filter(|_| first && self.service_installed());
        if let Ok(mut t) = target.lock() {
            *t = Some(on);
        }
        self.spot.edit = None;
        self.spawn(ctx, move |p, tx| {
            if let Some(s) = variant {
                super::result_msg(tx, service::refresh(p, &s), "Не удалось включить обход для хот-спота");
            }
            match hotspot::set(on) {
                Ok(()) => {
                    super::notify(tx, Lvl::Ok, if on { "Хот-спот включён" } else { "Хот-спот выключен" });
                    if on {
                        care(Why::Started);
                    }
                }
                Err(e) => super::notify(tx, Lvl::Err, e),
            }
            let now = hotspot::read();
            if let Ok(mut v) = view.lock() {
                *v = Some(now);
            }
            if let Ok(mut t) = target.lock() {
                *t = None;
            }
        });
    }

    fn spot_save(&mut self, ctx: &egui::Context) {
        let Some(edit) = &mut self.spot.edit else { return };
        if let Err(e) = hotspot::check(&edit.ssid, &edit.password) {
            edit.error = Some(e);
            return;
        }
        edit.error = None;
        if !self.spot.care.reset() {
            return;
        }
        let care = self.spot_care(ctx);
        let Some(edit) = &mut self.spot.edit else { return };
        let (ssid, password, saved, view) = (edit.ssid.clone(), edit.password.clone(), self.spot.saved.clone(), self.spot.view.clone());
        self.spot.saving = true;
        let ctx2 = ctx.clone();
        std::thread::spawn(move || {
            let r = hotspot::save(&ssid, &password);
            let now = hotspot::read();
            if now.as_ref().is_ok_and(|v| v.state == State::On) {
                care(Why::Started);
            }
            if let Ok(mut v) = view.lock() {
                *v = Some(now);
            }
            if let Ok(mut s) = saved.lock() {
                *s = Some(r);
            }
            ctx2.request_repaint();
        });
    }

    pub(super) fn spot_card(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, view: &SpotView) {
        let Some(Ok(v)) = &view.read else { return };
        let mut act = None;
        let fixing = matches!(view.stage, Stage::Fixing(_));
        let free = !self.busy && !self.spot.saving && !fixing;
        theme::card(ui, |ui| {
            if self.spot.edit.is_some() {
                self.spot_form(ui, &mut act);
                return;
            }
            ui.label(RichText::new("Подключите устройство к Wi-Fi").font(theme::semibold(15.0)).strong());
            ui.add(egui::Label::new(muted("Прокси и шлюз настраивать не нужно")).wrap());
            if let Some((text, color, button)) = care_note(view.stage) {
                ui.add_space(4.0);
                if theme::soft_note(ui, color, &text, button.map(|b| (b, free))) {
                    act = Some(Do::Repair);
                }
            }
            if let Some((text, fix)) = &view.problem {
                ui.add_space(4.0);
                if theme::soft_note(ui, YELLOW, text, fix.map(|f| (f.label(), free))) {
                    act = fix.map(Do::Fix);
                }
            }
            if self.warp_in_the_way() {
                ui.add_space(4.0);
                theme::soft_note(ui, YELLOW, "WARP сейчас пропускает весь трафик компьютера. Из-за этого обход для хот-спота может не работать", None);
            }
            ui.add_space(6.0);
            ui.horizontal_top(|ui| {
                ui.vertical(|ui| {
                    ui.set_width((ui.available_width() - 160.0).max(220.0));
                    ui.spacing_mut().item_spacing.y = 0.0;
                    theme::row(ui, 38.0, |ui| {
                        theme::row_label(ui, "Сеть", 76.0);
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if theme::icon_button(ui, theme::icon::COPY, "Скопировать имя сети").clicked() {
                                act = Some(Do::Copy(v.ssid.clone(), "Имя сети скопировано"));
                            }
                            ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                                ui.add(egui::Label::new(RichText::new(&v.ssid).font(theme::semibold(14.5)).color(Color32::WHITE)).truncate());
                            });
                        });
                    });
                    line(ui);
                    theme::row(ui, 38.0, |ui| {
                        theme::row_label(ui, "Пароль", 76.0);
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if theme::icon_button(ui, theme::icon::COPY, "Скопировать пароль").clicked() {
                                act = Some(Do::Copy(v.password.0.clone(), "Пароль скопирован"));
                            }
                            ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| hidden_text(ui, &v.password.0));
                        });
                    });
                    line(ui);
                    ui.add_space(10.0);
                    if ui.add_enabled(free, theme::GlassButton::new("Изменить")).clicked() {
                        act = Some(Do::Edit);
                    }
                });
                ui.add_space(12.0);
                ui.vertical(|ui| {
                    hidden_qr(ui, &hotspot::wifi_code(&v.ssid, &v.password), 128.0);
                    ui.add_space(2.0);
                    ui.add(egui::Label::new(muted("наведите курсор, затем камеру телефона").size(12.0)).wrap());
                });
            });
            ui.add_space(6.0);
            let live = self.spot.live.as_ref();
            let guests: Vec<(String, u64)> = live.and_then(|l| l.1.as_ref()).map(|l| l.guests.clone()).unwrap_or_default();
            if guests.is_empty() {
                ui.label(muted("Устройства появятся здесь, когда откроют какой-нибудь сайт").size(12.5));
            } else {
                ui.label(muted(format!("Были в сети за последние 5 минут · {}", guests.len())));
                for (ip, _) in &guests {
                    let seen = live.and_then(|l| l.2.iter().find(|a| a.app == *ip)).filter(|a| a.handled > 0);
                    let text = match seen {
                        Some(a) => format!("{} · {}", a.handled, a.hosts.iter().take(3).cloned().collect::<Vec<_>>().join(", ")),
                        None => "сайтов из списков пока нет".to_string(),
                    };
                    let rect = egui::Rect::from_min_size(ui.cursor().min, Vec2::new(ui.available_width(), 32.0));
                    ui.painter().rect_filled(rect, CornerRadius::same(10), Color32::from_white_alpha(6));
                    theme::row(ui, 32.0, |ui| {
                        ui.add_space(8.0);
                        ui.label(RichText::new(theme::icon::DEVICES).font(theme::icon_font(14.0)).color(CYAN));
                        ui.label(RichText::new(ip).size(13.5));
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            ui.add_space(8.0);
                            ui.add(egui::Label::new(muted(text).size(12.5)).truncate());
                        });
                    });
                }
            }
            ui.add_space(4.0);
            theme::fold_row(ui, false, "Важно знать: компьютер, VPN и скорость", &mut self.spot.fold);
            if self.spot.fold {
                ui.add(
                    egui::Label::new(muted(
                        "Компьютер должен быть включён и не должен засыпать. Окно HolyZapret можно закрыть: хот-спот и обход продолжат работать, если включена защита. Windows может сама выключить хот-спот, если несколько минут никто не подключён. Другой VPN на компьютере может помешать обходу. Если компьютер сам подключён к интернету по Wi-Fi, скорость может стать ниже: лучше использовать кабель.",
                    ))
                    .wrap(),
                );
                ui.add_space(4.0);
            }
        });
        let current = (v.ssid.clone(), v.password.clone());
        match act {
            Some(Do::Copy(text, done)) => {
                ctx.copy_text(text);
                self.toast(ctx, Lvl::Ok, done);
            }
            Some(Do::Edit) => self.spot.edit = Some(Edit { ssid: current.0, password: current.1, error: None }),
            Some(Do::Cancel) => self.spot.edit = None,
            Some(Do::Save) => self.spot_save(ctx),
            Some(Do::Generate) => {
                if let Some(e) = &mut self.spot.edit {
                    match hotspot::new_password() {
                        Ok(p) => (e.password, e.error) = (p, None),
                        Err(t) => e.error = Some(t),
                    }
                }
            }
            Some(Do::Fix(f)) => self.spot_fix(ctx, f),
            Some(Do::Repair) => self.spot_care(ctx)(Why::Button),
            None => {}
        }
    }

    fn spot_fix(&mut self, ctx: &egui::Context, f: Fix) {
        settings::set_ray_hotspot(true);
        self.spot.live_at = None;
        match (f, self.ray_current()) {
            (_, None) => self.toast(ctx, Lvl::Err, "Нет файла bin\\RayOfLight.exe: скачайте HolyZapret заново"),
            (Fix::Allow, Some(_)) => self.apply_to_service(ctx, "Обход для хот-спота включён".into()),
            (Fix::Protect | Fix::Here, Some(s)) => self.spawn(ctx, move |p, tx| {
                super::result_msg(tx, service::install(p, &s), "Не удалось включить защиту");
            }),
        }
    }

    fn spot_form(&mut self, ui: &mut egui::Ui, act: &mut Option<Do>) {
        let saving = self.spot.saving;
        let Some(e) = &mut self.spot.edit else { return };
        ui.label(RichText::new("Имя и пароль Wi-Fi").font(theme::semibold(15.0)).strong());
        ui.add_space(4.0);
        ui.add_enabled_ui(!saving, |ui| {
            let mut changed = false;
            theme::row(ui, 38.0, |ui| {
                theme::row_label(ui, "Сеть", 76.0);
                let width = (ui.available_width() - 60.0).min(340.0);
                changed |= ui.add(egui::TextEdit::singleline(&mut e.ssid).char_limit(32).desired_width(width)).changed();
            });
            theme::row(ui, 38.0, |ui| {
                theme::row_label(ui, "Пароль", 76.0);
                let width = (ui.available_width() - 60.0).min(340.0);
                changed |= hidden_input(ui, &mut e.password.0, width).changed();
                if theme::icon_button(ui, theme::icon::REFRESH, "Придумать пароль").clicked() {
                    *act = Some(Do::Generate);
                }
            });
            if changed {
                e.error = None;
            }
        });
        if let Some(text) = &e.error {
            ui.add(egui::Label::new(RichText::new(text).color(RED).size(13.0)).wrap());
        }
        ui.add_space(4.0);
        ui.allocate_ui_with_layout(Vec2::new(ui.available_width(), 36.0), egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if saving {
                ui.label(muted("Сохраняю…"));
                ui.spinner();
            } else {
                if ui.add_enabled(!self.busy, theme::GlassButton::new("Сохранить")).clicked() {
                    *act = Some(Do::Save);
                }
                if theme::button(ui, "Отмена").clicked() {
                    *act = Some(Do::Cancel);
                }
            }
            ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                ui.add(egui::Label::new(muted("Хот-спот перезапустится, устройства нужно будет подключить заново")).wrap());
            });
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn view(state: State) -> Result<View, String> {
        Ok(View { state, clients: 2, max: 8, ..Default::default() })
    }

    #[test]
    fn tile_shows_what_windows_really_does() {
        let t = tile(Some(&view(State::On)), None, Stage::Idle, false);
        assert_eq!((t.on, t.switch, t.text.as_str(), t.color), (true, Some(true), "работает · 2 из 8", GREEN));
        let t = tile(Some(&view(State::On)), None, Stage::Idle, true);
        assert_eq!((t.on, t.text.as_str(), t.color), (true, "без обхода", YELLOW));
        let t = tile(Some(&view(State::Off)), None, Stage::Idle, false);
        assert_eq!((t.on, t.switch, t.text.as_str()), (false, Some(true), "выключен"));
        let t = tile(Some(&view(State::Off)), Some(true), Stage::Idle, false);
        assert_eq!((t.on, t.switch, t.text.as_str()), (true, Some(false), "включается"));
        let t = tile(Some(&view(State::On)), Some(false), Stage::Idle, false);
        assert_eq!((t.on, t.switch, t.text.as_str()), (false, Some(false), "выключается"));
        assert_eq!([tile(Some(&view(State::Changing)), None, Stage::Idle, false).switch, tile(None, None, Stage::Idle, false).switch], [Some(false); 2], "переключатель не пропадает на время действия");
        let bad = Err("нет Wi-Fi".to_string());
        let t = tile(Some(&bad), None, Stage::Idle, false);
        assert_eq!((t.on, t.switch, t.text.as_str(), t.tip.as_deref()), (false, None, "недоступен", Some("нет Wi-Fi")));
    }

    #[test]
    fn repair_state_is_shown_on_the_tile_and_in_the_card() {
        let at = |state, stage| {
            let t = tile(Some(&view(state)), None, stage, true);
            (t.on, t.switch, t.text, t.color)
        };
        assert_eq!(at(State::Off, Stage::Fixing(2)), (true, Some(false), "исправляется".into(), GRAY));
        assert_eq!(at(State::On, Stage::Checking), (true, Some(true), "проверяется".into(), GRAY));
        for stage in [Stage::Broken, Stage::Failed] {
            assert_eq!(at(State::On, stage), (true, Some(true), "возможен сбой".into(), YELLOW));
            assert_eq!(at(State::Off, stage).2, "выключен");
            assert!(care_note(stage).is_some_and(|n| n.1 == YELLOW && n.2.is_some()));
        }
        assert!(care_note(Stage::Idle).is_none());
        assert!(care_note(Stage::Checking).is_some_and(|n| n.2.is_none()));
        assert!(care_note(Stage::Fixing(2)).is_some_and(|n| n.0.contains("попытка 2 из 4") && n.2.is_none()));
    }

    #[test]
    fn every_reason_without_bypass_has_the_right_button() {
        let open = HotspotLive { found: true, open: true, ..Default::default() };
        let good = || Facts { foreign: None, installed: true, running: true, allowed: true, live: Some(&open) };
        let fix = |f: Facts| problem(&f).map(|(_, fix)| fix);
        assert_eq!(fix(good()), None);
        assert_eq!(fix(Facts { foreign: Some("D:\\old".into()), ..good() }), Some(Some(Fix::Here)));
        assert_eq!(fix(Facts { installed: false, ..good() }), Some(Some(Fix::Protect)));
        assert_eq!(fix(Facts { running: false, ..good() }), Some(Some(Fix::Protect)));
        assert_eq!(fix(Facts { allowed: false, ..good() }), Some(Some(Fix::Allow)));
        assert_eq!(fix(Facts { live: None, ..good() }), Some(Some(Fix::Allow)));
        let looped = HotspotLive { looped: true, open: false, ..open.clone() };
        assert_eq!(fix(Facts { live: Some(&looped), ..good() }), Some(Some(Fix::Allow)));
        let error = HotspotLive { open: false, error: Some("код 5".into()), ..open.clone() };
        assert!(problem(&Facts { live: Some(&error), ..good() }).is_some_and(|(t, f)| t.contains("код 5") && f.is_none()));
        let wait = HotspotLive { open: false, ..open.clone() };
        assert_eq!(fix(Facts { live: Some(&wait), ..good() }), Some(None));
    }
}
