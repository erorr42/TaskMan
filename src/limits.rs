//! Ограничение программы: сколько процессора ей можно и на каких ядрах она работает.
//!
//! Долю процессора ограничивает «задание» Windows (job object). Процесс остаётся в нём до
//! своего закрытия вместе со всеми, кого он запустит, поэтому предел у них общий. При закрытии
//! TaskMan предел снимается, даже если программа упала: иначе снять его было бы уже нечем.

use std::collections::HashSet;
use std::mem::offset_of;
use std::ptr::null;
use std::sync::{Arc, Mutex, PoisonError};

use egui::{Align, Layout, RichText};
use windows_sys::Win32::Foundation::{ERROR_MORE_DATA, GetLastError, HANDLE};
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, IsProcessInJob, JOB_OBJECT_CPU_RATE_CONTROL_ENABLE,
    JOB_OBJECT_CPU_RATE_CONTROL_HARD_CAP, JOB_OBJECT_LIMIT_BREAKAWAY_OK,
    JOBOBJECT_BASIC_PROCESS_ID_LIST, JOBOBJECT_CPU_RATE_CONTROL_INFORMATION,
    JOBOBJECT_CPU_RATE_CONTROL_INFORMATION_0, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
    JOBOBJECTINFOCLASS, JobObjectBasicProcessIdList, JobObjectCpuRateControlInformation,
    JobObjectExtendedLimitInformation, QueryInformationJobObject, SetInformationJobObject,
};
use windows_sys::Win32::System::Threading::{PROCESS_SET_QUOTA, PROCESS_TERMINATE};

use crate::App;
use crate::rules::lock;
use crate::lang::{Text, say, tr};
use crate::sys::{self, Handle, ProcKey};

pub const LIMIT: Text = Text("Ограничить процессор…", "Limit processor use…");

const PERCENTS: [u32; 5] = [5, 10, 25, 50, 75];

/// Дескрипторы всех заданий. При сбое до самих `Limits` уже не добраться.
static JOBS: Mutex<Vec<isize>> = Mutex::new(Vec::new());

/// Снимает все пределы. Никого не ждёт, поэтому годится и для сбоя.
pub fn lift() {
    if let Ok(jobs) = JOBS.try_lock() {
        for &job in jobs.iter() {
            let _ = set_rate(job as HANDLE, None);
        }
    }
}

fn write<T>(job: HANDLE, class: JOBOBJECTINFOCLASS, value: &T) -> Result<(), String> {
    let size = size_of::<T>() as u32;
    // SAFETY: `value` живёт до конца вызова, размер настоящий.
    let ok = unsafe { SetInformationJobObject(job, class, std::ptr::from_ref(value).cast(), size) };
    if ok == 0 { Err(sys::last_error()) } else { Ok(()) }
}

/// Предел в сотых долях процента от всего процессора; `None` снимает его.
fn set_rate(job: HANDLE, rate: Option<u32>) -> Result<(), String> {
    let on = JOB_OBJECT_CPU_RATE_CONTROL_ENABLE | JOB_OBJECT_CPU_RATE_CONTROL_HARD_CAP;
    write(job, JobObjectCpuRateControlInformation, &JOBOBJECT_CPU_RATE_CONTROL_INFORMATION {
        ControlFlags: if rate.is_some() { on } else { 0 },
        Anonymous: JOBOBJECT_CPU_RATE_CONTROL_INFORMATION_0 {
            CpuRate: rate.map_or(0, |r| r.clamp(1, 10_000)),
        },
    })
}

struct Job {
    handle: Handle,
    /// `None` — предел снят, но процессы из задания уже не выходят.
    percent: Option<u32>,
}

impl Job {
    fn new() -> Result<Self, String> {
        // SAFETY: безымянное задание с обычными правами; дескриптор закроет Handle.
        let raw = unsafe { CreateJobObjectW(null(), null()) };
        if raw.is_null() {
            return Err(sys::last_error());
        }
        let job = Self { handle: Handle(raw), percent: None };
        JOBS.lock().unwrap_or_else(PoisonError::into_inner).push(raw as isize);
        // Иначе программам, которые выводят дочерний процесс из задания, Windows отказала бы в запуске.
        let mut allowed = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        allowed.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_BREAKAWAY_OK;
        write(raw, JobObjectExtendedLimitInformation, &allowed)?;
        Ok(job)
    }

