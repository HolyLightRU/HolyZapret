use super::App;
use super::home_ray::stat;
use crate::core::hosts::Trouble;
use crate::core::settings;
use crate::core::stream::check::{self, Miss, Server};
use crate::core::stream::meter::{Bar, Cause, kbit_for};
use crate::core::stream::{self, Live, Snapshot, Summary, lasted, number, rate_text};
use crate::theme::{self, GREEN, ORANGE, PINK, YELLOW};
use eframe::egui::{self, Color32, CornerRadius, RichText, Sense, Vec2};

const GRAY: Color32 = Color32::from_gray(175);
const HEAD: f32 = 46.0;
const LINE: f32 = 36.0;
const CHART: f32 = 76.0;

enum Act {
    Check,
    Cancel,
    Rate(u32),
    Fix,
    Hide(bool),
}

fn muted(text: impl Into<String>) -> RichText {
    RichText::new(text.into()).color(GRAY).size(13.0)
}

fn thin(ui: &egui::Ui, y: f32) {
    ui.painter().hline(ui.max_rect().x_range(), y, egui::Stroke::new(1.0, Color32::from_white_alpha(12)));
}

fn head(ui: &mut egui::Ui, on: bool, title: &str, chip: Option<(&str, Color32)>, sub: &str, right: impl FnOnce(&mut egui::Ui)) {
    theme::row(ui, HEAD, |ui| {
        theme::emblem(ui, on, theme::icon::STREAM, HEAD);
        ui.add_space(6.0);
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            right(ui);
            ui.with_layout(egui::Layout::top_down(egui::Align::Min), |ui| {
                ui.add_space(2.0);
                ui.spacing_mut().item_spacing.y = 2.0;
                theme::row(ui, 23.0, |ui| {
                    ui.label(RichText::new(title).font(theme::semibold(15.0)).strong().color(Color32::WHITE));
                    if let Some((text, color)) = chip {
                        theme::chip(ui, text, color);
                    }
                });
                ui.add(egui::Label::new(muted(sub)).truncate());
            });
        });
    });
}

fn rate_row(ui: &mut egui::Ui, s: &Snapshot, rate: u32, note: &str) -> Option<Act> {
    let mut act = None;
    theme::row(ui, 34.0, |ui| {
        if let Some(k) = s.kbit {
            ui.label(RichText::new(format!("Битрейт {} Мбит/с", rate_text(k))).color(Color32::from_gray(232)).size(13.5));
            ui.label(muted("из настроек OBS"));
        } else {
            ui.label(RichText::new(format!("Битрейт в {}, Мбит/с", s.app)).size(13.5));
            ui.add_space(2.0);
            let names = check::RATES.map(|r| r.to_string());
            let mut idx = check::RATES.iter().position(|r| *r * 1000 == rate).unwrap_or(1);
            if theme::segmented(ui, &names, &mut idx) {
                act = Some(Act::Rate(check::RATES[idx]));
            }
        }
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            ui.add(egui::Label::new(muted(note)).truncate());
        });
    });
    act
}

fn cost(kbit: u32) -> String {
    let secs = check::MAX_SERVERS as f64 * (check::SECS + 1.0);
    let mb = kbit as f64 / 1000.0 * check::SECS / 8.0 * check::MAX_SERVERS as f64;
    format!("около {secs:.0} с и {mb:.0} МБ")
}

