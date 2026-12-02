use super::problem_ui::{explain, line, muted, strong, two_lines};
use super::{App, Lvl, notify};
use crate::core::vtest::{self, Answer, Shot, Snap, Verdict};
use crate::core::{problem, ray, settings};
use crate::theme::{self, CYAN, GREEN, ORANGE, PINK, RED, YELLOW};
use eframe::egui::{self, Color32, RichText, Vec2};
use rayoflight::problem::Order;
use rayoflight::vtest::Mode;
use std::time::{Duration, Instant};

const SWITCH: Duration = Duration::from_secs(15);
const STALE: Duration = Duration::from_secs(10);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Step {
    #[default]
    Closed,
    Intro,
    Switch,
    Watch,
    Ask,
    Offer,
    Back,
    Done,
}

#[derive(Default)]
pub struct VideoState {
    step: Step,
    full: bool,
    link: String,
    share: bool,
    id: String,
    own: bool,
    token: String,
    since: Option<Instant>,
    polled: Option<Instant>,
    queue: Vec<(Mode, bool)>,
    shots: Vec<Shot>,
    snap: Snap,
    when: String,
    cancelled: bool,
    error: Option<String>,
    jump: bool,
}

enum Act {
    Start,
    Skip,
    Continue,
    Cancel,
    Close,
    Again,
    Answer(Answer),
    Repeat,
    Finish,
    Report,
    Protect,
}

impl VideoState {
    fn go(&mut self, step: Step) {
        self.step = step;
        self.since = Some(Instant::now());
        self.polled = None;
    }

    fn waited(&self) -> Duration {
        self.since.map(|t| t.elapsed()).unwrap_or_default()
    }

    fn repeating(&self) -> bool {
        self.queue.get(self.shots.len()).is_some_and(|q| q.1)
    }

    fn place(&self) -> String {
        let first = Mode::ALL.len();
        let n = self.shots.len() + 1;
        if self.repeating() { format!("Повтор {} из 2", n - first) } else { format!("Проверка {n} из {first}") }
    }

    fn head(&self) -> (&'static str, Color32, String, String) {
        use theme::icon;
        match self.step {
            Step::Closed | Step::Intro => {
                let sub = if self.full { "Первый шаг полного подбора, займёт 3–4 минуты" } else { "Займёт 3–4 минуты" };
                (icon::TV, PINK, "Проверка видео YouTube".into(), sub.into())
            }
            Step::Switch => (icon::REFRESH, CYAN, self.place(), "Готовлю движок".into()),
            Step::Watch => (icon::TV, PINK, self.place(), "Смотрите видео в браузере".into()),
            Step::Ask => (icon::HELP, YELLOW, self.place(), "Как играло видео?".into()),
            Step::Offer => (icon::HELP, YELLOW, "Один из режимов оказался лучше".into(), "Сравним ещё раз, чтобы исключить совпадение".into()),
            Step::Back => (icon::REFRESH, CYAN, "Возвращаю обычные настройки".into(), "Это займёт пару секунд".into()),
            Step::Done => {
                let v = vtest::verdict(&self.shots);
                let shaky = vtest::shaky(&self.shots, v);
                let (title, mut sub) = vtest::verdict_text(v);
                if shaky {
                    sub = "Часть сравнения ненадёжна, вывод может быть ошибочным. Лучше проверить ещё раз".into();
                }
                let (glyph, color) = match v {
                    _ if shaky => (icon::INFO, CYAN),
                    Verdict::Fine if !vtest::warnings(&self.shots).is_empty() => (icon::INFO, YELLOW),
                    Verdict::Twice(_) | Verdict::Fine => (icon::CHECK, GREEN),
                    Verdict::NoHelp => (icon::WARNING, ORANGE),
                    _ => (icon::INFO, CYAN),
                };
                (glyph, color, title, sub)
            }
        }
    }

