#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod admin;
mod archive;
mod autostart;
mod crash;
mod cycles;
mod details;
mod doctor;
mod export;
mod feed;
mod frames;
mod game;
mod graphs;
mod guard;
mod icons;
mod journal;
mod lang;
mod launches;
mod limits;
mod load;
mod locks;
mod model;
mod motion;
mod names;
mod network;
mod overlay;
mod prefs;
mod raster;
mod rules;
mod run;
mod services;
mod shell;
mod shortcut;
mod sign;
mod single;
mod store;
mod sys;
mod tabs;
mod tasks;
mod title;
mod traffic;
mod tray;
mod update;
mod window;

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::process::ExitCode;
use std::rc::Rc;
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::time::{Duration, Instant};

use egui::{
    Align, Align2, Color32, FontId, Key, Label, Layout, Mesh, Pos2, Rect, RichText, Sense,
    Stroke, StrokeKind, TextStyle, Theme, Ui, Vec2,
};
use egui_extras::{Column, TableBuilder};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    IsIconic, SPI_GETCLIENTAREAANIMATION, SystemParametersInfoW,
};

use doctor::{Doctor, WHY_SLOW};
use feed::{Input, Output, feed};
use game::GameMode;
use graphs::{Graphs, speed};
use journal::{History, Journal};
use limits::{LIMIT, Limiter, Limits};
use lang::{Text, say, tr};
use icons::{IconId, Icons};
use load::Meter;
use model::{Mode, Rows, SortBy, View};
use motion::{Motion, fade};
use names::Names;
use network::Network;
use overlay::Overlay;
use prefs::Prefs;
use launches::Launches;
use rules::{MemoryWatch, RULES, Rules, Watch, lock};
use services::{SERVICES, Services};
use sign::Origins;
use sys::{Collector, ProcKey, Process, Snapshot, Status};
use tabs::Tab;
use traffic::Traffic;
use tray::Tray;
use update::Update;

/// Откуда узнавать о новых версиях.
const REPO: &str = "erorr42/TaskMan";
const INTERVAL: Duration = Duration::from_secs(1);
const ACCENT: Color32 = Color32::from_rgb(56, 142, 222);
const HEAT_COLOR: Color32 = Color32::from_rgb(240, 130, 20);
const OPEN_LOCATION: Text = Text("Открыть расположение файла", "Open file location");
const CONNECTIONS: Text = Text("Подключения", "Connections");
const KILL_COLOR: Color32 = Color32::from_rgb(190, 50, 50);

const COLUMNS: [(SortBy, Text); 16] = [
    (SortBy::Name, Text("Имя", "Name")),
    (SortBy::Status, Text("Состояние", "Status")),
    (SortBy::Publisher, Text("Издатель", "Publisher")),
    (SortBy::File, Text("Имя файла", "File name")),
    (SortBy::Pid, Text("PID", "PID")),
    (SortBy::User, Text("Пользователь", "User")),
    (SortBy::Cpu, Text("ЦП", "CPU")),
    (SortBy::Memory, Text("Память", "Memory")),
    (SortBy::Io, Text("Чтение/запись", "Read/write")),
    (SortBy::NetDown, Text("Приём", "Download")),
    (SortBy::NetUp, Text("Отдача", "Upload")),
    (SortBy::Gpu, Text("GPU", "GPU")),
    (SortBy::Threads, Text("Потоки", "Threads")),
    (SortBy::Handles, Text("Дескрипторы", "Handles")),
    (SortBy::Signature, Text("Подпись", "Signature")),
    (SortBy::Command, Text("Командная строка", "Command line")),
];
/// Уже этого столбец с именем не бывает: дальше таблица прокручивается вбок.
const MIN_NAME: f32 = 160.0;
/// Чтобы текст не прилипал к числу в соседнем столбце.
const TEXT_INDENT: f32 = 10.0;

/// Ширина столбца; у имени — всё оставшееся место.
fn width(column: SortBy) -> f32 {
    match column {
        SortBy::Name => MIN_NAME,
        SortBy::Status => 115.0,
        SortBy::Publisher => 170.0,
        SortBy::File => 150.0,
        SortBy::Pid => 60.0,
        SortBy::User => 125.0,
        SortBy::Cpu => 65.0,
        SortBy::Memory => 95.0,
        SortBy::Io => 120.0,
        SortBy::NetDown | SortBy::NetUp => 95.0,
        SortBy::Gpu => 65.0,
        SortBy::Threads => 70.0,
        SortBy::Handles => 110.0,
        SortBy::Signature => 210.0,
        SortBy::Command => 360.0,
    }
}

/// Столбцы с текстом выравниваются влево, с числами — вправо.
fn is_text(column: SortBy) -> bool {
    use SortBy::{Command, File, Name, Publisher, Signature, Status, User};
    matches!(column, Name | Status | Publisher | File | User | Signature | Command)
}

fn window_title(is_admin: bool) -> &'static str {
    match is_admin {
        true => tr("TaskMan (администратор)", "TaskMan (administrator)"),
        false => "TaskMan",
    }
}

fn main() -> ExitCode {
    let log = prefs::path().map(|file| file.with_file_name("crash.log"));
    crash::watch("TaskMan", log, || {
        limits::lift();
        game::lift();
        traffic::stop();
    });
    match work() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            crash::tell(&say!("Не удалось открыть окно: {error}", "Could not open the window: {error}"));
            ExitCode::FAILURE
        }
    }
}

fn work() -> Result<(), Box<dyn std::error::Error>> {
    admin::wait_for_previous(std::env::args());
    let is_admin = admin::is_admin();
    if is_admin {
        admin::allow_system_processes();
    }
    let ctx = egui::Context::default();
    let hwnd = Arc::new(AtomicIsize::new(0));
    let tray = Arc::new(OnceLock::new());
    // Сбор данных стартует раньше окна, чтобы список был готов к первому кадру.
    // Язык нужен уже ему, поэтому настройки читаются ещё раньше.
    let file = prefs::path();
    let saved = file.as_deref().map(prefs::load).unwrap_or_default();
    lang::set_english(saved.english);
    let Some(_only) = single::claim(is_admin) else { return Ok(()) };
    // Замороженное прошлой копией просыпается, даже если она упала.
    game::recover();
    let mut app = App::new(ctx.clone(), Arc::clone(&hwnd), Arc::clone(&tray));
    app.use_prefs(&saved);
    app.is_admin = is_admin;
    use_windows_font(&ctx);
    use_style(&ctx, app.animate);
    let journal = Arc::clone(&app.shared.journal);
    let app = Rc::new(RefCell::new(app));
    let leave = {
        let app = Rc::clone(&app);
        move |(size, maximized): window::Shape| {
            traffic::stop();
            game::lift();
            journal.lock().unwrap_or_else(PoisonError::into_inner).save(true);
            // Занято, только если Windows выключается посреди кадра: тогда останутся прежние настройки.
            if let (Some(file), Ok(app)) = (&file, app.try_borrow()) {
                // Сообщить об ошибке уже негде; в следующий раз будет обычный вид.
                let _ = prefs::save(file, &Prefs { maximized, ..app.prefs(size) });
            }
        }
    };
    let shape = window::run(
        window::Settings {
            title: window_title(is_admin),
            size: saved.size,
            maximized: saved.maximized,
            on_top: saved.on_top,
            min_size: prefs::MIN_SIZE,
            icon: 1,
        },
        ctx,
        move |handle| hwnd.store(handle, Ordering::Relaxed),
        leave.clone(),
        |ui| app.borrow_mut().show(ui),
    )?;
    if let Some(tray) = tray.get() {
        tray.remove();
    }
    leave(shape);
    Ok(())
}

