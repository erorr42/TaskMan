//! Журнал запусков: что открывалось и закрывалось и кто это запустил.
//! Помогает узнать, что за окно мелькнуло и пропало. На диск ничего не пишется.

use std::collections::{HashMap, VecDeque};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use egui::{Align, Label, Layout, RichText, Sense, Ui};
use egui_extras::{Column, TableBuilder};

use crate::details::{self, local_time};
use crate::icons::IconId;
use crate::lang::{Text, say, tr};
use crate::rules::lock;
use crate::sys::{self, Collector, ProcKey};
use crate::{Action, App, OPEN_LOCATION, Shared, icon};

pub const LAUNCHES: Text = Text("Запуски", "Launches");

/// Старые записи уходят, чтобы память не росла.
const KEEP: usize = 2000;
/// Как часто смотреть, если просили ловить и короткие запуски.
const OFTEN: Duration = Duration::from_millis(200);
const SECOND: i64 = 10_000_000;

/// Процесс в том виде, в каком его видит журнал.
#[derive(Clone)]
pub struct Seen {
    pub key: ProcKey,
    pub parent: u32,
    pub name: Arc<str>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Launch {
    pub key: ProcKey,
    pub name: Arc<str>,
    pub path: Option<Arc<str>>,
    pub command: Arc<str>,
    /// Кто запустил. `None` — он уже закрылся до того, как его увидели.
    pub parent: Option<Arc<str>>,
    /// Когда закрылся; у работающих пусто. Время как у Windows, в единицах по 100 нс.
    pub ended: Option<i64>,
}

#[derive(Default)]
pub struct Launches {
    list: VecDeque<Launch>,
    /// Кто работает сейчас. `None`, пока не было ни одного замера.
    running: Option<HashMap<ProcKey, Arc<str>>>,
}

impl Launches {
    /// Сравнивает список процессов с прошлым. Первый список — точка отсчёта.
    /// `about` узнаёт путь и командную строку: у короткого процесса это нужно успеть сразу.
    pub fn step(&mut self, seen: Vec<Seen>, now: i64, about: impl Fn(ProcKey) -> (Option<String>, Arc<str>)) {
        let current: HashMap<ProcKey, Arc<str>> = seen.iter().map(|p| (p.key, Arc::clone(&p.name))).collect();
        let Some(before) = self.running.replace(current) else { return };
        let running = self.running.as_ref().expect("только что записано");
        for launch in self.list.iter_mut().filter(|launch| launch.ended.is_none()) {
            if !running.contains_key(&launch.key) {
                launch.ended = Some(now.max(launch.key.created));
            }
        }
        let mut fresh: Vec<&Seen> = seen.iter().filter(|p| p.key.pid != 0 && !before.contains_key(&p.key)).collect();
        fresh.sort_by_key(|p| p.key.created);
        for p in fresh {
            // Номера процессов повторяются: настоящий родитель запущен раньше.
            let older = |key: &ProcKey| key.pid == p.parent && key.created <= p.key.created;
            let known = running.iter().chain(&before).find(|(key, _)| older(key)).map(|(_, name)| Arc::clone(name));
            let recent = || self.list.iter().rev().find(|launch| older(&launch.key)).map(|launch| Arc::clone(&launch.name));
            let parent = known.or_else(recent);
            let (path, command) = about(p.key);
            let launch = Launch { key: p.key, name: Arc::clone(&p.name), path: path.map(Into::into), command, parent, ended: None };
            if self.list.len() == KEEP {
                self.list.pop_front();
            }
            self.list.push_back(launch);
        }
    }

    pub fn clear(&mut self) {
        self.list.clear();
    }

