use super::update_ui::{body, buttons, heading, window};
use super::{App, Msg};
use crate::core::uninstall::{self, Choice, Done};
use crate::core::{lanproxy, service, settings};
use crate::theme::{self, GREEN, RED, YELLOW};
use crate::tray;
use eframe::egui::{self, Color32, RichText};

#[derive(Default)]
pub enum Removal {
    #[default]
    No,
    Ask,
    Running(String),
    Failed(Vec<String>),
    Done(Done),
}

#[derive(Clone, Debug)]
pub enum Event {
    Stage(String),
    End(Result<Done, Vec<String>>),
}

pub struct RemovalUi {
    pub step: Removal,
    pub choice: Choice,
    pub can_recycle: bool,
}

impl Default for RemovalUi {
    fn default() -> Self {
        Self { step: Removal::No, choice: Choice { recycle: true, settings: false }, can_recycle: true }
    }
}

impl RemovalUi {
    pub fn active(&self) -> bool {
        matches!(self.step, Removal::Running(_) | Removal::Done(_))
    }

    pub fn done(&self) -> bool {
        matches!(self.step, Removal::Done(_))
    }
}

#[derive(Default)]
pub struct Leave {
    pub never: bool,
    pub stopping: bool,
    pub error: Option<String>,
}

fn danger(text: &str) -> egui::Button<'static> {
    egui::Button::new(RichText::new(text.to_string()).color(Color32::WHITE)).fill(RED.gamma_multiply(0.7))
}

fn problem(ui: &mut egui::Ui, text: &str) {
    ui.add_space(6.0);
    ui.add(egui::Label::new(RichText::new(text).color(RED)).wrap());
}

fn spinner(ui: &mut egui::Ui, text: &str) {
    ui.horizontal(|ui| {
        ui.spinner();
        ui.label(RichText::new(format!("{text}…")).color(Color32::from_gray(190)));
    });
}

fn note(ui: &mut egui::Ui, ok: bool, text: &str) {
    let (glyph, color) = if ok { (theme::icon::CHECK, GREEN) } else { (theme::icon::INFO, YELLOW) };
    ui.horizontal_top(|ui| {
        let (rect, _) = ui.allocate_exact_size(egui::vec2(18.0, 20.0), egui::Sense::hover());
        theme::paint_icon(ui.painter(), rect.center(), glyph, 13.0, color);
        ui.add(egui::Label::new(RichText::new(text).color(Color32::from_gray(215))).wrap());
    });
}

impl App {
    pub(super) fn ask_removal(&mut self) {
        let Some(p) = &self.paths else { return };
        self.removal.can_recycle = uninstall::can_recycle(&p.root);
        self.removal.choice = Choice { recycle: self.removal.can_recycle, settings: false };
        self.removal.step = Removal::Ask;
    }

    fn start_removal(&mut self, ctx: &egui::Context) {
        if self.working() || self.video_busy() {
            return;
        }
        self.check_stop();
        self.reinstall_later = false;
        self.removal.step = Removal::Running("Выключаю защиту".into());
        let choice = self.removal.choice;
        let repaint = ctx.clone();
        self.spawn(ctx, move |p, tx| {
            let end = uninstall::run(p, choice, |s| {
                let _ = tx.send(Msg::Removal(Event::Stage(s.into())));
                repaint.request_repaint();
            });
            let _ = tx.send(Msg::Removal(Event::End(end)));
        });
    }

    pub(super) fn on_removal(&mut self, e: Event) {
        self.removal.step = match e {
            Event::Stage(s) => Removal::Running(s),
            Event::End(Ok(done)) => {
                tray::show_window();
                Removal::Done(done)
            }
            Event::End(Err(errors)) => {
                self.quit_later = false;
                tray::show_window();
                Removal::Failed(errors)
            }
        };
    }