    fn set_rate(&self, rate: Option<u32>) -> Result<(), String> {
        set_rate(self.handle.0, rate)
    }

    fn holds(&self, process: &Handle) -> bool {
        let mut inside = 0;
        // SAFETY: оба дескриптора действительны, указатель ведёт на локальную переменную.
        unsafe { IsProcessInJob(process.0, self.handle.0, &mut inside) != 0 && inside != 0 }
    }

    fn members(&self) -> HashSet<u32> {
        const HEAD: usize = offset_of!(JOBOBJECT_BASIC_PROCESS_ID_LIST, ProcessIdList) / size_of::<usize>();
        let mut buffer = vec![0usize; 256];
        loop {
            let size = size_of_val(&buffer[..]) as u32;
            // SAFETY: буфер выровнен как список номеров, размер настоящий.
            let ok = unsafe {
                QueryInformationJobObject(
                    self.handle.0,
                    JobObjectBasicProcessIdList,
                    buffer.as_mut_ptr().cast(),
                    size,
                    std::ptr::null_mut(),
                )
            } != 0;
            // SAFETY: функция без условий.
            if !ok && unsafe { GetLastError() } == ERROR_MORE_DATA && buffer.len() < 1 << 20 {
                buffer = vec![0; buffer.len() * 4];
                continue;
            }
            // SAFETY: в начале буфера лежат два числа по четыре байта.
            let count = if ok { unsafe { buffer.as_ptr().cast::<u32>().add(1).read() } } else { 0 };
            return buffer.iter().skip(HEAD).take(count as usize).map(|pid| *pid as u32).collect();
        }
    }
}

impl Drop for Job {
    fn drop(&mut self) {
        if self.percent.is_some() {
            let _ = self.set_rate(None);
        }
        // Дескриптор закроется сразу после этого, и под его номером может появиться что угодно.
        let own = self.handle.0 as isize;
        JOBS.lock().unwrap_or_else(PoisonError::into_inner).retain(|job| *job != own);
    }
}

#[derive(Default)]
pub struct Limits(Vec<Job>);

impl Limits {
    /// Предел в процентах от всего процессора.
    pub fn get(&self, key: ProcKey) -> Option<u32> {
        if self.0.is_empty() {
            return None;
        }
        let process = Handle::open(key, 0).ok()?;
        self.0.iter().filter(|job| job.holds(&process)).filter_map(|job| job.percent).min()
    }

    /// Общий предел на все эти процессы вместе. Возвращает, с какими не получилось.
    pub fn set(&mut self, keys: &[ProcKey], percent: Option<u32>) -> Vec<String> {
        // Опустевшие задания больше не нужны.
        let mut members: Vec<HashSet<u32>> = self.0.iter().map(Job::members).collect();
        let mut keep = members.iter().map(|m| !m.is_empty());
        self.0.retain(|_| keep.next().unwrap_or(false));
        members.retain(|m| !m.is_empty());

        let mut errors = Vec::new();
        let mut open = Vec::new();
        for &key in keys {
            match Self::openable(key) {
                Ok(process) => open.push(process),
                Err(error) if error == sys::ALREADY_GONE.get() => {}
                Err(error) => errors.push(error),
            }
        }
        let Some(percent) = percent else {
            for job in self.0.iter_mut().filter(|job| open.iter().any(|p| job.holds(p))) {
                match job.set_rate(None) {
                    Ok(()) => job.percent = None,
                    Err(error) => errors.push(error),
                }
            }
            return errors;
        };

        // Выйти из задания нельзя, поэтому прежние задания этих процессов получают новый предел.
        // Вложенным свой уже не нужен: хватит внешнего.
        let pids: HashSet<u32> = keys.iter().map(|k| k.pid).collect();
        let inside: Vec<usize> = (0..self.0.len()).filter(|&i| members[i].is_subset(&pids)).collect();
        let nested = |i: usize| {
            inside.iter().any(|&j| {
                j != i && members[i].is_subset(&members[j]) && (members[i] != members[j] || j < i)
            })
        };
        let (inner, outer): (Vec<usize>, Vec<usize>) = inside.iter().partition(|&&i| nested(i));
        open.retain(|p| !outer.iter().any(|&i| self.0[i].holds(p)));
        if !open.is_empty() {
            match Job::new() {
                Ok(job) => {
                    let failed = open.iter().filter_map(|process| {
                        // SAFETY: оба дескриптора действительны и открыты с нужными правами.
                        let ok = unsafe { AssignProcessToJobObject(job.handle.0, process.0) };
                        (ok == 0).then(sys::last_error)
                    });
                    let failed: Vec<String> = failed.collect();
                    if failed.len() < open.len() {
                        self.0.push(job);
                    }
                    errors.extend(failed);
                }
                Err(error) => errors.push(error),
            }
        }
        let new = members.len()..self.0.len();
        let shared: Vec<usize> = outer.into_iter().chain(new).collect();
        for i in inner {
            if self.0[i].set_rate(None).is_ok() {
                self.0[i].percent = None;
            }
        }
        for &i in &shared {
            // Заданий бывает несколько, а предел один на всех.
            match self.0[i].set_rate(Some(percent * 100 / shared.len() as u32)) {
                Ok(()) => self.0[i].percent = Some(percent),
                Err(error) => errors.push(error),
            }
        }
        errors
    }

