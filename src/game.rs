//! Игровой режим: пока идёт игра, остальные программы получают меньше процессора, а выбранные
//! заморожены. Когда игра закрывается, всё возвращается как было.
//!
//! Саму игру, её запускатель и античит программа не трогает. Что изменено, записывается в файл
//! ещё до изменений: если TaskMan закроется неожиданно, при следующем запуске он всё вернёт.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use egui::{Align, Layout, RichText, ScrollArea};
use windows_sys::Win32::Foundation::RECT;
use windows_sys::Win32::Graphics::Gdi::{GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromWindow};
use windows_sys::Win32::System::RemoteDesktop::ProcessIdToSessionId;
use windows_sys::Win32::System::Threading::{
    ABOVE_NORMAL_PRIORITY_CLASS, BELOW_NORMAL_PRIORITY_CLASS, GetProcessInformation, HIGH_PRIORITY_CLASS,
    NORMAL_PRIORITY_CLASS, PROCESS_POWER_THROTTLING_CURRENT_VERSION, PROCESS_POWER_THROTTLING_EXECUTION_SPEED,
    PROCESS_POWER_THROTTLING_STATE, PROCESS_SET_INFORMATION, ProcessPowerThrottling, SetProcessInformation,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowRect};

use crate::lang::{Text, say, tr};
use crate::model::group_key;
use crate::rules::lock;
use crate::sys::{self, Handle, ProcKey, Process, Status};
use crate::{App, frames, prefs};

pub const GAME_MODE: Text = Text("Игровой режим", "Game mode");

/// Игра может перезапустить сама себя, поэтому режим выключается не сразу. В замерах, то есть секундах.
const PATIENCE: u32 = 5;

/// Разговоры, запись и музыка: если их замедлить, это слышно.
const LEAVE: [&str; 16] = [
    "discord.exe", "obs64.exe", "obs32.exe", "ts3client_win64.exe", "teamspeak.exe", "zoom.exe", "ms-teams.exe",
    "skype.exe", "telegram.exe", "spotify.exe", "яндекс музыка.exe", "aimp.exe", "steam.exe", "nvidia overlay.exe", "voicemeeter.exe", "medal.exe",
];
/// По этим словам узнаётся античит. Его не показываем и не трогаем никогда.
const ANTICHEAT: [&str; 7] = ["battleye", "beservice", "easyanticheat", "anticheat", "vgtray", "faceit", "_be.exe"];

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Choice {
    Leave,
    Quiet,
    Freeze,
}

pub const CHOICES: [(Choice, Text, &str); 3] = [
    (Choice::Leave, Text("не трогать", "leave"), "leave"),
    (Choice::Quiet, Text("тише", "quieter"), "quiet"),
    (Choice::Freeze, Text("заморозить", "freeze"), "freeze"),
];

fn usual(program: &str) -> Choice {
    if LEAVE.contains(&program) { Choice::Leave } else { Choice::Quiet }
}

/// Что было у процесса до игрового режима.
#[derive(Clone, PartialEq, Debug)]
struct Undo {
    key: ProcKey,
    /// Прежний приоритет, если он менялся.
    priority: Option<u32>,
    /// Включён режим экономии: Windows держит такую программу на медленных ядрах.
    eco: bool,
    frozen: bool,
}

impl Undo {
    fn to_text(&self) -> String {
        let priority = self.priority.unwrap_or(0);
        format!("{}|{}|{priority}|{}|{}\n", self.key.pid, self.key.created, u8::from(self.eco), u8::from(self.frozen))
    }

    fn parse(line: &str) -> Option<Self> {
        let parts: Vec<&str> = line.trim().split('|').collect();
        let [pid, created, priority, eco, frozen] = parts[..] else { return None };
        let known = |class: &u32| sys::PRIORITIES.iter().any(|(c, _)| c == class);
        Some(Self {
            key: ProcKey { pid: pid.parse().ok()?, created: created.parse().ok()? },
            priority: priority.parse().ok().filter(known),
            eco: eco == "1",
            frozen: frozen == "1",
        })
    }

