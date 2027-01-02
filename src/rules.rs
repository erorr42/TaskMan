//! Правила для программ: предел процессора, ядра и приоритет при каждом запуске.
//! И предупреждение о программе, которая долго занимает процессор.
//!
//! За новыми процессами следит фоновый поток, поэтому всё работает и при свёрнутом окне.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use egui::{Align, Layout, RichText};
use windows_sys::Win32::System::Threading::NORMAL_PRIORITY_CLASS;

use crate::App;
use crate::graphs::mem_percent;
use crate::lang::{Text, say, tr};
use crate::limits::Limits;
use crate::model::group_key;
use crate::sys::{self, ProcKey, Process, Snapshot};

pub const RULES: Text = Text("Правила…", "Rules…");

pub const LOADS: [u32; 3] = [25, 50, 80];
pub const MINUTES: [u32; 3] = [1, 5, 15];
pub const MEMORY: [u32; 3] = [80, 90, 95];
/// Память должна быть занята столько секунд подряд: одна большая задача — ещё не беда.
const MEMORY_SECONDS: f32 = 30.0;

/// Что делать с программой. Пустое поле — не вмешиваться.
#[derive(Clone, PartialEq, Debug)]
pub struct Rule {
    /// Имя файла маленькими буквами: по нему процессы собираются и в группы.
    pub program: Arc<str>,
    pub percent: Option<u32>,
    /// По биту на каждое ядро.
    pub cores: Option<usize>,
    pub priority: Option<u32>,
}

impl Rule {
    fn is_empty(&self) -> bool {
        self.percent.is_none() && self.cores.is_none() && self.priority.is_none()
    }

    fn describe(&self) -> String {
        let mut parts = Vec::new();
        if let Some(percent) = self.percent {
            parts.push(say!("не больше {percent}% процессора", "no more than {percent}% of the processor"));
        }
        if let Some(cores) = self.cores {
            parts.push(say!("ядер: {}", "cores: {}", cores.count_ones()));
        }
        let known = sys::PRIORITIES.iter().find(|(class, _)| Some(*class) == self.priority);
        if let Some((_, title)) = known {
            parts.push(say!("приоритет «{}»", "priority: {}", title.get()));
        }
        parts.join(", ")
    }

    /// Строка для файла настроек.
    pub fn to_text(&self) -> String {
        let show = |value: Option<String>| value.unwrap_or_else(|| "-".into());
        // Черта в имени файла невозможна.
        format!(
            "{}|{}|{}|{}",
            self.program,
            show(self.percent.map(|v| v.to_string())),
            show(self.cores.map(|v| format!("{v:x}"))),
            show(self.priority.map(|v| v.to_string())),
        )
    }

    pub fn parse(text: &str) -> Option<Self> {
        let parts: Vec<&str> = text.split('|').collect();
        let [program, percent, cores, priority] = parts[..] else { return None };
        let known = |class: &u32| sys::PRIORITIES.iter().any(|(c, _)| c == class);
        let rule = Self {
            program: group_key(program.trim()),
            percent: percent.parse().ok().filter(|v| (1..=100).contains(v)),
            cores: usize::from_str_radix(cores, 16).ok().filter(|v| *v != 0),
            priority: priority.parse().ok().filter(known),
        };
        (!rule.program.is_empty() && !rule.is_empty()).then_some(rule)
    }
}

/// О чём предупреждать.
#[derive(Clone, PartialEq, Debug)]
pub struct Alert {
    /// О долгой нагрузке на процессор.
    pub on: bool,
    /// Доля всего процессора.
    pub load: u32,
    pub minutes: u32,
    /// О том, что кончается память.
    pub memory: bool,
    pub memory_percent: u32,
    /// О новой программе в автозагрузке.
    pub startup: bool,
}

impl Default for Alert {
    fn default() -> Self {
        Self { on: false, load: 80, minutes: 5, memory: false, memory_percent: 90, startup: true }
    }
}

#[derive(Default)]
pub struct Rules {
    pub list: Vec<Rule>,
    pub alert: Alert,
    /// Процессы, с которыми уже разобрались: второй раз правило не навязывается.
    seen: HashSet<ProcKey>,
}

impl Rules {
    pub fn get(&self, program: &str) -> Option<&Rule> {
        self.list.iter().find(|rule| *rule.program == *program)
    }

