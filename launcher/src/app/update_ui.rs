use super::{App, Msg, Tab, notify, result_msg};
use crate::core::fetch::Progress;
use crate::core::tgproxy::control::human;
use crate::core::selfupdate::{self, Leave, Release};
use crate::core::{ray, service, settings};
use crate::log::Lvl;
use crate::theme::{self, CYAN, PINK, RED, YELLOW};
use eframe::egui::{self, Color32, CornerRadius, RichText};
use std::sync::Arc;

#[derive(Default)]
pub enum Back {
    #[default]
    No,
    Looking,
    Failed(String),
    Offer(Release),
}

#[derive(Default)]
pub struct UpdateUi {
    pub back: Back,
    pub enable: bool,
    pub target: String,
    pub open: bool,
    pub dismissed: Option<String>,
    pub running: bool,
    pub stage: String,
    pub error: Option<String>,
    pub progress: Arc<Progress>,
}

impl UpdateUi {
    pub fn status(&self) -> Option<String> {
        if !self.running {
            return None;
        }
        let (done, total) = self.progress.get();
        Some(if total > 0 && done < total {
            format!("Скачано {} из {}", human(done), human(total))
        } else {
            format!("{}…", self.stage)
        })
    }
}

pub(super) fn test_mark(ui: &mut egui::Ui) {
    egui::Frame::new().fill(YELLOW.gamma_multiply(0.17)).corner_radius(CornerRadius::same(10)).inner_margin(egui::Margin::symmetric(8, 1)).show(ui, |ui| {
        ui.label(RichText::new("тестовая").color(YELLOW).size(11.5));
    });
}

pub(super) fn window() -> egui::Frame {
    egui::Frame::new()
        .fill(Color32::from_rgba_unmultiplied(26, 22, 32, 250))
        .stroke(egui::Stroke::new(1.0, Color32::from_white_alpha(28)))
        .corner_radius(CornerRadius::same(14))
        .inner_margin(egui::Margin::same(20))
}

pub(super) fn heading(ui: &mut egui::Ui, text: &str) {
    ui.label(RichText::new(text).font(theme::semibold(17.0)).strong());
}

pub(super) fn body(ui: &mut egui::Ui, text: &str) {
    ui.add(egui::Label::new(RichText::new(text).color(Color32::from_gray(190))).wrap());
}

fn failure(ui: &mut egui::Ui, text: &str) {
    ui.add_space(6.0);
    ui.add(egui::Label::new(RichText::new(format!("Не получилось: {text}")).color(RED).size(12.5)).wrap());
}

pub(super) fn buttons(ui: &mut egui::Ui, add: impl FnOnce(&mut egui::Ui)) {
    let size = egui::vec2(ui.available_width(), 38.0);
    ui.allocate_ui_with_layout(size, egui::Layout::right_to_left(egui::Align::Center), add);
}

fn work(ui: &mut egui::Ui, u: &UpdateUi) {
    let (done, total) = u.progress.get();
    ui.label(RichText::new(format!("{}…", u.stage)).color(Color32::from_gray(200)));
    ui.add_space(6.0);
    if total > 0 && done < total {
        bar(ui, done as f32 / total as f32);
        ui.add_space(2.0);
        ui.label(RichText::new(format!("Скачано {} из {}", human(done), human(total))).color(Color32::from_gray(160)).size(12.5));
    } else {
        ui.horizontal(|ui| {
            ui.spinner();
            ui.label(RichText::new("Это займёт несколько секунд").color(Color32::from_gray(160)).size(12.5));
        });
    }
}

fn bar(ui: &mut egui::Ui, frac: f32) {
    let (rect, _) = ui.allocate_exact_size(egui::vec2(ui.available_width(), 8.0), egui::Sense::hover());
    ui.painter().rect_filled(rect, CornerRadius::same(4), Color32::from_white_alpha(18));
    if frac > 0.005 {
        let fill = egui::Rect::from_min_size(rect.min, egui::vec2(rect.width() * frac.clamp(0.0, 1.0), rect.height()));
        theme::gradient_rect(ui.painter(), fill, 4.0, PINK, CYAN);
    }
}

fn newer(p: &crate::core::paths::Paths, rel: &selfupdate::Release) -> bool {
    !crate::core::LOCAL_BUILD && !selfupdate::is_source(&p.root) && crate::core::update::local_version(p).is_some_and(|l| selfupdate::is_newer(&l, &rel.version))
}