    /// Возвращает всё как было. Закрывшийся процесс не мешает: его номер вместе со временем запуска не повторится.
    fn restore(&self) {
        if self.frozen {
            let _ = sys::set_frozen(self.key, false);
        }
        if self.eco {
            let _ = set_eco(self.key, false);
        }
        if let Some(class) = self.priority {
            let _ = sys::set_priority(self.key, class);
        }
    }
}

/// Копия списка для случая, когда программа падает: до остального тогда уже не добраться.
static ACTIVE: Mutex<Vec<Undo>> = Mutex::new(Vec::new());

fn file() -> Option<PathBuf> {
    prefs::path().map(|file| file.with_file_name("game.txt"))
}

/// Возвращает всё при закрытии и при сбое. Никого не ждёт.
pub fn lift() {
    if let Ok(mut active) = ACTIVE.try_lock() {
        if active.is_empty() {
            return;
        }
        active.drain(..).for_each(|undo| undo.restore());
        if let Some(file) = file() {
            let _ = std::fs::remove_file(file);
        }
    }
}

/// Доделывает то, чего не успела прошлая копия программы.
pub fn recover() {
    if let Some(file) = file() {
        recover_from(&file);
    }
}

fn recover_from(file: &Path) {
    let Ok(text) = std::fs::read_to_string(file) else { return };
    text.lines().filter_map(Undo::parse).for_each(|undo| undo.restore());
    let _ = std::fs::remove_file(file);
}

fn eco(key: ProcKey) -> Option<bool> {
    let process = Handle::open(key, 0).ok()?;
    let mut state =
        PROCESS_POWER_THROTTLING_STATE { Version: PROCESS_POWER_THROTTLING_CURRENT_VERSION, ..Default::default() };
    let size = size_of_val(&state) as u32;
    // SAFETY: дескриптор действителен, размер структуры настоящий.
    let ok = unsafe { GetProcessInformation(process.0, ProcessPowerThrottling, (&raw mut state).cast(), size) } != 0;
    ok.then_some(state.ControlMask & PROCESS_POWER_THROTTLING_EXECUTION_SPEED != 0)
}

/// `false` возвращает решение самой Windows.
fn set_eco(key: ProcKey, on: bool) -> Result<(), String> {
    let process = Handle::open(key, PROCESS_SET_INFORMATION)?;
    let bit = if on { PROCESS_POWER_THROTTLING_EXECUTION_SPEED } else { 0 };
    let state = PROCESS_POWER_THROTTLING_STATE {
        Version: PROCESS_POWER_THROTTLING_CURRENT_VERSION,
        ControlMask: bit,
        StateMask: bit,
    };
    let size = size_of_val(&state) as u32;
    // SAFETY: дескриптор открыт с нужным правом, размер структуры настоящий.
    let ok = unsafe { SetProcessInformation(process.0, ProcessPowerThrottling, (&raw const state).cast(), size) } != 0;
    if ok { Ok(()) } else { Err(sys::last_error()) }
}

/// Игра, все, кого она запустила, и те, кто запустил её.
fn family(processes: &[Process], game: &str) -> HashSet<ProcKey> {
    let by_pid: HashMap<u32, &Process> = processes.iter().map(|p| (p.key.pid, p)).collect();
    // Номера повторяются: настоящий родитель запущен раньше.
    let parent = |p: &Process| by_pid.get(&p.parent).copied().filter(|up| up.key.created <= p.key.created);
    let is_game = |p: &Process| *group_key(&p.name) == *game;
    let mut result = HashSet::new();
    for p in processes {
        let (mut line, mut at) = (vec![p.key], p);
        // Предел — на случай, если номера всё-таки замкнутся в круг.
        for _ in 0..32 {
            if is_game(at) {
                result.extend(line);
                break;
            }
            let Some(up) = parent(at) else { break };
            line.push(up.key);
            at = up;
        }
    }
    for p in processes.iter().filter(|p| is_game(p)) {
        let mut at = p;
        for _ in 0..32 {
            let Some(up) = parent(at) else { break };
            result.insert(up.key);
            at = up;
        }
    }
    result
}

