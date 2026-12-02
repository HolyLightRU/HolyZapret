use super::{App, Lvl, notify, plural};
use crate::core::problem::{self, Cause, Diagnosis, Record, Row};
use crate::core::{lists, ray, settings};
use crate::theme::{self, CYAN, GREEN, ORANGE, RED, YELLOW};
use eframe::egui::{self, Color32, CornerRadius, RichText, Sense, Vec2};
use rayoflight::problem::{Order, Quic};
use std::time::{Duration, Instant};

const ABOUT_QUIC: &str = "QUIC — способ, которым браузер загружает данные. Без него этот сайт может работать лучше. На других сайтах ничего не изменится.";
const TILES: usize = 6;
const SHOWN: usize = 3;
const ANSWER: Duration = Duration::from_secs(6);
const FINISH: Duration = Duration::from_secs(15);
const STALE: Duration = Duration::from_secs(8);
const HIDDEN: [&str; 6] = ["explorer.exe", "applicationframehost.exe", "textinputhost.exe", "systemsettings.exe", "shellexperiencehost.exe", "searchhost.exe"];

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Step {
    #[default]
    Closed,
    Pick,
    Rec,
    Finish,
    Result,
    Fix,
    After,
}

#[derive(Default)]
pub struct ProblemState {
    step: Step,
    app: Option<String>,
    site: String,
    token: String,
    since: Option<Instant>,
    polled: Option<Instant>,
    rec: Record,
    diag: Diagnosis,
    error: Option<String>,
    history: Vec<String>,
    open: bool,
    folded: bool,
    jump: bool,
    quic: Vec<String>,
    quic_job: Option<Quic>,
    trial: bool,
}

enum Act {
    Open,
    Fold,
    Pick,
    Start,
    Stop,
    Cancel,
    Close,
    Retry,
    NoQuic,
    Warp,
    Report,
    Protect,
    Worked(bool),
}

pub(super) fn muted(text: impl Into<String>) -> RichText {
    RichText::new(text.into()).color(Color32::from_gray(175)).size(13.0)
}

pub(super) fn strong(text: &str) -> RichText {
    RichText::new(text).font(theme::semibold(15.0)).strong()
}

pub(super) fn two_lines(ui: &mut egui::Ui, min_height: f32, title: (&str, egui::FontId, Color32), sub: &str, rows: usize) {
    let width = ui.available_width().max(40.0);
    let layout = |text: &str, font: egui::FontId, color: Color32| {
        let mut job = egui::text::LayoutJob::simple(text.to_string(), font, color, width);
        job.wrap.max_rows = rows;
        job.wrap.break_anywhere = rows == 1;
        ui.painter().layout_job(job)
    };
    let top = layout(title.0, title.1, title.2);
    let low = layout(sub, egui::FontId::proportional(13.0), Color32::from_gray(175));
    let gap = 3.0;
    let height = top.size().y + gap + low.size().y;
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(width, height.max(min_height)), Sense::hover());
    let at = egui::pos2(rect.left(), (rect.center().y - height / 2.0).round());
    let elided = top.elided;
    let next = at + Vec2::new(0.0, top.size().y + gap);
    ui.painter().galley(at, top, title.2);
    ui.painter().galley(next, low, Color32::from_gray(175));
    if elided {
        resp.on_hover_text(title.0);
    }
}

pub(super) fn explain(ui: &mut egui::Ui, text: &str) {
    ui.add(egui::Label::new(muted(text)).wrap());
}

pub(super) fn line(ui: &mut egui::Ui) {
    let y = ui.cursor().top();
    ui.painter().hline(ui.max_rect().x_range(), y, egui::Stroke::new(1.0, Color32::from_white_alpha(10)));
}

fn color_of(r: &Row) -> Color32 {
    match () {
        _ if r.frozen > 0 => ORANGE,
        _ if r.bad_now > 0 => YELLOW,
        _ if r.unsure > 0 => CYAN,
        _ => Color32::from_gray(175),
    }
}

fn site_line(ui: &mut egui::Ui, first: bool, r: &Row) {
    if !first {
        line(ui);
    }
    theme::row(ui, 50.0, |ui| {
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            ui.label(RichText::new(r.what()).color(color_of(r)).size(13.0));
            ui.add_space(10.0);
            ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                let name = r.host.as_deref().map(super::home_ray::shown).unwrap_or_else(|| "Сайт без имени".into());
                two_lines(ui, 40.0, (&name, egui::FontId::proportional(14.0), Color32::from_gray(235)), &r.how(), 1);
            });
        });
    });
}