fn engine_free(p: &crate::core::paths::Paths) -> bool {
    let s = service::status(p);
    let only_service = s.active_strategy().is_some() && s.foreign_engines.is_empty();
    !s.engine_running || only_service
}

fn install_quietly(p: &crate::core::paths::Paths, rel: &selfupdate::Release, tx: &std::sync::mpsc::Sender<Msg>) -> anyhow::Result<()> {
    let bytes = selfupdate::download(rel, None)?;
    let paused = service::pause_ours(p);
    let r = selfupdate::install(p, rel, &bytes);
    if let Some(paused) = paused {
        if let Err(e) = service::resume(p, paused) {
            notify(tx, Lvl::Err, format!("Служба после автообновления: {e}"));
        }
    }
    let sum = r?;
    notify(tx, Lvl::Ok, format!("Автообновление: {sum}"));
    let exe = std::env::current_exe().ok().filter(|_| sum.self_replaced);
    match exe {
        Some(exe) => {
            let dir = exe.parent().map(std::path::Path::to_path_buf).unwrap_or_default();
            std::process::Command::new(&exe)
                .args([crate::core::unpack::REOPEN_ARG, crate::core::unpack::UPDATED_ARG, crate::core::autostart::TRAY_ARG])
                .current_dir(dir)
                .spawn()?;
            crate::tray::exit()
        }
        None => {
            let _ = tx.send(Msg::Updated);
            crate::tray::inform("HolyZapret обновлён", &format!("Установлена версия {}", rel.version));
            Ok(())
        }
    }
}

pub(super) fn update_loop(
    p: crate::core::paths::Paths,
    auto: Arc<std::sync::atomic::AtomicBool>,
    ui_busy: Arc<std::sync::atomic::AtomicBool>,
    tx: std::sync::mpsc::Sender<Msg>,
    ctx: egui::Context,
) {
    use std::sync::atomic::Ordering;
    use std::time::{Duration, Instant};
    const EVERY: Duration = Duration::from_secs(6 * 3600);
    const IDLE: u64 = 10 * 60;
    const RETRY: Duration = Duration::from_secs(3600);
    let mut checked: Option<(Instant, bool)> = None;
    let mut found: Option<Release> = None;
    let mut wait_until: Option<Instant> = None;
    loop {
        let test = settings::test_updates();
        if checked.is_none_or(|(t, c)| c != test || t.elapsed() > EVERY) {
            if checked.is_some_and(|(_, c)| c != test) {
                found = None;
            }
            checked = Some((Instant::now(), test));
            let r = selfupdate::latest(test);
            if let Ok(rel) = &r {
                found = Some(rel.clone());
            }
            let _ = tx.send(Msg::Version(test, r.map_err(|e| e.to_string())));
            ctx.request_repaint();
        }
        let fresh = found.as_ref().filter(|r| newer(&p, r) && settings::test_updates() == test);
        if let Some(rel) = fresh {
            if !crate::tray::window_visible() && !crate::core::stream::on_air() && crate::core::settings::notified_version().as_deref() != Some(rel.version.as_str()) {
                crate::core::settings::set_notified_version(&rel.version);
                let text = if auto.load(Ordering::Relaxed) {
                    "Обновлю сам, когда компьютером не будут пользоваться"
                } else {
                    "Откройте лаунчер, чтобы обновиться"
                };
                let kind = if selfupdate::is_test(&rel.version) { "тестовая " } else { "" };
                crate::tray::inform(&format!("Вышла {kind}HolyZapret {}", rel.version), text);
            }
        }
        let ready = fresh.is_some()
            && auto.load(Ordering::Relaxed)
            && !crate::tray::window_visible()
            && !ui_busy.load(Ordering::Relaxed)
            && !crate::core::stream::on_air()
            && wait_until.is_none_or(|t| Instant::now() >= t)
            && crate::core::health::idle_secs() >= IDLE;
        if let Some(rel) = fresh.filter(|_| ready).cloned() {
            if engine_free(&p) && settings::test_updates() == test && crate::tray::claim() {
                if let Err(e) = install_quietly(&p, &rel, &tx) {
                    notify(&tx, Lvl::Err, format!("Автообновление не удалось: {e}"));
                    wait_until = Some(Instant::now() + RETRY);
                }
                crate::tray::release();
                ctx.request_repaint();
            }
        }
        std::thread::sleep(Duration::from_secs(60));
    }
}