fn server_line(ui: &mut egui::Ui, i: usize, s: &Server, kbit: u32, tag: Option<(&str, Color32)>, first: bool) {
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(ui.available_width(), LINE), Sense::hover());
    if !first {
        thin(ui, rect.top());
    }
    let p = ui.painter();
    let y = rect.center().y;
    let font = egui::FontId::proportional(13.5);
    let answered = !matches!(s.result, Some(Err(Miss::Hello | Miss::Connect)));
    let text = if answered { Color32::from_gray(232) } else { GRAY };
    p.text(egui::pos2(rect.left(), y), egui::Align2::LEFT_CENTER, format!("Сервер {}", i + 1), font.clone(), text);
    p.text(egui::pos2(rect.left() + 92.0, y), egui::Align2::LEFT_CENTER, format!("{} мс", s.rtt), font.clone(), GRAY);
    let bar = egui::Rect::from_min_max(egui::pos2(rect.left() + 150.0, y - 4.0), egui::pos2(rect.right() - 204.0, y + 4.0));
    p.rect_filled(bar, CornerRadius::same(4), Color32::from_white_alpha(12));
    let (value, color) = match &s.result {
        Some(Ok(v)) => {
            let full = bar.with_max_x(bar.left() + bar.width() * (v.mbit * 1000.0 / kbit.max(1) as f32).clamp(0.03, 1.0));
            p.rect_filled(full, CornerRadius::same(4), if v.holds { GREEN } else { ORANGE }.gamma_multiply(0.85));
            (format!("{} Мбит/с", number(v.mbit as f64)), Color32::from_gray(232))
        }
        Some(Err(Miss::Cut)) => ("обрывает".into(), ORANGE),
        Some(Err(_)) => ("не ответил".into(), GRAY),
        None if tag.is_some() => (String::new(), GRAY),
        None => ("ждёт".into(), GRAY),
    };
    p.text(egui::pos2(rect.right() - 190.0, y), egui::Align2::LEFT_CENTER, value, font, color);
    if let Some((tag, color)) = tag {
        theme::paint_pill(p, egui::pos2(rect.right(), y), tag, color);
    }
    let mut tip = format!("Адрес {}", s.ip);
    if let Some(Ok(v)) = &s.result {
        tip.push_str(&format!(", отставание {} с", number(v.lag as f64)));
        if let Some(l) = v.loss {
            tip.push_str(&format!(", потери {}%", number(l as f64)));
        }
    }
    resp.on_hover_text(tip);
}

fn after(l: &Summary) -> String {
    let speed = l.mbit.map(|m| format!(", {} Мбит/с", number(m))).unwrap_or_default();
    let breaks = if l.breaks.is_empty() { "без обрывов".into() } else { format!("обрывов {}", l.breaks.len()) };
    format!("Прошлый эфир: {}{speed}, {breaks}", lasted(l.secs))
}

fn idle(ui: &mut egui::Ui, s: &Snapshot, rate: u32) -> Option<Act> {
    let mut act = None;
    let sub = match (&s.last, s.denied) {
        (_, true) => "Без прав администратора стрим не видно".to_string(),
        (Some(l), _) => after(l),
        _ => format!("{} открыт, эфир ещё не начат", s.app),
    };
    head(ui, false, "Стрим", None, &sub, |ui| {
        if ui.add(theme::Primary("Проверить перед стримом".into())).on_hover_text("Отправит на серверы YouTube случайные данные с вашим битрейтом и посмотрит, до какого они доходят без задержек. Ключ трансляции не нужен").clicked() {
            act = Some(Act::Check);
        }
    });
    ui.add_space(4.0);
    rate_row(ui, s, rate, &cost(rate)).or(act)
}

fn checking(ui: &mut egui::Ui, s: &Snapshot) -> Option<Act> {
    let mut act = None;
    head(ui, true, "Проверка перед стримом", None, &s.check.stage, |ui| {
        if theme::button(ui, "Отмена").clicked() {
            act = Some(Act::Cancel);
        }
        ui.add_space(4.0);
        ui.add(egui::Spinner::new().size(18.0).color(PINK));
    });
    if !s.check.servers.is_empty() {
        ui.add_space(2.0);
        ui.spacing_mut().item_spacing.y = 0.0;
        let now = s.check.servers.iter().position(|x| x.result.is_none());
        for (i, x) in s.check.servers.iter().enumerate() {
            server_line(ui, i, x, s.check.kbit, (now == Some(i)).then_some(("проверяю", PINK)), i == 0);
        }
    }
    act
}