/// Контрастный текст покрупнее; тема, светлая или тёмная, берётся из Windows.
fn use_style(ctx: &egui::Context, animate: bool) {
    for (theme, text, weak) in [(Theme::Dark, 225, 165), (Theme::Light, 25, 95)] {
        ctx.style_mut_of(theme, |style| {
            style.animation_time = if animate { 0.12 } else { 0.0 };
            style.text_styles.insert(TextStyle::Body, FontId::proportional(14.0));
            style.text_styles.insert(TextStyle::Button, FontId::proportional(14.0));
            style.visuals.widgets.noninteractive.fg_stroke.color = Color32::from_gray(text);
            style.visuals.widgets.inactive.fg_stroke.color = Color32::from_gray(text);
            style.visuals.weak_text_color = Some(Color32::from_gray(weak));
        });
    }
}

/// Настройка Windows «Анимировать элементы управления и элементы внутри окна».
fn windows_animates() -> bool {
    let mut on = 1i32;
    // SAFETY: для этого запроса функция пишет один BOOL.
    unsafe {
        SystemParametersInfoW(SPI_GETCLIENTAREAANIMATION, 0, (&raw mut on).cast(), 0);
    }
    on != 0
}

/// Segoe UI, как в остальной системе; если его нет, остаётся встроенный шрифт.
fn use_windows_font(ctx: &egui::Context) {
    let windir = std::env::var("WINDIR").unwrap_or_else(|_| "C:\\Windows".into());
    if let Ok(bytes) = std::fs::read(format!("{windir}\\Fonts\\segoeui.ttf")) {
        let mut fonts = egui::FontDefinitions::default();
        fonts
            .font_data
            .insert("segoe".into(), egui::FontData::from_owned(bytes).into());
        fonts
            .families
            .entry(egui::FontFamily::Proportional)
            .or_default()
            .insert(0, "segoe".into());
        ctx.set_fonts(fonts);
    }
}

/// Фоновый поток: раз в секунду снимает данные и будит окно, только если оно не свёрнуто.
fn collect(
    ctx: egui::Context,
    hwnd: Arc<AtomicIsize>,
    tray: Arc<OnceLock<Tray>>,
    shared: Shared,
    out: Output,
    wake: Receiver<()>,
) {
    let mut collector = Collector::new();
    // Первый замер даёт список сразу; загрузку покажет второй, ей нужна точка отсчёта.
    if !out.send(collector.sample()) {
        return;
    }
    ctx.request_repaint();
    // Уже после первого списка: открытие окна счётчики не задерживают.
    if let Some(folder) = prefs::path().as_deref().and_then(std::path::Path::parent) {
        let old = Journal::open(folder.join("history"), journal::minute_now());
        *shared.journal.lock().unwrap_or_else(PoisonError::into_inner) = old;
    }
    let mut meter = Meter::new();
    let mut traffic = Traffic::start().ok();
    let mut wait = Duration::from_millis(250);
    let (mut watch, mut memory, mut sampled) = (Watch::default(), MemoryWatch::default(), Instant::now());
    loop {
        match wake.recv_timeout(wait) {
            Ok(()) => std::thread::sleep(Duration::from_millis(250)),
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return,
        }
        let start = Instant::now();
        let load = meter.read();
        let mut fps = None;
        let mut sample = collector.sample().map(|snapshot| Snapshot { load, ..snapshot });
        if let Ok(snapshot) = &mut sample {
            if let Some(cores) = meter.cores().filter(|cores| cores.len() == snapshot.cores.len()) {
                snapshot.cpu = cores.iter().sum::<f32>() / cores.len() as f32;
                snapshot.cores = cores;
            }
            meter.gpu_by_process(&mut snapshot.processes);
            launches::take(&shared, &snapshot.processes);
            lock(&shared.rules).apply(&snapshot.processes, &shared.limits);
            if let Some(traffic) = &mut traffic {
                traffic.split(&mut snapshot.processes);
                traffic.watch_frames(shared.overlay.wants_fps());
                fps = frames::take(frames::foreground());
            }
            if shared.want_hung.load(Ordering::Relaxed) {
                let hung = sys::hung_processes();
                for p in snapshot.processes.iter_mut().filter(|p| hung.contains(&p.key.pid)) {
                    // Замороженный процесс тоже не отвечает, но причина известна точнее.
                    if p.status == Status::Running {
                        p.status = Status::Hung;
                    }
                }
            }
            let mut journal = shared.journal.lock().unwrap_or_else(PoisonError::into_inner);
            journal.learn_paths(&snapshot.processes, sys::image_path);
            journal.add(snapshot, journal::minute_now());
        }
        let window = hwnd.load(Ordering::Relaxed);
        if window != 0
            && tray.get().is_none()
            && let Some(new) = Tray::start(window, Arc::clone(&shared.overlay))
        {
            let _ = tray.set(new);
        }
        let over = sample.as_ref().ok().and_then(|snapshot| lock(&shared.game).tick(&snapshot.processes));
        if let (Some(tray), Some(title)) = (tray.get(), over) {
            let (title, text) = game::notice(&title);
            tray.notify(title, text);
        }
        if let (Some(tray), Ok(snapshot)) = (tray.get(), &sample) {
            let alert = lock(&shared.rules).alert.clone();
            let passed = std::mem::replace(&mut sampled, Instant::now()).elapsed().as_secs_f32();
            for (name, load) in watch.step(&snapshot.processes, &alert, passed) {
                let (title, text) = rules::notice(&name, load, &alert);
                tray.notify(title, text);
            }
            if let Some((title, text)) = memory.step(snapshot, &alert, passed) {
                tray.notify(title, text);
            }
            tray.update(snapshot);
        }
        if let Ok(snapshot) = &sample
            && window != 0
        {
            shared.overlay.update(snapshot, fps, window);
        }
        if !out.send(sample) {
            return;
        }
        // SAFETY: IsIconic допускает любой дескриптор, даже уже недействительный.
        if unsafe { IsIconic(window as _) } == 0 {
            ctx.request_repaint();
        }
        // Ровно раз в секунду, вместе с самим замером: иначе график двигался бы рывками.
        wait = INTERVAL.saturating_sub(start.elapsed());
    }
}

/// Общее у окна и фонового потока.
#[derive(Clone, Default)]
struct Shared {
    /// Показан столбец «Состояние»: нужно искать зависшие окна.
    want_hung: Arc<AtomicBool>,
    journal: Arc<Mutex<Journal>>,
    overlay: Arc<Overlay>,
    rules: Arc<Mutex<Rules>>,
    limits: Arc<Mutex<Limits>>,
    launches: Arc<Mutex<Launches>>,
    game: Arc<Mutex<GameMode>>,
    /// За запусками следит отдельный поток, пять раз в секунду.
    quick: Arc<AtomicBool>,
    /// Новые записи автозагрузки, о которых сообщили в этот раз.
    fresh: Arc<Mutex<HashSet<String>>>,
}

struct Confirm {
    title: String,
    targets: Vec<(ProcKey, String)>,
}

