//! Вкладки «Автозагрузка» и «Кто держит файл».

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use egui::{Align, Id, Label, Layout, RichText, Ui};
use egui_extras::{Column, TableBuilder};

use crate::lang::{Text, say, tr};
use crate::autostart::{Entry, Loader};
use crate::icons::IconId;
use crate::locks::{Check, Holder, Report};
use crate::names::Names;
use crate::services::SERVICES;
use crate::sys::ProcKey;
use crate::rules::lock;
use crate::{ACCENT, App, Confirm, admin, icon, kill_button, title};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Tab {
    Processes,
    Autostart,
    Locks,
    History,
    Network,
    Services,
}

pub const TABS: [(Tab, Text); 6] = [
    (Tab::Processes, Text("Процессы", "Processes")),
    (Tab::Network, Text("Сеть", "Network")),
    (Tab::Services, SERVICES),
    (Tab::Autostart, Text("Автозагрузка", "Startup")),
    (Tab::Locks, Text("Кто держит файл", "Locked files")),
    (Tab::History, Text("История", "History")),
];

impl App {
    /// Возвращает место, занятое вкладками.
    pub fn tab_bar(&mut self, ui: &mut Ui) -> egui::Rect {
        // Фон выбранной вкладки рисуется под надписями и переезжает от одной к другой.
        let background = ui.painter().add(egui::Shape::Noop);
        let mut chosen = egui::Rect::NOTHING;
        let mut all = egui::Rect::NOTHING;
        for (tab, title) in TABS {
            let visuals = ui.visuals();
            let color = match self.tab == tab {
                true => visuals.selection.stroke.color,
                false => visuals.text_color(),
            };
            let label = RichText::new(title.get()).color(color);
            let response = ui.add(egui::Button::new(label).frame_when_inactive(false));
            if response.clicked() {
                self.open_tab(ui.ctx(), tab);
            }
            if self.tab == tab {
                chosen = response.rect;
            }
            all = all.union(response.rect);
        }
        if self.moving {
            let ctx = ui.ctx();
            let side = |name, value| ctx.animate_value_with_time(Id::unique(name), value, 0.16);
            chosen.min.x = side("tab_left", chosen.min.x);
            chosen.max.x = side("tab_right", chosen.max.x);
        }
        let fill = ui.visuals().selection.bg_fill;
        ui.painter().set(background, egui::Shape::rect_filled(chosen, 6.0, fill));
        all
    }

    pub fn admin_button(&self, ui: &mut Ui, rect: egui::Rect) {
        let waiting = self.restarting.load(Ordering::Relaxed);
        let hint = match self.is_admin {
            true => tr("Программа запущена от имени администратора", "Running as administrator"),
            false => tr(
                "Перезапустить от имени администратора. Можно будет завершать больше системных \
                 процессов, видеть обмен по сети у каждой программы и отключать автозагрузку для \
                 всех пользователей. Перетаскивание \
                 файлов в окно работать не будет.",
                "Restart as administrator. You will be able to end more system processes, see \
                 network use of each program and turn off startup items for all users. Dragging files into the window will not work.",
            ),
        };
        let response = title::admin_tool(ui, rect, hint, self.is_admin, waiting);
        if response.clicked() && !self.is_admin && !waiting {
            self.restarting.store(true, Ordering::Relaxed);
            let window = self.hwnd.load(Ordering::Relaxed);
            let (answers, waiting) = (self.answers.0.clone(), Arc::clone(&self.restarting));
            let ctx = ui.ctx().clone();
            std::thread::spawn(move || {
                if let Err(error) = admin::restart(window) {
                    let _ = answers.send((false, error));
                }
                waiting.store(false, Ordering::Relaxed);
                ctx.request_repaint();
            });
        }
    }

    pub fn open_tab(&mut self, ctx: &egui::Context, tab: Tab) {
        if self.tab != tab {
            self.tab_since = self.now;
        }
        self.tab = tab;
        self.message = None;
        if tab == Tab::Autostart {
            self.ask_autostart(ctx, None);
        }
        if tab == Tab::Network {
            self.network.only = None;
            self.network.refresh();
        }
        if tab == Tab::Services {
            self.services.only = None;
            self.services.refresh(ctx);
        }
    }

    fn ask_autostart(&mut self, ctx: &egui::Context, change: Option<(Entry, bool)>) {
        self.loader.get_or_insert_with(|| Loader::start(ctx.clone())).request(change);
    }

    pub fn receive_autostart(&mut self) {
        let Some(loader) = &mut self.loader else { return };
        while let Some(loaded) = loader.receive() {
            // Пока выполняются следующие просьбы, этот список уже устарел.
            if !loader.is_waiting() {
                self.autostart = loaded.entries;
            }
            if loaded.message.is_some() {
                self.message = loaded.message;
            }
        }
    }

    /// Файл можно бросить в окно на любой вкладке.
    pub fn accept_dropped_file(&mut self, ctx: &egui::Context) {
        let dropped = ctx.input(|i| i.raw.dropped_files.first().map(|f| f.path().to_owned()));
        if let Some(path) = dropped {
            self.check_file(ctx, &path);
        }
        if let Some(check) = &mut self.check {
            check.receive();
        }
    }