fn outcome(s: &Snapshot, rate: u32, answered: bool, holds: bool) -> ((&'static str, Color32), String) {
    if rate != s.check.kbit {
        return (("битрейт изменился", YELLOW), format!("Проверяли {} Мбит/с, нажмите «Проверить снова»", rate_text(s.check.kbit)));
    }
    let chip = match (answered, holds) {
        (_, true) => ("готово к эфиру", GREEN),
        (true, _) => ("битрейт великоват", ORANGE),
        _ => ("не получилось", YELLOW),
    };
    let sub = match (&s.check.error, s.pinned, s.trouble) {
        (Some(_), ..) => "Стрим сейчас, скорее всего, не запустится".to_string(),
        (_, Some(_), None) => format!("{} сам подключится к выбранному серверу", s.app),
        _ => format!("{} выберет сервер сам", s.app),
    };
    (chip, sub)
}

fn hosts_trouble(t: Trouble, app: &str) -> (String, bool) {
    match t {
        Trouble::Unreadable => (format!("Windows не может прочитать файл hosts, поэтому {app} выберет сервер сам"), true),
        Trouble::Ignored => (format!("Запись в файле hosts не подействовала, поэтому {app} выберет сервер сам"), false),
    }
}

fn checked(ui: &mut egui::Ui, s: &Snapshot, rate: u32) -> Option<Act> {
    let mut act = None;
    let best = s.check.servers.first().filter(|x| matches!(x.result, Some(Ok(_))));
    let holds = best.is_some_and(Server::holds);
    let steered = s.pinned.is_some() && s.trouble.is_none();
    let (chip, sub) = outcome(s, rate, best.is_some(), holds);
    head(ui, holds && rate == s.check.kbit, "Стрим", Some(chip), &sub, |ui| {
        if theme::button(ui, "Проверить снова").clicked() {
            act = Some(Act::Check);
        }
    });
    if let Some(e) = &s.check.error {
        ui.add_space(4.0);
        theme::soft_note(ui, YELLOW, e, None);
    } else {
        ui.add_space(2.0);
        ui.scope(|ui| {
            ui.spacing_mut().item_spacing.y = 0.0;
            for (i, x) in s.check.servers.iter().enumerate() {
                let tag = match &x.result {
                    _ if steered && s.pinned == Some(x.ip) => Some(("выбран", PINK)),
                    Some(Ok(v)) if !v.holds => Some(("не держит", GRAY)),
                    _ => None,
                };
                server_line(ui, i, x, s.check.kbit, tag, i == 0);
            }
        });
        if let Some(b) = best.filter(|_| !holds) {
            theme::soft_note(ui, ORANGE, &format!("Ни один сервер не держит {} Мбит/с. Поставьте в {} битрейт {}, тогда кадры не будут пропадать", rate_text(s.check.kbit), s.app, kbit_for(b.mbit() as f64)), None);
        }
    }
    if let Some(t) = s.trouble {
        let (text, fix) = hosts_trouble(t, s.app);
        if theme::soft_note(ui, YELLOW, &text, fix.then_some((if s.fixing { "Исправляю…" } else { "Исправить" }, !s.fixing))) {
            act = Some(Act::Fix);
        }
    }
    if let Some(e) = &s.pin_error {
        theme::soft_note(ui, YELLOW, &format!("Закрепить сервер не получилось: {e}. {} выберет сервер сам", s.app), None);
    }
    let y = ui.cursor().top();
    thin(ui, y);
    ui.add_space(4.0);
    let at = s.check.done_at.as_ref().map(|t| format!("проверено в {t}")).unwrap_or_default();
    rate_row(ui, s, rate, &at).or(act)
}

fn chart(ui: &mut egui::Ui, bars: &[Bar], usual: Option<f64>) {
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(ui.available_width(), CHART), Sense::hover());
    let p = ui.painter();
    let n = stream::meter::BARS;
    let top = bars.iter().map(|b| b.mbit).fold(usual.unwrap_or(0.0) as f32, f32::max).max(0.1) * 1.08;
    let slot = rect.width() / n as f32;
    let gap = (slot * 0.22).clamp(2.0, 5.0);
    let radius = ((slot - gap) / 2.0).min(7.0);
    let mut tip = None;
    for k in 0..n {
        let x = rect.left() + k as f32 * slot;
        let tube = egui::Rect::from_min_max(egui::pos2(x + gap / 2.0, rect.top()), egui::pos2(x + slot - gap / 2.0, rect.bottom()));
        let b = (k + bars.len()).checked_sub(n).and_then(|i| bars.get(i));
        let here = b.is_some() && resp.hover_pos().is_some_and(|pos| pos.x >= x && pos.x < x + slot);
        p.rect_filled(tube, CornerRadius::same(radius as u8), Color32::from_white_alpha(if here { 12 } else { 5 }));
        let Some(b) = b else { continue };
        let h = (b.mbit / top * rect.height()).max(radius * 2.0).min(rect.height());
        let color = if b.bad { ORANGE } else { PINK }.gamma_multiply(if here { 0.92 } else { 0.78 });
        p.rect_filled(tube.with_min_y(rect.bottom() - h), CornerRadius::same(radius as u8), color);
        if here {
            let when = if k + 1 == n { "Эта минута".to_string() } else { format!("{} мин назад", n - 1 - k) };
            tip = Some(format!("{when}: {} Мбит/с{}", number(b.mbit as f64), if b.bad { ", были трудности" } else { "" }));
        }
    }
    if let Some(t) = tip {
        resp.on_hover_text(t);
    }
}

