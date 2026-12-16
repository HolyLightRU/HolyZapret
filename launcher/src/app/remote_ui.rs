use super::App;
use super::phone_tab::muted;
use super::spot_ui::{hidden_qr, hidden_text};
use crate::core::remote::{self, Check, Reach, Saved, Upnp};
use crate::core::tgproxy::control::human;
use crate::log::Lvl;
use crate::theme::{self, GREEN, RED, YELLOW};
use eframe::egui::{self, Color32, RichText};

const GRAY: Color32 = Color32::from_gray(170);

#[derive(Default)]
pub struct RemoteState {
    saved: Option<Saved>,
    port: String,
    host: String,
    folds: [bool; 3],
}

enum Act {
    Toggle(bool),
    Proto(bool),
    Site(String),
    Copy(String),
    NewKey,
    Save,
    Recheck,
}

fn tile(ui: &mut egui::Ui, caption: &str, value: &str, color: Color32, tip: &str) {
    egui::Frame::new().fill(Color32::from_white_alpha(8)).corner_radius(12).inner_margin(egui::Margin::symmetric(12, 9)).show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.spacing_mut().item_spacing.y = 2.0;
        ui.add(egui::Label::new(muted(caption).size(12.5)).truncate());
        ui.add(egui::Label::new(RichText::new(value).font(theme::semibold(14.5)).color(color)).truncate().show_tooltip_when_elided(false));
    })
    .response
    .on_hover_text(tip);
}

fn address_state(c: &Check, reached: bool) -> (&'static str, Color32, &'static str) {
    if c.reach == Reach::Outside {
        return ("доступен · проверено", GREEN, "Лаунчер подключился к себе снаружи через WARP: адрес и порт открыты");
    }
    if c.reach == Reach::Closed {
        return ("снаружи не отвечает", RED, "Лаунчер постучался к себе снаружи через WARP и не дождался ответа: порт на роутере закрыт или адрес серый");
    }
    if reached && c.grey() != Some(true) {
        return ("доступен · проверено", GREEN, "Устройство из интернета уже подключилось с верным ключом, значит, адрес и порт открыты");
    }
    match (c.done, c.grey()) {
        (false, _) => ("проверяется", GRAY, "Сравниваю внешний адрес с тем, что сообщает роутер"),
        (true, Some(false)) => ("белый", GREEN, "Провайдер пускает входящие соединения к вашему адресу"),
        (true, Some(true)) => ("серый", RED, "Провайдер раздаёт один адрес многим абонентам (CGNAT) и не пускает входящие соединения"),
        (true, None) if c.warp => ("не узнать при WARP", YELLOW, "WARP в режиме «весь трафик» скрывает настоящий адрес. Отключите его и нажмите «Проверить снова»"),
        (true, None) => ("не удалось проверить", YELLOW, "Роутер не сообщил свой адрес. Если в договоре с провайдером есть «белый» или «статический» адрес, всё в порядке"),
    }
}

fn port_state(c: &Check, port: u16, reached: bool) -> (String, &'static str, Color32) {
    let name = format!("Порт {port} на роутере");
    if c.via_warp {
        return (name, "проверяю через WARP…", GRAY);
    }
    match c.reach {
        Reach::Outside => return (name, "открыт · проверено", GREEN),
        Reach::Inside => return (name, "открыт · проверено изнутри", GREEN),
        Reach::Closed if !reached => return (name, "закрыт", RED),
        _ => {}
    }
    match &c.upnp {
        Upnp::Failed(_) | Upnp::NoRouter if reached => (format!("Порт {port} на роутере"), "открыт", GREEN),
        Upnp::Looking => (format!("Порт {port} на роутере"), "проверяется", GRAY),
        Upnp::Mapped => (format!("Порт {port} на роутере"), "открыт сам (UPnP)", GREEN),
        Upnp::Failed(_) | Upnp::NoRouter => (format!("Порт {port} на роутере"), "откройте вручную", YELLOW),
    }
}