fn tile(ui: &mut egui::Ui, tex: Option<&egui::TextureHandle>, name: &str, on: bool, width: f32) -> bool {
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(width, 42.0), Sense::click());
    let hover = ui.ctx().animate_bool_responsive(resp.id.with("hover"), resp.hovered());
    let k = if on { 1.0 } else { 0.35 + 0.4 * hover };
    theme::glass(ui.painter(), rect, 12.0, k);
    if on {
        ui.painter().rect_stroke(rect, CornerRadius::same(12), egui::Stroke::new(1.0, theme::PINK.gamma_multiply(0.7)), egui::StrokeKind::Inside);
    }
    let spot = egui::Rect::from_center_size(egui::pos2((rect.left() + 22.0).round(), rect.center().y.round()), Vec2::splat(18.0));
    match tex {
        Some(t) => {
            egui::Image::new(t).fit_to_exact_size(spot.size()).paint_at(ui, spot);
        }
        None => {
            ui.painter().circle_filled(spot.center(), 4.0, Color32::from_gray(140));
        }
    }
    let label = egui::Rect::from_min_max(egui::pos2(rect.left() + 40.0, rect.top()), egui::pos2(rect.right() - 10.0, rect.bottom()));
    let text = egui::Label::new(RichText::new(name).size(13.5).color(if on { Color32::WHITE } else { Color32::from_gray(210) })).truncate().selectable(false);
    ui.new_child(egui::UiBuilder::new().max_rect(label).layout(egui::Layout::left_to_right(egui::Align::Center))).add(text);
    resp.on_hover_cursor(egui::CursorIcon::PointingHand).clicked()
}

fn short(app: &str) -> String {
    let name = app.strip_suffix(".exe").or_else(|| app.strip_suffix(".EXE")).unwrap_or(app);
    let mut chars = name.chars();
    chars.next().map(|c| c.to_uppercase().chain(chars).collect()).unwrap_or_default()
}

impl ProblemState {
    fn chosen_site(&self) -> Option<String> {
        let app = self.app.as_deref()?;
        (problem::is_browser(app) && !self.site.trim().is_empty()).then(|| lists::normalize_domain(&self.site).ok()).flatten()
    }

    fn go(&mut self, step: Step) {
        self.step = step;
        self.since = Some(Instant::now());
        self.polled = None;
        self.open = false;
        self.folded = false;
        self.jump = true;
    }

    fn fail(&mut self, step: Step, text: &str) {
        self.go(step);
        self.error = Some(text.into());
    }

    fn target(&self) -> String {
        let app = short(self.app.as_deref().unwrap_or(""));
        self.chosen_site().map(|s| format!("{app} · {s}")).unwrap_or(app)
    }

    fn head(&self) -> (&'static str, Color32, String, String) {
        use theme::icon;
        match self.step {
            Step::Closed => (icon::HELP, theme::PINK, "Что-то не работает?".into(), "Запишем проблему и подскажем, что попробовать".into()),
            Step::Pick => (icon::HELP, theme::PINK, "Что-то не работает?".into(), "Выберите программу, в которой проблема".into()),
            Step::Rec => {
                let secs = self.since.map(|t| t.elapsed().as_secs()).unwrap_or_default();
                (icon::RECORD, RED, format!("Идёт запись · {}:{:02}", secs / 60, secs % 60), self.target())
            }
            Step::Finish => (icon::RECORD, CYAN, "Разбираю запись".into(), "Жду ответа от последних соединений".into()),
            Step::Fix => {
                let title = match self.quic_job {
                    None => "Меняю приём",
                    Some(Quic::Try) => "Отключаю QUIC",
                    Some(Quic::Keep) => "Сохраняю",
                    Some(Quic::Back) => "Возвращаю QUIC",
                };
                (icon::REFRESH, CYAN, title.into(), "Это займёт пару секунд".into())
            }
            Step::After => (icon::REFRESH, GREEN, "Готово, проверьте ещё раз".into(), self.target()),
            Step::Result => {
                let (glyph, color, title) = match self.diag.cause {
                    Cause::Cut => (icon::WARNING, ORANGE, "Похоже, загрузка обрывается"),
                    Cause::Dns => (icon::WARNING, YELLOW, "Не удалось найти адрес сайта"),
                    Cause::Failing => (icon::WARNING, YELLOW, "Некоторые сайты отвечают не всегда"),
                    Cause::Games => (icon::GAME, YELLOW, "Игровые серверы не отвечают"),
                    Cause::Unproven => (icon::INFO, CYAN, "Причина точно не найдена"),
                    Cause::Clean => (icon::INFO, CYAN, "Причину найти не удалось"),
                    Cause::Nothing => (icon::INFO, CYAN, "Соединений не было"),
                };
                (glyph, color, title.into(), self.target())
            }
        }
    }
}