/// Кого можно касаться: программы этого пользователя, но не части Windows, не античит и не мы сами.
fn is_ours(p: &Process) -> bool {
    let session = |pid| {
        let mut session = 0;
        // SAFETY: указатель ведёт на локальную переменную.
        (unsafe { ProcessIdToSessionId(pid, &mut session) } != 0).then_some(session)
    };
    let name = p.name.to_lowercase();
    let me = std::process::id();
    p.key.pid > 4
        && p.key.pid != me
        && !ANTICHEAT.iter().any(|part| name.contains(part))
        && session(p.key.pid).is_some_and(|theirs| Some(theirs) == session(me))
        && sys::image_path(p.key).is_some_and(|path| !in_windows(&path))
}

fn in_windows(path: &str) -> bool {
    let windir = std::env::var("WINDIR").unwrap_or_else(|_| "C:\\Windows".into());
    path.to_lowercase().starts_with(&format!("{}\\", windir.to_lowercase()))
}

/// Что собираемся сделать с каждым процессом. Уже остановленные и тихие остаются как есть.
fn plan(processes: &[Process], game: Option<&str>, choice: impl Fn(&str) -> Choice, ours: impl Fn(&Process) -> bool) -> Vec<(ProcKey, Choice)> {
    let family = game.map(|game| family(processes, game)).unwrap_or_default();
    processes
        .iter()
        .filter(|p| !family.contains(&p.key) && p.status != Status::Suspended)
        .map(|p| (p, choice(&group_key(&p.name))))
        .filter(|(p, choice)| *choice != Choice::Leave && ours(p))
        .map(|(p, choice)| (p.key, choice))
        .collect()
}

/// Включённый режим.
struct Running {
    /// Имя файла игры. `None` — она ещё не запущена.
    game: Option<Arc<str>>,
    title: String,
    undo: Vec<Undo>,
    /// Кто работал, когда режим включили: игра среди них быть не может, если её ещё ждём.
    before: HashSet<ProcKey>,
    missing: u32,
}

#[derive(Default)]
pub struct GameMode {
    running: Option<Running>,
    /// Что выбрано для программ, если это не обычное.
    pub choices: HashMap<Arc<str>, Choice>,
}

impl GameMode {
    pub fn is_on(&self) -> bool {
        self.running.is_some()
    }

    pub fn choice(&self, program: &str) -> Choice {
        self.choices.get(program).copied().unwrap_or_else(|| usual(program))
    }

    pub fn choose(&mut self, program: &Arc<str>, choice: Choice) {
        if choice == usual(program) {
            self.choices.remove(program);
        } else {
            self.choices.insert(Arc::clone(program), choice);
        }
    }

    /// Включает режим. `file` — где записать, что было. Возвращает, сколько процессов изменено.
    fn start(&mut self, processes: &[Process], game: Option<Arc<str>>, title: String, file: Option<&Path>) -> Result<usize, String> {
        let plan = plan(processes, game.as_deref(), |program| self.choice(program), is_ours);
        let undo: Vec<Undo> = plan
            .into_iter()
            .filter_map(|(key, choice)| {
                let loud = [NORMAL_PRIORITY_CLASS, ABOVE_NORMAL_PRIORITY_CLASS, HIGH_PRIORITY_CLASS];
                let undo = match choice {
                    Choice::Freeze => Undo { key, priority: None, eco: false, frozen: true },
                    _ => Undo {
                        key,
                        priority: sys::priority(key).filter(|class| loud.contains(class)),
                        // Программа уже решила это сама — не вмешиваемся.
                        eco: eco(key) == Some(false),
                        frozen: false,
                    },
                };
                (undo.frozen || undo.eco || undo.priority.is_some()).then_some(undo)
            })
            .collect();
        // Сначала запись, потом дело: иначе после сбоя замороженное осталось бы замороженным.
        if let Some(file) = file {
            let write = || {
                if let Some(folder) = file.parent() {
                    std::fs::create_dir_all(folder)?;
                }
                std::fs::write(file, undo.iter().map(Undo::to_text).collect::<String>())
            };
            write().map_err(|e| e.to_string())?;
        }
        lock(&ACTIVE).extend(undo.iter().cloned());
        let mut done = 0;
        for undo in &undo {
            let mut changed = false;
            if undo.frozen {
                changed |= sys::set_frozen(undo.key, true).is_ok();
            }
            if undo.priority.is_some() {
                changed |= sys::set_priority(undo.key, BELOW_NORMAL_PRIORITY_CLASS).is_ok();
            }
            if undo.eco {
                changed |= set_eco(undo.key, true).is_ok();
            }
            done += usize::from(changed);
        }
        let before = processes.iter().map(|p| p.key).collect();
        self.running = Some(Running { game, title, undo, before, missing: 0 });
        Ok(done)
    }