    fn openable(key: ProcKey) -> Result<Handle, String> {
        let process = Handle::open(key, PROCESS_SET_QUOTA | PROCESS_TERMINATE)?;
        sys::refuse_windows(&process, key)?;
        Ok(process)
    }
}

/// Открытое окошко с ограничениями одной программы.
pub struct Limiter {
    name: String,
    keys: Vec<ProcKey>,
    percent: (Option<u32>, Option<u32>),
    /// Выбранные ядра: какими были и какими стали. По биту на каждое.
    cores: (usize, usize),
    /// Все ядра, которые есть. Ноль, если Windows их не сообщила.
    all: usize,
    /// Имя программы для правила и нужно ли оно: было и стало.
    program: Option<Arc<str>>,
    remember: (bool, bool),
}

impl App {
    pub fn open_limits(&mut self, name: String, keys: Vec<ProcKey>) {
        let masks: Vec<(usize, usize)> = keys.iter().filter_map(|&k| sys::affinity(k)).collect();
        let cores = masks.iter().fold(0, |sum, m| sum | m.0);
        let all = masks.iter().fold(0, |sum, m| sum | m.1);
        let percent = {
            let limits = lock(&self.shared.limits);
            keys.iter().filter_map(|&k| limits.get(k)).min()
        };
        let program = keys.first().and_then(|&key| self.program_of(key));
        let known = program.as_ref().is_some_and(|program| {
            self.rules().get(program).is_some_and(|r| r.percent.is_some() || r.cores.is_some())
        });
        self.limiter = Some(Limiter {
            name,
            keys,
            percent: (percent, percent),
            cores: (cores, cores),
            all,
            program,
            remember: (known, known),
        });
    }

