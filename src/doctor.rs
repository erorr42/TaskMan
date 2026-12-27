//! «Почему тормозит?»: смотрит на последние секунды и простыми словами говорит, что мешает.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;

use egui::{Align, Color32, Layout, RichText};

use crate::graphs::{clock, mem_percent, speed};
use crate::lang::{Text, say, tr};
use crate::model::group_key;
use crate::sys::{self, Snapshot};
use crate::{ACCENT, Action, App, HEAT_COLOR, KILL_COLOR};

pub const WHY_SLOW: Text = Text("Почему тормозит?", "Why is it slow?");

/// По стольким последним замерам делается вывод: один всплеск ни о чём не говорит.
const SPAN: usize = 10;
/// Меньше — ещё рано судить.
const ENOUGH: usize = 3;

/// Сколько занимает одна программа, все её процессы вместе.
#[derive(Clone, Copy, Default)]
struct Use {
    cpu: f32,
    memory: u64,
    io: f64,
    gpu: f32,
}

/// Замер, от которого осталось только нужное для вывода.
struct Brief {
    cpu: f32,
    /// Самое занятое ядро.
    core: f32,
    cores: usize,
    memory: f32,
    disk: f32,
    gpu: f32,
    temperature: Option<f32>,
    clock: Option<f64>,
    programs: HashMap<Arc<str>, Use>,
}

impl Brief {
    fn of(s: &Snapshot) -> Self {
        let mut programs: HashMap<Arc<str>, Use> = HashMap::new();
        for p in &s.processes {
            let sum = programs.entry(group_key(&p.name)).or_default();
            sum.cpu += p.cpu;
            sum.memory += p.memory;
            sum.io += p.io;
            sum.gpu += p.gpu.unwrap_or(0.0);
        }
        Self {
            cpu: s.cpu,
            core: s.cores.iter().copied().fold(0.0, f32::max),
            cores: s.cores.len(),
            memory: if s.mem_total > 0 { mem_percent(s) } else { 0.0 },
            disk: s.load.disk.map_or(0.0, |disk| disk.busy),
            gpu: s.load.gpu.map_or(0.0, |gpu| gpu.busy),
            temperature: s.load.gpu.and_then(|gpu| gpu.temperature),
            clock: s.load.cpu_clock,
            programs,
        }
    }
}

#[derive(Default)]
pub struct Doctor {
    briefs: VecDeque<Brief>,
    /// Открыто окошко с выводом.
    pub open: bool,
    /// Программы, чьи окна сейчас не отвечают.
    hung: Vec<Arc<str>>,
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
enum Level {
    /// Стоит знать, но это не беда.
    Note,
    Warm,
    Hot,
}

#[derive(Debug, PartialEq)]
struct Finding {
    level: Level,
    title: String,
    advice: String,
    /// Кто больше всех в этом виноват: имя файла маленькими буквами.
    who: Option<Arc<str>>,
}

impl Doctor {
    pub fn add(&mut self, snapshot: &Snapshot) {
        if !snapshot.has_rates {
            return;
        }
        if self.briefs.len() == SPAN {
            self.briefs.pop_front();
        }
        self.briefs.push_back(Brief::of(snapshot));
        if self.open {
            self.look_for_hung(snapshot);
        }
    }

    fn look_for_hung(&mut self, snapshot: &Snapshot) {
        let pids = if cfg!(test) { HashSet::new() } else { sys::hung_processes() };
        self.hung = snapshot.processes.iter().filter(|p| pids.contains(&p.key.pid)).map(|p| group_key(&p.name)).collect();
        self.hung.sort();
        self.hung.dedup();
    }

    fn average(&self, value: impl Fn(&Brief) -> f32) -> f32 {
        self.briefs.iter().map(value).sum::<f32>() / self.briefs.len().max(1) as f32
    }

    /// Кто в среднем занимает больше всех и сколько.
    fn top(&self, value: impl Fn(&Use) -> f64) -> Option<(Arc<str>, f64)> {
        let mut sums: HashMap<&Arc<str>, f64> = HashMap::new();
        for (name, one) in self.briefs.iter().flat_map(|brief| &brief.programs) {
            *sums.entry(name).or_default() += value(one);
        }
        let count = self.briefs.len() as f64;
        let top = sums.into_iter().max_by(|a, b| a.1.total_cmp(&b.1).then_with(|| b.0.cmp(a.0)))?;
        (top.1 > 0.0).then(|| (Arc::clone(top.0), top.1 / count))
    }