impl App {
    pub(super) fn open_update(&mut self) {
        self.update.open = true;
        if !self.update.running {
            self.update.error = None;
        }
    }

    pub(super) fn run_update(&mut self, ctx: &egui::Context) {
        let Some(rel) = self.remote_release.clone() else {
            self.check_version(ctx);
            return;
        };
        self.start_install(ctx, rel, false);
    }

    fn start_install(&mut self, ctx: &egui::Context, rel: Release, back: bool) {
        if self.update.running || self.busy {
            return;
        }
        if self.paths.as_ref().is_some_and(|p| selfupdate::is_source(&p.root)) {
            self.update.error = Some("лаунчер запущен из папки с исходным кодом, её обновлять нельзя".into());
            self.update.open = true;
            return;
        }
        let only_service = self.status.as_ref().is_some_and(|s| s.active_strategy().is_some() && s.foreign_engines.is_empty());
        if self.status.as_ref().is_some_and(|s| s.engine_running) && !only_service {
            self.update.error = Some("Сначала остановите подбор или другой обход: движок держит файлы, которые нужно обновить".into());
            self.update.open = true;
            return;
        }
        let progress = self.update.progress.clone();
        progress.reset();
        self.update.running = true;
        self.update.open = true;
        self.update.error = None;
        self.update.target = rel.version.clone();
        self.update.stage = format!("Скачиваю {}", rel.version);
        let exe = std::env::current_exe().ok();
        self.spawn(ctx, move |p, tx| {
            let bytes = match selfupdate::download(&rel, Some(&progress)) {
                Ok(b) => b,
                Err(e) => {
                    let _ = tx.send(Msg::UpdateFailed(e.to_string()));
                    return;
                }
            };
            if back {
                let _ = tx.send(Msg::UpdateStage("Проверяю настройки".into()));
                let fits = selfupdate::with_unpacked(&bytes, |root| ray::fitting_args(p, &root.join("bin").join(ray::EXE)).map(|_| ()));
                if let Err(e) = fits {
                    let _ = tx.send(Msg::UpdateFailed(format!("{e}. Ничего не изменилось")));
                    return;
                }
            }
            let _ = tx.send(Msg::UpdateStage("Устанавливаю".into()));
            let paused = service::pause_ours(p);
            let r = selfupdate::install(p, &rel, &bytes);
            if let Some(paused) = paused {
                let resumed = if back { service::resume_fitting(p, paused) } else { service::resume(p, paused) };
                result_msg(tx, resumed, "Служба после обновления");
            }
            if back && r.is_ok() {
                settings::set_seen_version(&rel.version);
                settings::forget_refresh();
            }
            match r {
                Ok(sum) => {
                    notify(tx, Lvl::Ok, sum.to_string());
                    let release_exe = p.root.join("HolyZapret Launcher.exe");
                    let exe = match exe {
                        Some(_) if crate::core::TEST_BUILD && !sum.self_replaced && release_exe.is_file() => Some(release_exe),
                        e if sum.self_replaced => e,
                        _ => None,
                    };
                    match exe {
                        Some(exe) => {
                            let _ = tx.send(Msg::Restart(exe));
                        }
                        None => {
                            let _ = tx.send(Msg::Updated);
                        }
                    }
                }
                Err(e) => {
                    let _ = tx.send(Msg::UpdateFailed(e.to_string()));
                }
            }
        });
    }

    pub(super) fn restart_into(&mut self, ctx: &egui::Context, exe: std::path::PathBuf) {
        let dir = exe.parent().map(std::path::Path::to_path_buf).unwrap_or_default();
        match std::process::Command::new(&exe).arg(crate::core::unpack::REOPEN_ARG).current_dir(dir).spawn() {
            Ok(_) => crate::tray::exit(),
            Err(e) => {
                self.update.running = false;
                self.update.open = false;
                self.update.back = Back::No;
                self.local_version = self.paths.as_ref().and_then(crate::core::update::local_version);
                self.toast(ctx, Lvl::Err, format!("Обновление установлено, но лаунчер не перезапустился: {e}. Закройте и откройте его вручную"));
            }
        }
    }

    pub(super) fn ask_test_channel(&mut self, ctx: &egui::Context, on: bool) {
        if on {
            self.update.enable = true;
        } else {
            self.set_test_channel(ctx, false);
        }
    }