    pub(super) fn report(&self) -> Vec<String> {
        let link = format!("https://youtu.be/{}", self.id);
        let mut out = vtest::report_lines(&self.shots, self.share.then_some(link.as_str()), !self.own);
        if !out.is_empty() {
            out.insert(0, format!("Время: {}", self.when));
        }
        out
    }
}

fn result_line(ui: &mut egui::Ui, first: bool, s: &Shot) {
    if !first {
        line(ui);
    }
    let color = match s.answer {
        Answer::Good => GREEN,
        Answer::Slow => YELLOW,
        Answer::Bad => RED,
        Answer::Unsure => Color32::from_gray(175),
    };
    theme::row(ui, 50.0, |ui| {
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            ui.label(RichText::new(s.answer.label()).color(color).size(13.0));
            ui.add_space(10.0);
            ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                let name = format!("{}{}", vtest::mode_label(s.mode), if s.repeat { " · повтор" } else { "" });
                let doubts = s.doubts();
                let mut sub = format!("{} МБ за {} с", vtest::mb(s.snap.total()), s.snap.secs);
                if s.snap.failed() > 0 {
                    sub.push_str(&format!(" · не открылось: {}", s.snap.failed()));
                }
                if s.snap.bare() > 0 {
                    sub.push_str(&format!(" · без обхода: {}", s.snap.bare()));
                }
                if !doubts.is_empty() {
                    sub.push_str(&format!(" · ненадёжно: {}", doubts.join(", ")));
                }
                two_lines(ui, 40.0, (&name, egui::FontId::proportional(14.0), Color32::from_gray(235)), &sub, 1);
            });
        });
    });
}

impl App {
    pub(super) fn video_busy(&self) -> bool {
        !matches!(self.video.step, Step::Closed | Step::Intro | Step::Done)
    }

    pub(super) fn video_open(&mut self, full: bool) {
        self.video.full = full;
        self.video.error = None;
        self.video.jump = true;
        self.video.go(Step::Intro);
    }

    pub(super) fn video_abort(&mut self) {
        if let Some(p) = self.paths.as_ref().filter(|_| self.video_busy()) {
            let _ = problem::send(p, &Order::Video { token: problem::new_token(), mode: None });
            self.video.go(Step::Closed);
        }
    }

    pub(super) fn video_start(&mut self) {
        let link = self.video.link.trim().to_string();
        let id = if link.is_empty() { Some(vtest::DEFAULT_VIDEO.to_string()) } else { vtest::video_id(&link) };
        let Some(id) = id else {
            self.video.error = Some("Это не похоже на ссылку на видео YouTube. Пример: https://youtu.be/aqz-KE-bpKQ".into());
            return;
        };
        if self.busy || self.problem_busy() || self.warp_blocks_checks(super::AfterWarp::Video) {
            return;
        }
        let st = &mut self.video;
        st.own = id != vtest::DEFAULT_VIDEO;
        st.id = id;
        st.shots.clear();
        st.cancelled = false;
        st.queue = Mode::ALL.iter().map(|m| (*m, false)).collect();
        st.when = crate::log::now_stamp();
        self.video_mode();
    }

    fn video_mode(&mut self) {
        let Some(&(mode, _)) = self.video.queue.get(self.video.shots.len()) else {
            let offer = !self.video.shots.iter().any(|s| s.repeat) && vtest::candidate(&self.video.shots).is_some();
            if offer {
                self.video.go(Step::Offer);
            } else {
                self.video_end(false);
            }
            return;
        };
        self.video_send(Some(mode), Step::Switch);
    }

    fn video_send(&mut self, mode: Option<Mode>, next: Step) {
        let Some(p) = self.paths.clone() else { return };
        vtest::forget(&p);
        self.video.token = problem::new_token();
        self.video.error = None;
        self.video.snap = Snap::default();
        match problem::send(&p, &Order::Video { token: self.video.token.clone(), mode }) {
            Ok(()) => self.video.go(next),
            Err(e) => self.video_fail(&format!("Не удалось передать команду движку: {e}")),
        }
    }