pub(super) fn trouble(l: &Live, app: &str) -> Option<String> {
    let place = if l.youtube { "YouTube" } else { "сервера стрима" };
    let bitrate = l.advice.map(|k| format!(" Поставьте в {app} битрейт {k}.")).unwrap_or_default();
    let next = l.next.map(|n| format!(" Если стрим прервётся, {app} подключится к серверу {n}.")).unwrap_or_default();
    Some(match l.cause? {
        Cause::Road | Cause::Server if l.local => format!("WARP или VPN не успевает передавать стрим.{bitrate}"),
        Cause::Road if l.loss.is_some_and(|x| x >= 0.3) => format!("Пакеты теряются по дороге до {place}, компьютер ни при чём.{bitrate}{next}"),
        Cause::Road => format!("Интернет не успевает отдавать стрим: канал может занимать что-то ещё, например загрузка на этом компьютере.{bitrate}{next}"),
        Cause::Server => {
            let who = if l.youtube { "YouTube" } else { "Сервер стрима" };
            let help = if next.is_empty() { " Обычно помогает другой сервер.".to_string() } else { next };
            format!("{who} не успевает принимать данные, интернет и компьютер ни при чём.{help}")
        }
        Cause::Computer => format!("{app} отдаёт меньше обычного, а интернет свободен. Если картинка движется, посмотрите в {app} нагрузку на процессор и видеокарту."),
    })
}

fn numbers(l: &Live, roomy: bool) -> [(String, String, String, Color32); 4] {
    let dash = || "—".to_string();
    let short = matches!(l.cause, Some(Cause::Road | Cause::Server));
    let speed = l.speed.filter(|_| l.connected);
    let of = match (l.cause, l.usual) {
        (Some(_), Some(u)) => format!("из {} Мбит/с", number(u)),
        _ => "Мбит/с".into(),
    };
    let loss = l.loss.filter(|_| l.connected);
    let color = match loss {
        Some(x) if x < 0.5 => GREEN,
        Some(x) if x < 1.5 => YELLOW,
        Some(_) => ORANGE,
        None => Color32::WHITE,
    };
    let minute = l.breaks.last().map(|s| format!("на {}-й минуте", s / 60 + 1));
    [
        (if !roomy { "Доходит" } else if l.youtube { "Доходит до YouTube" } else { "Доходит до сервера" }.into(), speed.map_or_else(dash, number), of, if short { ORANGE } else { Color32::WHITE }),
        ("Потери".into(), loss.map_or_else(dash, |x| format!("{}%", number(x))), if l.local { "не видно через VPN" } else { "по дороге" }.into(), color),
        ("Отклик".into(), l.rtt.filter(|_| l.connected).map_or_else(dash, |r| r.to_string()), l.server.map_or("мс".into(), |n| format!("мс, сервер {n}")), Color32::WHITE),
        ("Обрывы".into(), l.breaks.len().to_string(), minute.unwrap_or_else(|| "за эфир".into()), if l.breaks.is_empty() { Color32::WHITE } else { YELLOW }),
    ]
}