    /// Выводы, самые важные первыми. `None` — данных ещё мало. `base` — обычная частота процессора.
    fn findings(&self, base: Option<f64>, title: &impl Fn(&Arc<str>) -> String) -> Option<Vec<Finding>> {
        if self.briefs.len() < ENOUGH {
            return None;
        }
        let mut found = Vec::new();
        let mut add = |level, title: String, advice: String, who| found.push(Finding { level, title, advice, who });
        for name in &self.hung {
            add(
                Level::Hot,
                say!("{} не отвечает", "{} is not responding", title(name)),
                tr("Подождите немного: возможно, программа занята. Если не проходит, завершите её.", "Wait a little: the program may be busy. If it does not recover, end it.").into(),
                Some(Arc::clone(name)),
            );
        }

        let cpu = self.average(|b| b.cpu);
        let top = self.top(|one| f64::from(one.cpu));
        let mostly = |who: &Option<(Arc<str>, f64)>| {
            who.as_ref().map_or_else(String::new, |(name, load)| {
                say!("Больше всех занимает {}: {load:.0}%.", "{} uses the most: {load:.0}%.", title(name))
            })
        };
        if cpu >= 70.0 {
            let level = if cpu >= 90.0 { Level::Hot } else { Level::Warm };
            let advice = mostly(&top) + tr(" Закройте её или ограничьте: правая кнопка → «Ограничить процессор…».", " Close it or limit it: right-click → “Limit processor use…”.");
            add(level, say!("Процессор занят на {cpu:.0}%", "The processor is {cpu:.0}% busy"), advice, top.as_ref().map(|t| Arc::clone(&t.0)));
        } else {
            let cores = self.briefs.back().map_or(0, |b| b.cores);
            let one = 100.0 / cores.max(1) as f64;
            let core = self.average(|b| b.core);
            // Программа, которая умеет работать только на одном ядре, упирается именно в него.
            if let Some((name, _)) = top.filter(|(_, load)| cores > 1 && core >= 85.0 && *load >= one * 0.8 && *load < one * 1.6) {
                add(
                    Level::Note,
                    say!("{} полностью заняла одно ядро из {cores}", "{} fully uses one core of {cores}", title(&name)),
                    tr("Она может работать медленно сама, но остальным программам это почти не мешает.", "It may be slow itself, but it hardly disturbs other programs.").into(),
                    Some(name),
                );
            }
        }
        let now = self.average(|b| b.clock.unwrap_or(0.0) as f32);
        if let Some(base) = base
            && self.briefs.iter().all(|b| b.clock.is_some())
            && cpu >= 40.0
            && f64::from(now) < base * 0.7
        {
            add(
                Level::Warm,
                say!("Процессор работает медленнее обычного: {} вместо {}", "The processor is slower than usual: {} instead of {}", clock(f64::from(now)), clock(base)),
                tr("Так бывает при перегреве, разряженной батарее или в режиме экономии. Проверьте охлаждение и «Режим питания» в параметрах Windows.", "This happens when it overheats, the battery is low or power saving is on. Check the cooling and “Power mode” in Windows settings.").into(),
                None,
            );
        }

        let memory = self.average(|b| b.memory);
        if memory >= 80.0 {
            let top = self.top(|one| one.memory as f64);
            let who = top.as_ref().map_or_else(String::new, |(name, bytes)| {
                say!("Больше всех занимает {}: {:.1} ГБ.", "{} uses the most: {:.1} GB.", title(name), bytes / f64::from(1 << 30))
            });
            let advice = who + tr(" Когда память кончается, Windows переносит часть на диск, и всё замедляется. Закройте лишнее.", " When memory runs out, Windows moves part of it to the disk and everything slows down. Close what you do not need.");
            let level = if memory >= 90.0 { Level::Hot } else { Level::Warm };
            add(level, say!("Память занята на {memory:.0}%", "Memory is {memory:.0}% full"), advice, top.map(|t| t.0));
        }

        let disk = self.average(|b| b.disk);
        if disk >= 70.0 {
            let top = self.top(|one| one.io);
            let who = top.as_ref().map_or_else(String::new, |(name, bytes)| {
                say!("Больше всех читает и пишет {}: {}.", "{} reads and writes the most: {}.", title(name), speed(*bytes))
            });
            let advice = who + tr(" Подождите, пока закончит: это может быть обновление, проверка антивируса или копирование.", " Wait until it finishes: it may be an update, an antivirus scan or copying.");
            let level = if disk >= 90.0 { Level::Hot } else { Level::Warm };
            add(level, say!("Диск занят на {disk:.0}%", "The disk is {disk:.0}% busy"), advice, top.map(|t| t.0));
        }

        let hot = self.briefs.iter().filter_map(|b| b.temperature).fold(0.0, f32::max);
        if hot >= 85.0 {
            add(
                if hot >= 92.0 { Level::Hot } else { Level::Warm },
                say!("Видеокарта нагрелась до {hot:.0} °C", "The graphics card is at {hot:.0} °C"),
                tr("От перегрева она работает медленнее. Проверьте, крутятся ли вентиляторы и не забит ли корпус пылью.", "It slows down when overheated. Check that the fans spin and there is no dust inside.").into(),
                None,
            );
        }
        let gpu = self.average(|b| b.gpu);
        if gpu >= 90.0 {
            let top = self.top(|one| f64::from(one.gpu));
            let who = top.as_ref().map_or_else(String::new, |(name, _)| say!("Её занимает {}.", "It is used by {}.", title(name)));
            let advice = who + tr(" Для игры это нормально. Чтобы стало плавнее, снизьте в ней качество графики.", " This is normal for a game. To make it smoother, lower its graphics quality.");
            add(Level::Note, say!("Видеокарта занята на {gpu:.0}%", "The graphics card is {gpu:.0}% busy"), advice, top.map(|t| t.0));
        }
        found.sort_by_key(|finding| std::cmp::Reverse(finding.level));
        Some(found)
    }
}

impl App {
    pub fn open_doctor(&mut self) {
        self.doctor.open = true;
        self.doctor.look_for_hung(&self.snapshot);
    }