enum Action {
    Kill(ProcKey),
    KillTree(ProcKey),
    KillGroup(String, Vec<ProcKey>),
    OpenLocation(ProcKey),
    /// Открыть папку и выделить в ней этот файл.
    ShowFile(String),
    /// Перейти к списку процессов и найти там программу.
    FindProgram(String),
    Details(ProcKey),
    /// Показать, что эти процессы делают в сети.
    Connections(String, Vec<ProcKey>),
    /// Показать службы, которые работают в этих процессах.
    Services(String, Vec<ProcKey>),
    Priority(ProcKey, u32, &'static str),
    /// Запомнить нынешний приоритет для этой программы или забыть его.
    Always(ProcKey, bool),
    Limit(String, Vec<ProcKey>),
    Toggle(ProcKey),
    ToggleGroup(Arc<str>),
    SelectGroup(Arc<str>),
    /// `true` — остановить, `false` — пустить дальше.
    Freeze(String, Vec<ProcKey>, bool),
    Select(ProcKey),
}

/// Получилось ли и что об этом сказать.
type Answer = (bool, String);

struct App {
    samples: Input,
    /// Первый кадр ждёт первый снимок, чтобы окно открылось сразу со списком.
    await_first: bool,
    wake: Sender<()>,
    shared: Shared,
    history: History,
    /// Понятные названия по имени файла: в истории есть и уже закрытые программы.
    titles: HashMap<Arc<str>, Arc<str>>,
    columns: Vec<SortBy>,
    memory_percent: bool,
    show_graphs: bool,
    on_top: bool,
    snapshot: Snapshot,
    graphs: Graphs,
    motion: Motion,
    /// Плавные переходы включены в Windows.
    animate: bool,
    /// Есть ли движение в этом кадре: в неактивном окне его нет.
    moving: bool,
    now: f64,
    /// Секунд с прошлого кадра.
    passed: f32,
    tab_since: f64,
    rows: Rows,
    dirty: bool,
    search: String,
    sort: SortBy,
    descending: bool,
    mode: Mode,
    collapsed: HashSet<ProcKey>,
    expanded: HashSet<Arc<str>>,
    selected: Option<ProcKey>,
    /// Выделена строка группы. Процесс тогда не выделен.
    selected_group: Option<Arc<str>>,
    /// Строка, до которой нужно прокрутить список.
    scroll_to: Option<usize>,
    /// Сколько строк помещается в окне.
    page: usize,
    path: Option<String>,
    confirm: Option<Confirm>,
    message: Option<(bool, String)>,
    icons: Icons,
    names: Names,
    origins: Origins,
    network: Network,
    services: Services,
    /// Чем закончились дела в фоне.
    answers: (Sender<Answer>, Receiver<Answer>),
    limiter: Option<Limiter>,
    update: Update,
    /// Открыто окошко с правилами.
    show_rules: bool,
    doctor: Doctor,
    /// Открытое окошко игрового режима.
    game: Option<game::Dialog>,
    run: Option<run::Run>,
    last_command: String,
    /// Программа запущена с правами администратора.
    is_admin: bool,
    /// Окно уже ждёт ответа Windows о перезапуске.
    restarting: Arc<AtomicBool>,
    hwnd: Arc<AtomicIsize>,
    tab: Tab,
    autostart: Vec<autostart::Entry>,
    loader: Option<autostart::Loader>,
    check: Option<locks::Check>,
    details: Option<details::Details>,
    /// Чьи подробности открыть в этом кадре.
    show_details: Option<ProcKey>,
}

impl App {
    fn new(ctx: egui::Context, hwnd: Arc<AtomicIsize>, tray: Arc<OnceLock<Tray>>) -> Self {
        let (out, samples) = feed();
        let (wake, wake_rx) = channel();
        let icons = Icons::start(ctx.clone());
        let names = Names::start(ctx.clone());
        let window = Arc::clone(&hwnd);
        let shared = Shared::default();
        let collected = shared.clone();
        guard::start(shared.clone(), Arc::clone(&tray));
        std::thread::spawn(move || collect(ctx, window, tray, collected, out, wake_rx));
        Self {
            shared,
            await_first: true,
            animate: windows_animates(),
            icons,
            names,
            hwnd,
            ..Self::with_channels(samples, wake)
        }
    }

    fn with_channels(samples: Input, wake: Sender<()>) -> Self {
        Self {
            samples,
            await_first: false,
            wake,
            shared: Shared::default(),
            history: History::default(),
            titles: HashMap::new(),
            columns: Prefs::default().columns,
            memory_percent: false,
            show_graphs: true,
            on_top: false,
            snapshot: Snapshot::default(),
            graphs: Graphs::default(),
            motion: Motion::default(),
            animate: false,
            moving: false,
            now: 0.0,
            passed: 0.0,
            tab_since: f64::NEG_INFINITY,
            rows: Rows::default(),
            dirty: true,
            search: String::new(),
            sort: SortBy::Cpu,
            descending: true,
            mode: Mode::Groups,
            collapsed: HashSet::new(),
            expanded: HashSet::new(),
            selected: None,
            selected_group: None,
            scroll_to: None,
            page: 1,
            path: None,
            confirm: None,
            message: None,
            icons: Icons::default(),
            names: Names::default(),
            origins: Origins::default(),
            network: Network::default(),
            services: Services::default(),
            answers: channel(),
            limiter: None,
            update: Update::new(REPO),
            show_rules: false,
            doctor: Doctor::default(),
            game: None,
            run: None,
            last_command: String::new(),
            is_admin: false,
            restarting: Arc::default(),
            hwnd: Arc::default(),
            tab: Tab::Processes,
            autostart: Vec::new(),
            loader: None,
            check: None,
            details: None,
            show_details: None,
        }
    }

    fn use_prefs(&mut self, prefs: &Prefs) {
        self.sort = prefs.sort;
        self.descending = prefs.descending;
        self.mode = prefs.mode;
        self.graphs.show_cores = prefs.cores;
        self.show_graphs = prefs.graphs;
        self.on_top = prefs.on_top;
        self.memory_percent = prefs.memory_percent;
        self.columns.clone_from(&prefs.columns);
        self.mark_wanted();
        self.shared.overlay.set_place(prefs.overlay_place);
        self.shared.overlay.set_look(prefs.overlay_look.clone());
        self.shared.overlay.set(prefs.overlay);
        lang::set_english(prefs.english);
        {
            let mut rules = self.rules();
            rules.list.clone_from(&prefs.rules);
            rules.alert = prefs.alert.clone();
        }
        launches::set_quick(&self.shared, prefs.quick);
        lock(&self.shared.game).choices = prefs.game.iter().cloned().collect();
        self.dirty = true;
    }

    /// Возвращает, нужно ли было это раньше.
    fn mark_wanted(&self) -> bool {
        let wanted = self.columns.contains(&SortBy::Status);
        self.shared.want_hung.swap(wanted, Ordering::Relaxed)
    }

    fn shows_launches(&self) -> bool {
        self.columns.iter().any(|c| matches!(c, SortBy::User | SortBy::Command))
    }

    /// Набор столбцов изменился: данные для новых нужны сразу, а не через секунду.
    fn want_columns(&mut self, ctx: &egui::Context) {
        if !self.mark_wanted() && self.columns.contains(&SortBy::Status) {
            let _ = self.wake.send(());
        }
        self.names.update(&self.snapshot.processes, self.shows_launches());
        let wanted = self.columns.contains(&SortBy::Signature);
        self.origins.update(ctx, &self.snapshot.processes, wanted);
        self.origins.apply(&mut self.snapshot.processes);
        self.dirty = true;
    }

    fn prefs(&self, size: [f64; 2]) -> Prefs {
        let (rules, alert) = {
            let rules = self.rules();
            (rules.list.clone(), rules.alert.clone())
        };
        Prefs {
            size,
            maximized: false,
            sort: self.sort,
            descending: self.descending,
            mode: self.mode,
            cores: self.graphs.show_cores,
            graphs: self.show_graphs,
            on_top: self.on_top,
            memory_percent: self.memory_percent,
            columns: self.columns.clone(),
            overlay: self.shared.overlay.is_on(),
            overlay_place: self.shared.overlay.place(),
            overlay_look: self.shared.overlay.look(),
            english: lang::is_english(),
            rules,
            alert,
            quick: self.shared.quick.load(Ordering::Relaxed),
            game: {
                let mut choices: Vec<_> = lock(&self.shared.game).choices.iter().map(|(p, c)| (Arc::clone(p), *c)).collect();
                choices.sort_by(|a, b| a.0.cmp(&b.0));
                choices
            },
        }
    }

