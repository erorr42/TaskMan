//! История нагрузки за сутки: что и когда загружало компьютер, даже если окно было свёрнуто.
//!
//! Хранится только в памяти и по одной записи в минуту, на диск ничего не пишется.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

use egui::{Align, Align2, Color32, CursorIcon, FontId, Label, Layout, Pos2, RichText, Sense, Stroke, Ui, Vec2};
use egui_extras::{Column, TableBuilder};

use crate::details::local_time;
use crate::graphs::{self, area, mark, mem_percent, speed};
use crate::icons::IconId;
use crate::lang::{Text, say, tr};
use crate::sys::{ProcKey, Process, Snapshot};
use crate::{Action, App, OPEN_LOCATION, icon, number};

/// Сколько минут помнить.
const KEEP: usize = 24 * 60;
/// Сколько самых заметных программ запоминать за минуту по каждому показателю.
const TOP: usize = 10;
const HEIGHT: f32 = 170.0;

#[derive(Clone, Copy, PartialEq, Eq, Default, Debug)]
pub enum Metric {
    #[default]
    Cpu,
    Memory,
    Disk,
    Net,
    Gpu,
}

const METRICS: [(Metric, Text, Color32); 5] = [
    (Metric::Cpu, Text("Процессор", "Processor"), graphs::CPU),
    (Metric::Memory, Text("Память", "Memory"), graphs::MEMORY),
    (Metric::Disk, Text("Диск", "Disk"), graphs::DISK),
    (Metric::Net, Text("Сеть", "Network"), graphs::NET),
    (Metric::Gpu, Text("Видеокарта", "Graphics"), graphs::GPU),
];

const PERIODS: [(i64, Text); 3] = [
    (60, Text("1 час", "1 hour")),
    (6 * 60, Text("6 часов", "6 hours")),
    (KEEP as i64, Text("24 часа", "24 hours")),
];

/// Средние значения за минуту в порядке `Metric`.
type Values = [f32; METRICS.len()];

struct Minute {
    /// Минут с начала 1970 года.
    time: i64,
    /// `None`, если Windows не отдала данные.
    samples: u32,
    total: [Option<f32>; METRICS.len()],
    programs: Vec<(Arc<str>, Values)>,
}

/// Минута, которая ещё идёт.
#[derive(Default)]
struct Current {
    time: i64,
    samples: u32,
    total: [(f64, u32); METRICS.len()],
    programs: HashMap<Arc<str>, [f64; METRICS.len()]>,
}

impl Current {
    fn finish(&self) -> Minute {
        let count = f64::from(self.samples.max(1));
        let mut list: Vec<(&Arc<str>, Values)> =
            self.programs.iter().map(|(name, sum)| (name, sum.map(|v| (v / count) as f32))).collect();
        let mut keep = HashSet::new();
        for i in 0..METRICS.len() {
            list.sort_unstable_by(|a, b| b.1[i].total_cmp(&a.1[i]));
            keep.extend(list.iter().take(TOP).filter(|p| p.1[i] > 0.0).map(|p| p.0));
        }
        Minute {
            time: self.time,
            samples: self.samples,
            total: self.total.map(|(sum, n)| (n > 0).then(|| (sum / f64::from(n)) as f32)),
            programs: list
                .iter()
                .filter(|(name, _)| keep.contains(name))
                .map(|(name, values)| (Arc::clone(name), *values))
                .collect(),
        }
    }
}

#[derive(Default)]
pub struct Journal {
    minutes: VecDeque<Minute>,
    current: Current,
    /// Где лежит файл программы. Остаётся и после её закрытия.
    paths: HashMap<Arc<str>, Arc<str>>,
    /// Чей путь уже спрашивали: каждую секунду делать это незачем.
    asked: HashSet<ProcKey>,
}

#[derive(Clone, PartialEq, Debug)]
struct Program {
    name: Arc<str>,
    average: f32,
    peak: f32,
    /// Среднее, умноженное на время: для сети это объём в байтах.
    total: f64,
    /// Минута с самой большой нагрузкой.
    when: i64,
    path: Option<Arc<str>>,
}

#[derive(Default)]
struct Report {
    /// Время последней записи.
    now: i64,
    points: Vec<(i64, f32)>,
    programs: Vec<Program>,
}