    /// Сначала новые. `filter` — часть имени, пути, команды или того, кто запустил.
    fn find(&self, filter: &str) -> Vec<Launch> {
        let filter = filter.trim().to_lowercase();
        let has = |text: &str| text.to_lowercase().contains(&filter);
        let fits = |launch: &&Launch| {
            filter.is_empty()
                || has(&launch.name)
                || has(&launch.command)
                || launch.path.as_deref().is_some_and(has)
                || launch.parent.as_deref().is_some_and(has)
        };
        self.list.iter().rev().filter(fits).cloned().collect()
    }
}

fn about(key: ProcKey) -> (Option<String>, Arc<str>) {
    let command = details::launch(key).map(|(_, command)| command).unwrap_or_default();
    (sys::image_path(key), command)
}

/// Сейчас, как хранит Windows.
fn now() -> i64 {
    let since = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
    since.as_nanos() as i64 / 100 + 116_444_736_000_000_000
}

/// Обычный ежесекундный замер. Пропускается, если за запусками следит отдельный поток.
pub fn take(shared: &Shared, processes: &[sys::Process]) {
    if shared.quick.load(Ordering::Relaxed) {
        return;
    }
    let seen = processes.iter().map(|p| Seen { key: p.key, parent: p.parent, name: Arc::clone(&p.name) }).collect();
    lock(&shared.launches).step(seen, now(), about);
}

/// Включает или выключает поток, который замечает и запуски короче секунды.
pub fn set_quick(shared: &Shared, on: bool) {
    if shared.quick.swap(on, Ordering::Relaxed) || !on {
        return;
    }
    let shared = shared.clone();
    std::thread::spawn(move || {
        let mut collector = Collector::new();
        while shared.quick.load(Ordering::Relaxed) {
            if let Ok(seen) = collector.list() {
                lock(&shared.launches).step(seen, now(), about);
            }
            std::thread::sleep(OFTEN);
        }
    });
}

/// «0,4 с», «12 с», «3 мин 5 с», «2 ч 10 мин».
fn lasted(time: i64) -> String {
    let seconds = time.max(0) / SECOND;
    match (seconds / 3600, seconds / 60 % 60, seconds % 60) {
        (0, 0, 0..10) => say!("{} с", "{} s", format!("{:.1}", time.max(0) as f64 / SECOND as f64).replace('.', tr(",", "."))),
        (0, 0, s) => say!("{s} с", "{s} s"),
        (0, m, s) => say!("{m} мин {s} с", "{m} min {s} s"),
        (h, m, _) => say!("{h} ч {m} мин", "{h} h {m} min"),
    }
}

/// Время с секундами; если это не сегодня, то и дата.
fn moment(time: i64, now: i64) -> String {
    let Some(at) = local_time(time) else { return String::new() };
    let clock = format!("{:02}:{:02}:{:02}", at.wHour, at.wMinute, at.wSecond);
    let today = local_time(now).is_some_and(|now| (now.wDay, now.wMonth) == (at.wDay, at.wMonth));
    if today { clock } else { format!("{:02}.{:02} {clock}", at.wDay, at.wMonth) }
}

impl App {
    /// Часть вкладки «История».
    pub fn launches_view(&mut self, ui: &mut Ui) {
        let list = lock(&self.shared.launches).find(&self.history.filter);
        ui.horizontal(|ui| {
            let hint = tr("Поиск по имени, пути или команде", "Search by name, path or command");
            ui.add(egui::TextEdit::singleline(&mut self.history.filter).hint_text(hint).desired_width(260.0));
            let mut quick = self.shared.quick.load(Ordering::Relaxed);
            let hint = tr("Проверять пять раз в секунду вместо одного. Немного больше занимает процессор", "Check five times a second instead of once. Uses the processor slightly more");
            if ui.checkbox(&mut quick, tr("Ловить запуски короче секунды", "Catch launches shorter than a second")).on_hover_text(hint).changed() {
                set_quick(&self.shared, quick);
            }
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if ui.button(tr("Очистить", "Clear")).clicked() {
                    lock(&self.shared.launches).clear();
                }
                ui.label(RichText::new(say!("Записей: {}", "Entries: {}", list.len())).weak());
            });
        });
        let note = tr(
            "Записывается, пока TaskMan открыт, в том числе свёрнутый. На диск не сохраняется.",
            "Recorded while TaskMan is open, even minimized. Not saved to the disk.",
        );
        ui.label(RichText::new(note).weak());
        ui.add_space(4.0);
        if list.is_empty() {
            ui.vertical_centered(|ui| {
                ui.add_space(80.0);
                ui.label(RichText::new(tr("Пока ничего не запускалось", "Nothing has been started yet")).weak());
            });
            return;
        }
        self.icons.set_scale(ui.ctx().pixels_per_point());
        let (mut missing, mut chosen, mut action) = (Vec::new(), None, None);
        let time = now();
        TableBuilder::new(ui)
            .id_salt("launches")
            .striped(true)
            .sense(Sense::click())
            .cell_layout(Layout::left_to_right(Align::Center))
            .auto_shrink(false)
            .column(Column::exact(105.0))
            .column(Column::exact(210.0).clip(true))
            .column(Column::exact(160.0).clip(true))
            .column(Column::exact(95.0))
            .column(Column::remainder().at_least(120.0).clip(true))
            .header(24.0, |mut header| {
                for title in [
                    tr("Когда", "When"),
                    tr("Программа", "Program"),
                    tr("Кто запустил", "Started by"),
                    tr("Работала", "Ran for"),
                    tr("Командная строка", "Command line"),
                ] {
                    header.col(|ui| _ = ui.add(Label::new(RichText::new(title).strong()).selectable(false)));
                }
            })
            .body(|body| {
                body.rows(26.0, list.len(), |mut line| {
                    let launch = &list[line.index()];
                    line.set_selected(self.history.launch == Some(launch.key));
                    let put = |ui: &mut Ui, text: &str, weak: bool| {
                        let text = RichText::new(text);
                        ui.add(Label::new(if weak { text.weak() } else { text }).selectable(false).truncate());
                    };
                    line.col(|ui| put(ui, &moment(launch.key.created, time), true));
                    line.col(|ui| {
                        let id = launch.path.as_deref().map(|path| IconId::File(Arc::from(Path::new(path))));
                        icon(ui, id.as_ref().and_then(|id| self.icons.get(id)));
                        missing.extend(id.filter(|id| !self.icons.is_requested(id)));
                        let title = self.titles.get(&launch.name).unwrap_or(&launch.name);
                        let label = ui.add(Label::new(&**title).selectable(false).truncate());
                        if *title != launch.name {
                            label.on_hover_text(&*launch.name);
                        }
                    });
                    line.col(|ui| match &launch.parent {
                        Some(name) => put(ui, self.titles.get(name).unwrap_or(name), false),
                        None => put(ui, tr("уже закрыт", "already closed"), true),
                    });
                    line.col(|ui| match launch.ended {
                        Some(ended) => put(ui, &lasted(ended - launch.key.created), false),
                        None => put(ui, tr("работает", "running"), true),
                    });
                    line.col(|ui| put(ui, &launch.command, true));
                    let response = line.response();
                    if response.clicked() || response.secondary_clicked() {
                        chosen = Some((launch.key, launch.path.as_deref().map(str::to_owned)));
                    }
                    response.context_menu(|ui| {
                        if ui.add_enabled(launch.path.is_some(), egui::Button::new(OPEN_LOCATION.get())).clicked() {
                            action = launch.path.as_ref().map(|path| Action::ShowFile(path.to_string()));
                            ui.close();
                        }
                        let known = !launch.command.is_empty();
                        if ui.add_enabled(known, egui::Button::new(tr("Скопировать командную строку", "Copy command line"))).clicked() {
                            ui.ctx().copy_text(launch.command.to_string());
                            ui.close();
                        }
                        let running = launch.ended.is_none();
                        if ui.add_enabled(running, egui::Button::new(tr("Показать в процессах", "Show in processes"))).clicked() {
                            action = Some(Action::FindProgram(launch.name.to_string()));
                            ui.close();
                        }
                    });
                });
            });
        self.icons.request(missing);
        if let Some((key, path)) = chosen {
            self.history.launch = Some(key);
            self.history.path = path;
            self.message = None;
            ui.request_repaint();
        }
        if let Some(action) = action {
            self.apply(action);
            ui.request_repaint();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;
    use std::time::Instant;

    fn seen(list: &[(u32, i64, u32, &str)]) -> Vec<Seen> {
        list.iter().map(|&(pid, created, parent, name)| Seen { key: ProcKey { pid, created }, parent, name: name.into() }).collect()
    }

    fn quiet(_: ProcKey) -> (Option<String>, Arc<str>) {
        (None, "".into())
    }

    #[test]
    fn notices_starts_ends_and_parents() {
        let mut launches = Launches::default();
        launches.step(seen(&[(4, 1, 0, "System"), (10, 5, 4, "explorer.exe")]), 100, quiet);
        assert!(launches.list.is_empty());
        // Запустивший и запущенный появились между замерами вместе.
        launches.step(seen(&[(4, 1, 0, "System"), (10, 5, 4, "explorer.exe"), (30, 160, 20, "ping.exe"), (20, 150, 10, "cmd.exe")]), 200, quiet);
        // Оба закрылись, а тот, кого запустил закрытый, ещё нет. Номер 10 достался другому, более новому.
        launches.step(seen(&[(4, 1, 0, "System"), (10, 290, 4, "new.exe"), (40, 280, 20, "late.exe"), (50, 285, 10, "odd.exe")]), 300, quiet);
        let list = launches.find("");
        let short: Vec<_> = list.iter().map(|l| (&*l.name, l.parent.as_deref(), l.ended)).collect();
        assert_eq!(
            short,
            [
                ("new.exe", Some("System"), None),
                ("odd.exe", Some("explorer.exe"), None),
                ("late.exe", Some("cmd.exe"), None),
                ("ping.exe", Some("cmd.exe"), Some(300)),
                ("cmd.exe", Some("explorer.exe"), Some(300)),
            ]
        );
        assert_eq!(launches.find(" CMD ").len(), 3);
        launches.clear();
        // Очистка не превращает работающие программы в новые запуски.
        launches.step(seen(&[(4, 1, 0, "System"), (10, 290, 4, "new.exe")]), 400, quiet);
        assert!(launches.list.is_empty());
    }

    #[test]
    fn memory_does_not_grow() {
        let mut launches = Launches::default();
        launches.step(vec![], 0, quiet);
        for n in 1..=KEEP as i64 + 50 {
            launches.step(seen(&[(1, n, 0, "a.exe")]), n, quiet);
        }
        assert_eq!((launches.list.len(), launches.list[0].key.created), (KEEP, 51));
    }

    #[test]
    fn times_are_readable() {
        let texts = [4_000_000, 12 * SECOND, 185 * SECOND, 7800 * SECOND, -5].map(lasted);
        assert_eq!(texts, ["0,4 с", "12 с", "3 мин 5 с", "2 ч 10 мин", "0,0 с"]);
        let at = now();
        assert_eq!(moment(at, at).len(), 8);
        assert!(moment(at - 40 * 86_400 * SECOND, at).len() > 8);
    }

    /// Настоящая программа, которая живёт доли секунды: обычный замер её бы пропустил.
    #[test]
    fn catches_a_very_short_launch() {
        let shared = Shared::default();
        set_quick(&shared, true);
        let begin = Instant::now();
        let ready = || lock(&shared.launches).running.is_some();
        while !ready() {
            assert!(begin.elapsed() < Duration::from_secs(10));
            std::thread::sleep(Duration::from_millis(10));
        }
        let mut child = Command::new("ping").args(["-n", "2", "-w", "300", "127.0.0.1"]).stdout(std::process::Stdio::null()).spawn().unwrap();
        let pid = child.id();
        child.wait().unwrap();
        let found = || lock(&shared.launches).find("").into_iter().find(|l| l.key.pid == pid && l.ended.is_some());
        let launch = loop {
            if let Some(launch) = found() {
                break launch;
            }
            assert!(begin.elapsed() < Duration::from_secs(20), "запуск не замечен");
            std::thread::sleep(Duration::from_millis(20));
        };
        set_quick(&shared, false);
        assert_eq!(&*launch.name.to_lowercase(), "ping.exe");
        assert!(launch.command.contains("127.0.0.1") && launch.path.unwrap().to_lowercase().ends_with("\\ping.exe"));
        assert!(launch.parent.is_some());
    }
}