    fn set_test_channel(&mut self, ctx: &egui::Context, on: bool) {
        settings::set_test_updates(on);
        self.test_updates = on;
        self.remote_version = None;
        self.remote_release = None;
        self.version_error = None;
        self.update.dismissed = None;
        self.update.error = None;
        self.update.open = false;
        let test = self.local_version.as_deref().is_some_and(selfupdate::is_test);
        self.update.back = if !on && test { Back::Looking } else { Back::No };
        self.check_version(ctx);
    }

    pub(super) fn left_test_channel(&mut self, found: Result<&Release, &String>) {
        if !matches!(self.update.back, Back::Looking) {
            return;
        }
        let local = self.local_version.clone().unwrap_or_default();
        self.update.back = match found {
            Err(e) => Back::Failed(e.clone()),
            Ok(rel) => match selfupdate::after_test_channel(&local, &rel.version) {
                Leave::Back => Back::Offer(rel.clone()),
                Leave::Update => {
                    self.update.open = true;
                    Back::No
                }
                Leave::Stay => Back::No,
            },
        };
    }

    fn draw_enable(&mut self, ctx: &egui::Context) {
        let (mut yes, mut no) = (false, false);
        let modal = egui::Modal::new(egui::Id::NULL.with("test_channel")).frame(window()).show(ctx, |ui| {
            ui.set_width(440.0);
            heading(ui, "Получать тестовые версии?");
            ui.add_space(4.0);
            body(
                ui,
                "В них новое появляется раньше, но что-то может работать хуже или сломаться. Если найдёте ошибку, пришлите отчёт. Переключатель можно выключить в любой момент: лаунчер сразу предложит поставить последнюю обычную версию.",
            );
            ui.add_space(14.0);
            buttons(ui, |ui| {
                yes = ui.add(theme::Primary("Включить".into())).clicked();
                no = theme::button(ui, "Отмена").clicked();
            });
        });
        if yes {
            self.set_test_channel(ctx, true);
        }
        if yes || no || super::modal_close(ctx, &modal) {
            self.update.enable = false;
        }
    }