    fn receive(&mut self, ctx: &egui::Context) {
        // Снимок занимает единицы миллисекунд; предел нужен, чтобы окно открылось в любом случае.
        if std::mem::take(&mut self.await_first) {
            self.samples.wait(Duration::from_millis(100));
        }
        let samples = self.samples.take();
        // У более ранних замеров списка процессов уже нет, они нужны только графикам.
        let latest = samples.iter().rposition(Result::is_ok);
        for (index, sample) in samples.into_iter().enumerate() {
            match sample {
                Ok(mut snapshot) => {
                    self.graphs.add(&snapshot);
                    if Some(index) != latest {
                        continue;
                    }
                    self.icons.forget_closed(snapshot.processes.iter().map(|p| p.key));
                    let launches = self.shows_launches();
                    self.names.update(&snapshot.processes, launches);
                    self.names.apply(&mut snapshot.processes);
                    let wanted = self.columns.contains(&SortBy::Signature);
                    self.origins.update(ctx, &snapshot.processes, wanted);
                    self.origins.apply(&mut snapshot.processes);
                    self.doctor.add(&snapshot);
                    self.snapshot = snapshot;
                    if self.tab == Tab::Network {
                        self.network.refresh();
                    }
                    if self.tab == Tab::Services {
                        self.services.refresh(ctx);
                    }
                    self.learn_titles();
                    self.dirty = true;
                }
                Err(error) => self.message = Some((false, error)),
            }
        }
        self.receive_autostart();
        if let Some(message) = self.services.receive().or_else(|| self.update.receive()) {
            self.message = Some(message);
        }
        self.icons.receive();
        if self.names.receive() {
            self.names.apply(&mut self.snapshot.processes);
            self.learn_titles();
            self.dirty = true;
        }
        if self.origins.receive() {
            self.origins.apply(&mut self.snapshot.processes);
            self.dirty = true;
        }
        if let Ok(answer) = self.answers.1.try_recv() {
            self.message = Some(answer);
        }
        if self.dirty {
            self.dirty = false;
            let list = &self.snapshot.processes;
            if self.selected.is_some_and(|k| !list.iter().any(|p| p.key == k)) {
                self.selected = None;
                self.path = None;
            }
            self.rows = model::build_rows(
                list,
                &View {
                    search: &self.search,
                    sort: self.sort,
                    descending: self.descending,
                    mode: self.mode,
                    collapsed: &self.collapsed,
                    expanded: &self.expanded,
                },
            );
            // Группа могла закрыться, распасться или не пройти поиск.
            if self.selected_group.as_ref().is_some_and(|name| !self.rows.groups.iter().any(|g| model::group_key(&g.total.name) == *name)) {
                self.selected_group = None;
            }
            self.motion.update(&self.rows, list, self.now);
        }
    }

    fn learn_titles(&mut self) {
        for p in self.snapshot.processes.iter().filter(|p| p.title != p.name) {
            if !self.titles.contains_key(&p.name) {
                self.titles.insert(Arc::clone(&p.name), Arc::clone(&p.title));
            }
        }
    }

    fn find(&self, key: ProcKey) -> Option<&Process> {
        self.snapshot.processes.iter().find(|p| p.key == key)
    }

    /// Понятное название процесса для сообщений.
    fn title_of(&self, key: ProcKey) -> String {
        self.find(key).map_or_else(|| tr("Процесс", "Process").into(), |p| p.title.to_string())
    }

    fn apply(&mut self, action: Action) {
        match action {
            Action::Select(key) => {
                if self.selected != Some(key) {
                    self.selected = Some(key);
                    self.selected_group = None;
                    self.path = sys::image_path(key);
                }
            }
            Action::SelectGroup(name) => {
                self.selected = None;
                self.path = None;
                self.selected_group = Some(name);
            }
            Action::Toggle(key) => {
                if !self.collapsed.remove(&key) {
                    self.collapsed.insert(key);
                }
                self.dirty = true;
            }
            Action::ToggleGroup(name) => {
                self.selected_group = Some(Arc::clone(&name));
                if self.expanded.remove(&name) {
                    // Выделение не должно оставаться на строке, которую уже не видно.
                    if self
                        .selected
                        .and_then(|k| self.find(k))
                        .is_some_and(|p| model::group_key(&p.name) == name) {
                        self.selected = None;
                        self.path = None;
                    }
                } else {
                    self.selected = None;
                    self.path = None;
                    self.expanded.insert(name);
                }
                self.dirty = true;
            }
            Action::Kill(key) => {
                let file = self.find(key).filter(|p| p.title != p.name);
                let file = file.map_or_else(String::new, |p| format!("{}, ", p.name));
                let name = self.title_of(key);
                self.confirm = Some(Confirm {
                    title: say!("Завершить {name} ({file}PID {})?", "End {name} ({file}PID {})?", key.pid),
                    targets: vec![(key, name)],
                });
            }
            Action::KillTree(key) => {
                let list = &self.snapshot.processes;
                let targets: Vec<_> = model::descendants(list, key)
                    .into_iter()
                    .map(|i| (list[i].key, list[i].title.to_string()))
                    .collect();
                self.confirm = Some(Confirm {
                    title: say!(
                        "Завершить {} и все дочерние процессы? Всего: {}",
                        "End {} and all its child processes? Total: {}",
                        self.title_of(key),
                        targets.len()
                    ),
                    targets,
                });
            }
            Action::KillGroup(name, keys) => {
                self.confirm = Some(Confirm {
                    title: say!("Завершить все процессы {name}? Всего: {}", "End all {name} processes? Total: {}", keys.len()),
                    targets: keys.into_iter().map(|key| (key, name.clone())).collect(),
                });
            }
            Action::Freeze(name, keys, freeze) => self.freeze(&name, &keys, freeze),
            Action::Details(key) => {
                self.apply(Action::Select(key));
                self.show_details = Some(key);
            }
            Action::Connections(name, keys) => self.show_connections(name, &keys),
            Action::Services(name, keys) => self.show_services(name, &keys),
            Action::OpenLocation(key) => match sys::image_path(key) {
                Some(path) => self.apply(Action::ShowFile(path)),
                None => {
                    let text = tr("не удалось узнать, где лежит файл: процесс защищён Windows", "could not find the file: the process is protected by Windows");
                    self.message = Some((false, format!("{}: {text}", self.title_of(key))));
                }
            },
            Action::ShowFile(path) => {
                let answers = self.answers.0.clone();
                // Проводник может открываться долго, окно ждать его не должно.
                std::thread::spawn(move || {
                    if let Err(error) = shell::show_in_folder(&path) {
                        let _ = answers.send((false, error));
                    }
                });
            }
            Action::FindProgram(name) => {
                self.tab = Tab::Processes;
                self.tab_since = self.now;
                self.message = None;
                self.search = name;
                self.dirty = true;
            }
            Action::Limit(name, keys) => self.open_limits(name, keys),
            Action::Always(key, on) => self.remember_priority(key, on),
            Action::Priority(key, class, label) => {
                let name = self.title_of(key);
                self.message = Some(match sys::set_priority(key, class) {
                    Ok(()) => (true, say!("{name}: приоритет «{label}»", "{name}: priority set to {label}")),
                    Err(e) => (false, format!("{name}: {e}")),
                });
                // Выбор запоминается: значит, и дальше нужен новый приоритет, а не прежний.
                if let Some(program) = self.program_of(key) {
                    let mut rules = self.rules();
                    if rules.get(&program).is_some_and(|rule| rule.priority.is_some()) {
                        rules.change(&program, |rule| rule.priority = Some(class));
                    }
                }
            }
        }
    }