    /// Выключает режим и возвращает всё как было.
    fn stop(&mut self, processes: &[Process], file: Option<&Path>) {
        let Some(running) = self.running.take() else { return };
        running.undo.iter().for_each(Undo::restore);
        // Кого тихая программа запустила уже при нас, тот родился с низким приоритетом.
        let quiet: HashSet<u32> = running.undo.iter().filter(|u| u.priority.is_some()).map(|u| u.key.pid).collect();
        for p in processes.iter().filter(|p| !running.before.contains(&p.key) && quiet.contains(&p.parent)) {
            if sys::priority(p.key) == Some(BELOW_NORMAL_PRIORITY_CLASS) {
                let _ = sys::set_priority(p.key, NORMAL_PRIORITY_CLASS);
            }
        }
        lock(&ACTIVE).retain(|undo| !running.undo.contains(undo));
        if let Some(file) = file {
            let _ = std::fs::remove_file(file);
        }
    }

    /// Каждую секунду: узнаёт запущенную игру и замечает, что она закрылась. Тогда возвращает её название.
    /// `screen` — кто занимает весь экран.
    fn step(&mut self, processes: &[Process], screen: Option<u32>, file: Option<&Path>) -> Option<String> {
        let running = self.running.as_mut()?;
        let Some(game) = &running.game else {
            let found = processes.iter().find(|p| Some(p.key.pid) == screen && !running.before.contains(&p.key));
            if let Some(p) = found {
                (running.game, running.title) = (Some(group_key(&p.name)), p.name.to_string());
            }
            return None;
        };
        if processes.iter().any(|p| group_key(&p.name) == *game) {
            running.missing = 0;
            return None;
        }
        running.missing += 1;
        if running.missing < PATIENCE {
            return None;
        }
        let title = running.title.clone();
        self.stop(processes, file);
        Some(title)
    }

    pub fn tick(&mut self, processes: &[Process]) -> Option<String> {
        let waits = self.running.as_ref()?.game.is_none();
        self.step(processes, if waits { full_screen() } else { None }, file().as_deref())
    }
}

/// Процесс, чьё окно закрывает весь монитор.
fn full_screen() -> Option<u32> {
    let (mut window, mut monitor) =
        (RECT::default(), MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() });
    // SAFETY: функции допускают любой дескриптор, указатели ведут на локальные переменные.
    let ok = unsafe {
        let front = GetForegroundWindow();
        GetWindowRect(front, &mut window) != 0
            && GetMonitorInfoW(MonitorFromWindow(front, MONITOR_DEFAULTTONEAREST), &mut monitor) != 0
    };
    let screen = monitor.rcMonitor;
    let covers = window.left <= screen.left
        && window.top <= screen.top
        && window.right >= screen.right
        && window.bottom >= screen.bottom;
    (ok && covers).then(frames::foreground).filter(|pid| *pid != 0)
}

/// Заголовок и текст уведомления, когда игра закрылась.
pub fn notice(title: &str) -> (String, String) {
    (
        tr("Игровой режим выключен", "Game mode is off").into(),
        say!("{title} закрыта. Остальные программы снова работают как обычно.", "{title} has closed. Other programs work as usual again."),
    )
}

struct Row {
    program: Arc<str>,
    title: String,
    cpu: f32,
    memory: u64,
}

/// Открытое окошко.
pub struct Dialog {
    game: Option<Arc<str>>,
    rows: Vec<Row>,
}