impl App {
    pub(super) fn problem_poll(&mut self, ctx: &egui::Context) {
        if !matches!(self.problem.step, Step::Rec | Step::Finish | Step::Fix) {
            return;
        }
        ctx.request_repaint_after(Duration::from_millis(500));
        if self.problem.polled.is_some_and(|t| t.elapsed() < Duration::from_millis(500)) {
            return;
        }
        self.problem.polled = Some(Instant::now());
        let Some(p) = self.paths.clone() else { return };
        let waited = self.problem.since.map(|t| t.elapsed()).unwrap_or_default();
        let found = problem::read(&p, &self.problem.token);
        let site = self.problem.chosen_site();
        if self.problem.step == Step::Fix && self.problem.quic_job.is_some() {
            let state = found.map(|(rec, _)| rec.state);
            if state.is_some() || waited > ANSWER {
                if state.is_some() {
                    problem::forget(&p);
                } else {
                    problem::drop_order(&p);
                }
                self.problem_quic_done(ctx, state.as_deref() == Some("quic"));
            }
            return;
        }
        let st = &mut self.problem;
        match (st.step, found) {
            (Step::Rec | Step::Finish, Some((rec, _))) if rec.state == "done" => {
                st.diag = problem::diagnose(&rec, site.as_deref());
                st.quic = site.as_deref().map(|s| problem::quic_sites(&rec, s)).unwrap_or_default();
                st.rec = rec;
                st.history.push(format!("запись: {}", problem::cause_text(st.diag.cause)));
                st.go(Step::Result);
                problem::forget(&p);
            }
            (Step::Rec | Step::Finish, Some((rec, age))) if rec.state == "recording" && age < STALE => st.rec = rec,
            (Step::Rec | Step::Finish, Some(_)) => {
                st.fail(Step::Pick, "Запись прервалась: движок перезапустился. Запишите проблему ещё раз");
                problem::forget(&p);
            }
            (Step::Rec, None) if waited > ANSWER => {
                problem::drop_order(&p);
                st.fail(Step::Pick, "Движок не начал запись. Выключите и снова включите защиту");
            }
            (Step::Finish, None) if waited > FINISH => st.fail(Step::Pick, "Движок не отдал запись. Запишите проблему ещё раз"),
            (Step::Fix, Some((rec, _))) if rec.state == "retried" => {
                problem::forget(&p);
                if rec.changed.is_empty() {
                    st.fail(Step::Result, "Другого приёма для этих сайтов не нашлось. Сохраните отчёт");
                } else {
                    for (h, from, to) in &rec.changed {
                        st.history.push(format!("{h}: {} → {}", ray::experiment_label(from), ray::experiment_label(to)));
                    }
                    st.go(Step::After);
                }
            }
            (Step::Fix, _) if waited > ANSWER => {
                problem::drop_order(&p);
                st.fail(Step::Result, "Движок не ответил. Попробуйте ещё раз или сохраните отчёт");
            }
            _ => {}
        }
    }

    fn problem_quic(&mut self, what: Quic) {
        let token = problem::new_token();
        self.problem.token = token.clone();
        self.problem.quic_job = Some(what);
        let sites = self.problem.quic.clone();
        let back = self.problem.step;
        self.problem_order(Order::Quic { token, what, sites }, Step::Fix);
        if self.problem.step == back {
            self.problem.quic_job = None;
        }
    }