impl Journal {
    /// Узнаёт пути у новых процессов. Если у программ одинаковое имя файла,
    /// остаётся путь той, что запущена последней.
    pub fn learn_paths(&mut self, list: &[Process], path: impl Fn(ProcKey) -> Option<String>) {
        let mut new: Vec<&Process> = list.iter().filter(|p| !self.asked.contains(&p.key)).collect();
        new.sort_unstable_by_key(|p| p.key.created);
        for p in new {
            if let Some(path) = path(p.key) {
                self.paths.insert(Arc::clone(&p.name), path.into());
            }
        }
        self.asked = list.iter().map(|p| p.key).collect();
    }

    pub fn add(&mut self, snapshot: &Snapshot, minute: i64) {
        if !snapshot.has_rates {
            return;
        }
        if self.current.time != minute {
            if self.current.samples > 0 {
                self.minutes.push_back(self.current.finish());
            }
            self.current = Current { time: minute, ..Default::default() };
            // Если часы перевели назад, прежние записи оказались бы в будущем.
            self.minutes.retain(|m| m.time < minute && m.time > minute - KEEP as i64);
        }
        let current = &mut self.current;
        current.samples += 1;
        let load = &snapshot.load;
        let total = [
            Some(snapshot.cpu),
            Some(mem_percent(snapshot)),
            load.disk.map(|d| d.busy),
            load.net.map(|n| (n.down + n.up) as f32),
            load.gpu.map(|g| g.busy),
        ];
        for ((sum, count), value) in current.total.iter_mut().zip(total) {
            if let Some(value) = value {
                *sum += f64::from(value);
                *count += 1;
            }
        }
        for p in &snapshot.processes {
            if !current.programs.contains_key(&p.name) {
                current.programs.insert(Arc::clone(&p.name), [0.0; METRICS.len()]);
            }
            let Some(sum) = current.programs.get_mut(&p.name) else { continue };
            let gpu = f64::from(p.gpu.unwrap_or(0.0));
            let net = p.net.map_or(0.0, |[down, up]| down + up);
            let values = [f64::from(p.cpu), p.memory as f64, p.io, net, gpu];
            for (sum, value) in sum.iter_mut().zip(values) {
                *sum += value;
            }
        }
    }

    /// Общая нагрузка за последние `period` минут и программы: за всё это время или,
    /// если выбрана минута, только за неё.
    fn report(&self, metric: Metric, period: i64, chosen: Option<i64>) -> Report {
        if self.current.samples == 0 {
            return Report::default();
        }
        let last = self.current.finish();
        let now = last.time;
        let all = self.minutes.iter().chain([&last]);
        let shown: Vec<&Minute> = all.filter(|m| m.time > now - period).collect();
        let index = metric as usize;
        let points = shown.iter().filter_map(|m| Some((m.time, m.total[index]?))).collect();

        let mut count = 0;
        let mut programs: HashMap<&Arc<str>, Program> = HashMap::new();
        for minute in shown.iter().filter(|m| chosen.is_none_or(|c| c == m.time)) {
            count += 1;
            for (name, values) in &minute.programs {
                let value = values[index];
                let program = programs.entry(name).or_insert_with(|| Program {
                    name: Arc::clone(name),
                    average: 0.0,
                    peak: -1.0,
                    total: 0.0,
                    when: 0,
                    path: self.paths.get(name).cloned(),
                });
                program.average += value;
                // Замеры идут раз в секунду.
                program.total += f64::from(value) * f64::from(minute.samples);
                if value > program.peak {
                    (program.peak, program.when) = (value, minute.time);
                }
            }
        }
        // Меньше этого в таблице были бы одни нули.
        let least = if matches!(metric, Metric::Cpu | Metric::Gpu) { 0.05 } else { 1.0 };
        let mut programs: Vec<Program> = programs
            .into_values()
            .filter(|p| p.peak >= least)
            .map(|p| Program { average: p.average / count as f32, ..p })
            .collect();
        programs.sort_unstable_by(|a, b| {
            b.average.total_cmp(&a.average).then_with(|| a.name.cmp(&b.name))
        });
        Report { now, points, programs }
    }
}

pub fn minute_now() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs() as i64 / 60
}

/// Часы и минуты по местному времени.
fn clock(minute: i64) -> String {
    let time = local_time((minute * 60 + 11_644_473_600) * 10_000_000);
    time.map_or_else(String::new, |t| format!("{:02}:{:02}", t.wHour, t.wMinute))
}