#[cfg(test)]
impl Dialog {
    /// Для картинки в описании: файл, название, процессор и память в МБ.
    pub fn pretend(game: &str, rows: &[(&str, &str, f32, u64)]) -> Self {
        let row = |&(file, title, cpu, memory): &(&str, &str, f32, u64)| Row {
            program: group_key(file),
            title: title.into(),
            cpu,
            memory: memory << 20,
        };
        Self { game: Some(group_key(game)), rows: rows.iter().map(row).collect() }
    }
}

impl App {
    pub fn open_game(&mut self) {
        let mut rows: HashMap<Arc<str>, (Row, f32)> = HashMap::new();
        for p in self.snapshot.processes.iter().filter(|p| is_ours(p)) {
            let program = group_key(&p.name);
            let row = Row { program: Arc::clone(&program), title: p.title.to_string(), cpu: 0.0, memory: 0 };
            let (row, gpu) = rows.entry(program).or_insert((row, 0.0));
            row.cpu += p.cpu;
            row.memory += p.memory;
            *gpu += p.gpu.unwrap_or(0.0);
        }
        // Игра, скорее всего, та, что сильнее всех занимает видеокарту.
        let game = rows.values().filter(|(_, gpu)| *gpu >= 20.0).max_by(|a, b| a.1.total_cmp(&b.1));
        let game = game.map(|(row, _)| Arc::clone(&row.program));
        let mut rows: Vec<Row> = rows.into_values().map(|(row, _)| row).collect();
        rows.sort_by(|a, b| b.memory.cmp(&a.memory).then_with(|| a.program.cmp(&b.program)));
        self.game = Some(Dialog { game, rows });
    }

