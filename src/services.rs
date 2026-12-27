//! Вкладка «Службы»: что работает в фоне Windows, и какие службы внутри svchost.exe.

use std::collections::HashMap;
use std::ptr::null;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::{Duration, Instant};

use egui::{Align, Button, Label, Layout, RichText, Sense, Ui};
use egui_extras::{Column, TableBuilder};
use windows_sys::Win32::Foundation::{
    ERROR_ACCESS_DENIED, ERROR_INSUFFICIENT_BUFFER, ERROR_MORE_DATA, GetLastError,
};
use windows_sys::Win32::System::Services::{
    CloseServiceHandle, ControlService, ENUM_SERVICE_STATUS_PROCESSW, ENUM_SERVICE_STATUSW,
    EnumDependentServicesW, EnumServicesStatusExW, OpenSCManagerW, OpenServiceW,
    QUERY_SERVICE_CONFIGW, QueryServiceConfig2W, QueryServiceConfigW, QueryServiceStatus,
    SC_ENUM_PROCESS_INFO, SC_HANDLE, SC_MANAGER_CONNECT, SC_MANAGER_ENUMERATE_SERVICE,
    SERVICE_ACCEPT_STOP, SERVICE_ACTIVE, SERVICE_AUTO_START, SERVICE_CONFIG_DELAYED_AUTO_START_INFO,
    SERVICE_CONFIG_DESCRIPTION, SERVICE_CONTROL_STOP, SERVICE_DELAYED_AUTO_START_INFO,
    SERVICE_DEMAND_START, SERVICE_DESCRIPTIONW, SERVICE_DISABLED, SERVICE_ENUMERATE_DEPENDENTS,
    SERVICE_QUERY_CONFIG, SERVICE_QUERY_STATUS, SERVICE_RUNNING, SERVICE_START,
    SERVICE_START_PENDING, SERVICE_STATE_ALL, SERVICE_STATUS, SERVICE_STOP, SERVICE_STOP_PENDING,
    SERVICE_STOPPED, SERVICE_WIN32, StartServiceW,
};

use crate::autostart::{NEED_ADMIN, wide};
use crate::lang::{Text, say, tr};
use crate::sys::{ProcKey, Process};
use crate::tabs::Tab;
use crate::{Action, App, TEXT_INDENT, kill_button, number, text};

pub const SERVICES: Text = Text("Службы", "Services");

/// Дольше служба обычно не запускается и не останавливается.
const PATIENCE: Duration = Duration::from_secs(30);

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum State {
    Stopped,
    Running,
    Starting,
    Stopping,
    Paused,
}

impl State {
    fn new(code: u32) -> Self {
        match code {
            SERVICE_STOPPED => Self::Stopped,
            SERVICE_START_PENDING => Self::Starting,
            SERVICE_STOP_PENDING => Self::Stopping,
            SERVICE_RUNNING => Self::Running,
            // Приостановлена, приостанавливается или продолжает работу.
            _ => Self::Paused,
        }
    }

    fn text(self) -> &'static str {
        match self {
            Self::Stopped => tr("Остановлена", "Stopped"),
            Self::Running => tr("Работает", "Running"),
            Self::Starting => tr("Запускается", "Starting"),
            Self::Stopping => tr("Останавливается", "Stopping"),
            Self::Paused => tr("Приостановлена", "Paused"),
        }
    }
}

/// То, что меняется редко и читается у каждой службы отдельно.
#[derive(Clone, Default, Debug)]
struct Config {
    /// `None` — Windows не дала узнать.
    start: Option<Text>,
    about: String,
}

#[derive(Clone, Debug)]
pub struct Service {
    /// Короткое имя: по нему к службе обращаются программы.
    pub name: String,
    pub title: String,
    pub state: State,
    /// Ноль, если служба не работает.
    pub pid: u32,
    /// Согласна ли она остановиться сейчас.
    can_stop: bool,
    config: Config,
}