/// Что выбрано на вкладке.
pub struct History {
    metric: Metric,
    period: i64,
    chosen: Option<i64>,
    /// Имя файла выделенной программы.
    selected: Option<Arc<str>>,
    /// Что написать о ней внизу окна.
    pub path: Option<String>,
}

impl Default for History {
    fn default() -> Self {
        Self { metric: Metric::Cpu, period: PERIODS[0].0, chosen: None, selected: None, path: None }
    }
}

impl App {
    pub fn history_tab(&mut self, ui: &mut Ui) {
        ui.horizontal(|ui| {
            for (metric, title, _) in METRICS {
                ui.selectable_value(&mut self.history.metric, metric, title.get());
            }
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                for (period, title) in PERIODS.into_iter().rev() {
                    ui.selectable_value(&mut self.history.period, period, title.get());
                }
            });
        });
        ui.add_space(4.0);

        let History { metric, period, chosen, .. } = self.history;
        let journal = &self.shared.journal;
        let read = |chosen| {
            journal.lock().unwrap_or_else(PoisonError::into_inner).report(metric, period, chosen)
        };
        let mut report = read(chosen);
        let before = chosen;
        // Выбранная минута могла уйти за край графика.
        if chosen.is_some_and(|c| !report.points.iter().any(|p| p.0 == c)) {
            self.history.chosen = None;
        }
        if let Some(clicked) = plot(ui, &report, metric, period, self.history.chosen) {
            self.history.chosen = if self.history.chosen == Some(clicked) { None } else { Some(clicked) };
        }
        ui.add_space(4.0);
        ui.horizontal(|ui| {
            let from = report.points.first().map_or(report.now, |p| p.0);
            let title = match self.history.chosen {
                Some(minute) => say!("Нагрузка в {}", "Load at {}", clock(minute)),
                None => say!("Нагрузка с {} до {}", "Load from {} to {}", clock(from), clock(report.now)),
            };
            ui.label(RichText::new(title).strong());
            if self.history.chosen.is_some() {
                if ui.button(tr("За всё время", "Whole period")).clicked() {
                    self.history.chosen = None;
                }
            } else {
                let hint = tr("щёлкните по графику, чтобы выбрать минуту", "click the graph to pick a minute");
                ui.label(RichText::new(hint).weak());
            }
        });
        let note = match metric {
            Metric::Disk => tr(
                "У программ учтены все чтения и записи, не только на диск.",
                "For programs, all reads and writes are counted, not only those to the disk.",
            ),
            Metric::Net if !self.is_admin => tr(
                "По программам обмен виден только с правами администратора (щит вверху).",
                "Use by each program is visible only to an administrator (the shield above).",
            ),
            _ => tr(
                "Записывается, пока программа открыта, в том числе свёрнутой. При закрытии стирается.",
                "Recorded while this program is open, even minimized. Erased when it is closed.",
            ),
        };
        ui.add(Label::new(RichText::new(note).weak()).truncate());
        ui.add_space(4.0);
        if self.history.chosen != before {
            report = read(self.history.chosen);
            ui.request_repaint();
        }
        self.programs_table(ui, &report);
        let selected = report.programs.iter().find(|p| Some(&p.name) == self.history.selected.as_ref());
        self.history.path = selected.map(|p| match &p.path {
            Some(path) => path.to_string(),
            None => tr(
                "Где лежит файл, неизвестно: процесс защищён Windows",
                "File location is unknown: the process is protected by Windows",
            )
            .into(),
        });
    }

    fn programs_table(&mut self, ui: &mut Ui, report: &Report) {
        let metric = self.history.metric;
        let one_minute = self.history.chosen.is_some();
        let format = |value: f32| match metric {
            Metric::Cpu | Metric::Gpu => format!("{value:.1}%"),
            Metric::Memory => say!("{:.1} МБ", "{:.1} MB", value / 1048576.0),
            Metric::Disk | Metric::Net => speed(f64::from(value)),
        };
        self.icons.set_scale(ui.ctx().pixels_per_point());
        let mut missing = Vec::new();
        let mut selected = None;
        let mut action = None;
        // О сети обычно спрашивают, сколько скачано, а не с какой средней скоростью.
        let second = match metric {
            Metric::Net => tr("Всего", "Total"),
            _ => tr("В среднем", "Average"),
        };
        let titles: &[&str] = match one_minute {
            true => &[tr("Программа", "Program"), second],
            false => &[
                tr("Программа", "Program"),
                second,
                tr("Максимум", "Peak"),
                tr("Когда", "When"),
            ],
        };
        let mut table = TableBuilder::new(ui)
            .id_salt(("history", one_minute))
            .striped(true)
            .sense(Sense::click())
            .cell_layout(Layout::left_to_right(Align::Center))
            .auto_shrink(false)
            .column(Column::remainder().at_least(200.0).clip(true));
        for _ in &titles[1..] {
            table = table.column(Column::exact(120.0));
        }
        table
            .header(24.0, |mut header| {
                for (i, title) in titles.iter().enumerate() {
                    header.col(|ui| {
                        let layout = match i {
                            0 => Layout::left_to_right(Align::Center),
                            _ => Layout::right_to_left(Align::Center),
                        };
                        ui.with_layout(layout, |ui| {
                            ui.add(Label::new(RichText::new(*title).strong()).selectable(false));
                        });
                    });
                }
            })
            .body(|body| {
                body.rows(28.0, report.programs.len(), |mut line| {
                    let program = &report.programs[line.index()];
                    let running = self.snapshot.processes.iter().any(|p| p.name == program.name);
                    line.set_selected(self.history.selected.as_ref() == Some(&program.name));
                    line.col(|ui| {
                        // Значок есть, только если программа ещё работает.
                        let list = &self.snapshot.processes;
                        let id = list.iter().find(|p| p.name == program.name);
                        let id = id.map(|p| IconId::Process(p.key));
                        icon(ui, id.as_ref().and_then(|id| self.icons.get(id)));
                        if let Some(id) = id.filter(|id| !self.icons.is_requested(id)) {
                            missing.push(id);
                        }
                        let title = self.titles.get(&program.name).unwrap_or(&program.name);
                        let label = Label::new(&**title).selectable(false).truncate();
                        let label = ui.add(label);
                        if *title != program.name {
                            label.on_hover_text(&*program.name);
                        }
                    });
                    line.col(|ui| {
                        let shown = match metric {
                            Metric::Net => volume(program.total),
                            _ => format(program.average),
                        };
                        number(ui, shown, true);
                    });
                    if !one_minute {
                        line.col(|ui| number(ui, format(program.peak), true));
                        line.col(|ui| number(ui, clock(program.when), true));
                    }
                    let response = line.response();
                    if response.clicked() || response.secondary_clicked() {
                        selected = Some(Arc::clone(&program.name));
                    }
                    response.context_menu(|ui| {
                        let known = program.path.is_some();
                        let open = egui::Button::new(OPEN_LOCATION.get());
                        if ui.add_enabled(known, open).clicked()
                            && let Some(path) = &program.path
                        {
                            action = Some(Action::ShowFile(path.to_string()));
                            ui.close();
                        }
                        let copy = egui::Button::new(tr("Скопировать путь", "Copy path"));
                        if ui.add_enabled(known, copy).clicked()
                            && let Some(path) = &program.path
                        {
                            ui.ctx().copy_text(path.to_string());
                            ui.close();
                        }
                        ui.separator();
                        // У закрытой программы процессов уже нет.
                        let find = egui::Button::new(tr("Показать в процессах", "Show in processes"));
                        if ui.add_enabled(running, find).clicked() {
                            action = Some(Action::FindProgram(program.name.to_string()));
                            ui.close();
                        }
                    });
                });
            });
        self.icons.request(missing);
        if selected.is_some() {
            self.history.selected = selected;
            self.message = None;
            ui.request_repaint();
        }
        if let Some(action) = action {
            self.apply(action);
            ui.request_repaint();
        }
    }
}