fn on_air(ui: &mut egui::Ui, s: &Snapshot, l: &Live, hide: bool) -> Option<Act> {
    let mut act = None;
    let chip = match (l.connected, l.cause) {
        (false, _) => ("жду подключения", YELLOW),
        (_, None) => ("сеть держит битрейт", GREEN),
        (_, Some(Cause::Road)) => ("сеть не успевает", ORANGE),
        (_, Some(Cause::Server)) if l.local => ("сеть не успевает", ORANGE),
        (_, Some(Cause::Server)) => ("сервер не успевает", ORANGE),
        (_, Some(Cause::Computer)) => ("битрейт просел", YELLOW),
    };
    let sub = if l.connected {
        format!("В эфире {}", lasted(l.secs))
    } else {
        let to = l.next.map(|n| format!(" к серверу {n}")).unwrap_or_default();
        format!("Соединение закрылось. Если эфир не закончен, {} подключится снова{to}", s.app)
    };
    head(ui, l.connected, if l.youtube { "Стрим на YouTube" } else { "Стрим" }, Some(chip), &sub, |_| {});
    ui.add_space(4.0);
    let gap = 32.0;
    let items = numbers(l, ui.available_width() > 600.0);
    let rects = ui.scope(|ui| {
        ui.spacing_mut().item_spacing.x = gap;
        ui.columns(items.len(), |c| {
            items.iter().zip(c.iter_mut()).map(|((label, value, sub, color), u)| {
                stat(u, label, value, sub, *color, 26.0);
                u.min_rect()
            }).collect::<Vec<_>>()
        })
    });
    for pair in rects.inner.windows(2) {
        ui.painter().vline(pair[0].right() + gap / 2.0, pair[0].top() + 2.0..=pair[0].bottom() - 2.0, egui::Stroke::new(1.0, Color32::from_white_alpha(14)));
    }
    ui.add_space(2.0);
    let y = ui.cursor().top();
    thin(ui, y);
    ui.add_space(8.0);
    chart(ui, &l.bars, l.usual);
    if let Some(t) = trouble(l, s.app).filter(|_| l.connected) {
        theme::soft_note(ui, if l.cause == Some(Cause::Computer) { YELLOW } else { ORANGE }, &t, None);
    }
    theme::row(ui, 30.0, |ui| {
        let (r, _) = ui.allocate_exact_size(Vec2::splat(18.0), Sense::hover());
        theme::paint_icon(ui.painter(), r.center(), if hide { theme::icon::EYE_OFF } else { theme::icon::EYE }, 16.0, GRAY);
        ui.label(RichText::new(if hide { "Зрители не видят это окно" } else { "Зрители видят это окно" }).size(13.5));
        let mut v = hide;
        if theme::toggle(ui, &mut v).on_hover_text("Пока идёт эфир, окно лаунчера не попадает в захват экрана: там видны ваш адрес и сайты, которые вы открываете").changed() {
            act = Some(Act::Hide(v));
        }
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            ui.add(egui::Label::new(muted("обновления и уведомления ждут")).truncate());
        });
    });
    act
}

fn body(ui: &mut egui::Ui, s: &Snapshot, rate: u32, hide: bool) -> Option<Act> {
    match &s.live {
        Some(l) => on_air(ui, s, l, hide),
        None if s.check.running => checking(ui, s),
        None if s.check.done_at.is_some() => checked(ui, s, rate),
        None => idle(ui, s, rate),
    }
}