    fn freeze(&mut self, name: &str, keys: &[ProcKey], freeze: bool) {
        let mut done = Vec::new();
        let mut errors = Vec::new();
        for &key in keys {
            match sys::set_frozen(key, freeze) {
                Ok(()) => done.push(key),
                Err(error) if error == sys::ALREADY_GONE.get() => {}
                Err(error) => errors.push(error),
            }
        }
        if !freeze {
            let left = sys::still_frozen(&done);
            done.retain(|key| !left.contains(key));
            let text = tr(
                "остановлен самой Windows или другой программой, отсюда его не разбудить",
                "suspended by Windows itself or another program, it cannot be resumed from here",
            );
            errors.extend(left.iter().map(|_| text.to_owned()));
        }
        // Новое состояние видно сразу, не дожидаясь следующего замера.
        let status = if freeze { Status::Suspended } else { Status::Running };
        for p in self.snapshot.processes.iter_mut().filter(|p| done.contains(&p.key)) {
            p.status = status;
        }
        if freeze && !done.is_empty() && !self.columns.contains(&SortBy::Status) {
            // Иначе о замороженной программе легко забыть.
            self.columns.push(SortBy::Status);
            let order = |c: &SortBy| COLUMNS.iter().position(|(by, _)| by == c);
            self.columns.sort_by_key(order);
            if !self.mark_wanted() {
                let _ = self.wake.send(());
            }
        }
        self.message = Some(match errors.first() {
            Some(error) if done.is_empty() => (false, format!("{name}: {error}")),
            Some(error) => {
                let (ok, total) = (done.len(), done.len() + errors.len());
                (false, say!("{name}: получилось {ok} из {total}. {error}", "{name}: {ok} of {total} done. {error}"))
            }
            None if done.is_empty() => (false, format!("{name}: {}", sys::ALREADY_GONE.get())),
            None if freeze => (true, say!(
                "Заморожено: {name}. Разморозить можно правой кнопкой мыши.",
                "Frozen: {name}. Right-click it to unfreeze."
            )),
            None => (true, say!("Разморожено: {name}", "Unfrozen: {name}")),
        });
        self.dirty = true;
        let _ = self.wake.send(());
    }

    fn set_language(&mut self, ctx: &egui::Context, english: bool) {
        lang::set_english(english);
        self.message = None;
        self.dirty = true;
        let title = window_title(self.is_admin).to_owned();
        ctx.send_viewport_cmd(egui::ViewportCommand::Title(title));
        ctx.request_repaint();
    }

    fn kill(&mut self, targets: Vec<(ProcKey, String)>) {
        let total = targets.len();
        let errors: Vec<String> = targets
            .into_iter()
            .filter_map(|(key, name)| {
                // Дочерний процесс мог закрыться сам вслед за главным: цель достигнута.
                let error = sys::terminate(key).err().filter(|e| e != sys::ALREADY_GONE.get())?;
                Some(format!("{name} ({}): {error}", key.pid))
            })
            .collect();
        self.message = Some(if let Some(first) = errors.first() {
            let done = total - errors.len();
            (false, say!("Завершено {done} из {total}. {first}", "Ended {done} of {total}. {first}"))
        } else {
            (true, say!("Завершено процессов: {total}", "Processes ended: {total}"))
        });
        let _ = self.wake.send(());
    }