    /// Меняет правило, а если его нет — создаёт. Пустое правило исчезает.
    pub fn change(&mut self, program: &Arc<str>, change: impl FnOnce(&mut Rule)) {
        let old = self.list.iter().position(|rule| rule.program == *program);
        let mut rule = old.map_or_else(
            || Rule { program: Arc::clone(program), percent: None, cores: None, priority: None },
            |at| self.list.remove(at),
        );
        change(&mut rule);
        if !rule.is_empty() {
            self.list.push(rule);
            self.list.sort_by(|a, b| a.program.cmp(&b.program));
        }
    }

    /// Применяет правила к процессам, которых раньше не было.
    pub fn apply(&mut self, processes: &[Process], limits: &Mutex<Limits>) {
        let present: HashSet<ProcKey> = processes.iter().map(|p| p.key).collect();
        for rule in &self.list {
            let members: Vec<ProcKey> =
                processes.iter().filter(|p| group_key(&p.name) == rule.program).map(|p| p.key).collect();
            let fresh = members.iter().filter(|key| !self.seen.contains(key));
            // Ошибки здесь обычны: процесс уже закрылся или Windows не даёт его трогать.
            let mut unlimited = false;
            for &key in fresh {
                if let Some(class) = rule.priority {
                    let _ = sys::set_priority(key, class);
                }
                if let Some(cores) = rule.cores
                    && let Some((_, all)) = sys::affinity(key)
                    && cores & all != 0
                {
                    let _ = sys::set_affinity(key, cores & all);
                }
                // Кого запустила уже ограниченная программа, тот под её пределом с рождения.
                unlimited |= rule.percent.is_some() && lock(limits).get(key).is_none();
            }
            if unlimited {
                lock(limits).set(&members, rule.percent);
            }
        }
        self.seen = present;
    }
}

pub fn lock<T>(value: &Mutex<T>) -> MutexGuard<'_, T> {
    value.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Кто давно занимает процессор.
#[derive(Default)]
pub struct Watch(HashMap<Arc<str>, Heat>);

#[derive(Default)]
struct Heat {
    /// Сколько секунд программа занята. Короткая передышка счёт не обнуляет.
    seconds: f32,
    told: bool,
}

impl Watch {
    /// Программы, о которых пора сказать: имя и сколько процессора они занимают сейчас.
    /// О каждой говорится один раз, пока она не успокоится.
    pub fn step(&mut self, processes: &[Process], alert: &Alert, passed: f32) -> Vec<(String, f32)> {
        if !alert.on {
            self.0.clear();
            return Vec::new();
        }
        // После сна компьютера прошло много времени, но нагрузки всё это время не было.
        let passed = passed.clamp(0.0, 5.0);
        let limit = (alert.minutes * 60) as f32;
        let mut loads: HashMap<Arc<str>, (f32, &str)> = HashMap::new();
        for p in processes.iter().filter(|p| p.key.pid != 0) {
            loads.entry(group_key(&p.name)).or_insert((0.0, &p.name)).0 += p.cpu;
        }
        let mut found = Vec::new();
        for (key, (load, name)) in &loads {
            let busy = *load >= alert.load as f32;
            if !busy && !self.0.contains_key(key) {
                continue;
            }
            let heat = self.0.entry(Arc::clone(key)).or_default();
            // Остывает быстрее, чем нагревается, но не мгновенно.
            heat.seconds = (heat.seconds + if busy { passed } else { -3.0 * passed }).clamp(0.0, limit);
            if heat.seconds >= limit && !heat.told {
                heat.told = true;
                found.push(((*name).to_owned(), *load));
            }
        }
        self.0.retain(|key, heat| heat.seconds > 0.0 && loads.contains_key(key));
        found
    }
}

/// Следит, не кончается ли память.
#[derive(Default)]
pub struct MemoryWatch {
    seconds: f32,
    told: bool,
}