    pub fn limits_dialog(&mut self, ctx: &egui::Context) {
        let Some(limiter) = &mut self.limiter else { return };
        let mut decision = None;
        let modal = egui::Modal::new(egui::Id::unique("limits")).show(ctx, |ui| {
            ui.set_width(460.0);
            let title = say!("Ограничить {}", "Limit {}", limiter.name);
            ui.add(egui::Label::new(RichText::new(title).size(16.0).strong()).truncate());
            ui.add_space(8.0);
            ui.label(tr("Не больше такой доли всего процессора:", "No more than this share of the whole processor:"));
            ui.horizontal(|ui| {
                let percent = &mut limiter.percent.1;
                ui.selectable_value(percent, None, tr("Без предела", "No limit"));
                for value in PERCENTS {
                    ui.selectable_value(percent, Some(value), format!("{value}%"));
                }
            });
            let note = tr(
                "Предел общий для программы и всех, кого она запустит. Снимется, когда вы закроете TaskMan.",
                "The limit is shared by the program and everything it starts. It is lifted when you close TaskMan.",
            );
            ui.label(RichText::new(note).weak());
            ui.add_space(8.0);
            ui.separator();
            if limiter.all == 0 {
                ui.label(tr("Ядра выбрать нельзя: Windows не даёт доступа.", "Cores cannot be chosen: Windows denies access."));
            } else {
                core_choice(ui, limiter);
            }
            if let Some(program) = &limiter.program {
                ui.separator();
                let title = say!("Так же при каждом запуске {program}", "The same every time {program} starts");
                ui.checkbox(&mut limiter.remember.1, title)
                    .on_hover_text(tr("Действует, пока открыт TaskMan", "Works while TaskMan is open"));
            }
            ui.add_space(10.0);
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if ui.button(tr("Отмена", "Cancel")).clicked() {
                    decision = Some(false);
                }
                let changed = limiter.percent.0 != limiter.percent.1
                    || limiter.cores.0 != limiter.cores.1
                    || limiter.remember.0 != limiter.remember.1;
                let ready = changed && (limiter.all == 0 || limiter.cores.1 != 0);
                if ui.add_enabled(ready, egui::Button::new(tr("Применить", "Apply"))).clicked() {
                    decision = Some(true);
                }
            });
        });
        if modal.should_close() {
            decision.get_or_insert(false);
        }
        if let Some(yes) = decision
            && let Some(limiter) = self.limiter.take()
            && yes
        {
            self.limit(&limiter);
        }
    }

    fn limit(&mut self, limiter: &Limiter) {
        let Limiter { name, keys, percent, cores, all, program, remember } = limiter;
        let mut errors = Vec::new();
        let mut done = Vec::new();
        if percent.0 != percent.1 {
            errors.extend(lock(&self.shared.limits).set(keys, percent.1));
            done.push(match percent.1 {
                Some(percent) => say!("не больше {percent}% процессора", "no more than {percent}% of the processor"),
                None => tr("предел снят", "limit removed").into(),
            });
        }
        if cores.0 != cores.1 {
            let failed = keys.iter().filter_map(|&key| sys::set_affinity(key, cores.1).err());
            errors.extend(failed.filter(|e| e != sys::ALREADY_GONE.get()));
            let count = cores.1.count_ones();
            done.push(match cores.1 == *all {
                true => tr("все ядра", "all cores").into(),
                false => say!("ядер: {count}", "cores: {count}"),
            });
        }
        if let Some(program) = program.as_ref().filter(|_| remember.0 || remember.1) {
            let own = (cores.1 != *all && cores.1 != 0).then_some(cores.1);
            let (percent, cores) = if remember.1 { (percent.1, own) } else { (None, None) };
            self.rules().change(program, |rule| (rule.percent, rule.cores) = (percent, cores));
            done.push(match percent.is_some() || cores.is_some() {
                true => tr("так будет при каждом запуске", "the same every time it starts").into(),
                false => tr("правила больше нет", "the rule is removed").into(),
            });
        }
        self.message = Some(match errors.first() {
            Some(error) => {
                let more = errors.len();
                (false, say!("{name}: не всё получилось (ошибок: {more}). {error}", "{name}: not everything worked (errors: {more}). {error}"))
            }
            None => (true, format!("{name}: {}", done.join(", "))),
        });
    }
}