    pub(super) fn draw_removal(&mut self, ctx: &egui::Context) {
        if matches!(self.removal.step, Removal::No) {
            return;
        }
        let free = !self.working() && !self.video_busy();
        let can_recycle = self.removal.can_recycle;
        let root = self.paths.as_ref().map(|p| p.root.clone()).unwrap_or_default();
        let (mut cancel, mut go, mut open) = (false, false, None);
        let RemovalUi { step, choice, .. } = &mut self.removal;
        let modal = egui::Modal::new(egui::Id::NULL.with("removal")).frame(window()).show(ctx, |ui| {
            ui.set_width(440.0);
            match step {
                Removal::No => {}
                Removal::Ask => {
                    heading(ui, "Удалить HolyZapret?");
                    ui.add_space(4.0);
                    body(ui, "Защита выключится. Лаунчер уберёт службу, драйвер WinDivert, автозапуск и свои правила брандмауэра. Перезагрузка не нужна.");
                    ui.add_space(8.0);
                    let sub = if can_recycle { "Вместе со списками. Чужие файлы в папке останутся" } else { "Из этой папки отправить в корзину нельзя" };
                    theme::setting_row(ui, true, "Отправить файлы в корзину", sub, "", &mut choice.recycle, can_recycle);
                    theme::setting_row(ui, false, "Удалить мои настройки", "И подобранные приёмы. Вернуть их не получится", "", &mut choice.settings, true);
                    ui.add_space(12.0);
                    buttons(ui, |ui| {
                        go = ui.add_enabled(free, danger("Удалить")).on_disabled_hover_text("Дождитесь, пока закончится текущее действие").clicked();
                        cancel = theme::button(ui, "Отмена").clicked();
                    });
                }
                Removal::Running(stage) => {
                    ctx.request_repaint_after(std::time::Duration::from_millis(200));
                    heading(ui, "Удаляю HolyZapret");
                    ui.add_space(8.0);
                    spinner(ui, stage);
                }
                Removal::Failed(errors) => {
                    heading(ui, "Удалить пока не получилось");
                    ui.add_space(4.0);
                    body(ui, "Файлы и настройки остались на месте. Мешает вот что:");
                    for e in errors.iter() {
                        problem(ui, e);
                    }
                    ui.add_space(14.0);
                    buttons(ui, |ui| {
                        go = ui.add_enabled(free, danger("Повторить")).clicked();
                        cancel = theme::button(ui, "Закрыть").clicked();
                    });
                }
                Removal::Done(done) => {
                    heading(ui, if done.others { "Осталось удалить файлы" } else { "Папку можно удалять" });
                    ui.add_space(6.0);
                    for n in &done.notes {
                        note(ui, n.ok, &n.text);
                    }
                    ui.add_space(6.0);
                    body(
                        ui,
                        match (done.recycled, done.others) {
                            (true, false) => "В папке остался только лаунчер: пока он открыт, удалить сам себя он не может. Закройте его и удалите папку.",
                            (true, true) => "Осталось удалить только лаунчер: пока он открыт, удалить сам себя он не может. Другие файлы в этой папке не от HolyZapret.",
                            (false, false) => "Закройте лаунчер и удалите папку.",
                            (false, true) => "Закройте лаунчер и удалите файлы HolyZapret. В этой папке есть и другие файлы, поэтому не удаляйте её целиком.",
                        },
                    );
                    ui.add_space(14.0);
                    let only_launcher = done.others;
                    buttons(ui, |ui| {
                        if ui.add(theme::Primary("Открыть папку и выйти".into())).clicked() {
                            open = Some(only_launcher);
                        }
                    });
                }
            }
        });
        let closed = super::modal_close(ctx, &modal);
        if go {
            self.start_removal(ctx);
        } else if cancel || (closed && matches!(self.removal.step, Removal::Ask | Removal::Failed(_))) {
            self.removal.step = Removal::No;
        } else if let Some(only_launcher) = open {
            uninstall::show(&root, only_launcher);
            tray::exit();
        }
    }