    fn draw_back(&mut self, ctx: &egui::Context) {
        if self.update.running && !self.update.open {
            return;
        }
        ctx.request_repaint_after(std::time::Duration::from_millis(250));
        let local = self.local_version.clone().unwrap_or_else(|| "?".into());
        let free = !self.busy && !self.video_busy();
        let (mut stay, mut hide, mut retry, mut go) = (false, false, false, None);
        let u = &self.update;
        let modal = egui::Modal::new(egui::Id::NULL.with("update_back")).frame(window()).show(ctx, |ui| {
            ui.set_width(440.0);
            match &u.back {
                Back::Offer(rel) if u.running => {
                    heading(ui, &format!("Возвращаюсь на HolyZapret {}", rel.version));
                    ui.add_space(4.0);
                    work(ui, u);
                }
                Back::Offer(rel) => {
                    let v = &rel.version;
                    heading(ui, &format!("Установить обычную версию {v}?"));
                    ui.add_space(4.0);
                    body(
                        ui,
                        &format!(
                            "Тестовые версии больше приходить не будут. Сейчас установлена {local}. Можно сразу вернуться на {v}: списки, правила и настройки сохранятся, но того, чего в {v} ещё нет, не будет. Защита остановится на несколько секунд, а лаунчер сам перезапустится."
                        ),
                    );
                    ui.add_space(6.0);
                    body(ui, "Если остаться, обновление придёт со следующим обычным релизом.");
                }
                Back::Failed(_) => {
                    heading(ui, "Не удалось проверить обычную версию");
                    ui.add_space(4.0);
                    body(ui, "Тестовые версии больше приходить не будут, а установленная останется до следующего обычного релиза. Проверьте интернет и попробуйте ещё раз.");
                }
                _ => {
                    heading(ui, "Тестовые версии выключены");
                    ui.add_space(4.0);
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.label(RichText::new("Ищу последнюю обычную версию…").color(Color32::from_gray(190)));
                    });
                }
            }
            if let Some(e) = &u.error {
                failure(ui, e);
            } else if let Back::Failed(e) = &u.back {
                failure(ui, e);
            }
            ui.add_space(14.0);
            buttons(ui, |ui| {
                if u.running {
                    hide = theme::button(ui, "Скрыть").on_hover_text("Установка продолжится, ход виден в «Настройках»").clicked();
                    return;
                }
                match &u.back {
                    Back::Offer(rel) => {
                        let label = if u.error.is_some() { "Повторить".to_string() } else { format!("Установить {}", rel.version) };
                        ui.add_enabled_ui(free, |ui| {
                            if ui.add(theme::Primary(label)).clicked() {
                                go = Some(rel.clone());
                            }
                        });
                        stay = theme::button(ui, "Остаться на тестовой").clicked();
                    }
                    Back::Failed(_) => {
                        retry = ui.add(theme::Primary("Повторить".into())).clicked();
                        stay = theme::button(ui, "Закрыть").clicked();
                    }
                    _ => stay = theme::button(ui, "Закрыть").clicked(),
                }
            });
        });
        let closed = super::modal_close(ctx, &modal);
        if let Some(rel) = go {
            self.start_install(ctx, rel, true);
        } else if retry {
            self.set_test_channel(ctx, false);
        } else if hide {
            self.update.open = false;
        } else if (stay || closed) && !self.update.running {
            self.update.back = Back::No;
            self.update.open = false;
            self.update.error = None;
        }
    }

    pub(super) fn draw_update(&mut self, ctx: &egui::Context) {
        if self.whats_new.is_some() && !self.update.running {
            return;
        }
        if self.update.enable {
            self.draw_enable(ctx);
            return;
        }
        if !matches!(self.update.back, Back::No) {
            self.draw_back(ctx);
            return;
        }
        let available = self.update_available().filter(|_| self.paths.is_some());
        if let Some(v) = &available {
            let quiet = self.busy || self.picker.running || self.tab == Tab::Wizard || self.confirm.is_some() || self.unpack.is_some() || self.share.open;
            if !crate::core::LOCAL_BUILD && !self.update.open && !self.update.running && self.update.dismissed.as_ref() != Some(v) && !quiet {
                self.update.open = true;
            }
        }
        if !self.update.open {
            return;
        }
        let Some(v) = self.update.running.then(|| self.update.target.clone()).or(available) else {
            self.update.open = false;
            return;
        };
        if self.update.running {
            ctx.request_repaint_after(std::time::Duration::from_millis(250));
        }
        let local = self.local_version.clone().unwrap_or_else(|| "?".into());
        let test = selfupdate::is_test(&v);
        let (mut go, mut later, mut hide, mut notes) = (false, false, false, false);
        let u = &self.update;
        let modal = egui::Modal::new(egui::Id::NULL.with("update")).frame(window()).show(ctx, |ui| {
            ui.set_width(440.0);
            ui.horizontal(|ui| {
                heading(ui, &if u.running { format!("Обновляю HolyZapret до {v}") } else { format!("Вышла HolyZapret {v}") });
                if test {
                    test_mark(ui);
                }
            });
            ui.add_space(4.0);
            if u.running {
                work(ui, u);
            } else {
                let warning = if test { " Это тестовая версия, в ней возможны ошибки." } else { "" };
                body(
                    ui,
                    &format!(
                        "Сейчас установлена {local}.{warning} Обновление скачается с GitHub и встанет поверх: ваши списки, правила и настройки сохранятся. Защита остановится на несколько секунд, а лаунчер сам перезапустится."
                    ),
                );
            }
            if let Some(e) = &u.error {
                failure(ui, e);
            }
            ui.add_space(14.0);
            buttons(ui, |ui| {
                if u.running {
                    hide = theme::button(ui, "Скрыть").on_hover_text("Обновление продолжится, ход виден в «Настройках»").clicked();
                    return;
                }
                go = ui.add(theme::Primary(if u.error.is_some() { "Повторить" } else { "Обновить" }.into())).clicked();
                later = theme::button(ui, "Позже").clicked();
                if test {
                    notes = theme::button(ui, "Что нового").clicked();
                }
            });
        });
        if super::modal_close(ctx, &modal) && !self.update.running {
            later = true;
        }
        if notes {
            self.show_notes(ctx, &v);
        } else if go {
            self.run_update(ctx);
        } else if later {
            self.update.open = false;
            self.update.dismissed = Some(v);
        } else if hide {
            self.update.open = false;
        }
    }

    fn show_notes(&self, ctx: &egui::Context, version: &str) {
        let (tx, ctx, version) = (self.tx.clone(), ctx.clone(), version.to_string());
        std::thread::spawn(move || {
            match selfupdate::notes(&version) {
                Ok(text) => {
                    let _ = tx.send(Msg::WhatsNew(version, text));
                }
                Err(e) => notify(&tx, Lvl::Err, format!("Не удалось загрузить описание: {e}")),
            }
            ctx.request_repaint();
        });
    }
}