    pub fn doctor_dialog(&mut self, ctx: &egui::Context) {
        if !self.doctor.open {
            return;
        }
        let title = |name: &Arc<str>| {
            let known = self.snapshot.processes.iter().find(|p| group_key(&p.name) == *name);
            known.map_or_else(|| name.to_string(), |p| p.title.to_string())
        };
        let findings = self.doctor.findings(crate::load::base_clock(), &title);
        let (mut close, mut show) = (false, None);
        let modal = egui::Modal::new(egui::Id::unique("doctor")).show(ctx, |ui| {
            ui.set_width(560.0);
            ui.label(RichText::new(WHY_SLOW.get()).size(16.0).strong());
            ui.add_space(6.0);
            match &findings {
                None => _ = ui.label(tr("Смотрю на компьютер несколько секунд…", "Watching the computer for a few seconds…")),
                Some(list) if list.is_empty() => {
                    ui.label(RichText::new(tr("Сейчас ничего не мешает", "Nothing is in the way right now")).strong());
                    ui.label(tr("Оставьте TaskMan открытым и нажмите эту кнопку, когда снова затормозит. Что было раньше, видно на вкладке «История».", "Keep TaskMan open and press this button when it slows down again. The “History” tab shows what happened before."));
                }
                Some(list) => {
                    for finding in list {
                        let color = match finding.level {
                            Level::Hot => KILL_COLOR,
                            Level::Warm => HEAT_COLOR,
                            Level::Note => ACCENT,
                        };
                        paragraph(ui, finding, color, &mut show);
                        ui.add_space(8.0);
                    }
                }
            }
            ui.add_space(6.0);
            ui.separator();
            if findings.is_some() {
                let d = &self.doctor;
                let numbers = say!(
                    "В среднем за последние секунды: процессор {:.0}%, память {:.0}%, диск {:.0}%, видеокарта {:.0}%",
                    "Average of the last seconds: processor {:.0}%, memory {:.0}%, disk {:.0}%, graphics card {:.0}%",
                    d.average(|b| b.cpu),
                    d.average(|b| b.memory),
                    d.average(|b| b.disk),
                    d.average(|b| b.gpu)
                );
                ui.label(RichText::new(numbers).weak());
            }
            ui.add_space(4.0);
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                close = ui.button(tr("Закрыть", "Close")).clicked();
            });
        });
        if close || modal.should_close() || show.is_some() {
            self.doctor.open = false;
        }
        if let Some(name) = show {
            self.apply(Action::FindProgram(name));
            ctx.request_repaint();
        }
    }
}