impl Service {
    fn matches(&self, query: &str) -> bool {
        query.is_empty()
            || self.title.to_lowercase().contains(query)
            || self.name.to_lowercase().contains(query)
            || self.pid != 0 && self.pid.to_string() == query
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Change {
    Start,
    Stop,
    Restart,
}

/// Дескриптор службы или их диспетчера.
struct Open(SC_HANDLE);

impl Open {
    fn manager() -> Result<Self, u32> {
        // SAFETY: пустые строки — этот компьютер и обычная база служб.
        Self::check(unsafe {
            OpenSCManagerW(null(), null(), SC_MANAGER_CONNECT | SC_MANAGER_ENUMERATE_SERVICE)
        })
    }

    fn service(&self, name: &str, access: u32) -> Result<Self, u32> {
        // SAFETY: диспетчер открыт, имя завершено нулём.
        Self::check(unsafe { OpenServiceW(self.0, wide(name).as_ptr(), access) })
    }

    fn check(raw: SC_HANDLE) -> Result<Self, u32> {
        // SAFETY: функция без условий.
        if raw.is_null() { Err(unsafe { GetLastError() }) } else { Ok(Self(raw)) }
    }

    fn status(&self) -> Result<SERVICE_STATUS, u32> {
        let mut status = SERVICE_STATUS::default();
        // SAFETY: дескриптор открыт с правом SERVICE_QUERY_STATUS.
        done(unsafe { QueryServiceStatus(self.0, &mut status) })?;
        Ok(status)
    }

    /// Ждёт нужного состояния. Служба вправе не послушаться или остановиться сразу после запуска.
    fn wait(&self, wanted: u32) -> Result<(), String> {
        let begin = Instant::now();
        loop {
            let status = self.status().map_err(explain)?;
            match status.dwCurrentState {
                now if now == wanted => return Ok(()),
                SERVICE_STOPPED => {
                    return Err(match status.dwWin32ExitCode {
                        0 => tr("служба сразу остановилась: сейчас ей нечего делать", "the service stopped at once: it has nothing to do now").into(),
                        code => explain(code),
                    });
                }
                _ if begin.elapsed() > PATIENCE => {
                    return Err(tr("служба не ответила за 30 секунд", "the service did not respond in 30 seconds").into());
                }
                _ => std::thread::sleep(Duration::from_millis(100)),
            }
        }
    }
}

impl Drop for Open {
    fn drop(&mut self) {
        // SAFETY: дескриптор открыт нами и закрывается один раз.
        unsafe { CloseServiceHandle(self.0) };
    }
}

fn done(ok: i32) -> Result<(), u32> {
    // SAFETY: функция без условий.
    if ok == 0 { Err(unsafe { GetLastError() }) } else { Ok(()) }
}

fn explain(code: u32) -> String {
    match code {
        ERROR_ACCESS_DENIED => NEED_ADMIN.get().into(),
        // У таких кодов на самом деле другой смысл: служба вернула собственную ошибку.
        1066 => tr("служба сообщила об ошибке", "the service reported an error").into(),
        code => std::io::Error::from_raw_os_error(code as i32).to_string(),
    }
}

/// Буфер с ответом Windows, выровненный под любую её структуру. Список может вырасти между
/// вызовами, поэтому попыток несколько.
fn ask(get: impl Fn(*mut u8, u32, *mut u32) -> i32) -> Result<Vec<u64>, u32> {
    let mut buffer = vec![0u64; 512];
    for _ in 0..5 {
        let size = size_of_val(&buffer[..]) as u32;
        let mut needed = 0;
        match done(get(buffer.as_mut_ptr().cast(), size, &mut needed)) {
            Ok(()) => return Ok(buffer),
            Err(ERROR_MORE_DATA | ERROR_INSUFFICIENT_BUFFER) => {
                // У списка «нужно» — это сколько не поместилось, а не весь размер.
                buffer = vec![0; ((size + needed) as usize).div_ceil(8) + 512];
            }
            Err(code) => return Err(code),
        }
    }
    Err(ERROR_MORE_DATA)
}

/// # Safety
/// Указатель пуст или ведёт на строку с нулём на конце.
unsafe fn string(text: *const u16) -> String {
    if text.is_null() {
        return String::new();
    }
    // SAFETY: строка завершена нулём, до него и читаем.
    unsafe {
        let length = (0..).take_while(|&i| *text.add(i) != 0).count();
        String::from_utf16_lossy(std::slice::from_raw_parts(text, length))
    }
}

/// Список служб без описаний: быстро, одним запросом.
fn read(manager: &Open) -> Result<Vec<Service>, u32> {
    let count = std::cell::Cell::new(0);
    // SAFETY: размер буфера настоящий, остальные указатели ведут на локальные переменные.
    let buffer = ask(|at, size, needed| unsafe {
        let (mut found, mut from) = (0, 0);
        let ok = EnumServicesStatusExW(
            manager.0,
            SC_ENUM_PROCESS_INFO,
            SERVICE_WIN32,
            SERVICE_STATE_ALL,
            at,
            size,
            needed,
            &mut found,
            &mut from,
            null(),
        );
        count.set(found as usize);
        ok
    })?;
    // SAFETY: Windows записала в начало буфера столько структур, строки лежат в нём же.
    let list = unsafe {
        let list = buffer.as_ptr().cast::<ENUM_SERVICE_STATUS_PROCESSW>();
        std::slice::from_raw_parts(list, count.get())
    };
    Ok(list
        .iter()
        .map(|raw| {
            let status = &raw.ServiceStatusProcess;
            Service {
                // SAFETY: см. выше.
                name: unsafe { string(raw.lpServiceName) },
                // SAFETY: см. выше.
                title: unsafe { string(raw.lpDisplayName) },
                state: State::new(status.dwCurrentState),
                pid: status.dwProcessId,
                can_stop: status.dwControlsAccepted & SERVICE_ACCEPT_STOP != 0,
                config: Config::default(),
            }
        })
        .collect())
}

fn config(manager: &Open, name: &str) -> Config {
    let Ok(service) = manager.service(name, SERVICE_QUERY_CONFIG) else { return Config::default() };
    // SAFETY: в этих запросах размер буфера настоящий, а дескриптор открыт с нужным правом.
    let second = |level| ask(|at, size, needed| unsafe {
        QueryServiceConfig2W(service.0, level, at, size, needed)
    });
    // SAFETY: как выше.
    let main = ask(|at, size, needed| unsafe {
        QueryServiceConfigW(service.0, at.cast(), size, needed)
    });
    let start = main.ok().and_then(|buffer| {
        // SAFETY: буфер начинается с этой структуры.
        let start = unsafe { &*buffer.as_ptr().cast::<QUERY_SERVICE_CONFIGW>() }.dwStartType;
        let delayed = || second(SERVICE_CONFIG_DELAYED_AUTO_START_INFO).is_ok_and(|buffer| {
            // SAFETY: буфер начинается с этой структуры.
            unsafe { &*buffer.as_ptr().cast::<SERVICE_DELAYED_AUTO_START_INFO>() }.fDelayedAutostart != 0
        });
        Some(match start {
            SERVICE_AUTO_START if delayed() => Text("Вместе с Windows, позже", "With Windows, delayed"),
            SERVICE_AUTO_START => Text("Вместе с Windows", "With Windows"),
            SERVICE_DEMAND_START => Text("Когда понадобится", "When needed"),
            SERVICE_DISABLED => Text("Отключена", "Disabled"),
            _ => return None,
        })
    });
    let about = second(SERVICE_CONFIG_DESCRIPTION).map(|buffer| {
        // SAFETY: буфер начинается с этой структуры, строка лежит в нём же.
        unsafe { string((*buffer.as_ptr().cast::<SERVICE_DESCRIPTIONW>()).lpDescription) }
    });
    // Перевод строки сломал бы строку таблицы.
    let about = about.unwrap_or_default().split_whitespace().collect::<Vec<_>>().join(" ");
    Config { start, about }
}

/// Названия служб, которые работают в этом процессе.
pub fn inside(pid: u32) -> Vec<String> {
    let list = Open::manager().and_then(|manager| read(&manager)).unwrap_or_default();
    list.into_iter().filter(|s| s.pid == pid && pid != 0).map(|s| s.title).collect()
}

/// Работающие службы, которым нужна эта.
fn dependents(service: &Open) -> Result<Vec<String>, u32> {
    let count = std::cell::Cell::new(0);
    // SAFETY: размер буфера настоящий, дескриптор открыт с правом SERVICE_ENUMERATE_DEPENDENTS.
    let buffer = ask(|at, size, needed| unsafe {
        let mut found = 0;
        let ok = EnumDependentServicesW(service.0, SERVICE_ACTIVE, at.cast(), size, needed, &mut found);
        count.set(found as usize);
        ok
    })?;
    // SAFETY: Windows записала в начало буфера столько структур, строки лежат в нём же.
    unsafe {
        let list = buffer.as_ptr().cast::<ENUM_SERVICE_STATUSW>();
        let list = std::slice::from_raw_parts(list, count.get());
        Ok(list.iter().map(|raw| string(raw.lpDisplayName)).collect())
    }
}

fn start(manager: &Open, name: &str) -> Result<(), String> {
    let service = manager.service(name, SERVICE_START | SERVICE_QUERY_STATUS).map_err(explain)?;
    // SAFETY: дескриптор открыт с правом SERVICE_START, параметров нет.
    done(unsafe { StartServiceW(service.0, 0, null()) }).map_err(explain)?;
    service.wait(SERVICE_RUNNING)
}

fn stop(manager: &Open, name: &str) -> Result<(), String> {
    let access = SERVICE_STOP | SERVICE_QUERY_STATUS | SERVICE_ENUMERATE_DEPENDENTS;
    let service = manager.service(name, access).map_err(explain)?;
    // Останавливать за компанию и другие службы нельзя: об этом никто не просил.
    let needed = dependents(&service).map_err(explain)?;
    if !needed.is_empty() {
        return Err(say!("сначала остановите тех, кому она нужна: {}", "first stop the services that need it: {}", needed.join(", ")));
    }
    let mut status = SERVICE_STATUS::default();
    // SAFETY: дескриптор открыт с правом SERVICE_STOP.
    done(unsafe { ControlService(service.0, SERVICE_CONTROL_STOP, &mut status) }).map_err(explain)?;
    service.wait(SERVICE_STOPPED)
}

fn change(name: &str, title: &str, change: Change) -> (bool, String) {
    let result = Open::manager().map_err(explain).and_then(|manager| match change {
        Change::Start => start(&manager, name),
        Change::Stop => stop(&manager, name),
        Change::Restart => stop(&manager, name).and_then(|()| start(&manager, name)),
    });
    match result {
        Err(error) => (false, format!("{title}: {error}")),
        Ok(()) => (true, match change {
            Change::Start => say!("{title}: служба запущена", "{title}: the service is running"),
            Change::Stop => say!("{title}: служба остановлена", "{title}: the service is stopped"),
            Change::Restart => say!("{title}: служба перезапущена", "{title}: the service has been restarted"),
        }),
    }
}

/// Просьба: имя, название и что сделать. Без неё список просто читается заново.
type Request = Option<(String, String, Change)>;

struct Loaded {
    list: Result<Vec<Service>, String>,
    message: Option<(bool, String)>,
}

/// Работает в фоне: служба может останавливаться долго.
struct Loader {
    ask: Sender<Request>,
    done: Receiver<Loaded>,
    waiting: usize,
}

impl Loader {
    fn start(ctx: egui::Context) -> Self {
        let (ask, requests) = channel::<Request>();
        let (answer, done) = channel();
        std::thread::spawn(move || {
            // Способ запуска и описание меняются редко, каждую секунду их не перечитываем.
            let mut known: HashMap<String, Config> = HashMap::new();
            for request in requests {
                let message = request.map(|(name, title, what)| change(&name, &title, what));
                let list = Open::manager().and_then(|manager| {
                    let mut list = read(&manager)?;
                    for service in &mut list {
                        let config = known
                            .entry(service.name.clone())
                            .or_insert_with(|| config(&manager, &service.name));
                        service.config = config.clone();
                    }
                    list.sort_by_cached_key(|s| s.title.to_lowercase());
                    Ok(list)
                });
                if answer.send(Loaded { list: list.map_err(explain), message }).is_err() {
                    return;
                }
                ctx.request_repaint();
            }
        });
        Self { ask, done, waiting: 0 }
    }

    fn request(&mut self, request: Request) {
        if self.ask.send(request).is_ok() {
            self.waiting += 1;
        }
    }
}

/// Что показано на вкладке.
#[derive(Default)]
pub struct Services {
    loader: Option<Loader>,
    /// `None`, пока список не прочитан.
    list: Option<Result<Vec<Service>, String>>,
    search: String,
    running: bool,
    /// Показаны только службы этой программы.
    pub only: Option<(String, Vec<u32>)>,
    selected: Option<String>,
    /// Остановка или перезапуск, о которых ещё нужно спросить: имя, название и что сделать.
    confirm: Option<(String, String, Change)>,
}

impl Services {
    /// Новый запрос не нужен, пока нет ответа на прежний.
    pub fn refresh(&mut self, ctx: &egui::Context) {
        let loader = self.loader.get_or_insert_with(|| Loader::start(ctx.clone()));
        if loader.waiting == 0 {
            loader.request(None);
        }
    }

    pub fn receive(&mut self) -> Option<(bool, String)> {
        let loader = self.loader.as_mut()?;
        let mut message = None;
        while let Ok(loaded) = loader.done.try_recv() {
            loader.waiting -= 1;
            self.list = Some(loaded.list);
            message = loaded.message.or(message);
        }
        message
    }
}

/// Запустил ли этот процесс диспетчер служб, то есть есть ли в нём службы.
pub fn is_host(p: &Process, manager: Option<u32>) -> bool {
    manager.is_some_and(|pid| p.parent == pid)
}

pub fn manager(processes: &[Process]) -> Option<u32> {
    processes.iter().find(|p| p.name.eq_ignore_ascii_case("services.exe")).map(|p| p.key.pid)
}

impl App {
    /// Открывает вкладку и оставляет на ней только службы этих процессов.
    pub fn show_services(&mut self, name: String, keys: &[ProcKey]) {
        self.tab = Tab::Services;
        self.tab_since = self.now;
        self.message = None;
        self.services.only = Some((name, keys.iter().map(|k| k.pid).collect()));
        self.services.search.clear();
    }

    fn change_service(&mut self, ctx: &egui::Context, (name, title, what): (String, String, Change)) {
        self.message = Some((true, match what {
            Change::Start => say!("{title}: запускаю…", "{title}: starting…"),
            Change::Stop => say!("{title}: останавливаю…", "{title}: stopping…"),
            Change::Restart => say!("{title}: перезапускаю…", "{title}: restarting…"),
        }));
        let loader = self.services.loader.get_or_insert_with(|| Loader::start(ctx.clone()));
        loader.request(Some((name, title, what)));
    }

    pub fn services_tab(&mut self, ui: &mut Ui) {
        let mut only = self.services.only.take();
        let mut wanted = None;
        ui.horizontal(|ui| {
            ui.add(
                egui::TextEdit::singleline(&mut self.services.search)
                    .hint_text(tr("Название или PID", "Name or PID"))
                    .desired_width(240.0),
            );
            ui.checkbox(&mut self.services.running, tr("Только работающие", "Running only"));
            if let Some((name, _)) = &only
                && ui.button(say!("Только {name}  ×", "Only {name}  ×"))
                    .on_hover_text(tr("Показать все службы", "Show all services"))
                    .clicked()
            {
                only = None;
            }
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let list = self.services.list.as_ref().and_then(|list| list.as_ref().ok());
                let selected = self.services.selected.as_ref();
                let chosen = list.into_iter().flatten().find(|s| Some(&s.name) == selected);
                for (what, title) in BUTTONS {
                    let ready = self.is_admin && chosen.is_some_and(|s| is_possible(s, what));
                    if ui.add_enabled(ready, Button::new(title.get())).clicked() {
                        wanted = chosen.map(|s| (s.name.clone(), s.title.clone(), what));
                    }
                }
            });
        });
        self.services.only = only;
        let note = match self.is_admin {
            true => tr(
                "Остановленная служба запустится снова, если понадобится Windows или другой программе.",
                "A stopped service starts again if Windows or another program needs it.",
            ),
            false => tr(
                "Чтобы запускать и останавливать службы, нужны права администратора (щит вверху).",
                "To start and stop services, administrator rights are needed (the shield above).",
            ),
        };
        ui.add(Label::new(RichText::new(note).weak()).truncate());
        ui.add_space(4.0);

        if self.services.list.is_none() {
            self.services.refresh(ui.ctx());
        }
        let list = match &self.services.list {
            None => {
                ui.label(tr("Читаю список…", "Reading the list…"));
                return;
            }
            Some(Err(error)) => {
                ui.colored_label(ui.visuals().error_fg_color, say!("Не удалось прочитать службы: {error}", "Could not read services: {error}"));
                return;
            }
            Some(Ok(list)) => list,
        };
        let query = self.services.search.trim().to_lowercase();
        let shown: Vec<&Service> = list
            .iter()
            .filter(|s| !self.services.running || s.state != State::Stopped)
            .filter(|s| self.services.only.as_ref().is_none_or(|(_, pids)| pids.contains(&s.pid)))
            .filter(|s| s.matches(&query))
            .collect();
        if shown.is_empty() {
            ui.label(tr("Ничего не найдено.", "Nothing found."));
            return;
        }

        let (mut selected, mut process) = (None, None);
        TableBuilder::new(ui)
            .id_salt("services")
            .striped(true)
            .sense(Sense::click())
            .cell_layout(Layout::left_to_right(Align::Center))
            .auto_shrink(false)
            .column(Column::exact(280.0).clip(true))
            .column(Column::exact(120.0))
            .column(Column::exact(175.0))
            .column(Column::exact(60.0))
            .column(Column::remainder().at_least(100.0).clip(true))
            .header(24.0, |mut header| {
                let titles = [tr("Служба", "Service"), tr("Состояние", "Status"), tr("Как запускается", "Starts"), "PID", tr("Описание", "Description")];
                for (i, title) in titles.into_iter().enumerate() {
                    header.col(|ui| {
                        let layout = match i {
                            3 => Layout::right_to_left(Align::Center),
                            _ => Layout::left_to_right(Align::Center),
                        };
                        ui.with_layout(layout, |ui| {
                            if i == 4 {
                                ui.add_space(TEXT_INDENT);
                            }
                            ui.add(Label::new(RichText::new(title).strong()).selectable(false));
                        });
                    });
                }
            })
            .body(|body| {
                body.rows(26.0, shown.len(), |mut line| {
                    let service = shown[line.index()];
                    let works = service.state != State::Stopped;
                    line.set_selected(self.services.selected.as_ref() == Some(&service.name));
                    line.col(|ui| {
                        let title = RichText::new(&service.title);
                        let title = if works { title } else { title.weak() };
                        ui.add(Label::new(title).selectable(false).truncate()).on_hover_text(&service.name);
                    });
                    line.col(|ui| {
                        let state = RichText::new(service.state.text());
                        let state = if works { state } else { state.weak() };
                        ui.add(Label::new(state).selectable(false));
                    });
                    line.col(|ui| {
                        let start = service.config.start.map_or("–", Text::get);
                        ui.add(Label::new(RichText::new(start).weak()).selectable(false));
                    });
                    line.col(|ui| {
                        if service.pid != 0 {
                            number(ui, service.pid.to_string(), true);
                        }
                    });
                    line.col(|ui| text(ui, &service.config.about));

                    let response = line.response();
                    if response.clicked() || response.secondary_clicked() {
                        selected = Some(service.name.clone());
                    }
                    response.context_menu(|ui| {
                        for (what, title) in BUTTONS.into_iter().rev() {
                            let ready = self.is_admin && is_possible(service, what);
                            if ui.add_enabled(ready, Button::new(title.get())).clicked() {
                                wanted = Some((service.name.clone(), service.title.clone(), what));
                                ui.close();
                            }
                        }
                        ui.separator();
                        let button = Button::new(tr("Показать процесс", "Show the process"));
                        if ui.add_enabled(service.pid != 0, button).clicked() {
                            process = Some(service.pid);
                            ui.close();
                        }
                    });
                });
            });

        if selected.is_some() {
            self.services.selected = selected;
        }
        if let Some(pid) = process {
            self.apply(Action::FindProgram(pid.to_string()));
        }
        match wanted {
            Some(request) if request.2 == Change::Start => self.change_service(ui.ctx(), request),
            Some(request) => self.services.confirm = Some(request),
            None => {}
        }
    }