impl App {
    pub(super) fn stream_card(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let Some(s) = stream::snapshot() else { return };
        ctx.request_repaint_after(std::time::Duration::from_secs(1));
        let rate = s.kbit.unwrap_or(settings::stream_rate() * 1000);
        let act = theme::card(ui, |ui| body(ui, &s, rate, settings::stream_hide()));
        ui.add_space(2.0);
        match act {
            Some(Act::Check) => {
                let protected = self.status.as_ref().is_some_and(|s| s.engine_running);
                stream::start_check(rate, protected);
            }
            Some(Act::Cancel) => stream::cancel_check(),
            Some(Act::Fix) => stream::fix_hosts(),
            Some(Act::Rate(r)) => settings::set_stream_rate(r),
            Some(Act::Hide(v)) => settings::set_stream_hide(v),
            None => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn live(cause: Option<Cause>) -> Live {
        Live {
            youtube: true,
            connected: true,
            secs: 6000,
            speed: Some(5.2),
            usual: Some(8.1),
            loss: Some(2.4),
            rtt: Some(118),
            local: false,
            breaks: vec![2270],
            cause,
            advice: Some(4500),
            bars: vec![],
            server: Some(1),
            next: Some(2),
        }
    }

    #[test]
    fn every_trouble_is_explained_in_plain_words() {
        let say = |l: &Live| trouble(l, "OBS");
        assert_eq!(say(&live(None)), None);
        let road = say(&live(Some(Cause::Road))).unwrap();
        assert_eq!(road, "Пакеты теряются по дороге до YouTube, компьютер ни при чём. Поставьте в OBS битрейт 4500. Если стрим прервётся, OBS подключится к серверу 2.");
        let busy = say(&Live { loss: Some(0.1), next: None, ..live(Some(Cause::Road)) }).unwrap();
        assert!(busy.starts_with("Интернет не успевает") && busy.ends_with("битрейт 4500."));
        let server = say(&Live { next: None, advice: None, ..live(Some(Cause::Server)) }).unwrap();
        assert!(server.starts_with("YouTube не успевает") && server.ends_with("другой сервер."));
        let tunnel = say(&Live { local: true, loss: None, ..live(Some(Cause::Server)) }).unwrap();
        assert!(tunnel.starts_with("WARP или VPN"));
        assert!(say(&live(Some(Cause::Computer))).unwrap().starts_with("OBS отдаёт меньше обычного"));
        for text in [road, busy, server, tunnel] {
            assert!(!text.contains("  ") && text.ends_with('.'), "{text}");
        }
    }

    #[test]
    fn numbers_follow_the_state() {
        let n = numbers(&live(Some(Cause::Road)), true);
        assert_eq!(n.each_ref().map(|x| x.1.as_str()), ["5,2", "2,4%", "118", "1"]);
        assert_eq!((n[0].2.as_str(), n[2].2.as_str(), n[3].2.as_str()), ("из 8,1 Мбит/с", "мс, сервер 1", "на 38-й минуте"));
        assert_eq!((n[0].3, n[1].3), (ORANGE, ORANGE));
        let calm = numbers(&Live { cause: None, loss: Some(0.1), breaks: vec![], ..live(None) }, false);
        assert_eq!((calm[0].2.as_str(), calm[1].3, calm[3].2.as_str()), ("Мбит/с", GREEN, "за эфир"));
        let gone = numbers(&Live { connected: false, ..live(None) }, true);
        assert_eq!(gone.each_ref().map(|x| x.1.as_str()), ["—", "—", "—", "1"]);
    }

    #[test]
    fn card_promises_the_server_only_when_the_record_works() {
        let ip = [64, 233, 164, 1].into();
        let s = Snapshot {
            app: "OBS",
            denied: false,
            check: stream::Check { kbit: 20000, done_at: Some("22:00".into()), ..Default::default() },
            pinned: Some(ip),
            pin_error: None,
            trouble: None,
            fixing: false,
            kbit: Some(20000),
            last: None,
            live: None,
        };
        let say = |s: &Snapshot, rate| outcome(s, rate, true, true);
        assert_eq!(say(&s, 20000).0.0, "готово к эфиру");
        assert_eq!(say(&s, 20000).1, "OBS сам подключится к выбранному серверу");
        assert_eq!(say(&Snapshot { trouble: Some(Trouble::Unreadable), ..s.clone() }, 20000).1, "OBS выберет сервер сам");
        assert_eq!(say(&Snapshot { pinned: None, ..s.clone() }, 20000).1, "OBS выберет сервер сам");
        let changed = say(&s, 6800);
        assert_eq!((changed.0.0, changed.1.as_str()), ("битрейт изменился", "Проверяли 20 Мбит/с, нажмите «Проверить снова»"));
        assert_eq!(hosts_trouble(Trouble::Unreadable, "OBS"), ("Windows не может прочитать файл hosts, поэтому OBS выберет сервер сам".into(), true));
        assert!(!hosts_trouble(Trouble::Ignored, "OBS").1, "права тут ни при чём");
    }

    #[test]
    fn cost_of_the_check_is_told_in_advance() {
        assert_eq!([6000, 8000, 20000].map(cost), ["около 30 с и 18 МБ", "около 30 с и 24 МБ", "около 30 с и 60 МБ"]);
        let l = Summary { app: "OBS", secs: 6000, mbit: Some(7.94), loss: Some(0.2), breaks: vec![2270] };
        assert_eq!(after(&l), "Прошлый эфир: 1 ч 40 мин, 7,9 Мбит/с, обрывов 1");
    }
}