    fn header(&mut self, ui: &mut Ui) {
        ui.add_space(4.0);
        if self.show_graphs {
            self.graphs.show(ui, &self.snapshot);
            ui.add_space(6.0);
        }
        ui.horizontal(|ui| {
            let search = ui.add(
                egui::TextEdit::singleline(&mut self.search)
                    .hint_text(tr("Поиск по имени или PID (Ctrl+F)", "Search by name or PID (Ctrl+F)"))
                    // В узком окне иначе не поместились бы кнопки справа.
                    .desired_width((ui.available_width() - 720.0).clamp(150.0, 280.0)),
            );
            if ui.input(|i| i.modifiers.command && i.key_pressed(Key::F)) {
                search.request_focus();
            }
            self.dirty |= search.changed();
            if !self.search.is_empty() && ui.button(tr("Очистить", "Clear")).clicked() {
                self.search.clear();
                self.dirty = true;
            }
            for (mode, label) in [(Mode::Groups, tr("Группы", "Groups")), (Mode::Tree, tr("Дерево", "Tree"))] {
                let mut on = self.mode == mode;
                if ui.checkbox(&mut on, label).changed() {
                    self.mode = if on { mode } else { Mode::List };
                    self.dirty = true;
                }
            }
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let ready = self.selected.is_some() || self.selected_group.is_some();
                let button = kill_button(tr("Завершить процесс", "End process"), ready);
                if ui.add_enabled(ready, button).clicked() {
                    self.kill_selected();
                }
                if ui.button(run::START.get()).clicked() {
                    self.open_run();
                }
                if ui.button(RULES.get()).clicked() {
                    self.show_rules = true;
                }
                if ui.button(WHY_SLOW.get()).clicked() {
                    self.open_doctor();
                }
            });
        });
        ui.add_space(4.0);
    }

    fn footer(&mut self, ui: &mut Ui) {
        ui.horizontal(|ui| {
            ui.label(say!("Процессов: {}", "Processes: {}", self.snapshot.processes.len()));
            if self.rows.matched != self.snapshot.processes.len() {
                ui.label(say!("найдено: {}", "found: {}", self.rows.matched));
            }
            ui.separator();
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                // На кнопке тот язык, который она включит, и на нём же.
                let other = tr("English", "Русский");
                if ui.add(egui::Button::new(other).small().frame_when_inactive(false)).clicked() {
                    self.set_language(ui.ctx(), !lang::is_english());
                }
                if let Some(page) = self.update.button(ui, false) {
                    let answers = self.answers.0.clone();
                    std::thread::spawn(move || {
                        if let Some(code) = shell::execute(0, "", &page, "", "") {
                            let _ = answers.send((false, sys::describe(code)));
                        }
                    });
                }
                ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                    if let Some((ok, text)) = &self.message {
                        let visuals = ui.visuals();
                        let color = if *ok { visuals.text_color() } else { visuals.error_fg_color };
                        ui.add(Label::new(RichText::new(text).color(color)).truncate());
                    } else if let Some(path) = match self.tab {
                        Tab::History => &self.history.path,
                        _ => &self.path,
                    } {
                        ui.add(Label::new(path).truncate());
                    }
                });
            });
        });
    }

    fn table(&mut self, ui: &mut Ui) {
        let mut action = None;
        let rules = self.rules().list.clone();
        self.icons.set_scale(ui.ctx().pixels_per_point());
        let icons = &self.icons;
        let motion = &mut self.motion;
        let (now, passed, moving) = (self.now, self.passed, self.moving);
        let mut missing_icons = Vec::new();
        let mut new_sort = None;
        let (rows, groups) = (&self.rows.rows, &self.rows.groups);
        let processes = &self.snapshot.processes;
        let grouped = self.mode == Mode::Groups;
        let mem_total = self.snapshot.mem_total.max(1) as f32;
        let (selected, collapsed, expanded) = (self.selected, &self.collapsed, &self.expanded);
        let selected_group = self.selected_group.as_ref();
        let manager = services::manager(processes);
        let scroll_to = self.scroll_to.take();
        self.page = ((ui.available_height() - 24.0) / 30.0).max(1.0) as usize;
        let (sort, descending) = (self.sort, self.descending);
        let (columns, memory_percent) = (&self.columns, self.memory_percent);
        let mut choose_columns = false;
        let is_admin = self.is_admin;

        // Если столбцов слишком много, таблица прокручивается вбок.
        let gaps = ui.spacing().item_spacing.x * (columns.len() - 1) as f32;
        let needed = columns.iter().map(|&c| width(c)).sum::<f32>() + gaps;
        let total = ui.available_width().max(needed);
        egui::ScrollArea::horizontal().auto_shrink(false).show(ui, |ui| {
        ui.set_max_width(total);
        ui.set_min_width(total);
        let mut table = TableBuilder::new(ui)
            .striped(true)
            .sense(Sense::click())
            .cell_layout(Layout::left_to_right(Align::Center))
            .auto_shrink(false);
        for &column in columns {
            table = table.column(match column {
                SortBy::Name => Column::remainder().at_least(MIN_NAME).clip(true),
                _ => Column::exact(width(column)).clip(is_text(column)),
            });
        }
        if let Some(row) = scroll_to {
            table = table.scroll_to_row(row, None);
        }
        table
            .header(24.0, |mut header| {
                for (by, title) in COLUMNS.into_iter().filter(|(c, _)| columns.contains(c)) {
                    let title = title.get();
                    let (_, mut cell) = header.col(|ui| {
                        let layout = if is_text(by) {
                            Layout::left_to_right(Align::Center)
                        } else {
                            Layout::right_to_left(Align::Center)
                        };
                        ui.with_layout(layout, |ui| {
                            if is_text(by) && by != SortBy::Name {
                                ui.add_space(TEXT_INDENT);
                            }
                            let arrow = match (sort == by, descending) {
                                (false, _) => "",
                                (true, true) => " ▼",
                                (true, false) => " ▲",
                            };
                            let text = RichText::new(format!("{title}{arrow}")).strong();
                            ui.add(Label::new(text).selectable(false));
                        });
                    });
                    if !is_admin && matches!(by, SortBy::NetDown | SortBy::NetUp) {
                        cell = cell.on_hover_text(tr("Видно только с правами администратора", "Visible only to an administrator"));
                    }
                    if cell.clicked() {
                        new_sort = Some(by);
                    }
                    choose_columns |= cell.secondary_clicked();
                }
            })
            .body(|body| {
                body.rows(26.0, rows.len(), |mut line| {
                    let row = rows[line.index()];
                    let group = row.is_group.then(|| &groups[row.index]);
                    let p = group.map_or_else(|| &processes[row.index], |g| &g.total);
                    let toggle = || match group {
                        Some(_) => Action::ToggleGroup(model::group_key(&p.name)),
                        None => Action::Toggle(p.key),
                    };
                    let id = (p.key, row.is_group);
                    let opacity = if moving { motion.opacity(id, now) } else { 1.0 };
                    let targets = [
                        heat(p.cpu / 100.0),
                        heat(p.memory as f32 / mem_total),
                        heat(p.gpu.unwrap_or(0.0) / 100.0),
                    ];
                    let [cpu_heat, memory_heat, gpu_heat] = motion.heat(id, targets, passed, moving);
                    let is_selected = match group {
                        Some(_) => selected_group == Some(&model::group_key(&p.name)),
                        None => selected == Some(p.key),
                    };
                    line.set_selected(is_selected);
                    line.col(|ui| {
                        ui.multiply_opacity(opacity);
                        ui.add_space(row.depth as f32 * 16.0);
                        if row.has_children {
                            let closed = match group {
                                Some(_) => !expanded.contains(&model::group_key(&p.name)),
                                None => collapsed.contains(&p.key),
                            };
                            let icon = if closed { "►" } else { "▼" };
                            if ui.add(egui::Button::new(icon).frame(false)).clicked() {
                                action = Some(toggle());
                            }
                        } else if row.depth > 0 || grouped {
                            ui.add_space(18.0);
                        }
                        let id = IconId::Process(p.key);
                        icon(ui, icons.get(&id));
                        if !icons.is_requested(&id) {
                            missing_icons.push(id);
                        }
                        let name = match group {
                            Some(g) => format!("{} ({})", p.title, g.members.len()),
                            None => p.title.to_string(),
                        };
                        let label = ui.add(Label::new(name).selectable(false).truncate());
                        if p.title != p.name {
                            label.on_hover_text(&*p.name);
                        }
                    });
                    for &column in &columns[1..] {
                        line.col(|ui| {
                            ui.multiply_opacity(opacity);
                            match column {
                                SortBy::Name => {}
                                SortBy::Status => text(ui, p.status.text()),
                                SortBy::Publisher => text(ui, &p.publisher),
                                SortBy::File => text(ui, &p.name),
                                SortBy::User => text(ui, &p.user),
                                SortBy::Command => text(ui, &p.command),
                                SortBy::Pid if group.is_some() => {}
                                SortBy::Pid => number(ui, p.key.pid.to_string(), true),
                                SortBy::Cpu => {
                                    if !is_selected {
                                        heat_cell(ui, cpu_heat);
                                    }
                                    number(ui, format!("{:.1}%", p.cpu), p.cpu >= 0.05);
                                }
                                SortBy::Memory => {
                                    if !is_selected {
                                        heat_cell(ui, memory_heat);
                                    }
                                    let memory = p.memory as f32;
                                    let shown = match memory_percent {
                                        true => format!("{:.1}%", memory / mem_total * 100.0),
                                        false => say!("{:.1} МБ", "{:.1} MB", memory / 1048576.0),
                                    };
                                    number(ui, shown, true);
                                }
                                SortBy::Io => number(ui, speed(p.io), p.io >= 1.0),
                                SortBy::Gpu => {
                                    if !is_selected {
                                        heat_cell(ui, gpu_heat);
                                    }
                                    let shown = p.gpu.map_or("–".into(), |v| format!("{v:.1}%"));
                                    number(ui, shown, p.gpu.is_some_and(|v| v >= 0.05));
                                }
                                SortBy::NetDown | SortBy::NetUp => {
                                    let value = p.net.map(|n| n[usize::from(column == SortBy::NetUp)]);
                                    number(ui, value.map_or("–".into(), speed), value.is_some_and(|v| v >= 1.0));
                                }
                                SortBy::Signature => {
                                    if let Some(origin) = &p.origin {
                                        let shown = RichText::new(origin.text());
                                        let shown = details::doubtful(ui, shown, origin.doubt());
                                        ui.add_space(TEXT_INDENT);
                                        ui.add(Label::new(shown).selectable(false).truncate());
                                    }
                                }
                                SortBy::Threads => number(ui, p.threads.to_string(), true),
                                SortBy::Handles => number(ui, p.handles.to_string(), true),
                            }
                        });
                    }

                    let response = line.response();
                    if let Some(group) = group {
                        if response.clicked() {
                            action.get_or_insert_with(toggle);
                        }
                        response.context_menu(|ui| {
                            let label = say!("Завершить все процессы ({})", "End all processes ({})", group.members.len());
                            if ui.button(label).clicked() {
                                let keys = group.members.iter().map(|&i| processes[i].key);
                                action = Some(Action::KillGroup(p.title.to_string(), keys.collect()));
                                ui.close();
                            }
                            // Уже замороженные второй раз останавливать нельзя: их пришлось бы
                            // и будить дважды.
                            let frozen = p.status == Status::Suspended;
                            let label = match frozen {
                                true => tr("Разморозить все", "Unfreeze all"),
                                false => tr("Заморозить все", "Freeze all"),
                            };
                            if ui.button(label).clicked() {
                                let members = group.members.iter().map(|&i| &processes[i]);
                                let fit = members.filter(|p| (p.status == Status::Suspended) == frozen);
                                let keys = fit.map(|p| p.key).collect();
                                action = Some(Action::Freeze(p.title.to_string(), keys, !frozen));
                                ui.close();
                            }
                            if ui.button(LIMIT.get()).clicked() {
                                let keys = group.members.iter().map(|&i| processes[i].key);
                                action = Some(Action::Limit(p.title.to_string(), keys.collect()));
                                ui.close();
                            }
                            if ui.button(CONNECTIONS.get()).clicked() {
                                let keys = group.members.iter().map(|&i| processes[i].key);
                                action = Some(Action::Connections(p.title.to_string(), keys.collect()));
                                ui.close();
                            }
                            let mut hosts = group.members.iter().map(|&i| &processes[i]).peekable();
                            if hosts.peek().is_some_and(|p| services::is_host(p, manager))
                                && ui.button(SERVICES.get()).clicked()
                            {
                                action = Some(Action::Services(p.title.to_string(), hosts.map(|p| p.key).collect()));
                                ui.close();
                            }
                            if ui.button(OPEN_LOCATION.get()).clicked() {
                                action = Some(Action::OpenLocation(p.key));
                                ui.close();
                            }
                        });
                        return;
                    }
                    if response.double_clicked() {
                        action = Some(Action::Details(p.key));
                    } else if response.clicked() || response.secondary_clicked() {
                        action.get_or_insert(Action::Select(p.key));
                    }
                    response.context_menu(|ui| {
                        if ui.button(tr("Подробности", "Details")).clicked() {
                            action = Some(Action::Details(p.key));
                            ui.close();
                        }
                        if ui.button(CONNECTIONS.get()).clicked() {
                            action = Some(Action::Connections(p.title.to_string(), vec![p.key]));
                            ui.close();
                        }
                        if services::is_host(p, manager) && ui.button(SERVICES.get()).clicked() {
                            action = Some(Action::Services(p.title.to_string(), vec![p.key]));
                            ui.close();
                        }
                        ui.separator();
                        if ui.button(tr("Завершить процесс", "End process")).clicked() {
                            action = Some(Action::Kill(p.key));
                            ui.close();
                        }
                        if ui.button(tr("Завершить с дочерними", "End with child processes")).clicked() {
                            action = Some(Action::KillTree(p.key));
                            ui.close();
                        }
                        let frozen = p.status == Status::Suspended;
                        let label = match frozen {
                            true => tr("Разморозить", "Unfreeze"),
                            false => tr("Заморозить", "Freeze"),
                        };
                        if ui.button(label).clicked() {
                            let name = p.title.to_string();
                            action = Some(Action::Freeze(name, vec![p.key], !frozen));
                            ui.close();
                        }
                        if ui.button(OPEN_LOCATION.get()).clicked() {
                            action = Some(Action::OpenLocation(p.key));
                            ui.close();
                        }
                        ui.separator();
                        if ui.button(LIMIT.get()).clicked() {
                            action = Some(Action::Limit(p.title.to_string(), vec![p.key]));
                            ui.close();
                        }
                        ui.menu_button(tr("Приоритет", "Priority"), |ui| {
                            let current = sys::priority(p.key);
                            for (class, label) in sys::PRIORITIES {
                                let label = label.get();
                                if ui.radio(current == Some(class), label).clicked() {
                                    action = Some(Action::Priority(p.key, class, label));
                                    ui.close();
                                }
                            }
                            ui.separator();
                            let program = model::group_key(&p.name);
                            let mut always = rules.iter().any(|r| r.program == program && r.priority.is_some());
                            if ui.checkbox(&mut always, tr("При каждом запуске", "Every time it starts")).changed() {
                                action = Some(Action::Always(p.key, always));
                                ui.close();
                            }
                        });
                    });
                });
            });
        });

        self.header_menu(ui, choose_columns);
        if !missing_icons.is_empty() {
            self.icons.request(missing_icons);
        }
        if let Some(by) = new_sort {
            self.descending = if self.sort == by {
                !self.descending
            } else {
                matches!(by, SortBy::Status | SortBy::Signature) || !(is_text(by) || by == SortBy::Pid)
            };
            self.sort = by;
            self.dirty = true;
        }
        if let Some(action) = action {
            if matches!(action, Action::Select(_)) {
                self.message = None;
            }
            self.apply(action);
        }
        if self.dirty {
            ui.ctx().request_repaint();
        }
    }

    /// Меню общее для всех заголовков: столбец, на котором его открыли, может исчезнуть.
    fn header_menu(&mut self, ui: &Ui, open: bool) {
        let id = egui::Id::unique("header_menu");
        egui::Popup::new(id, ui.ctx().clone(), egui::PopupAnchor::Pointer, ui.layer_id())
            .kind(egui::PopupKind::Menu)
            .layout(Layout::top_down_justified(Align::Min))
            .style(egui::containers::menu::menu_style)
            .open_memory(open.then_some(egui::SetOpenCommand::Bool(true)))
            .at_pointer_fixed()
            .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
            .show(|ui| self.column_menu(ui));
    }

    fn confirm_dialog(&mut self, ctx: &egui::Context) {
        let Some(confirm) = &self.confirm else { return };
        let mut decision = None;
        let modal = egui::Modal::new(egui::Id::unique("confirm")).show(ctx, |ui| {
            ui.set_width(420.0);
            ui.label(RichText::new(&confirm.title).size(16.0).strong());
            ui.add_space(6.0);
            ui.label(tr("Несохранённые данные будут потеряны.", "Unsaved data will be lost."));
            if confirm.targets.len() > 1 {
                egui::ScrollArea::vertical().max_height(160.0).show(ui, |ui| {
                    for (key, name) in &confirm.targets {
                        ui.label(format!("{name} (PID {})", key.pid));
                    }
                });
            }
            ui.add_space(10.0);
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if ui.button(tr("Отмена", "Cancel")).clicked() {
                    decision = Some(false);
                }
                if ui.add(kill_button(tr("Завершить", "End"), true)).clicked() {
                    decision = Some(true);
                }
            });
        });
        if modal.should_close() {
            decision.get_or_insert(false);
        }
        if let Some(yes) = decision
            && let Some(confirm) = self.confirm.take()
            && yes
        {
            self.kill(confirm.targets);
            if self.tab == Tab::Locks {
                self.recheck(ctx);
            }
        }
    }
}