    pub fn service_dialog(&mut self, ctx: &egui::Context) {
        let Some((_, title, what)) = &self.services.confirm else { return };
        let restart = *what == Change::Restart;
        let mut decision = None;
        let modal = egui::Modal::new(egui::Id::unique("service")).show(ctx, |ui| {
            ui.set_width(420.0);
            let question = match restart {
                true => say!("Перезапустить службу «{title}»?", "Restart the service “{title}”?"),
                false => say!("Остановить службу «{title}»?", "Stop the service “{title}”?"),
            };
            ui.label(RichText::new(question).size(16.0).strong());
            ui.add_space(6.0);
            ui.label(tr(
                "Программы и части Windows, которым она нужна, могут перестать работать.",
                "Programs and parts of Windows that need it may stop working.",
            ));
            ui.add_space(10.0);
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if ui.button(tr("Отмена", "Cancel")).clicked() {
                    decision = Some(false);
                }
                let yes = if restart { RESTART } else { STOP };
                if ui.add(kill_button(yes.get(), true)).clicked() {
                    decision = Some(true);
                }
            });
        });
        if modal.should_close() {
            decision.get_or_insert(false);
        }
        if let Some(yes) = decision
            && let Some(request) = self.services.confirm.take()
            && yes
        {
            self.change_service(ctx, request);
        }
    }
}