    fn problem_quic_done(&mut self, ctx: &egui::Context, done: bool) {
        let st = &mut self.problem;
        let Some(job) = st.quic_job.take() else { return };
        match (job, done) {
            (Quic::Try, true) => {
                st.trial = true;
                st.history.push(format!("временно отключён QUIC: {}", st.quic.join(", ")));
                st.go(Step::After);
            }
            (Quic::Try, false) => st.fail(Step::Result, "Не удалось отключить QUIC. Попробуйте ещё раз или сохраните отчёт"),
            (Quic::Keep, true) => {
                st.trial = false;
                self.ray.recheck();
                self.toast(ctx, Lvl::Ok, "Готово: этот сайт теперь открывается без QUIC. Вернуть его можно в «Настройки → Основное»");
                self.problem_close();
            }
            (Quic::Keep, false) => st.fail(Step::After, "Не удалось сохранить. Попробуйте ещё раз"),
            (Quic::Back, true) => {
                st.trial = false;
                st.go(Step::Pick);
            }
            (Quic::Back, false) => {
                st.trial = false;
                st.fail(Step::Pick, "Движок не ответил. QUIC вернётся сам в течение часа или после перезапуска защиты");
            }
        }
    }

    pub(super) fn problem_busy(&self) -> bool {
        matches!(self.problem.step, Step::Rec | Step::Finish | Step::Fix) || self.problem.trial
    }

    fn problem_order(&mut self, order: Order, next: Step) {
        let Some(p) = self.paths.clone() else { return };
        let back = self.problem.step;
        match problem::send(&p, &order) {
            Ok(()) => {
                self.problem.error = None;
                self.problem.go(next);
            }
            Err(e) => self.problem.fail(back, &format!("Не удалось передать команду движку: {e}")),
        }
    }

    fn problem_close(&mut self) {
        if let Some(p) = &self.paths {
            if matches!(self.problem.step, Step::Rec | Step::Finish) {
                let _ = problem::send(p, &Order::Cancel(self.problem.token.clone()));
            }
            problem::forget(p);
        }
        self.problem.rec = Record::default();
        self.problem.diag = Diagnosis::default();
        self.problem.quic.clear();
        self.problem.error = None;
        self.problem.go(Step::Closed);
    }

    fn problem_report(&mut self, ctx: &egui::Context) {
        let st = &self.problem;
        let (isp, city) = settings::report_place();
        let blank = |s: String| if s.trim().is_empty() { "(впишите сами)".to_string() } else { s };
        let when = crate::log::now_stamp();
        let head = vec![
            format!("Дата: {when}"),
            format!("HolyZapret: {}", env!("CARGO_PKG_VERSION")),
            format!("Windows: {}", crate::core::report::windows_name()),
            format!("Провайдер: {}", blank(isp)),
            format!("Город: {}", blank(city)),
            "Что не работает: (впишите сами)".to_string(),
            format!("Приём: {}, QUIC: {}, видео YouTube: {}", ray::tcp_experiment(), settings::ray_quic(), ray::video_label(&settings::ray_video())),
            format!("Игровой фильтр: {}", self.status.as_ref().map(|s| s.game.summary()).unwrap_or_default()),
            format!("WARP, если не открылось: {}", if settings::ray_warp() { "включён" } else { "выключен" }),
        ];
        let text = problem::report(&head, st.app.as_deref().unwrap_or("?"), st.chosen_site().as_deref(), &st.rec, &st.diag, &st.history);
        self.spawn(ctx, move |_, tx| match crate::core::report::save(&text, &when) {
            Ok(path) => {
                notify(tx, Lvl::Ok, format!("Отчёт сохранён на рабочий стол: {}", path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()));
                crate::core::report::reveal(&path);
            }
            Err(e) => notify(tx, Lvl::Err, format!("Не удалось сохранить отчёт: {e}")),
        });
    }