    fn must_warn(&self) -> bool {
        settings::warn_on_quit() && self.paths.as_ref().is_some_and(service::protecting)
    }

    pub(super) fn quit_needs_answer(&self) -> bool {
        self.leave.is_some() || self.removal.active() || lanproxy::control::running() || self.working() || self.must_warn()
    }

    pub(super) fn quit(&mut self, ctx: &egui::Context) {
        if self.removal.done() {
            tray::exit();
        }
        if self.removal.active() {
            tray::show_window();
            return;
        }
        if self.leave.is_some() {
            tray::show_window();
        } else if self.must_warn() {
            tray::show_window();
            self.confirm = None;
            self.leave = Some(Leave::default());
        } else if lanproxy::control::running() {
            tray::show_window();
            self.confirm = Some(super::confirm::Confirm::QuitSharing);
        } else {
            if self.working() {
                tray::show_window();
            }
            self.request_quit(ctx);
        }
    }

    pub(super) fn on_stopped(&mut self, r: Result<String, String>) {
        match r {
            Ok(_) => self.quit_later = true,
            Err(e) => {
                if let Some(l) = &mut self.leave {
                    l.stopping = false;
                    l.error = Some(e);
                }
            }
        }
    }

    pub(super) fn draw_leave(&mut self, ctx: &egui::Context) {
        let sharing = lanproxy::control::running();
        let free = !self.working() && !self.video_busy();
        let Some(l) = &mut self.leave else { return };
        let (mut cancel, mut stop, mut keep) = (false, false, false);
        let modal = egui::Modal::new(egui::Id::NULL.with("leave")).frame(window()).show(ctx, |ui| {
            ui.set_width(470.0);
            if l.stopping {
                ctx.request_repaint_after(std::time::Duration::from_millis(200));
                heading(ui, "Выхожу из HolyZapret");
                ui.add_space(8.0);
                spinner(ui, "Выключаю защиту");
                return;
            }
            if let Some(e) = &l.error {
                heading(ui, "Защита выключилась не полностью");
                problem(ui, e);
            } else {
                heading(ui, "Защита продолжит работать");
                ui.add_space(4.0);
                body(
                    ui,
                    "Лаунчер закроется, а обход останется включённым, в том числе после перезагрузки. Пока он включён, папку HolyZapret не удалить. Это не вирус: её файлы использует служба.",
                );
            }
            if sharing {
                ui.add_space(8.0);
                theme::soft_note(ui, YELLOW, &super::confirm::sharing_exit(), None);
            }
            ui.add_space(10.0);
            let failed = l.error.is_some();
            if !failed {
                theme::setting_row(ui, true, "Больше не спрашивать", "При следующих выходах защита останется включённой", "", &mut l.never, true);
                ui.add_space(8.0);
            }
            buttons(ui, |ui| {
                keep = ui.add(theme::Primary(if failed { "Всё равно выйти" } else { "Оставить и выйти" }.into())).clicked();
                stop = ui
                    .add_enabled(free, theme::GlassButton::new(if failed { "Повторить" } else { "Выключить и выйти" }))
                    .on_disabled_hover_text("Дождитесь, пока закончится текущее действие")
                    .clicked();
                cancel = theme::button(ui, "Отмена").clicked();
            });
        });
        let closed = super::modal_close(ctx, &modal) && !l.stopping;
        if (keep || stop) && l.never {
            settings::set_warn_on_quit(false);
        }
        if keep {
            self.leave = None;
            self.request_quit(ctx);
        } else if stop {
            l.stopping = true;
            l.error = None;
            self.reinstall_later = false;
            self.check_stop();
            self.spawn(ctx, |p, tx| {
                let _ = tx.send(Msg::Stopped(service::remove_fully(&p.root)));
            });
        } else if cancel || closed {
            self.leave = None;
        }
    }
}