impl App {
    /// Время кадра и движение. Графики едут постоянно, но только в активном окне.
    fn tick(&mut self, ctx: &egui::Context) {
        let (now, focused) = ctx.input(|i| (i.time, i.focused));
        // После паузы не прыгаем сразу к концу.
        self.passed = (now - self.now).clamp(0.0, 0.1) as f32;
        self.now = now;
        self.moving = self.animate && focused;
    }

    fn kill_selected(&mut self) {
        if let Some(key) = self.selected {
            self.apply(Action::Kill(key));
        } else if let Some(group) = self.find_group() {
            let list = &self.snapshot.processes;
            let keys = group.members.iter().map(|&i| list[i].key).collect();
            self.apply(Action::KillGroup(group.total.title.to_string(), keys));
        }
    }

    fn find_group(&self) -> Option<&model::Group> {
        let name = self.selected_group.as_ref()?;
        self.rows.groups.iter().find(|g| model::group_key(&g.total.name) == *name)
    }

    /// Управление списком процессов с клавиатуры.
    fn keys(&mut self, ctx: &egui::Context) {
        let pressed = |key| ctx.input(|i| i.key_pressed(key));
        if pressed(Key::Delete) {
            self.kill_selected();
            return;
        }
        let rows = &self.rows.rows;
        let list = &self.snapshot.processes;
        let key_of = |row: &model::Row| model::group_key(&self.rows.groups[row.index].total.name);
        let at = rows.iter().position(|row| match row.is_group {
            true => self.selected_group.as_ref() == Some(&key_of(row)),
            false => self.selected == Some(list[row.index].key),
        });
        if let Some(at) = at {
            let row = rows[at];
            let is_open = match row.is_group {
                true => self.expanded.contains(&key_of(&row)),
                false => row.has_children && !self.collapsed.contains(&list[row.index].key),
            };
            let toggle = match row.is_group {
                true => Action::ToggleGroup(key_of(&row)),
                false => Action::Toggle(list[row.index].key),
            };
            if pressed(Key::Enter) {
                self.apply(if row.is_group { toggle } else { Action::Details(list[row.index].key) });
                return;
            }
            if pressed(Key::ArrowRight) && row.has_children && !is_open
                || pressed(Key::ArrowLeft) && is_open
            {
                self.apply(toggle);
                return;
            }
            // Из закрытой ветки или из процесса — к тому, внутри чего он лежит.
            if pressed(Key::ArrowLeft) {
                if let Some(up) = rows[..at].iter().rposition(|r| r.depth < row.depth) {
                    self.select_row(up);
                }
                return;
            }
        }
        let next = match at {
            _ if pressed(Key::Home) => 0,
            _ if pressed(Key::End) => usize::MAX,
            None if pressed(Key::ArrowDown) || pressed(Key::ArrowUp) => 0,
            Some(at) if pressed(Key::ArrowDown) => at + 1,
            Some(at) if pressed(Key::ArrowUp) => at.saturating_sub(1),
            at if pressed(Key::PageDown) => at.unwrap_or(0) + self.page,
            at if pressed(Key::PageUp) => at.unwrap_or(0).saturating_sub(self.page),
            _ => return,
        };
        if let Some(last) = rows.len().checked_sub(1) {
            self.select_row(next.min(last));
        }
    }