impl MemoryWatch {
    /// Заголовок и текст, если пора сказать. Говорится один раз, пока память не освободится.
    pub fn step(&mut self, snapshot: &Snapshot, alert: &Alert, passed: f32) -> Option<(String, String)> {
        if !alert.memory || snapshot.mem_total == 0 {
            *self = Self::default();
            return None;
        }
        let used = mem_percent(snapshot);
        let limit = alert.memory_percent as f32;
        if used < limit {
            self.seconds = 0.0;
            // Запас: иначе на самой границе уведомления шли бы одно за другим.
            self.told &= used >= limit - 5.0;
            return None;
        }
        self.seconds += passed.clamp(0.0, 5.0);
        if self.told || self.seconds < MEMORY_SECONDS {
            return None;
        }
        self.told = true;
        let mut sums: HashMap<Arc<str>, (u64, &str)> = HashMap::new();
        for p in &snapshot.processes {
            sums.entry(group_key(&p.name)).or_insert((0, &p.name)).0 += p.memory;
        }
        let top = sums.into_values().max();
        let who = top.map_or_else(String::new, |(bytes, name)| {
            let size = bytes as f64 / f64::from(1 << 30);
            say!(" Больше всех у {name}: {size:.1} ГБ.", " {name} uses the most: {size:.1} GB.")
        });
        Some((
            say!("Память занята на {used:.0}%", "Memory is {used:.0}% full"),
            say!("Скоро всё может замедлиться.{who} Нажмите, чтобы открыть TaskMan.", "Everything may slow down soon.{who} Click to open TaskMan."),
        ))
    }
}

/// Заголовок и текст уведомления о нагрузке.
pub fn notice(name: &str, load: f32, alert: &Alert) -> (String, String) {
    (
        say!("{name} нагружает процессор", "{name} is using the processor"),
        say!(
            "Уже {} мин. программа занимает больше {}% процессора, сейчас {load:.0}%. Нажмите, чтобы открыть TaskMan.",
            "For {} min. it has used more than {}% of the processor, now {load:.0}%. Click to open TaskMan.",
            alert.minutes,
            alert.load
        ),
    )
}