    pub(super) fn problem_card(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let mut act = None;
        let opened = self.problem.step != Step::Closed;
        let (glyph, color, title, sub) = self.problem.head();
        let jump = std::mem::take(&mut self.problem.jump) && opened;
        theme::card(ui, |ui| {
            let top = ui.cursor().min;
            theme::row(ui, 36.0, |ui| {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if !opened {
                        if theme::button(ui, "Разобраться").clicked() {
                            act = Some(Act::Open);
                        }
                    } else {
                        let (chevron, tip) = if self.problem.folded { (theme::icon::CHEVRON_DOWN, "Развернуть") } else { (theme::icon::CHEVRON_UP, "Свернуть") };
                        if theme::icon_button(ui, chevron, tip).clicked() {
                            act = Some(Act::Fold);
                        }
                    }
                    ui.add_space(8.0);
                    ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                        ui.spacing_mut().item_spacing.x = 10.0;
                        ui.label(RichText::new(glyph).font(theme::icon_font(18.0)).color(color));
                        two_lines(ui, 36.0, (&title, theme::semibold(15.0), Color32::WHITE), &sub, 1);
                    });
                });
            });
            if jump {
                ui.scroll_to_rect(egui::Rect::from_min_size(top - Vec2::new(0.0, 20.0), Vec2::new(10.0, 10.0)), Some(egui::Align::Min));
            }
            let mut body = egui::collapsing_header::CollapsingState::load_with_default_open(ctx, ui.make_persistent_id("problem_body"), false);
            body.set_open(opened && !self.problem.folded);
            body.show_body_unindented(ui, |ui| {
                ui.add_space(4.0);
                line(ui);
                ui.add_space(8.0);
                match self.problem.step {
                    Step::Closed => {}
                    Step::Pick => self.problem_pick(ui, ctx, &mut act),
                    Step::Rec | Step::Finish => self.problem_rec(ui, &mut act),
                    Step::Result => self.problem_result(ui, &mut act),
                    Step::Fix => {
                        ui.spinner();
                    }
                    Step::After => self.problem_after(ui, &mut act),
                }
            });
        });
        match act {
            Some(Act::Open) => {
                self.problem.history.clear();
                self.problem.error = None;
                self.problem.go(Step::Pick);
            }
            Some(Act::Fold) => self.problem.folded = !self.problem.folded,
            Some(Act::Pick) => {
                self.problem.error = None;
                self.problem.go(Step::Pick);
            }
            Some(Act::Start) => {
                let Some(app) = self.problem.app.clone() else { return };
                if problem::is_browser(&app) && !self.problem.site.trim().is_empty() && self.problem.chosen_site().is_none() {
                    self.problem.error = Some("Не похоже на адрес сайта. Пример: soundcloud.com".into());
                    return;
                }
                if let Some(p) = &self.paths {
                    problem::forget(p);
                }
                let token = problem::new_token();
                self.problem.token = token.clone();
                self.problem.rec = Record::default();
                self.problem_order(Order::Start { token, app }, Step::Rec);
            }
            Some(Act::Stop) => self.problem_order(Order::Stop(self.problem.token.clone()), Step::Finish),
            Some(Act::Cancel | Act::Close) => self.problem_close(),
            Some(Act::Retry) => {
                let token = problem::new_token();
                self.problem.token = token.clone();
                let sites = self.problem.diag.retry.clone();
                self.problem_order(Order::Retry { token, sites }, Step::Fix);
            }
            Some(Act::NoQuic) => self.problem_quic(Quic::Try),
            Some(Act::Warp) => {
                self.problem.history.push("включён «WARP, если не открылось»".into());
                self.set_warp_fallback(ctx, true);
                self.problem.error = None;
                self.problem.go(Step::After);
            }
            Some(Act::Report) => self.problem_report(ctx),
            Some(Act::Protect) => self.install_general(ctx),
            Some(Act::Worked(yes)) => {
                let mark = format!("помогло: {}", if yes { "да" } else { "нет" });
                if self.problem.history.last() != Some(&mark) {
                    self.problem.history.push(mark);
                }
                if self.problem.trial {
                    self.problem_quic(if yes { Quic::Keep } else { Quic::Back });
                } else if yes {
                    self.toast(ctx, Lvl::Ok, "Отлично, проблема решена");
                    self.problem_close();
                } else {
                    self.problem.error = None;
                    self.problem.go(Step::Pick);
                }
            }
            None => {}
        }
    }

    fn problem_error(&self, ui: &mut egui::Ui) {
        if let Some(e) = &self.problem.error {
            ui.add_space(4.0);
            theme::soft_note(ui, RED, e, None);
        }
    }

    fn problem_pick(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, act: &mut Option<Act>) {
        self.check_processes();
        let on = self.home.running();
        if !on {
            let installed = self.status.as_ref().is_some_and(|s| s.service != crate::core::service::ServiceState::NotInstalled);
            let text = if installed { "Движок сейчас не работает, записать проблему не получится" } else { "Сначала включите защиту: запись ведёт её движок" };
            if theme::soft_note(ui, YELLOW, text, Some(("Включить защиту", !self.busy))) {
                *act = Some(Act::Protect);
            }
            ui.add_space(6.0);
        }
        if self.warp_in_the_way() {
            theme::soft_note(ui, YELLOW, "WARP сейчас пропускает весь трафик. Если проблема бывает без WARP, сначала отключите его", None);
            ui.add_space(6.0);
        }
        let busy_apps = self.home.active_apps();
        let place = |n: &str| busy_apps.iter().position(|a| a.eq_ignore_ascii_case(n)).unwrap_or(usize::MAX);
        let all = self.check.running_list.clone();
        let me = std::env::current_exe().ok().and_then(|p| p.file_name().map(|f| f.to_string_lossy().to_lowercase())).unwrap_or_default();
        let mut shown: Vec<String> = all
            .iter()
            .filter(|n| {
                let low = n.to_lowercase();
                self.check.windowed.contains(&low) && low != me && !HIDDEN.contains(&low.as_str())
            })
            .cloned()
            .collect();
        shown.sort_by_key(|n| (place(n), n.to_lowercase()));
        shown.truncate(TILES);
        if let Some(a) = self.problem.app.clone().filter(|a| !shown.contains(a)) {
            shown.truncate(TILES - 1);
            shown.push(a);
        }
        let columns = if ui.available_width() >= 560.0 { 3 } else { 2 };
        let gap = 8.0;
        let width = ((ui.available_width() - gap * (columns as f32 - 1.0)) / columns as f32).floor();
        for part in shown.chunks(columns) {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = gap;
                for name in part {
                    let tex = super::ray_ui::app_icon(ctx, &mut self.ray.icons, name);
                    if tile(ui, tex.as_ref(), &short(name), self.problem.app.as_ref() == Some(name), width) {
                        self.problem.app = Some(name.clone());
                        self.problem.error = None;
                    }
                }
            });
        }
        ui.add_space(4.0);
        theme::row(ui, 36.0, |ui| {
            egui::ComboBox::from_id_salt("problem_pick").selected_text("Другая программа").width(200.0).height(360.0).popup_style(theme::solid_popup()).show_ui(ui, |ui| {
                ui.add(egui::TextEdit::singleline(&mut self.check.filter).hint_text("Поиск по имени").desired_width(f32::INFINITY));
                let f = self.check.filter.trim().to_lowercase();
                let names: Vec<&String> = all.iter().filter(|n| f.is_empty() || n.to_lowercase().contains(&f)).collect();
                let chosen = self.problem.app.clone();
                let is = |n: &str| chosen.as_deref() == Some(n);
                if let Some(n) = super::ray_ui::proc_rows(ui, &mut self.ray.icons, names, &self.check.windowed, &is) {
                    self.problem.app = Some(n);
                    self.problem.error = None;
                    ui.close();
                }
            });
            if self.problem.app.as_deref().is_some_and(problem::is_browser) {
                ui.add_space(8.0);
                let width = (ui.available_width() - 36.0).clamp(120.0, 300.0);
                let edit = egui::TextEdit::singleline(&mut self.problem.site).hint_text("Сайт, если проблема с ним").desired_width(width);
                let resp = ui.add(edit).on_hover_text("Например, soundcloud.com. Необязательно, но так точнее: иначе в запись попадут все вкладки");
                if resp.changed() {
                    self.problem.error = None;
                }
            }
        });
        self.problem_error(ui);
        ui.add_space(8.0);
        theme::row(ui, 38.0, |ui| {
            if ui.add_enabled(on && !self.busy && !self.video_busy() && self.problem.app.is_some(), theme::Primary("Начать запись".into())).clicked() {
                *act = Some(Act::Start);
            }
            if theme::button(ui, "Отмена").clicked() {
                *act = Some(Act::Close);
            }
        });
    }

    fn problem_rec(&mut self, ui: &mut egui::Ui, act: &mut Option<Act>) {
        let finishing = self.problem.step == Step::Finish;
        let st = &self.problem;
        if finishing {
            ui.spinner();
        } else {
            ui.label(strong("Повторите то, что не работает"));
            ui.add(egui::Label::new(muted("Например, обновите страницу, включите трек и дождитесь, пока он встанет. Окно можно свернуть, запись продолжится и остановится сама через 10 минут.")).wrap());
            ui.add_space(10.0);
            let site = st.chosen_site();
            let d = problem::diagnose(&st.rec, site.as_deref());
            let rows: Vec<&Row> = st.rec.rows.iter().filter(|r| !d.other.contains(r)).collect();
            let total: u64 = rows.iter().map(|r| r.total).sum();
            let ok: u64 = rows.iter().map(|r| r.answered).sum();
            let bad: u64 = rows.iter().map(|r| r.bad + r.frozen).sum();
            let stats = [("Соединений", total, Color32::WHITE), ("Ответили", ok, if ok > 0 { GREEN } else { Color32::WHITE }), ("Не прошли", bad, if bad > 0 { YELLOW } else { Color32::WHITE })];
            ui.columns(3, |c| {
                for ((label, n, col), cu) in stats.iter().zip(c.iter_mut()) {
                    super::home_ray::stat(cu, label, &n.to_string(), "", *col, 24.0);
                }
            });
        }
        ui.add_space(10.0);
        theme::row(ui, 38.0, |ui| {
            if !finishing && ui.add(theme::Primary("Проблема повторилась".into())).clicked() {
                *act = Some(Act::Stop);
            }
            if theme::button(ui, "Отмена").clicked() {
                *act = Some(Act::Cancel);
            }
        });
    }

    fn problem_result(&mut self, ui: &mut egui::Ui, act: &mut Option<Act>) {
        let d = self.problem.diag.clone();
        let adaptive = settings::ray_experiment() == "adaptive";
        let warp_on = settings::ray_warp();
        let warp_here = self.warp.as_ref().is_some_and(|w| w.installed);
        explain(
            ui,
            match d.cause {
                Cause::Cut => "Сайт отвечает, но потом данные перестают приходить. Смена приёма здесь обычно не помогает.",
                Cause::Dns => "Провайдер ответил неправильно, а шифрованный DNS не ответил. Попробуйте ещё раз чуть позже.",
                Cause::Failing if d.retry.is_empty() => "Возможно, проблема в этом. Сменить приём для этих сайтов нельзя: под именем каждого написано, как он открывается.",
                Cause::Failing => "Возможно, проблема в этом. Попробуйте подобрать приём заново.",
                Cause::Games => "Движок сам пробует разные приёмы. Если серверы закрыты по адресу, может помочь только WARP в режиме «весь трафик».",
                Cause::Unproven => "Эти сайты открываются без обхода и ответили, но данных пришло мало. Если проблема с ними, попробуйте другой приём.",
                Cause::Clean => "Во время записи сбоев не видно, но некоторые проблемы движок заметить не может.",
                Cause::Nothing => "Возможно, программа использовала уже открытые. Перезапустите её или обновите страницу во время записи.",
            },
        );
        ui.add_space(4.0);
        for (i, r) in d.items.iter().take(SHOWN).enumerate() {
            site_line(ui, i == 0, r);
        }
        if d.cause == Cause::Clean {
            ui.label(strong("Что можно проверить"));
            for t in ["Повторяется ли проблема, если выключить защиту", "Открывается ли сайт через VPN: возможно, он сам не пускает из РФ"] {
                ui.add(egui::Label::new(muted(format!("•  {t}"))).wrap());
            }
        }
        let can_retry = adaptive && !d.retry.is_empty();
        if !adaptive && !d.retry.is_empty() {
            ui.add(egui::Label::new(muted("Выбран один приём для всех сайтов. Чтобы подбирать приёмы отдельно, включите самоподстройку в «Настройки → Основное».")).wrap());
        } else if can_retry {
            ui.label(muted("Приёмы для остальных сайтов не изменятся"));
        }
        let mut can_warp = false;
        if d.cause == Cause::Cut {
            let text = match (adaptive, warp_on, warp_here) {
                (false, _, _) => "WARP для отдельных сайтов работает только с самоподстройкой",
                (_, true, _) => "«WARP, если не открылось» уже включён. Если не помогло, сохраните отчёт",
                (_, _, false) => "Здесь может помочь Cloudflare WARP: установите его, затем запишите проблему ещё раз",
                _ => {
                    can_warp = true;
                    "Через WARP пойдут только сайты, которые не открылись другими способами"
                }
            };
            ui.add(egui::Label::new(muted(text)).wrap());
        }
        let can_quic = matches!(d.cause, Cause::Clean | Cause::Unproven | Cause::Failing)
            && !self.problem.quic.is_empty()
            && settings::ray_quic() != "block"
            && !self.warp_in_the_way();
        let quic_first = !can_warp && (d.cause == Cause::Clean || !can_retry);
        if can_quic && quic_first {
            ui.add(egui::Label::new(muted(ABOUT_QUIC)).wrap());
        } else if d.cause == Cause::Clean && self.problem.chosen_site().is_none() && self.problem.app.as_deref().is_some_and(problem::is_browser) {
            ui.add(egui::Label::new(muted("Если проблема с одним сайтом, укажите его и запишите ещё раз: подсказок может быть больше.")).wrap());
        }
        self.problem_error(ui);
        ui.add_space(10.0);
        let busy = self.busy || self.video_busy();
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = Vec2::new(10.0, 8.0);
            let retry = format!("Подобрать заново · {}", d.retry.len());
            let gentle = can_warp || d.cause == Cause::Unproven;
            if can_warp && ui.add_enabled(!busy, theme::Primary("Включить WARP для таких сайтов".into())).clicked() {
                *act = Some(Act::Warp);
            }
            if can_retry && gentle && ui.add_enabled(!busy, theme::GlassButton::new(retry.clone())).clicked() {
                *act = Some(Act::Retry);
            }
            if can_retry && !gentle && ui.add_enabled(!busy, theme::Primary(retry)).clicked() {
                *act = Some(Act::Retry);
            }
            let quic = "Попробовать без QUIC";
            if can_quic && quic_first && ui.add_enabled(!busy, theme::Primary(quic.into())).clicked() {
                *act = Some(Act::NoQuic);
            }
            if can_quic && !quic_first && ui.add_enabled(!busy, theme::GlassButton::new(quic)).on_hover_text(ABOUT_QUIC).clicked() {
                *act = Some(Act::NoQuic);
            }
            if ui.add_enabled(!busy, theme::GlassButton::new("Сохранить отчёт")).on_hover_text("Имена посторонних сайтов без сбоев в отчёт не попадут").clicked() {
                *act = Some(Act::Report);
            }
            if theme::button(ui, "Записать ещё раз").clicked() {
                *act = Some(Act::Pick);
            }
            if theme::button(ui, "Закрыть").clicked() {
                *act = Some(Act::Close);
            }
        });
        self.problem_details(ui, &d);
    }

    fn problem_details(&mut self, ui: &mut egui::Ui, d: &Diagnosis) {
        let rest = d.items.get(SHOWN..).unwrap_or_default();
        let fixed = d.dns.iter().filter(|(_, w)| w != "failed").count();
        if rest.is_empty() && d.fine == 0 && d.other.is_empty() && fixed == 0 {
            return;
        }
        ui.add_space(6.0);
        let title = if rest.is_empty() { "Подробности".to_string() } else { format!("Подробности · ещё {}", rest.len()) };
        theme::fold_row(ui, false, &title, &mut self.problem.open);
        if !self.problem.open {
            return;
        }
        for (i, r) in rest.iter().take(12).enumerate() {
            site_line(ui, i == 0, r);
        }
        if rest.len() > 12 {
            ui.label(muted(format!("И ещё {}, все они есть в отчёте", rest.len() - 12)));
        }
        if d.fine > 0 {
            ui.label(muted(format!("Без заметных сбоев: {} {}", d.fine, plural(d.fine, "сайт", "сайта", "сайтов"))));
        }
        if fixed > 0 {
            ui.label(muted(format!("Движок исправил ответы DNS для сайтов: {fixed}. Какой программе они были нужны, неизвестно")));
        }
        if !d.other.is_empty() {
            ui.add_space(4.0);
            ui.label(strong("Может быть не связано с проблемой"));
            for (i, r) in d.other.iter().take(12).enumerate() {
                site_line(ui, i == 0, r);
            }
        }
    }

    fn problem_after(&mut self, ui: &mut egui::Ui, act: &mut Option<Act>) {
        let text = if self.problem.trial {
            "Полностью закройте браузер, откройте его снова и повторите то, что не работало. Если поможет, этот сайт и дальше будет открываться без QUIC. Если нет, всё станет как было."
        } else {
            "Обновите страницу или перезапустите программу и повторите то, что не работало."
        };
        explain(ui, text);
        ui.add_space(6.0);
        ui.label(strong("Теперь работает?"));
        ui.add_space(6.0);
        theme::row(ui, 38.0, |ui| {
            if ui.add(theme::Primary("Да, работает".into())).clicked() {
                *act = Some(Act::Worked(true));
            }
            if theme::button(ui, "Нет, записать ещё раз").clicked() {
                *act = Some(Act::Worked(false));
            }
        });
        self.problem_error(ui);
    }
}