const STOP: Text = Text("Остановить", "Stop");
const RESTART: Text = Text("Перезапустить", "Restart");
/// Справа налево, как их расставляет строка над списком.
const BUTTONS: [(Change, Text); 3] =
    [(Change::Restart, RESTART), (Change::Stop, STOP), (Change::Start, Text("Запустить", "Start"))];

fn is_possible(service: &Service, change: Change) -> bool {
    let disabled = service.config.start == Some(Text("Отключена", "Disabled"));
    match change {
        Change::Start => service.state == State::Stopped && !disabled,
        Change::Stop => service.can_stop,
        // Отключённую службу обратно было бы уже не запустить.
        Change::Restart => service.can_stop && !disabled,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Служба, которой на самом деле нет.
    fn fake(name: &str, title: &str, pid: u32) -> Service {
        Service {
            name: name.into(),
            title: title.into(),
            state: if pid == 0 { State::Stopped } else { State::Running },
            pid,
            can_stop: pid != 0,
            config: Config { start: Some(Text("Вместе с Windows", "With Windows")), about: "about".into() },
        }
    }

    #[test]
    fn reads_real_services() {
        let manager = Open::manager().unwrap();
        let list = read(&manager).unwrap();
        let rpc = list.iter().find(|s| s.name.eq_ignore_ascii_case("RpcSs")).unwrap();
        // Без неё Windows не работает, и остановить её нельзя.
        assert!(rpc.state == State::Running && rpc.pid != 0 && !is_possible(rpc, Change::Stop));
        assert!(inside(rpc.pid).contains(&rpc.title));
        let config = config(&manager, "RpcSs");
        assert_eq!(config.start, Some(Text("Вместе с Windows", "With Windows")));
        assert!(!config.about.is_empty());
        assert!(list.iter().all(|s| !s.title.is_empty() && (s.pid != 0) == (s.state != State::Stopped)));
        // Службы без описания или без доступа не мешают остальным.
        assert!(list.iter().filter(|s| super::config(&manager, &s.name).start.is_some()).count() > 20);
    }

    #[test]
    fn missing_service_is_reported() {
        for what in [Change::Start, Change::Stop, Change::Restart] {
            let (ok, text) = change("нет-такой-службы", "Служба", what);
            assert!(!ok && text.starts_with("Служба: "), "{text}");
        }
        assert!(Open::manager().unwrap().service("RpcSs", SERVICE_QUERY_STATUS).unwrap().wait(SERVICE_RUNNING).is_ok());
    }

    #[test]
    fn buttons_follow_state() {
        let (works, stopped) = (fake("a", "a", 5), fake("b", "b", 0));
        let ready = |s: &Service| [Change::Start, Change::Stop, Change::Restart].map(|c| is_possible(s, c));
        assert_eq!((ready(&works), ready(&stopped)), ([false, true, true], [true, false, false]));
        let mut disabled = works;
        disabled.config.start = Some(Text("Отключена", "Disabled"));
        assert_eq!(ready(&disabled), [false, true, false]);
    }
}