    fn video_end(&mut self, cancelled: bool) {
        self.video.cancelled = cancelled;
        self.video_send(None, Step::Back);
    }

    fn video_fail(&mut self, text: &str) {
        if let Some(p) = &self.paths {
            let _ = problem::send(p, &Order::Video { token: problem::new_token(), mode: None });
            vtest::forget(p);
        }
        self.video.shots.clear();
        self.video.error = Some(text.into());
        self.video.go(Step::Intro);
    }

    pub(super) fn video_poll(&mut self, ctx: &egui::Context) {
        if !matches!(self.video.step, Step::Switch | Step::Watch | Step::Back) {
            return;
        }
        ctx.request_repaint_after(Duration::from_millis(500));
        if self.video.polled.is_some_and(|t| t.elapsed() < Duration::from_millis(500)) {
            return;
        }
        self.video.polled = Some(Instant::now());
        let Some(p) = self.paths.clone() else { return };
        let waited = self.video.waited();
        let found = vtest::read(&p, &self.video.token);
        match (self.video.step, found) {
            (Step::Switch | Step::Back, Some((s, _))) if s.state == "no" => {
                self.video_fail("Проверка видео работает только с движком тестовой сборки. Выключите и снова включите защиту");
            }
            (Step::Switch, Some((s, _))) if s.state == "on" => {
                let url = vtest::video_url(&self.video.id, self.video.shots.len());
                ctx.open_url(egui::OpenUrl::new_tab(url));
                self.video.go(Step::Watch);
            }
            (Step::Switch, _) if waited > SWITCH => {
                if let Some(p) = &self.paths {
                    problem::drop_order(p);
                }
                self.video_fail("Движок не переключил режим. Выключите и снова включите защиту");
            }
            (Step::Watch, Some((s, age))) if age < STALE => {
                self.video.snap = s;
                if waited >= Duration::from_secs(vtest::WATCH) {
                    self.video.go(Step::Ask);
                    ctx.send_viewport_cmd(egui::ViewportCommand::RequestUserAttention(egui::UserAttentionType::Critical));
                }
            }
            (Step::Watch, _) if waited > STALE => self.video_fail("Движок перестал отвечать, проверка остановлена. Проверьте, включена ли защита"),
            (Step::Back, found) => {
                let off = found.is_some_and(|(s, _)| s.state == "off");
                if off || waited > SWITCH {
                    vtest::forget(&p);
                    self.video_finished(ctx, off);
                }
            }
            _ => {}
        }
    }

    fn video_finished(&mut self, ctx: &egui::Context, off: bool) {
        if self.video.cancelled {
            self.video.shots.clear();
            self.video.go(Step::Intro);
        } else {
            self.video.go(Step::Done);
        }
        if !off {
            self.video.error = Some("Движок не ответил. Если проверка ещё идёт, обычные настройки вернутся сами в течение 10 минут".into());
            return;
        }
        if self.video.full && !self.video.cancelled {
            self.video.full = false;
            self.start_full_report(ctx);
        }
    }

    fn video_report(&mut self, ctx: &egui::Context) {
        let (isp, city) = settings::report_place();
        let blank = |s: String| if s.trim().is_empty() { "(впишите сами)".to_string() } else { s };
        let when = crate::log::now_stamp();
        let mut out = vec![
            "Отчёт HolyZapret: проверка видео YouTube".to_string(),
            format!("HolyZapret: {}, тестовая сборка", env!("CARGO_PKG_VERSION")),
            format!("Windows: {}", crate::core::report::windows_name()),
            format!("Провайдер: {}", blank(isp)),
            format!("Город: {}", blank(city)),
            format!("Приём: {}, QUIC: {}, видео YouTube: {}", ray::tcp_experiment(), settings::ray_quic(), ray::video_label(&settings::ray_video())),
            String::new(),
        ];
        out.extend(self.video.report());
        let text = out.join("\n") + "\n";
        self.spawn(ctx, move |_, tx| match crate::core::report::save(&text, &when) {
            Ok(path) => {
                notify(tx, Lvl::Ok, format!("Отчёт сохранён на рабочий стол: {}", path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()));
                crate::core::report::reveal(&path);
            }
            Err(e) => notify(tx, Lvl::Err, format!("Не удалось сохранить отчёт: {e}")),
        });
    }