impl App {
    pub fn rules(&self) -> MutexGuard<'_, Rules> {
        lock(&self.shared.rules)
    }

    /// Имя, по которому живут правила этого процесса.
    pub fn program_of(&self, key: ProcKey) -> Option<Arc<str>> {
        self.find(key).map(|p| group_key(&p.name))
    }

    /// Запоминает приоритет, который у процесса сейчас, или забывает его.
    pub fn remember_priority(&mut self, key: ProcKey, on: bool) {
        let Some(program) = self.program_of(key) else { return };
        let priority = if on { sys::priority(key) } else { None };
        self.rules().change(&program, |rule| rule.priority = priority);
        self.message = Some(match (on, priority) {
            (true, None) => (false, say!("{program}: не удалось узнать приоритет", "{program}: could not read the priority")),
            (true, Some(_)) => (true, say!("{program}: приоритет будет таким при каждом запуске, пока открыт TaskMan", "{program}: this priority will be set every time it starts while TaskMan is open")),
            (false, _) => (true, say!("{program}: приоритет больше не запоминается", "{program}: the priority is no longer remembered")),
        });
    }

    /// Удаляет правило и возвращает уже запущенной программе обычные условия.
    fn drop_rule(&mut self, rule: &Rule) {
        self.rules().change(&rule.program, |r| (r.percent, r.cores, r.priority) = (None, None, None));
        let list = self.snapshot.processes.iter().filter(|p| group_key(&p.name) == rule.program);
        let keys: Vec<ProcKey> = list.map(|p| p.key).collect();
        if rule.percent.is_some() {
            lock(&self.shared.limits).set(&keys, None);
        }
        for &key in &keys {
            if rule.cores.is_some()
                && let Some((_, all)) = sys::affinity(key)
            {
                let _ = sys::set_affinity(key, all);
            }
            if rule.priority.is_some() {
                let _ = sys::set_priority(key, NORMAL_PRIORITY_CLASS);
            }
        }
        self.message = Some((true, say!("{}: правило удалено", "{}: the rule is removed", rule.program)));
    }

    pub fn rules_dialog(&mut self, ctx: &egui::Context) {
        if !self.show_rules {
            return;
        }
        let list = self.rules().list.clone();
        let mut alert = self.rules().alert.clone();
        let (mut close, mut dropped) = (false, None);
        let modal = egui::Modal::new(egui::Id::unique("rules")).show(ctx, |ui| {
            ui.set_width(520.0);
            ui.label(RichText::new(tr("Правила для программ", "Rules for programs")).size(16.0).strong());
            ui.add_space(6.0);
            if list.is_empty() {
                ui.label(RichText::new(tr(
                    "Правил пока нет. Чтобы предел процессора, ядра или приоритет ставились сами при каждом запуске программы, нажмите на неё правой кнопкой и отметьте это в окне «Ограничить процессор…» или в меню «Приоритет».",
                    "There are no rules yet. To set a processor limit, cores or priority every time a program starts, right-click it and tick the box in “Limit processor use…” or in the “Priority” menu.",
                )).weak());
            }
            egui::ScrollArea::vertical().max_height(220.0).show(ui, |ui| {
                for rule in &list {
                    ui.horizontal(|ui| {
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if ui.button(tr("Удалить", "Remove")).clicked() {
                                dropped = Some(rule.clone());
                            }
                            ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                                ui.label(&*rule.program);
                                ui.add(egui::Label::new(RichText::new(rule.describe()).weak()).truncate());
                            });
                        });
                    });
                }
            });
            ui.add_space(8.0);
            ui.separator();
            ui.checkbox(&mut alert.on, tr("Предупреждать о долгой нагрузке", "Warn about a long load"));
            ui.add_enabled_ui(alert.on, |ui| {
                ui.horizontal(|ui| {
                    ui.label(tr("Программа занимает процессор больше чем на", "A program uses more than this share of the processor:"));
                    for load in LOADS {
                        ui.selectable_value(&mut alert.load, load, format!("{load}%"));
                    }
                });
                ui.horizontal(|ui| {
                    ui.label(tr("и это длится дольше, минут:", "for longer than, minutes:"));
                    for minutes in MINUTES {
                        ui.selectable_value(&mut alert.minutes, minutes, minutes.to_string());
                    }
                });
            });
            ui.horizontal(|ui| {
                ui.checkbox(&mut alert.memory, tr("Предупреждать, когда память занята больше чем на", "Warn when memory is fuller than"));
                ui.add_enabled_ui(alert.memory, |ui| {
                    for percent in MEMORY {
                        ui.selectable_value(&mut alert.memory_percent, percent, format!("{percent}%"));
                    }
                });
            });
            ui.checkbox(&mut alert.startup, tr("Сообщать о новых программах в автозагрузке", "Tell about new programs that start with Windows"));
            ui.add_space(8.0);
            ui.label(RichText::new(tr(
                "Правила и предупреждения работают, пока TaskMan открыт, в том числе свёрнутый.",
                "Rules and warnings work while TaskMan is open, even when minimized.",
            )).weak());
            ui.add_space(8.0);
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                close = ui.button(tr("Закрыть", "Close")).clicked();
            });
        });
        self.rules().alert = alert;
        if let Some(rule) = dropped {
            self.drop_rule(&rule);
        }
        if close || modal.should_close() {
            self.show_rules = false;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::limits::tests::busy;

    fn process(pid: u32, name: &str, cpu: f32) -> Process {
        Process { key: ProcKey { pid, created: 1 }, name: name.into(), title: name.into(), cpu, ..Default::default() }
    }

    #[test]
    fn rule_survives_saving() {
        for rule in [
            Rule { program: "a b=c.exe".into(), percent: Some(25), cores: Some(0b1010), priority: Some(NORMAL_PRIORITY_CLASS) },
            Rule { program: "я.exe".into(), percent: None, cores: Some(1), priority: None },
        ] {
            assert_eq!(Rule::parse(&rule.to_text()), Some(rule));
        }
        for broken in ["", "a.exe", "a.exe|-|-|-", "a.exe|500|0|7", "|25|-|-", "a|b|c|d|e"] {
            assert_eq!(Rule::parse(broken), None, "{broken}");
        }
    }

    #[test]
    fn empty_rule_disappears() {
        let mut rules = Rules::default();
        let (a, b): (Arc<str>, Arc<str>) = ("a.exe".into(), "b.exe".into());
        rules.change(&b, |r| r.percent = Some(5));
        rules.change(&a, |r| r.priority = Some(NORMAL_PRIORITY_CLASS));
        rules.change(&a, |r| r.percent = Some(10));
        assert_eq!(rules.list.len(), 2);
        assert_eq!(rules.get("a.exe").unwrap().percent, Some(10));
        rules.change(&a, |r| (r.percent, r.priority) = (None, None));
        assert!(rules.get("a.exe").is_none() && rules.get("b.exe").is_some());
    }

    /// Настоящий процесс: правило действует на новый и не трогает тот, с которым уже разобрались.
    #[test]
    fn rule_is_applied_once_to_new_process() {
        let (_child, key) = busy();
        let limits = Mutex::new(Limits::default());
        let mut rules = Rules::default();
        let list = [Process { key, name: "CMD.exe".into(), ..Default::default() }];
        const LOW: u32 = windows_sys::Win32::System::Threading::BELOW_NORMAL_PRIORITY_CLASS;
        rules.change(&"cmd.exe".into(), |r| {
            (r.percent, r.cores, r.priority) = (Some(10), Some(1), Some(LOW));
        });
        rules.apply(&list, &limits);
        assert_eq!(lock(&limits).get(key), Some(10));
        assert_eq!(sys::affinity(key).unwrap().0, 1);
        assert_eq!(sys::priority(key), Some(LOW));
        // Пользователь передумал насчёт этого запуска: правило не возвращает своё.
        sys::set_priority(key, NORMAL_PRIORITY_CLASS).unwrap();
        lock(&limits).set(&[key], None);
        rules.apply(&list, &limits);
        assert_eq!((sys::priority(key), lock(&limits).get(key)), (Some(NORMAL_PRIORITY_CLASS), None));
    }

    #[test]
    fn full_memory_is_told_once() {
        let alert = Alert { memory: true, ..Default::default() };
        let mut watch = MemoryWatch::default();
        let mut game = process(1, "Game.exe", 0.0);
        game.memory = 6 << 30;
        let mut run = |used: u64, seconds: usize| -> Vec<String> {
            let s = Snapshot { processes: vec![game.clone(), process(2, "b.exe", 0.0)], mem_used: used, mem_total: 100, ..Default::default() };
            (0..seconds).filter_map(|_| watch.step(&s, &alert, 1.0)).map(|(title, text)| title + &text).collect()
        };
        assert!(run(95, 29).is_empty() && run(50, 1).is_empty() && run(95, 29).is_empty());
        let told = run(95, 100);
        assert!(told.len() == 1 && told[0].contains("95%") && told[0].contains("Game.exe: 6.0 ГБ"), "{told:?}");
        // Чуть ниже предела — ещё тот же случай, заметно ниже — уже новый.
        assert!(run(88, 5).is_empty() && run(95, 60).is_empty() && run(60, 1).is_empty());
        assert_eq!(run(95, 60).len(), 1);
        assert!(MemoryWatch::default().step(&Snapshot { mem_used: 99, mem_total: 100, ..Default::default() }, &Alert::default(), 60.0).is_none());
    }

    #[test]
    fn long_load_is_told_once() {
        let alert = Alert { on: true, load: 50, minutes: 1, ..Default::default() };
        let mut watch = Watch::default();
        // Нагрузка двух процессов складывается: вместе они как раз на пределе.
        let hot = [process(1, "Game.exe", 30.0), process(2, "game.exe", 25.0), process(3, "b.exe", 40.0)];
        let cold = [process(1, "Game.exe", 1.0), process(3, "b.exe", 40.0)];
        let mut run = |list: &[Process], seconds: usize| -> usize {
            (0..seconds).map(|_| watch.step(list, &alert, 1.0).len()).sum()
        };
        assert_eq!(run(&hot, 50), 0);
        // Секундная передышка счёт почти не сбивает.
        assert_eq!(run(&cold, 1), 0);
        assert_eq!(run(&hot, 12), 0);
        assert_eq!(run(&hot, 2), 1);
        assert_eq!(run(&hot, 300), 0);
        // Успокоилась и снова занялась — это уже новый случай.
        assert_eq!(run(&cold, 30), 0);
        assert_eq!(run(&hot, 61), 1);
        // Бездействие системы — не программа, а сон компьютера — не нагрузка.
        let mut watch = Watch::default();
        assert!(watch.step(&[process(0, "idle", 100.0), process(1, "a.exe", 90.0)], &alert, 9000.0).is_empty());
        assert_eq!(watch.0.len(), 1);
        assert!(watch.step(&hot, &Alert::default(), 1.0).is_empty() && watch.0.is_empty());
    }
}