fn core_choice(ui: &mut egui::Ui, limiter: &mut Limiter) {
    let cores = &mut limiter.cores.1;
    ui.horizontal(|ui| {
        ui.label(tr("Работать на ядрах:", "Run on cores:"));
        if ui.add_enabled(*cores != limiter.all, egui::Button::new(tr("Все", "All")).small()).clicked() {
            *cores = limiter.all;
        }
        if ui.add_enabled(*cores != 0, egui::Button::new(tr("Ни одного", "None")).small()).clicked() {
            *cores = 0;
        }
    });
    let available = (0..usize::BITS).filter(|i| limiter.all >> i & 1 == 1);
    egui::ScrollArea::vertical().max_height(170.0).show(ui, |ui| {
        egui::Grid::new("cores").num_columns(8).show(ui, |ui| {
            for (place, i) in available.enumerate() {
                let mut on = *cores >> i & 1 == 1;
                if ui.checkbox(&mut on, i.to_string()).changed() {
                    *cores ^= 1 << i;
                }
                if place % 8 == 7 {
                    ui.end_row();
                }
            }
        });
    });
    let note = match *cores {
        0 => tr("Выберите хотя бы одно ядро.", "Choose at least one core."),
        _ => tr("Выбор ядер действует, пока программа не закроется.", "The choice of cores lasts until the program is closed."),
    };
    ui.label(RichText::new(note).weak());
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use std::process::{Child, Command, Stdio};
    use std::time::{Duration, Instant};

    /// Закрывает процесс, даже если тест упал: иначе он занимал бы ядро впустую.
    pub struct Busy(Child);

    impl Drop for Busy {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    /// Процесс, который занимает одно ядро целиком. Сам закончится через несколько секунд или минуту.
    pub fn busy() -> (Busy, ProcKey) {
        let mut child = Command::new("cmd")
            .args(["/c", "echo 1 & for /l %i in (1,1,20000000) do @rem"])
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map(Busy)
            .unwrap();
        // Дождаться первых слов: до этого процесс ещё только загружается.
        std::io::Read::read_exact(child.0.stdout.as_mut().unwrap(), &mut [0]).unwrap();
        let list = sys::Collector::new().sample().unwrap().processes;
        let key = list.iter().find(|p| p.key.pid == child.0.id()).unwrap().key;
        (child, key)
    }

    /// Какую часть одного ядра процесс занимает.
    fn load(key: ProcKey) -> f64 {
        let process = Handle::open(key, 0).unwrap();
        let (start, before) = (Instant::now(), sys::cpu_time(&process).unwrap());
        std::thread::sleep(Duration::from_millis(900));
        (sys::cpu_time(&process).unwrap() - before) as f64 / 1e7 / start.elapsed().as_secs_f64()
    }

    #[test]
    fn limit_slows_down_and_is_lifted() {
        let (_first, a) = busy();
        let (_second, b) = busy();
        let mut limits = Limits::default();
        let free = load(a);
        // Сначала один, потом оба вместе: у них общий предел.
        assert!(limits.set(&[a], Some(1)).is_empty());
        assert_eq!((limits.get(a), limits.get(b)), (Some(1), None));
        assert!(limits.set(&[a, b], Some(2)).is_empty());
        assert_eq!((limits.get(a), limits.get(b)), (Some(2), Some(2)));
        std::thread::sleep(Duration::from_millis(300));
        let (one, two) = std::thread::scope(|s| {
            let two = s.spawn(|| load(b));
            (load(a), two.join().unwrap())
        });
        let cores = std::thread::available_parallelism().unwrap().get() as f64;
        println!("без предела {free:.2} ядра, с пределом {one:.2} и {two:.2}, ядер {cores}");
        assert!(one + two < 0.02 * cores * 2.0 + 0.05 && one + two < free, "предел не действует");
        // У одного из них — свой, меньший; остальное не меняется.
        assert!(limits.set(&[b], Some(1)).is_empty());
        assert_eq!((limits.get(a), limits.get(b)), (Some(2), Some(1)));
        assert!(limits.set(&[a, b], None).is_empty());
        assert_eq!((limits.get(a), limits.get(b)), (None, None));
        assert!(limits.set(&[a, b], Some(1)).is_empty());
        // TaskMan упал: предел снимается без самих `Limits`.
        lift();
        std::thread::sleep(Duration::from_millis(300));
        let fallen = load(a);
        println!("после сбоя {fallen:.2}");
        assert!(fallen > one * 2.0, "предел остался: {fallen} против {one}");
        assert!(limits.set(&[a, b], Some(1)).is_empty());
        // TaskMan закрылся: предел снят.
        drop(limits);
        std::thread::sleep(Duration::from_millis(300));
        let after = load(a);
        println!("после закрытия {after:.2}");
        assert!(after > one * 2.0, "предел остался: {after} против {one}");
    }

    #[test]
    fn windows_and_taskman_are_not_limited() {
        let list = sys::Collector::new().sample().unwrap().processes;
        let mut limits = Limits::default();
        for key in [std::process::id()].iter().filter_map(|id| list.iter().find(|p| p.key.pid == *id)) {
            assert_eq!(limits.set(&[key.key], Some(50)).len(), 1);
        }
        let explorer = list.iter().find(|p| p.name.eq_ignore_ascii_case("explorer.exe"));
        if let Some(explorer) = explorer {
            assert_eq!(limits.set(&[explorer.key], Some(50)).len(), 1);
        }
        assert!(limits.0.is_empty());
    }
}