    fn check_file(&mut self, ctx: &egui::Context, path: &Path) {
        self.open_tab(ctx, Tab::Locks);
        self.check = Some(Check::start(ctx, path, Duration::ZERO));
    }

    pub fn autostart_tab(&mut self, ui: &mut Ui) {
        let on = self.autostart.iter().filter(|e| e.enabled).count();
        ui.horizontal(|ui| {
            let waiting = self.loader.as_ref().is_some_and(Loader::is_waiting);
            if self.autostart.is_empty() && waiting {
                ui.label(tr("Читаю список…", "Reading the list…"));
            } else {
                ui.label(say!("Включено {on} из {}", "{on} of {} enabled", self.autostart.len()));
            }
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if ui.button(tr("Обновить", "Refresh")).clicked() {
                    self.ask_autostart(ui.ctx(), None);
                }
            });
        });
        ui.label(RichText::new(tr("Снятая галочка отключает запуск вместе с Windows. Сама программа не удаляется. Задания самой Windows здесь не показаны.", "Clear a checkbox to stop a program from starting with Windows. The program itself is not removed. Windows' own tasks are not shown here.")).weak());
        ui.add_space(6.0);

        self.icons.set_scale(ui.ctx().pixels_per_point());
        let mut toggled = None;
        let mut missing = Vec::new();
        let fresh = lock(&self.shared.fresh).clone();
        TableBuilder::new(ui)
            .striped(true)
            .cell_layout(Layout::left_to_right(Align::Center))
            .auto_shrink(false)
            .column(Column::exact(230.0).clip(true))
            .column(Column::remainder().at_least(100.0).clip(true))
            .column(Column::exact(130.0))
            .column(Column::exact(95.0))
            .header(24.0, |mut header| {
                for title in [tr("Программа", "Program"), tr("Что запускается", "What is started"), tr("Для кого", "For whom"), tr("Откуда", "Source")] {
                    header.col(|ui| {
                        ui.add(Label::new(RichText::new(title).strong()).selectable(false));
                    });
                }
            })
            .body(|body| {
                body.rows(28.0, self.autostart.len(), |mut line| {
                    let index = line.index();
                    let entry = &self.autostart[index];
                    line.col(|ui| {
                        let mut enabled = entry.enabled;
                        if ui.checkbox(&mut enabled, "").changed() {
                            toggled = Some((index, enabled));
                        }
                        let file = entry.file.as_deref().unwrap_or(Path::new(""));
                        let id = IconId::File(Arc::from(file));
                        icon(ui, self.icons.get(&id));
                        if !self.icons.is_requested(&id) {
                            missing.push(id);
                        }
                        let name = RichText::new(&entry.name);
                        let name = if entry.enabled { name } else { name.weak() };
                        if !fresh.is_empty() && fresh.contains(&entry.id()) {
                            let mark = RichText::new(tr("новое", "new")).size(12.0).color(ACCENT);
                            ui.add(Label::new(mark).selectable(false));
                        }
                        ui.add(Label::new(name).selectable(false).truncate());
                    });
                    line.col(|ui| {
                        let command = RichText::new(&entry.command).weak();
                        ui.add(Label::new(command).selectable(false).truncate());
                    });
                    for text in [entry.who.get(), entry.place.get()] {
                        line.col(|ui| {
                            ui.add(Label::new(text).selectable(false));
                        });
                    }
                });
            });
        self.icons.request(missing);

        if let Some((index, enabled)) = toggled {
            // Галочка меняется сразу, а потом список покажет, что действительно записано в системе.
            let entry = self.autostart[index].clone();
            self.autostart[index].enabled = enabled;
            self.ask_autostart(ui.ctx(), Some((entry, enabled)));
            ui.ctx().request_repaint();
        }
    }

    pub fn locks_tab(&mut self, ui: &mut Ui) {
        let Some(check) = &self.check else {
            ui.vertical_centered(|ui| {
                ui.add_space(120.0);
                if self.is_admin {
                    ui.label(RichText::new(tr("Здесь перетаскивание не работает", "Drag and drop does not work here")).size(20.0));
                    ui.add_space(6.0);
                    let text = tr(
                        "Windows запрещает его программам с правами администратора. \
                         Закройте программу и запустите её как обычно.",
                        "Windows blocks it for programs running as administrator. \
                         Close the program and start it normally.",
                    );
                    ui.label(RichText::new(text).weak());
                    return;
                }
                ui.label(RichText::new(tr("Перетащите сюда файл, папку или ярлык", "Drop a file, folder or shortcut here")).size(20.0));
                ui.add_space(6.0);
                ui.label(RichText::new(tr("Покажу, какой процесс мешает их удалить", "You will see which process prevents deleting it")).weak());
            });
            return;
        };
        let path = check.path.clone();
        ui.add(Label::new(RichText::new(path.display().to_string()).strong()).truncate());
        ui.add_space(4.0);
        let report = match &check.report {
            None => {
                ui.label(tr("Проверяю…", "Checking…"));
                return;
            }
            Some(Err(error)) => {
                ui.colored_label(ui.visuals().error_fg_color, say!("Не удалось проверить: {error}", "Could not check: {error}"));
                return;
            }
            Some(Ok(report)) => report,
        };

        let mut again = false;
        let mut kill: Option<Vec<(ProcKey, String)>> = None;
        ui.horizontal(|ui| {
            let text = match report.holders.len() {
                0 => tr("Свободно: ни один процесс не мешает", "Free: no process is using it").to_owned(),
                n => say!("Мешают процессы: {n}", "Processes using it: {n}"),
            };
            ui.label(text);
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                again = ui.button(tr("Проверить снова", "Check again")).clicked();
                if report.holders.len() > 1 && ui.add(kill_button(tr("Завершить все", "End all"), true)).clicked() {
                    kill = Some(report.holders.iter().map(|h| (h.key, holder_title(&self.names, h))).collect());
                }
            });
        });
        for note in notes(report) {
            ui.label(RichText::new(note).weak());
        }
        ui.add_space(6.0);
        self.icons.set_scale(ui.ctx().pixels_per_point());
        let mut missing = Vec::new();
        if !report.holders.is_empty() {
            TableBuilder::new(ui)
                .id_salt(Id::unique("holders"))
                .striped(true)
                .cell_layout(Layout::left_to_right(Align::Center))
                .auto_shrink(false)
                .column(Column::exact(230.0).clip(true))
                .column(Column::exact(70.0))
                .column(Column::remainder().at_least(150.0).clip(true))
                .column(Column::exact(100.0))
                .header(24.0, |mut header| {
                    for title in [tr("Процесс", "Process"), "PID", tr("Что открыто", "What is open"), ""] {
                        header.col(|ui| {
                            ui.add(Label::new(RichText::new(title).strong()).selectable(false));
                        });
                    }
                })
                .body(|body| {
                    body.rows(30.0, report.holders.len(), |mut line| {
                        let holder = &report.holders[line.index()];
                        line.col(|ui| {
                            let id = IconId::Process(holder.key);
                            icon(ui, self.icons.get(&id));
                            if !self.icons.is_requested(&id) {
                                missing.push(id);
                            }
                            let name = holder_title(&self.names, holder);
                            let label = Label::new(&name).selectable(false).truncate();
                            let label = ui.add(label);
                            if name != holder.name {
                                label.on_hover_text(&holder.name);
                            }
                        });
                        line.col(|ui| {
                            ui.add(Label::new(holder.key.pid.to_string()).selectable(false));
                        });
                        line.col(|ui| {
                            let text = opened(&path, &holder.file, holder.files);
                            ui.add(Label::new(RichText::new(text).weak()).selectable(false).truncate());
                        });
                        line.col(|ui| {
                            if ui.add(kill_button(tr("Завершить", "End"), true)).clicked() {
                                kill = Some(vec![(holder.key, holder_title(&self.names, holder))]);
                            }
                        });
                    });
                });
        }
        self.icons.request(missing);

        if let Some(targets) = kill {
            let title = match &targets[..] {
                [(key, name)] => say!("Завершить {name} (PID {})?", "End {name} (PID {})?", key.pid),
                many => say!("Завершить все мешающие процессы? Всего: {}", "End all processes using it? Total: {}", many.len()),
            };
            self.confirm = Some(Confirm { title, targets });
        }
        if again {
            self.message = None;
            self.recheck(ui.ctx());
        }
    }

    /// Повторяет проверку того же файла, например после завершения процесса.
    pub fn recheck(&mut self, ctx: &egui::Context) {
        if let Some(check) = &self.check {
            let path = check.path.clone();
            self.check = Some(Check::start(ctx, &path, Duration::from_millis(300)));
        }
    }
}