fn paragraph(ui: &mut egui::Ui, finding: &Finding, color: Color32, show: &mut Option<String>) {
    ui.horizontal_top(|ui| {
        let (rect, _) = ui.allocate_exact_size(egui::Vec2::new(12.0, 20.0), egui::Sense::hover());
        ui.painter().circle_filled(rect.center(), 5.0, color);
        ui.vertical(|ui| {
            ui.label(RichText::new(&finding.title).strong());
            ui.add(egui::Label::new(finding.advice.trim()).wrap());
            if let Some(name) = &finding.who
                && ui.button(tr("Показать в списке", "Show in the list")).clicked()
            {
                *show = Some(name.to_string());
            }
        });
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::load::{Disk, Gpu, Load};
    use crate::sys::{ProcKey, Process};

    fn snapshot(cpu: f32, core: f32, programs: &[(&str, f32, u64)]) -> Snapshot {
        let process = |(n, (name, cpu, memory)): (usize, &(&str, f32, u64))| Process {
            key: ProcKey { pid: n as u32 + 1, created: 1 },
            name: (*name).into(),
            title: (*name).into(),
            cpu: *cpu,
            memory: *memory,
            io: f64::from(*cpu) * 1e6,
            gpu: Some(*cpu),
            ..Default::default()
        };
        Snapshot {
            processes: programs.iter().enumerate().map(process).collect(),
            cpu,
            cores: vec![core, 1.0, 1.0, 1.0],
            mem_used: 40,
            mem_total: 100,
            has_rates: true,
            load: Load::default(),
        }
    }

    fn findings(s: &Snapshot, base: Option<f64>) -> Vec<(Level, String, Option<Arc<str>>)> {
        let mut doctor = Doctor::default();
        for _ in 0..ENOUGH {
            assert!(doctor.findings(base, &|name| name.to_string()).is_none());
            doctor.add(s);
        }
        let list = doctor.findings(base, &|name| name.to_string()).unwrap();
        list.into_iter().map(|f| (f.level, f.title, f.who)).collect()
    }

    #[test]
    fn calm_computer_has_no_findings() {
        assert_eq!(findings(&snapshot(20.0, 60.0, &[("a.exe", 5.0, 10)]), Some(4e9)), []);
    }

    #[test]
    fn names_the_reason_and_the_culprit() {
        // Два процесса одной программы вместе занимают больше всех.
        let mut s = snapshot(95.0, 99.0, &[("Game.exe", 30.0, 10), ("game.exe", 30.0, 10), ("b.exe", 35.0, 5 << 30)]);
        (s.mem_used, s.mem_total) = (85, 100);
        let list = findings(&s, None);
        assert_eq!(list[0], (Level::Hot, "Процессор занят на 95%".into(), Some("game.exe".into())));
        assert_eq!(list[1], (Level::Warm, "Память занята на 85%".into(), Some("b.exe".into())));

        s = snapshot(26.0, 100.0, &[("old.exe", 25.0, 1)]);
        assert_eq!(findings(&s, None), [(Level::Note, "old.exe полностью заняла одно ядро из 4".into(), Some("old.exe".into()))]);

        s = snapshot(10.0, 10.0, &[("copy.exe", 5.0, 1)]);
        s.load.disk = Some(Disk { busy: 98.0, read: 1.0, write: 1.0 });
        s.load.gpu = Some(Gpu { busy: 97.0, temperature: Some(95.0), ..Default::default() });
        let titles: Vec<String> = findings(&s, None).into_iter().map(|f| f.1).collect();
        assert_eq!(titles, ["Диск занят на 98%", "Видеокарта нагрелась до 95 °C", "Видеокарта занята на 97%"]);
    }

    #[test]
    fn slow_clock_matters_only_under_load() {
        let mut s = snapshot(50.0, 60.0, &[("a.exe", 5.0, 1)]);
        s.load.cpu_clock = Some(1.2e9);
        assert!(findings(&s, Some(4e9))[0].1.starts_with("Процессор работает медленнее обычного"));
        assert_eq!(findings(&s, None), []);
        s.cpu = 5.0;
        assert_eq!(findings(&s, Some(4e9)), []);
    }

    #[test]
    fn one_burst_is_not_a_reason() {
        let mut doctor = Doctor::default();
        for cpu in [5.0, 5.0, 5.0, 100.0, 5.0] {
            doctor.add(&snapshot(cpu, cpu, &[("a.exe", cpu, 1)]));
        }
        assert_eq!(doctor.findings(None, &|name| name.to_string()), Some(vec![]));
        for _ in 0..50 {
            doctor.add(&snapshot(5.0, 5.0, &[]));
        }
        assert_eq!(doctor.briefs.len(), SPAN);
    }
}