    pub fn game_dialog(&mut self, ctx: &egui::Context) {
        let Some(dialog) = &mut self.game else { return };
        let mut mode = lock(&self.shared.game);
        let (mut close, mut start, mut stop) = (false, false, false);
        let modal = egui::Modal::new(egui::Id::unique("game_mode")).show(ctx, |ui| {
            ui.set_width(560.0);
            ui.label(RichText::new(GAME_MODE.get()).size(16.0).strong());
            ui.add_space(6.0);
            if let Some(running) = &mode.running {
                let frozen = running.undo.iter().filter(|undo| undo.frozen).count();
                let quiet = running.undo.len() - frozen;
                ui.label(match &running.game {
                    Some(_) => say!("Включён, игра: {}", "On, the game: {}", running.title),
                    None => tr("Включён, жду игру: она узнаётся, когда займёт весь экран", "On, waiting for the game: it is recognised when it fills the screen").into(),
                });
                ui.label(say!("Процессов, которые стали тише: {quiet}, заморожено: {frozen}", "Processes made quieter: {quiet}, frozen: {frozen}"));
                ui.label(RichText::new(tr("Когда игра закроется, всё вернётся само. При закрытии TaskMan тоже.", "Everything is restored when the game closes. Closing TaskMan does it too.")).weak());
            } else {
                ui.label(tr(
                    "Другие программы будут меньше мешать игре. Когда она закроется, всё вернётся как было. Саму игру и античит TaskMan не трогает.",
                    "Other programs will get in the way of the game less. When it closes, everything goes back to how it was. TaskMan does not touch the game itself or the anti-cheat.",
                ));
                ui.add_space(6.0);
                let later = tr("ещё не запущена", "not started yet");
                let title = |program: &Arc<str>| {
                    dialog.rows.iter().find(|row| row.program == *program).map_or_else(|| program.to_string(), |row| row.title.clone())
                };
                let chosen = dialog.game.as_ref().map_or_else(|| later.to_owned(), title);
                ui.horizontal(|ui| {
                    ui.label(tr("Игра:", "The game:"));
                    egui::ComboBox::from_id_salt("game").selected_text(chosen).width(300.0).show_ui(ui, |ui| {
                        ui.selectable_value(&mut dialog.game, None, later);
                        for row in &dialog.rows {
                            ui.selectable_value(&mut dialog.game, Some(Arc::clone(&row.program)), &row.title);
                        }
                    });
                });
                ui.add_space(6.0);
                ScrollArea::vertical().max_height(280.0).auto_shrink([false, true]).show(ui, |ui| {
                    for row in dialog.rows.iter().filter(|row| dialog.game.as_ref() != Some(&row.program)) {
                        ui.horizontal(|ui| {
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                let before = mode.choice(&row.program);
                                let mut choice = before;
                                for (value, title, _) in CHOICES.into_iter().rev() {
                                    ui.selectable_value(&mut choice, value, title.get());
                                }
                                if choice != before {
                                    mode.choose(&row.program, choice);
                                }
                                let size = row.memory as f64 / 1048576.0;
                                ui.label(RichText::new(say!("{:.0}%, {size:.0} МБ", "{:.0}%, {size:.0} MB", row.cpu)).weak());
                                ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                                    ui.add(egui::Label::new(&row.title).truncate());
                                });
                            });
                        });
                    }
                });
                ui.add_space(6.0);
                ui.label(RichText::new(tr(
                    "Замороженная программа не отвечает, теряет связь с интернетом и не играет звук. Выбор запоминается.",
                    "A frozen program does not respond, loses its internet connection and plays no sound. The choice is remembered.",
                )).weak());
            }
            ui.add_space(8.0);
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                close = ui.button(tr("Закрыть", "Close")).clicked();
                match mode.is_on() {
                    true => stop = ui.button(tr("Выключить и вернуть всё", "Turn off and restore")).clicked(),
                    false => start = ui.button(tr("Включить", "Turn on")).clicked(),
                }
            });
        });
        let list = &self.snapshot.processes;
        if start {
            let game = dialog.game.clone();
            let title = game.as_ref().and_then(|game| dialog.rows.iter().find(|row| row.program == *game));
            let title = title.map_or_else(String::new, |row| row.title.clone());
            self.message = Some(match mode.start(list, game, title, file().as_deref()) {
                Ok(count) => (true, say!("Игровой режим включён, изменено процессов: {count}", "Game mode is on, processes changed: {count}")),
                Err(error) => (false, say!("Не удалось включить игровой режим: {error}", "Could not turn on game mode: {error}")),
            });
        }
        if stop {
            mode.stop(list, file().as_deref());
            self.message = Some((true, tr("Игровой режим выключен, всё возвращено", "Game mode is off, everything is restored").into()));
        }
        drop(mode);
        if start || stop || close || modal.should_close() {
            self.game = None;
            ctx.request_repaint();
        }
        if start || stop {
            let _ = self.wake.send(());
        }
    }

    pub fn game_is_on(&self) -> bool {
        lock(&self.shared.game).is_on()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::limits::tests::busy;

    fn process(pid: u32, parent: u32, name: &str) -> Process {
        Process { key: ProcKey { pid, created: i64::from(pid) }, parent, name: name.into(), title: name.into(), ..Default::default() }
    }

    #[test]
    fn game_and_its_relatives_are_not_touched() {
        let list = [
            process(10, 0, "Launcher.exe"),
            process(20, 10, "Game.exe"),
            process(30, 20, "crash_handler.exe"),
            process(40, 10, "store.exe"),
            process(50, 0, "browser.exe"),
            process(51, 50, "browser.exe"),
            process(60, 0, "discord.exe"),
            process(70, 0, "sync.exe"),
        ];
        let mut mode = GameMode::default();
        mode.choose(&"sync.exe".into(), Choice::Freeze);
        let pids = |game| -> Vec<(u32, Choice)> {
            plan(&list, game, |p| mode.choice(p), |_| true).into_iter().map(|(key, choice)| (key.pid, choice)).collect()
        };
        use Choice::{Freeze, Quiet};
        assert_eq!(pids(Some("game.exe")), [(40, Quiet), (50, Quiet), (51, Quiet), (70, Freeze)]);
        // Игры ещё нет: из известных не трогаем только то, что просили.
        assert_eq!(pids(None).len(), 7);
        // Обычный выбор не хранится.
        mode.choose(&"sync.exe".into(), Quiet);
        mode.choose(&"discord.exe".into(), Choice::Leave);
        assert_eq!(mode.choice(&group_key("Яндекс Музыка.exe")), Choice::Leave);
        assert!(mode.choices.is_empty());
    }

    #[test]
    fn record_survives_saving() {
        for undo in [
            Undo { key: ProcKey { pid: 5, created: 134_000_000 }, priority: Some(NORMAL_PRIORITY_CLASS), eco: true, frozen: false },
            Undo { key: ProcKey { pid: 7, created: 1 }, priority: None, eco: false, frozen: true },
        ] {
            assert_eq!(Undo::parse(&undo.to_text()), Some(undo));
        }
        assert!(["", "1|2|3", "a|b|c|d|e"].iter().all(|line| Undo::parse(line).is_none()));
    }

    #[test]
    fn windows_and_anticheat_are_never_ours() {
        let list = sys::Collector::new().sample().unwrap().processes;
        let ours: Vec<&Process> = list.iter().filter(|p| is_ours(p)).collect();
        for p in &ours {
            let path = sys::image_path(p.key).unwrap();
            assert!(!in_windows(&path) && p.key.pid != std::process::id(), "{path}");
        }
        assert!(!ours.iter().any(|p| p.name.to_lowercase().contains("battleye")));
    }

    /// Настоящие процессы: один становится тише, другой замирает, а потом всё возвращается.
    #[test]
    fn changes_and_restores_real_programs() {
        let folder = crate::locks::tests::Folder::new("game");
        let file = folder.0.join("game.txt");
        let ((_a, quiet), (_b, cold)) = (busy(), busy());
        let list = [
            Process { key: quiet, name: "quiet.exe".into(), ..Default::default() },
            Process { key: cold, name: "cold.exe".into(), ..Default::default() },
        ];
        let start = |undo: &[Undo]| {
            for undo in undo {
                if undo.frozen {
                    sys::set_frozen(undo.key, true).unwrap();
                } else {
                    sys::set_priority(undo.key, BELOW_NORMAL_PRIORITY_CLASS).unwrap();
                    set_eco(undo.key, true).unwrap();
                }
            }
        };
        let undo = [
            Undo { key: quiet, priority: Some(NORMAL_PRIORITY_CLASS), eco: true, frozen: false },
            Undo { key: cold, priority: None, eco: false, frozen: true },
        ];
        assert_eq!(eco(quiet), Some(false));
        let changed = || {
            assert_eq!((sys::priority(quiet), eco(quiet)), (Some(BELOW_NORMAL_PRIORITY_CLASS), Some(true)));
            assert_eq!(sys::tests::settled(cold.pid, Status::Suspended), Status::Suspended);
        };
        let restored = || {
            assert_eq!((sys::priority(quiet), eco(quiet)), (Some(NORMAL_PRIORITY_CLASS), Some(false)));
            assert_eq!(sys::tests::settled(cold.pid, Status::Running), Status::Running);
        };
        start(&undo);
        changed();
        // Игра закрылась: через несколько секунд всё как было.
        let running = |game: Option<&str>| Running {
            game: game.map(Into::into),
            title: "Игра".into(),
            undo: undo.to_vec(),
            before: list.iter().map(|p| p.key).collect(),
            missing: 0,
        };
        let mut mode = GameMode { running: Some(running(Some("game.exe"))), ..Default::default() };
        let with_game = [list[0].clone(), list[1].clone(), process(900_001, 0, "Game.exe")];
        assert_eq!(mode.step(&with_game, None, None), None);
        for _ in 1..PATIENCE {
            assert_eq!(mode.step(&list, None, None), None);
        }
        assert_eq!(mode.step(&list, None, None), Some("Игра".into()));
        assert!(!mode.is_on());
        restored();

        // TaskMan пропал посреди игры: следующий запуск возвращает всё по записи.
        std::fs::write(&file, undo.iter().map(Undo::to_text).collect::<String>()).unwrap();
        start(&undo);
        changed();
        recover_from(&file);
        restored();
        assert!(!file.exists());

        // Ещё не запущенную игру узнаём по новому окну во весь экран, а не по старому.
        let mut mode = GameMode { running: Some(running(None)), ..Default::default() };
        mode.step(&with_game, Some(quiet.pid), None);
        assert!(mode.running.as_ref().unwrap().game.is_none());
        mode.step(&with_game, Some(900_001), None);
        assert_eq!(mode.running.as_ref().unwrap().game.as_deref(), Some("game.exe"));
        mode.stop(&list, None);
    }
}