impl App {
    pub(super) fn remote_card(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        if self.remote.saved.is_none() {
            let s = remote::load();
            self.remote.port = s.port.to_string();
            self.remote.host = s.host.clone();
            self.remote.saved = Some(s);
        }
        let Some(saved) = self.remote.saved.clone() else { return };
        let snap = remote::snapshot();
        if snap.is_some() {
            ctx.request_repaint_after(std::time::Duration::from_secs(1));
        }
        let protected = self.status.as_ref().is_some_and(|s| s.engine_running);
        let mut act = None;
        theme::card(ui, |ui| {
            let state = match &snap {
                Some(s) if s.active > 0 => (format!("работает · соединений {}", s.active), GREEN),
                Some(s) if s.check.grey() == Some(true) => ("адрес серый".to_string(), RED),
                Some(_) => ("работает".to_string(), GREEN),
                None => ("выключен".to_string(), GRAY),
            };
            ui.horizontal(|ui| {
                theme::emblem(ui, snap.is_some(), theme::icon::GLOBE, 46.0);
                ui.add_space(6.0);
                ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing.y = 3.0;
                    ui.horizontal(|ui| {
                        ui.label(RichText::new("Доступ из интернета").font(theme::semibold(15.0)).strong().color(Color32::WHITE));
                        ui.add_space(4.0);
                        theme::chip(ui, &state.0, state.1);
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            let mut v = snap.is_some();
                            if theme::toggle(ui, &mut v).changed() {
                                act = Some(Act::Toggle(v));
                            }
                        });
                    });
                    ui.add(egui::Label::new(muted("Телефон вне дома ходит через ваш компьютер")).truncate().show_tooltip_when_elided(false));
                });
            })
            .response
            .on_hover_text(format!(
                "{} С мобильного интернета или чужого Wi-Fi телефон подключается к вашему компьютеру по зашифрованному каналу с ключом и получает обход HolyZapret. Нужен «белый» адрес у провайдера и открытый порт на роутере. Работает, пока открыт лаунчер.",
                if saved.vless { format!("VLESS Reality: для провайдера соединение выглядит как заход на {}.", saved.reality.sni) } else { "Shadowsocks 2022.".to_string() }
            ));
            let Some(s) = &snap else { return };
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                let mut idx = saved.vless as usize;
                if theme::segmented(ui, &["Shadowsocks 2022".to_string(), "VLESS Reality".to_string()], &mut idx) {
                    act = Some(Act::Proto(idx == 1));
                }
                ui.add_space(6.0);
                let tip = if saved.vless {
                    format!("Для фильтра соединение выглядит как заход на {}: кто постучится без ключа, получит настоящий сайт. Самый живучий вариант", saved.reality.sni)
                } else {
                    "Быстрый и простой. Если с мобильного перестанет подключаться, попробуйте VLESS Reality".to_string()
                };
                ui.add(egui::Label::new(muted(if saved.vless { format!("маскировка под {}", saved.reality.sni) } else { "шифрование с ключом".to_string() }).size(12.5)).truncate()).on_hover_text(tip);
            });
            let address = Some(saved.host.trim().to_string()).filter(|h| !h.is_empty()).or_else(|| s.check.public.map(|ip| ip.to_string()));
            ui.add_space(10.0);
            ui.columns(3, |c| {
                let reached = s.devices.iter().any(|d| crate::core::lanproxy::public(&d.ip));
                let (a, ac, at) = address_state(&s.check, reached);
                tile(&mut c[0], "Адрес", a, ac, at);
                let (pc, pv, pcol) = port_state(&s.check, s.port, reached);
                let tip = match (s.check.reach, &s.check.upnp) {
                    (Reach::Outside, _) => "Лаунчер подключился к себе через WARP, то есть как настоящий телефон из интернета".to_string(),
                    (Reach::Inside, _) => "Лаунчер подключился к своему внешнему адресу и попал обратно к себе: правило на роутере работает. Окончательно доступ снаружи подтвердит телефон".to_string(),
                    (Reach::Closed, _) => "Через WARP до порта достучаться не удалось. Проверьте правило на роутере и адрес компьютера в нём".to_string(),
                    _ => match &s.check.upnp {
                    Upnp::Failed(e) => format!("Роутер не открыл порт сам: {e}. Откройте его вручную, см. ниже"),
                    Upnp::NoRouter => "Роутер не ответил по UPnP: обычно эта функция выключена в его настройках. Откройте порт вручную, см. ниже".to_string(),
                    _ => "Лаунчер открывает порт на роутере сам и закрывает при выходе".to_string(),
                    },
                };
                tile(&mut c[1], &pc, pv, pcol, &tip);
                let mut tip = format!("Подключений всего {}, отклонено {}", s.total, s.refused);
                for (why, n) in s.reasons.iter().take(6) {
                    tip.push_str(&format!("\n· {why}: {n}"));
                }
                tile(&mut c[2], "С включения", &format!("↓ {} · ↑ {}", human(s.down), human(s.up)), Color32::WHITE, &tip);
            });
            ui.add_space(10.0);
            match &address {
                Some(addr) => {
                    let link = remote::link(&saved, addr);
                    ui.horizontal_top(|ui| {
                        hidden_qr(ui, &link, 138.0);
                        ui.add_space(14.0);
                        ui.vertical(|ui| {
                            ui.add(egui::Label::new(muted("Отсканируйте в v2rayNG, Hiddify или Happ: плюс → «Сканировать QR-код». Ссылка — это ключ: не отправляйте её посторонним. QR и ссылка видны, пока на них наведена мышь")).wrap());
                            ui.add_space(6.0);
                            hidden_text(ui, &link);
                            ui.add_space(6.0);
                            ui.horizontal(|ui| {
                                if theme::button(ui, "Скопировать ссылку").clicked() {
                                    act = Some(Act::Copy(link.clone()));
                                }
                                if theme::button(ui, "Новый ключ").on_hover_text("Старая ссылка перестанет работать на всех телефонах").clicked() {
                                    act = Some(Act::NewKey);
                                }
                            });
                        });
                    });
                }
                None if !s.check.done => {
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.label(muted("Узнаю внешний адрес…"));
                    });
                }
                None => {
                    theme::soft_note(ui, YELLOW, "Внешний адрес не удалось узнать. Впишите его или свой домен в «Дополнительно», и появится ссылка для телефона", None);
                }
            }
            if s.whitelisted {
                ui.add_space(6.0);
                let who = if s.active > 0 { "у одного из телефонов" } else { "у телефона" };
                theme::soft_note(ui, YELLOW, &format!("Похоже, {who} режим белых списков на мобильном интернете: оператор пропускает соединение, но обрывает данные к адресам не из своего списка. Тут не поможет ни один протокол. Через Wi-Fi или когда белые списки выключат, доступ заработает"), None);
            }
            if s.check.grey() == Some(true) {
                ui.add_space(6.0);
                theme::soft_note(ui, RED, "Адрес «серый»: провайдер не пускает входящие соединения, и телефон снаружи не подключится. Попросите у провайдера белый адрес — обычно это недорогая услуга", None);
            }
            if !protected {
                ui.add_space(6.0);
                theme::soft_note(ui, YELLOW, "Защита сейчас выключена: телефон получит интернет через компьютер, но без обхода", None);
            }
            if !s.last_error.is_empty() {
                ui.add_space(4.0);
                ui.add(egui::Label::new(muted(format!("Последняя ошибка: {}", s.last_error)).size(12.5)).truncate());
            }
            ui.add_space(4.0);
            theme::fold_row(ui, false, &format!("Устройства · {}", s.devices.len()), &mut self.remote.folds[0]);
            if self.remote.folds[0] {
                if s.devices.is_empty() {
                    ui.label(muted("Пока никто не подключался").size(12.5));
                }
                for d in s.devices.iter().take(8) {
                    let ago = d.last.elapsed().as_secs();
                    let when = if d.open > 0 { "сейчас подключено".to_string() } else if ago < 60 { "меньше минуты назад".into() } else { format!("{} мин назад", ago / 60) };
                    ui.add(egui::Label::new(muted(format!("{} · {when} · получено {}", d.ip, human(d.down))).size(12.5)).truncate());
                }
                ui.add_space(4.0);
            }
            theme::fold_row(ui, false, "Порт не открылся сам? Как открыть вручную", &mut self.remote.folds[1]);
            if self.remote.folds[1] {
                let me = crate::core::lanproxy::lan_ip().map(|i| i.to_string()).unwrap_or_else(|| "адрес компьютера".into());
                let router = remote::router_ip().map_or_else(|| "обычно http://192.168.0.1 или http://192.168.1.1".to_string(), |ip| format!("http://{ip}"));
                for (n, t) in [
                    format!("Откройте настройки роутера в браузере: {router}. Логин и пароль обычно на наклейке снизу"),
                    "Найдите «Переадресация портов», «Port forwarding», «Virtual Server» или «Виртуальные серверы» (часто в разделе NAT)".to_string(),
                    format!("Добавьте правило: протокол TCP и UDP (или «оба», «все»), внешний и внутренний порт {}, адрес компьютера {me}", s.port),
                    "Или включите в роутере UPnP и нажмите «Проверить снова» в «Дополнительно» — лаунчер откроет порт сам. Если установлен Cloudflare WARP, «Проверить снова» ненадолго включит его в режиме прокси, постучится к вам снаружи и вернёт как было".to_string(),
                ]
                .iter()
                .enumerate()
                {
                    ui.add(egui::Label::new(muted(format!("{}. {t}", n + 1)).size(12.5)).wrap());
                }
                ui.add_space(4.0);
            }
            theme::fold_row(ui, false, "Дополнительно: порт, адрес для ссылки", &mut self.remote.folds[2]);
            if self.remote.folds[2] {
                theme::row(ui, 36.0, |ui| {
                    theme::row_label(ui, "Порт", 120.0);
                    ui.add(egui::TextEdit::singleline(&mut self.remote.port).desired_width(72.0));
                });
                if saved.vless {
                    theme::row(ui, 36.0, |ui| {
                        theme::row_label(ui, "Сайт для маскировки", 120.0);
                        egui::ComboBox::from_id_salt("remote_site").selected_text(&saved.reality.sni).width(200.0).show_ui(ui, |ui| {
                            for site in remote::SITES {
                                if ui.selectable_label(saved.reality.sni == site, site).clicked() {
                                    act = Some(Act::Site(site.to_string()));
                                }
                            }
                        })
                        .response
                        .on_hover_text("Имя сайта видит фильтр провайдера. Российские сайты вроде vk.ru и max.ru вызывают меньше подозрений. После смены отсканируйте QR заново");
                    });
                }
                theme::row(ui, 36.0, |ui| {
                    theme::row_label(ui, "Адрес или домен", 120.0);
                    ui.add(egui::TextEdit::singleline(&mut self.remote.host).hint_text("определяется сам").desired_width(200.0));
                    if theme::button(ui, "Сохранить").clicked() {
                        act = Some(Act::Save);
                    }
                    if theme::button(ui, "Проверить снова").clicked() {
                        act = Some(Act::Recheck);
                    }
                });
            }
        });
        match act {
            Some(Act::Toggle(on)) => {
                let mut s = saved;
                s.enabled = on;
                remote::save(&s);
                self.remote.saved = Some(s.clone());
                if on {
                    let ctx2 = ctx.clone();
                    self.spawn(ctx, move |_, tx| {
                        match remote::start(&s) {
                            Ok(()) => super::notify(tx, Lvl::Ok, format!("Доступ из интернета включён, порт {}", s.port)),
                            Err(e) => super::notify(tx, Lvl::Err, format!("Доступ из интернета не включился: {e}")),
                        }
                        ctx2.request_repaint();
                    });
                } else {
                    self.spawn(ctx, |_, tx| {
                        let text = if remote::stop() {
                            "Доступ из интернета выключен, порт на роутере закрыт"
                        } else {
                            "Доступ из интернета выключен, компьютер больше не принимает подключения. Правило на роутере, добавленное вручную, осталось: если доступ больше не нужен, удалите его"
                        };
                        super::notify(tx, Lvl::Info, text);
                    });
                }
            }
            Some(Act::Copy(link)) => {
                ctx.copy_text(link);
                self.toast(ctx, Lvl::Ok, "Ссылка скопирована. Это ключ: не отправляйте её посторонним");
            }
            Some(Act::Proto(v)) => {
                let mut s = saved;
                s.vless = v;
                self.remote_apply(ctx, s, if v { "Включён VLESS Reality: отсканируйте новый QR на телефоне" } else { "Включён Shadowsocks 2022: отсканируйте новый QR на телефоне" });
            }
            Some(Act::Site(site)) => {
                let mut s = saved;
                s.reality.sni = site;
                self.remote_apply(ctx, s, "Сайт для маскировки сменён: отсканируйте новый QR на телефоне");
            }
            Some(Act::NewKey) => {
                let mut s = saved;
                s.key = remote::new_key();
                s.reality = remote::new_reality(&s.reality.sni);
                self.remote_apply(ctx, s, "Новый ключ готов, старая ссылка больше не работает");
            }
            Some(Act::Save) => {
                let port = self.remote.port.trim().parse::<u16>().ok().filter(|p| *p >= 1024);
                let host = self.remote.host.trim().to_string();
                match port {
                    None => self.toast(ctx, Lvl::Err, "Порт должен быть числом от 1024 до 65535"),
                    Some(_) if !host.is_empty() && !remote::valid_host(&host) => self.toast(ctx, Lvl::Err, "Адрес должен быть IP-адресом или доменом, например home.duckdns.org"),
                    Some(p) => {
                        let mut s = saved;
                        s.port = p;
                        s.host = host;
                        self.remote_apply(ctx, s, "Настройки доступа из интернета сохранены");
                    }
                }
            }
            Some(Act::Recheck) => remote::recheck(),
            None => {}
        }
    }

    fn remote_apply(&mut self, ctx: &egui::Context, s: Saved, done: &'static str) {
        remote::save(&s);
        self.remote.saved = Some(s.clone());
        if !remote::running() {
            self.toast(ctx, Lvl::Ok, done);
            return;
        }
        self.spawn(ctx, move |_, tx| match remote::start(&s) {
            Ok(()) => super::notify(tx, Lvl::Ok, done),
            Err(e) => super::notify(tx, Lvl::Err, format!("Доступ из интернета не включился: {e}")),
        });
    }
}