    pub(super) fn video_card(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        if self.video.step == Step::Closed {
            return;
        }
        let mut act = None;
        let (glyph, color, title, sub) = self.video.head();
        let jump = std::mem::take(&mut self.video.jump);
        theme::card(ui, |ui| {
            let top = ui.cursor().min;
            theme::row(ui, 36.0, |ui| {
                ui.spacing_mut().item_spacing.x = 10.0;
                ui.label(RichText::new(glyph).font(theme::icon_font(18.0)).color(color));
                two_lines(ui, 36.0, (&title, theme::semibold(15.0), Color32::WHITE), &sub, 1);
            });
            if jump {
                ui.scroll_to_rect(egui::Rect::from_min_size(top - Vec2::new(0.0, 20.0), Vec2::new(10.0, 10.0)), Some(egui::Align::Min));
            }
            ui.add_space(4.0);
            line(ui);
            ui.add_space(8.0);
            match self.video.step {
                Step::Closed => {}
                Step::Intro => self.video_intro(ui, &mut act),
                Step::Switch | Step::Back => {
                    ui.spinner();
                }
                Step::Watch => self.video_watch(ui),
                Step::Ask => {
                    explain(ui, "Сначала закройте вкладку с этим видео, потом выберите ответ. Если проверка не последняя, после ответа видео откроется снова.");
                    ui.add_space(10.0);
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing = Vec2::new(10.0, 8.0);
                        for a in Answer::ALL {
                            if theme::button(ui, a.label()).clicked() {
                                act = Some(Act::Answer(a));
                            }
                        }
                    });
                }
                Step::Offer => {
                    explain(ui, "Видео откроется ещё два раза: с обычными настройками и с тем режимом, который был лучше. Это займёт около полутора минут.");
                    ui.add_space(10.0);
                    theme::row(ui, 38.0, |ui| {
                        if ui.add(theme::Primary("Сравнить ещё раз".into())).clicked() {
                            act = Some(Act::Repeat);
                        }
                        if theme::button(ui, "Не повторять").clicked() {
                            act = Some(Act::Finish);
                        }
                    });
                }
                Step::Done => self.video_done(ui, &mut act),
            }
            if matches!(self.video.step, Step::Switch | Step::Watch | Step::Ask) {
                ui.add_space(10.0);
                theme::row(ui, 34.0, |ui| {
                    if theme::button(ui, "Остановить проверку").clicked() {
                        act = Some(Act::Cancel);
                    }
                });
            }
        });
        ui.add_space(2.0);
        match act {
            Some(Act::Start) => self.video_start(),
            Some(Act::Skip) => {
                self.video.shots.clear();
                self.video.full = false;
                self.video.go(Step::Closed);
                self.start_full_report(ctx);
            }
            Some(Act::Continue) => {
                self.video.full = false;
                self.start_full_report(ctx);
            }
            Some(Act::Cancel) => self.video_end(true),
            Some(Act::Close) => self.video.go(Step::Closed),
            Some(Act::Again) => self.video_open(false),
            Some(Act::Answer(answer)) => {
                if let Some(&(mode, repeat)) = self.video.queue.get(self.video.shots.len()) {
                    let snap = std::mem::take(&mut self.video.snap);
                    self.video.shots.push(Shot { mode, answer, repeat, snap });
                }
                self.video_mode();
            }
            Some(Act::Repeat) => {
                if let Some(m) = vtest::candidate(&self.video.shots) {
                    self.video.queue.extend([(Mode::Now, true), (m, true)]);
                }
                self.video_mode();
            }
            Some(Act::Finish) => self.video_end(false),
            Some(Act::Report) => self.video_report(ctx),
            Some(Act::Protect) => self.install_general(ctx),
            None => {}
        }
    }

    fn video_error(&self, ui: &mut egui::Ui) {
        if let Some(e) = &self.video.error {
            ui.add_space(4.0);
            theme::soft_note(ui, RED, e, None);
        }
    }

    fn video_intro(&mut self, ui: &mut egui::Ui, act: &mut Option<Act>) {
        self.home.refresh(self.paths.as_ref());
        let on = self.home.running();
        if !on {
            if theme::soft_note(ui, YELLOW, "Для проверки нужна включённая защита", Some(("Включить защиту", !self.busy))) {
                *act = Some(Act::Protect);
            }
            ui.add_space(6.0);
        }
        explain(
            ui,
            "Лаунчер по очереди включит 4 режима и каждый раз откроет видео в браузере. Смотрите его 35 секунд, затем вернитесь сюда и нажмите ответ. Откройте браузер заранее, закройте другие вкладки YouTube и не сворачивайте лаунчер. После проверки настройки вернутся.",
        );
        ui.add_space(8.0);
        let width = ui.available_width().min(460.0);
        if ui.add(egui::TextEdit::singleline(&mut self.video.link).hint_text("Ссылка на видео, которое не грузится").desired_width(width)).changed() {
            self.video.error = None;
        }
        if self.video.link.trim().is_empty() {
            ui.label(muted("Если ссылки нет, откроется мультфильм Big Buck Bunny"));
        } else {
            ui.checkbox(&mut self.video.share, "Добавить ссылку в отчёт");
        }
        self.video_error(ui);
        ui.add_space(8.0);
        let free = !self.busy && !self.picker.running() && !self.rules.running() && !self.problem_busy();
        theme::row(ui, 38.0, |ui| {
            if ui.add_enabled(on && free, theme::Primary("Начать проверку".into())).clicked() {
                *act = Some(Act::Start);
            }
            if self.video.full && ui.add_enabled(free, theme::GlassButton::new("Пропустить видео")).clicked() {
                *act = Some(Act::Skip);
            }
            if theme::button(ui, "Закрыть").clicked() {
                *act = Some(Act::Close);
            }
        });
    }

    fn video_watch(&self, ui: &mut egui::Ui) {
        let secs = self.video.waited().as_secs().min(vtest::WATCH);
        ui.label(strong(&format!("Осталось {} с", vtest::WATCH - secs)));
        explain(ui, "Если видео не началось, нажмите на него. Рекламу пропустите, качество не меняйте. Когда время выйдет, вернитесь сюда.");
        ui.add_space(8.0);
        ui.add(egui::ProgressBar::new(secs as f32 / vtest::WATCH as f32).desired_height(8.0).fill(PINK));
    }

    fn video_done(&mut self, ui: &mut egui::Ui, act: &mut Option<Act>) {
        for (i, s) in self.video.shots.iter().enumerate() {
            result_line(ui, i == 0, s);
        }
        for w in vtest::warnings(&self.video.shots) {
            ui.add_space(4.0);
            theme::soft_note(ui, YELLOW, w, None);
        }
        self.video_error(ui);
        ui.add_space(8.0);
        let picking = self.picker.running();
        if picking {
            ui.label(muted("Теперь идёт подбор. Эти результаты попадут в общий отчёт, можно отойти от компьютера"));
            return;
        }
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = Vec2::new(10.0, 8.0);
            if self.video.full && ui.add_enabled(!self.busy, theme::Primary("Перейти к подбору".into())).clicked() {
                *act = Some(Act::Continue);
            }
            if !self.video.full && ui.add_enabled(!self.busy, theme::Primary("Сохранить отчёт".into())).clicked() {
                *act = Some(Act::Report);
            }
            if theme::button(ui, "Проверить ещё раз").clicked() {
                *act = Some(Act::Again);
            }
            if theme::button(ui, "Закрыть").clicked() {
                *act = Some(Act::Close);
            }
        });
    }
}