    fn select_row(&mut self, at: usize) {
        let row = self.rows.rows[at];
        self.message = None;
        self.scroll_to = Some(at);
        self.apply(match row.is_group {
            true => Action::SelectGroup(model::group_key(&self.rows.groups[row.index].total.name)),
            false => Action::Select(self.snapshot.processes[row.index].key),
        });
    }

    fn show(&mut self, ui: &mut Ui) {
        let ctx = ui.ctx().clone();
        self.tick(&ctx);
        self.receive(&ctx);
        let gliding = self.graphs.advance(self.passed, self.moving && self.show_graphs && self.tab == Tab::Processes);
        let fading = self.motion.is_fading(self.now) || self.now - self.tab_since < motion::FADE;
        if self.moving && fading {
            ctx.request_repaint();
        } else if let Some(pause) = gliding {
            ctx.request_repaint_after(pause);
        }
        self.accept_dropped_file(&ctx);
        if self.confirm.is_none()
            && self.details.is_none()
            && self.run.is_none()
            && self.limiter.is_none()
            && !self.show_rules
            && !self.doctor.open
            && self.game.is_none()
            && self.tab == Tab::Processes
            && !ctx.egui_wants_keyboard_input()
        {
            self.keys(&ctx);
        }
        let frame = egui::Frame::side_top_panel(ui.style()).inner_margin(0.0);
        egui::Panel::top("tabs").frame(frame).show(ui, |ui| self.title_bar(ui));
        // Вкладка могла только что смениться, поэтому прозрачность считаем после щелчка.
        let opacity = if self.moving { fade(self.now - self.tab_since) } else { 1.0 };
        if self.tab == Tab::Processes {
            egui::Panel::top("header").show(ui, |ui| {
                ui.multiply_opacity(opacity);
                self.header(ui);
            });
        }
        egui::Panel::bottom("footer").show(ui, |ui| self.footer(ui));
        egui::CentralPanel::default().show(ui, |ui| {
            ui.multiply_opacity(opacity);
            match self.tab {
                Tab::Processes => self.table(ui),
                Tab::Network => self.network_tab(ui),
                Tab::Services => self.services_tab(ui),
                Tab::Autostart => self.autostart_tab(ui),
                Tab::Locks => self.locks_tab(ui),
                Tab::History => self.history_tab(ui),
            }
        });
        if let Some(key) = self.show_details.take() {
            self.open_details(&ctx, key);
        }
        self.details_dialog(&ctx);
        self.confirm_dialog(&ctx);
        self.service_dialog(&ctx);
        self.limits_dialog(&ctx);
        self.rules_dialog(&ctx);
        self.doctor_dialog(&ctx);
        self.game_dialog(&ctx);
        self.run_dialog(&ctx);
        drop_hint(&ctx);
    }
}

/// Пока над окном держат файл, показывает, что его можно отпустить.
fn drop_hint(ctx: &egui::Context) {
    if ctx.input(|i| i.raw.hovered_files.is_empty()) {
        return;
    }
    let layer = egui::LayerId::new(egui::Order::Foreground, egui::Id::unique("drop_hint"));
    let painter = ctx.layer_painter(layer);
    let rect = ctx.content_rect();
    let visuals = ctx.global_style().visuals.clone();
    painter.rect_filled(rect, 0.0, visuals.window_fill.gamma_multiply(0.85));
    let border = Stroke::new(3.0, ACCENT);
    painter.rect_stroke(rect.shrink(8.0), 8.0, border, StrokeKind::Inside);
    painter.text(
        rect.center(),
        Align2::CENTER_CENTER,
        tr("Отпустите, и я покажу, какой процесс держит файл", "Drop it to see which process is using the file"),
        FontId::proportional(20.0),
        visuals.strong_text_color(),
    );
}

/// Место под значок занято всегда, чтобы имена не сдвигались, когда он загрузится.
fn icon(ui: &mut Ui, texture: Option<&egui::TextureHandle>) {
    let (rect, _) = ui.allocate_exact_size(Vec2::splat(icons::SIZE), Sense::hover());
    if let Some(texture) = texture {
        // Точно по пикселям экрана, иначе мелкий значок размоется.
        let scale = ui.ctx().pixels_per_point();
        let min = Pos2::new(
            (rect.min.x * scale).round() / scale,
            (rect.min.y * scale).round() / scale,
        );
        let mut mesh = Mesh::with_texture(texture.id());
        let uv = Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0));
        mesh.add_rect_with_uv(Rect::from_min_size(min, rect.size()), uv, Color32::WHITE);
        ui.painter().add(mesh);
    }
}

/// Не поместившийся текст обрезается, а целиком виден при наведении.
fn text(ui: &mut Ui, text: &str) {
    if !text.is_empty() {
        ui.add_space(TEXT_INDENT);
        ui.add(Label::new(text).selectable(false).truncate());
    }
}

fn number(ui: &mut Ui, text: String, active: bool) {
    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
        let text = RichText::new(text);
        let text = if active { text } else { text.weak() };
        ui.add(Label::new(text).selectable(false));
    });
}

pub fn kill_button(text: &str, enabled: bool) -> egui::Button<'_> {
    if enabled {
        egui::Button::new(RichText::new(text).color(Color32::WHITE)).fill(KILL_COLOR)
    } else {
        egui::Button::new(text)
    }
}

/// Насколько ярко подсветить долю от всего компьютера, 0..1.
/// Корень делает заметными и небольшие доли: один процесс редко занимает больше трети.
fn heat(share: f32) -> f32 {
    if share < 0.005 { 0.0 } else { share.min(1.0).sqrt() }
}

fn heat_cell(ui: &Ui, heat: f32) {
    if heat > 0.0 {
        let rect = ui.max_rect().expand2(ui.spacing().item_spacing * 0.5);
        let color = HEAT_COLOR.gamma_multiply((0.08 + 0.72 * heat) * (heat * 20.0).min(1.0));
        ui.painter().with_clip_rect(rect).rect_filled(rect, 0.0, color);
    }
}

#[cfg(test)]
mod tests;