fn holder_title(names: &Names, holder: &Holder) -> String {
    names.get(holder.key).map_or_else(|| holder.name.clone(), |name| name.to_string())
}

fn notes(report: &Report) -> Vec<String> {
    let mut notes = Vec::new();
    if report.skipped > 0 {
        notes.push(say!(
            "Не удалось проверить: {}. Возможно, нужны права администратора.",
            "Could not be checked: {}. Administrator rights may be needed.",
            report.skipped
        ));
    }
    if report.truncated {
        notes.push(say!("Папка очень большая, проверена только часть: {}.", "The folder is very large, only part of it was checked: {}.", report.checked));
    }
    if report.holders.is_empty() && report.skipped == 0 {
        notes.push(
            tr("Если удалить всё равно не получается, скорее всего, не хватает прав администратора.", "If it still cannot be deleted, administrator rights are probably needed.").into(),
        );
    }
    notes
}

/// Путь внутри проверяемой папки и число остальных открытых файлов.
fn opened(root: &Path, file: &Path, files: usize) -> String {
    let short = match file.strip_prefix(root) {
        Ok(inner) if !inner.as_os_str().is_empty() => inner.display().to_string(),
        _ if file.is_dir() => tr("сама папка", "the folder itself").into(),
        _ => tr("сам файл", "the file itself").into(),
    };
    match files {
        0 | 1 => short,
        n => say!("{short} и ещё {}", "{short} and {} more", n - 1),
    }
}