fn volume(bytes: f64) -> String {
    let mib = bytes / 1048576.0;
    match mib {
        1024.0.. => say!("{:.1} ГБ", "{:.1} GB", mib / 1024.0),
        1.0.. => say!("{mib:.1} МБ", "{mib:.1} MB"),
        _ => say!("{:.0} КБ", "{:.0} KB", (mib * 1024.0).ceil()),
    }
}

/// Рисует график и возвращает минуту, по которой щёлкнули.
fn plot(ui: &mut Ui, report: &Report, metric: Metric, period: i64, chosen: Option<i64>) -> Option<i64> {
    let size = Vec2::new(ui.available_width(), HEIGHT);
    let (full, response) = ui.allocate_exact_size(size, Sense::click());
    let response = response.on_hover_cursor(CursorIcon::PointingHand);
    let mut rect = full;
    rect.max.y -= 18.0;
    let color = METRICS[metric as usize].2;
    let painter = ui.painter_at(rect);
    let visuals = ui.visuals();
    let weak = visuals.weak_text_color();
    painter.rect_filled(rect, 4.0, visuals.extreme_bg_color);
    if report.points.is_empty() {
        let text = tr("Нет данных", "No data");
        painter.text(rect.center(), Align2::CENTER_CENTER, text, FontId::proportional(14.0), weak);
        return None;
    }

    // Всё, кроме сети, измеряется в процентах.
    let (top, describe): (f32, fn(f32) -> String) = match metric {
        Metric::Net => {
            let highest = report.points.iter().map(|p| p.1).fold(graphs::MIN_SPEED, f32::max);
            (graphs::scale(highest), |v| speed(f64::from(v)))
        }
        _ => (100.0, |v| format!("{v:.0}%")),
    };
    let start = report.now - (period - 1);
    let step = rect.width() / (period - 1) as f32;
    let x = |minute: i64| rect.left() + (minute - start) as f32 * step;
    let at = |&(minute, value): &(i64, f32)| {
        let y = egui::lerp(rect.bottom()..=rect.top() + 2.0, (value / top).clamp(0.0, 1.0));
        Pos2::new(x(minute), y)
    };
    // Пока компьютер спал, записей не было: в этом месте линия прерывается.
    for part in report.points.chunk_by(|a, b| b.0 - a.0 <= 1) {
        if let [only] = part {
            painter.circle_filled(at(only), 2.0, color);
        }
        area(&painter, rect, part.iter().map(at).collect(), 1.5, color);
    }
    let grid = Stroke::new(1.0, weak.gamma_multiply(0.25));
    for quarter in 1..4 {
        painter.hline(rect.x_range(), rect.bottom() - rect.height() * quarter as f32 / 4.0, grid);
    }
    let small = FontId::proportional(10.5);
    painter.text(rect.min + Vec2::new(4.0, 1.0), Align2::LEFT_TOP, describe(top), small.clone(), weak);
    for sixth in 0..=6 {
        let minute = start + (period - 1) * sixth / 6;
        let align = match sixth {
            0 => Align2::LEFT_TOP,
            6 => Align2::RIGHT_TOP,
            _ => Align2::CENTER_TOP,
        };
        let place = Pos2::new(x(minute), rect.bottom() + 2.0);
        ui.painter().text(place, align, clock(minute), small.clone(), weak);
    }
    if let Some(minute) = chosen {
        painter.vline(x(minute), rect.y_range(), Stroke::new(2.0, visuals.strong_text_color()));
    }

    let pointer = response.hover_pos().or_else(|| response.interact_pointer_pos())?;
    let nearest = report.points.iter().min_by(|a, b| {
        (at(a).x - pointer.x).abs().total_cmp(&(at(b).x - pointer.x).abs())
    })?;
    // Там, где записей нет, подсказка вводила бы в заблуждение.
    if (at(nearest).x - pointer.x).abs() > step.max(8.0) {
        return None;
    }
    let text = format!("{}: {}", clock(nearest.0), describe(nearest.1));
    mark(ui, &painter, rect, at(nearest), text, color);
    response.clicked().then_some(nearest.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snapshot(list: &[(&str, f32)]) -> Snapshot {
        let processes = list
            .iter()
            .map(|&(name, cpu)| Process { name: name.into(), cpu, ..Default::default() })
            .collect();
        let cpu = list.iter().map(|p| p.1).sum();
        Snapshot { processes, cpu, has_rates: true, ..Default::default() }
    }

    #[test]
    fn finds_what_loaded_and_when() {
        let mut journal = Journal::default();
        // Две копии одной программы складываются, а замеры внутри минуты усредняются.
        journal.add(&snapshot(&[("game", 10.0), ("game", 10.0), ("mail", 2.0)]), 100);
        journal.add(&snapshot(&[("game", 40.0), ("mail", 4.0)]), 100);
        journal.add(&snapshot(&[("mail", 90.0)]), 101);
        let report = journal.report(Metric::Cpu, 60, None);
        assert_eq!(report.now, 101);
        assert_eq!(report.points, [(100, 33.0), (101, 90.0)]);
        let found = |name: &str, average, peak, when| Program { name: name.into(), average, peak, when, path: None, total: 0.0 };
        let plain = |report: Report| -> Vec<Program> {
            report.programs.into_iter().map(|p| Program { total: 0.0, ..p }).collect()
        };
        assert_eq!(plain(report), [found("mail", 46.5, 90.0, 101), found("game", 15.0, 30.0, 100)]);

        let minute = journal.report(Metric::Cpu, 60, Some(100));
        assert_eq!(minute.points.len(), 2);
        assert_eq!(plain(minute), [found("game", 30.0, 30.0, 100), found("mail", 3.0, 3.0, 100)]);
        assert!(journal.report(Metric::Disk, 60, None).points.is_empty());
        assert_eq!(journal.report(Metric::Cpu, 1, None).points, [(101, 90.0)]);
    }

    #[test]
    fn counts_how_much_was_downloaded() {
        let mut journal = Journal::default();
        for (minute, seconds, rate) in [(100, 60, 1000.0), (101, 30, 5000.0)] {
            let mut snapshot = snapshot(&[("browser", 0.0), ("mail", 0.0)]);
            snapshot.processes[0].net = Some([rate, rate / 10.0]);
            snapshot.load.net = Some(crate::load::Net { down: rate, up: rate / 10.0 });
            for _ in 0..seconds {
                journal.add(&snapshot, minute);
            }
        }
        let report = journal.report(Metric::Net, 60, None);
        assert_eq!(report.points, [(100, 1100.0), (101, 5500.0)]);
        assert_eq!(report.programs.len(), 1);
        let browser = &report.programs[0];
        assert_eq!((browser.total, browser.peak, browser.when), (60.0 * 1100.0 + 30.0 * 5500.0, 5500.0, 101));
        assert_eq!(volume(browser.total), "226 КБ");
        assert_eq!(volume(3.0 * 1048576.0), "3.0 МБ");
        assert_eq!(volume(2.5 * 1073741824.0), "2.5 ГБ");
    }

    #[test]
    fn remembers_path_after_program_closes() {
        let process = |pid, created, name: &str| Process {
            key: ProcKey { pid, created },
            name: name.into(),
            ..Default::default()
        };
        let mut journal = Journal::default();
        let list = [process(2, 20, "setup.exe"), process(1, 10, "setup.exe"), process(3, 5, "lsass.exe")];
        let path = |key: ProcKey| (key.pid != 3).then(|| format!("D:\\{}\\setup.exe", key.pid));
        journal.learn_paths(&list, path);
        // Второй раз об этих же процессах не спрашивают.
        journal.learn_paths(&list, |_| panic!("лишний вопрос"));
        journal.learn_paths(&[], |_| None);
        assert_eq!(journal.paths.get("setup.exe").map(|p| &**p), Some("D:\\2\\setup.exe"));
        assert!(!journal.paths.contains_key("lsass.exe"));
        journal.add(&snapshot(&[("setup.exe", 9.0)]), 100);
        let report = journal.report(Metric::Cpu, 60, None);
        assert_eq!(report.programs[0].path.as_deref(), Some("D:\\2\\setup.exe"));
    }

    #[test]
    fn keeps_a_day_and_only_noticeable_programs() {
        let mut journal = Journal::default();
        let names: Vec<String> = (0..100).map(|i| format!("p{i}")).collect();
        let list: Vec<(&str, f32)> =
            names.iter().enumerate().map(|(i, n)| (n.as_str(), i as f32 / 100.0)).collect();
        let busy = snapshot(&list);
        for minute in 0..KEEP as i64 + 200 {
            journal.add(&busy, minute);
        }
        assert_eq!(journal.minutes.len(), KEEP - 1);
        assert!(journal.minutes.iter().all(|m| m.programs.len() == TOP));
        assert_eq!(journal.report(Metric::Cpu, KEEP as i64, None).points.len(), KEEP);
        // Часы перевели назад: записи «из будущего» не остаются.
        journal.add(&busy, 1000);
        assert!(journal.minutes.iter().all(|m| m.time < 1000));
        assert_eq!(journal.report(Metric::Cpu, 60, None).now, 1000);
    }
}
