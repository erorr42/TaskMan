//! Окно с подробностями о процессе: кто, когда и с какими параметрами его запустил.

use std::mem::size_of;
use std::ptr::{null, null_mut};
use std::sync::Arc;
use std::sync::mpsc::{Receiver, channel};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use egui::{Align, Label, Layout, RichText, Ui};
use windows_sys::Wdk::System::Threading::{NtQueryInformationProcess, ProcessCommandLineInformation};
use windows_sys::Win32::Foundation::{CloseHandle, FILETIME, HANDLE, SYSTEMTIME, UNICODE_STRING};
use windows_sys::Win32::Security::{
    GetTokenInformation, LookupAccountSidW, TOKEN_ELEVATION, TOKEN_INFORMATION_CLASS, TOKEN_QUERY,
    TOKEN_USER, TokenElevation, TokenUser,
};
use windows_sys::Win32::System::Threading::OpenProcessToken;
use windows_sys::Win32::System::Time::{FileTimeToSystemTime, SystemTimeToTzSpecificLocalTime};

use crate::lang::{Text, say, tr};
use crate::graphs::speed;
use crate::icons::IconId;
use crate::services::{self, SERVICES};
use crate::sign::{self, Doubt, Origin};
use crate::sys::{self, Handle, ProcKey, Process};
use crate::{Action, App, CONNECTIONS, OPEN_LOCATION, icon, kill_button, model};

/// `None` — Windows не дала узнать.
#[derive(Default, Debug)]
pub struct Info {
    path: Option<String>,
    command: Option<String>,
    user: Option<String>,
    admin: Option<bool>,
    /// Какие службы Windows в нём работают.
    services: Vec<String>,
}

pub struct Details {
    /// Последние известные данные: остаются на экране, даже если процесс закрылся.
    process: Process,
    alive: bool,
    /// Название того, кто запустил, и он сам, если ещё работает.
    parent: (String, Option<ProcKey>),
    info: Option<Info>,
    result: Receiver<Info>,
    /// Большой файл проверяется дольше остального, поэтому подпись приходит отдельно.
    origin: Option<Origin>,
    checked: Receiver<Origin>,
}

impl App {
    pub fn open_details(&mut self, ctx: &egui::Context, key: ProcKey) {
        let list = &self.snapshot.processes;
        let Some(index) = list.iter().position(|p| p.key == key) else { return };
        let process = list[index].clone();
        let parent = match model::parent(list, index) {
            Some(i) => (with_pid(&list[i]), Some(list[i].key)),
            None if process.parent == 0 => ("Windows".into(), None),
            None => (say!("уже закрыт (PID был {})", "already closed (PID was {})", process.parent), None),
        };
        // Имя пользователя Windows иногда ищет в сети, окно ждать этого не должно.
        let (done, result) = channel();
        let (signed, checked) = channel();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let _ = done.send(collect(key));
            ctx.request_repaint();
            let origin = sys::image_path(key).map(|path| sign::check(&path));
            let _ = signed.send(origin.unwrap_or_default());
            ctx.request_repaint();
        });
        self.details =
            Some(Details { process, alive: true, parent, info: None, result, origin: None, checked });
    }

    pub fn details_dialog(&mut self, ctx: &egui::Context) {
        let Some(details) = &mut self.details else { return };
        if let Ok(info) = details.result.try_recv() {
            details.info = Some(info);
        }
        if let Ok(origin) = details.checked.try_recv() {
            details.origin = Some(origin);
        }
        let key = details.process.key;
        match self.snapshot.processes.iter().find(|p| p.key == key) {
            Some(p) => details.process = p.clone(),
            None => details.alive = false,
        }
        let details = &*details;
        // Строка процесса может быть вне экрана, тогда его значок ещё не загружен.
        let id = IconId::Process(key);
        if details.alive && !self.icons.is_requested(&id) {
            self.icons.request(vec![id.clone()]);
        }
        let lines = details.lines();
        let (mut close, mut action, mut open_parent) = (false, None, None);
        let modal = egui::Modal::new(egui::Id::unique("details")).show(ctx, |ui| {
            ui.set_width(650.0);
            ui.horizontal(|ui| {
                icon(ui, self.icons.get(&id));
                let title = RichText::new(&*details.process.title).size(18.0).strong();
                ui.add(Label::new(title).truncate());
            });
            if !details.alive {
                ui.colored_label(ui.visuals().error_fg_color, tr("Процесс уже завершился", "The process has already ended"));
            }
            ui.add_space(8.0);
            for (name, value) in &lines {
                let parent = details.parent.1.filter(|_| *name == PARENT.get() && details.alive);
                line(ui, name, |ui| match parent {
                    Some(parent) => {
                        if ui.link(value).on_hover_text(tr("Показать подробности о нём", "Show its details")).clicked() {
                            open_parent = Some(parent);
                        }
                    }
                    None if *name == COMMAND.get() => {
                        // Параметры бывают на несколько экранов.
                        egui::ScrollArea::vertical().max_height(120.0).show(ui, |ui| {
                            ui.add(Label::new(value).wrap());
                        });
                    }
                    None => {
                        let mut value = RichText::new(value);
                        let doubt = details.origin.as_ref().map(Origin::doubt);
                        if let Some(doubt) = doubt.filter(|_| *name == SIGNATURE.get()) {
                            value = doubtful(ui, value, doubt);
                        }
                        ui.add(Label::new(value).wrap());
                    }
                });
            }
            ui.add_space(12.0);
            ui.horizontal(|ui| {
                if ui.button(tr("Скопировать всё", "Copy all")).clicked() {
                    let text: Vec<String> =
                        lines.iter().map(|(name, value)| format!("{name}: {value}")).collect();
                    ui.ctx().copy_text(text.join("\r\n"));
                }
                if ui.add_enabled(details.alive, egui::Button::new(OPEN_LOCATION.get())).clicked() {
                    action = Some(Action::OpenLocation(key));
                }
                if ui.add_enabled(details.alive, egui::Button::new(CONNECTIONS.get())).clicked() {
                    action = Some(Action::Connections(details.process.title.to_string(), vec![key]));
                }
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    close = ui.button(tr("Закрыть", "Close")).clicked();
                    let kill = kill_button(tr("Завершить", "End"), details.alive);
                    if ui.add_enabled(details.alive, kill).clicked() {
                        action = Some(Action::Kill(key));
                    }
                });
            });
        });
        if close || modal.should_close() || action.is_some() {
            self.details = None;
        }
        if let Some(action) = action {
            self.apply(action);
        }
        if let Some(parent) = open_parent {
            self.apply(Action::Select(parent));
            self.open_details(ctx, parent);
        }
    }
}

const PARENT: Text = Text("Кто запустил", "Started by");
const SIGNATURE: Text = Text("Подпись файла", "File signature");
const COMMAND: Text = Text("Параметры запуска", "Command line");

impl Details {
    fn lines(&self) -> Vec<(&'static str, String)> {
        let p = &self.process;
        let info = |get: fn(&Info) -> Option<String>| match &self.info {
            None => tr("загружаю…", "loading…").to_owned(),
            Some(info) => get(info).unwrap_or_else(|| tr("нет доступа", "no access").into()),
        };
        let mut lines = vec![
            (tr("Файл", "File"), p.name.to_string()),
            ("PID", p.key.pid.to_string()),
            (tr("Расположение", "Location"), info(|i| i.path.clone())),
            (
                SIGNATURE.get(),
                self.origin.as_ref().map_or_else(|| tr("проверяю…", "checking…").into(), Origin::explain),
            ),
            (COMMAND.get(), info(|i| i.command.clone())),
            (PARENT.get(), self.parent.0.clone()),
            (tr("Когда запущен", "Started"), started(p.key.created)),
            (tr("Пользователь", "User"), info(|i| i.user.clone())),
            (
                tr("Права", "Rights"),
                info(|i| Some(if i.admin? { tr("администратора", "administrator") } else { tr("обычные", "standard") }.into())),
            ),
            (
                tr("Нагрузка", "Load"),
                say!("процессор {:.1}%, память {:.1} МБ", "processor {:.1}%, memory {:.1} MB", p.cpu, p.memory as f64 / 1048576.0),
            ),
            (
                tr("Сеть", "Network"),
                match p.net {
                    Some([down, up]) => say!("приём {}, отдача {}", "download {}, upload {}", speed(down), speed(up)),
                    None => tr("видно только с правами администратора", "visible only to an administrator").into(),
                },
            ),
        ];
        if let Some(info) = self.info.as_ref().filter(|info| !info.services.is_empty()) {
            lines.push((SERVICES.get(), info.services.join(", ")));
        }
        lines
    }
}

/// Цветом отмечено только то, к чему стоит присмотреться.
pub fn doubtful(ui: &Ui, text: RichText, doubt: Doubt) -> RichText {
    match doubt {
        Doubt::Strong => text.color(ui.visuals().error_fg_color),
        Doubt::Some => text.color(ui.visuals().warn_fg_color),
        Doubt::None | Doubt::Unknown => text,
    }
}

fn line(ui: &mut Ui, name: &str, value: impl FnOnce(&mut Ui)) {
    ui.horizontal_top(|ui| {
        ui.allocate_ui_with_layout(
            egui::vec2(140.0, 20.0),
            Layout::left_to_right(Align::Min),
            |ui| {
                ui.set_min_width(140.0);
                ui.label(RichText::new(name).weak());
            },
        );
        ui.vertical(value);
    });
}

fn with_pid(p: &Process) -> String {
    format!("{} (PID {})", p.title, p.key.pid)
}

fn collect(key: ProcKey) -> Info {
    let services = services::inside(key.pid);
    let Ok(handle) = Handle::open(key, 0) else { return Info { services, ..Info::default() } };
    let token = Token::open(&handle);
    Info {
        path: sys::image_path(key),
        command: command_line(&handle),
        user: token.as_ref().and_then(Token::user),
        admin: token.as_ref().and_then(Token::is_admin),
        services,
    }
}

/// Пользователь и параметры запуска для столбцов списка.
pub fn launch(key: ProcKey) -> Option<(Arc<str>, Arc<str>)> {
    let handle = Handle::open(key, 0).ok()?;
    let user = Token::open(&handle).and_then(|t| t.user()).unwrap_or_default();
    let command = command_line(&handle).unwrap_or_default();
    // Перевод строки сломал бы строку таблицы.
    let command = command.split_whitespace().collect::<Vec<_>>().join(" ");
    Some((user.into(), command.into()))
}

fn command_line(handle: &Handle) -> Option<String> {
    // Места хватит для самой длинной строки. Спрашивать размер у Windows нельзя:
    // 32-битной программе на 64-битной системе она отвечает неверно.
    // u64, чтобы буфер был выровнен как требует структура.
    let mut buffer = vec![0u64; (size_of::<UNICODE_STRING>() + 0x1_0000).div_ceil(8)];
    let mut size = size_of_val(buffer.as_slice()) as u32;
    // SAFETY: размер совпадает с буфером; строка, на которую указывает заголовок, лежит в нём же.
    unsafe {
        let status = NtQueryInformationProcess(
            handle.0,
            ProcessCommandLineInformation,
            buffer.as_mut_ptr().cast(),
            size,
            &mut size,
        );
        if status < 0 {
            return None;
        }
        let text = &*buffer.as_ptr().cast::<UNICODE_STRING>();
        if text.Buffer.is_null() {
            return None;
        }
        let text = std::slice::from_raw_parts(text.Buffer, text.Length as usize / 2);
        let text = String::from_utf16_lossy(text).trim().to_owned();
        Some(if text.is_empty() { tr("нет", "none").into() } else { text })
    }
}

pub struct Token(HANDLE);

impl Token {
    pub fn open(process: &Handle) -> Option<Self> {
        let mut token = null_mut();
        // SAFETY: дескриптор процесса действителен, токен закроет Drop.
        let ok = unsafe { OpenProcessToken(process.0, TOKEN_QUERY, &mut token) };
        (ok != 0).then_some(Self(token))
    }

    /// Сведения нужного вида в выровненном буфере.
    fn query(&self, class: TOKEN_INFORMATION_CLASS) -> Option<Vec<u64>> {
        // Часть сведений Windows отдаёт только при точном размере, поэтому сначала узнаём его.
        let mut size = 0;
        // SAFETY: с нулевым размером функция только сообщает, сколько нужно места.
        unsafe { GetTokenInformation(self.0, class, null_mut(), 0, &mut size) };
        if size == 0 {
            return None;
        }
        let mut buffer = vec![0u64; (size as usize).div_ceil(8)];
        // SAFETY: буфер не меньше указанного размера.
        let ok = unsafe {
            GetTokenInformation(
                self.0,
                class,
                buffer.as_mut_ptr().cast(),
                size,
                &mut size,
            )
        };
        (ok != 0).then_some(buffer)
    }

    pub fn is_admin(&self) -> Option<bool> {
        let data = self.query(TokenElevation)?;
        // SAFETY: для этого вида сведений буфер начинается с TOKEN_ELEVATION.
        Some(unsafe { &*data.as_ptr().cast::<TOKEN_ELEVATION>() }.TokenIsElevated != 0)
    }

    fn user(&self) -> Option<String> {
        let data = self.query(TokenUser)?;
        let (mut name, mut domain) = ([0u16; 257], [0u16; 257]);
        let (mut name_length, mut domain_length) = (name.len() as u32, domain.len() as u32);
        let mut kind = 0;
        // SAFETY: буфер начинается с TOKEN_USER, его SID лежит там же; длины совпадают с буферами.
        let ok = unsafe {
            let sid = (*data.as_ptr().cast::<TOKEN_USER>()).User.Sid;
            LookupAccountSidW(
                null(),
                sid,
                name.as_mut_ptr(),
                &mut name_length,
                domain.as_mut_ptr(),
                &mut domain_length,
                &mut kind,
            )
        };
        (ok != 0).then(|| String::from_utf16_lossy(&name[..name_length as usize]))
    }
}

impl Drop for Token {
    fn drop(&mut self) {
        // SAFETY: токен получен от OpenProcessToken и закрывается один раз.
        unsafe { CloseHandle(self.0) };
    }
}

fn started(created: i64) -> String {
    let Some(time) = local_time(created).filter(|_| created > 0) else {
        return tr("неизвестно", "unknown").into();
    };
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs() as i64;
    let ago = now - (created / 10_000_000 - 11_644_473_600);
    say!(
        "{:02}.{:02}.{} в {:02}:{:02}:{:02} ({})",
        "{:02}.{:02}.{} at {:02}:{:02}:{:02} ({})",
        time.wDay,
        time.wMonth,
        time.wYear,
        time.wHour,
        time.wMinute,
        time.wSecond,
        elapsed(Duration::from_secs(ago.max(0) as u64))
    )
}

/// Время по часам пользователя; на входе — единицы по 100 нс, как их хранит Windows.
pub fn local_time(created: i64) -> Option<SYSTEMTIME> {
    let time =
        FILETIME { dwLowDateTime: created as u32, dwHighDateTime: (created >> 32) as u32 };
    let (mut utc, mut local) = (SYSTEMTIME::default(), SYSTEMTIME::default());
    // SAFETY: все указатели ведут на локальные переменные; пустой пояс — текущий.
    let ok = unsafe {
        FileTimeToSystemTime(&time, &mut utc) != 0
            && SystemTimeToTzSpecificLocalTime(null(), &utc, &mut local) != 0
    };
    ok.then_some(local)
}

fn elapsed(time: Duration) -> String {
    let minutes = time.as_secs() / 60;
    match (minutes / 1440, minutes / 60 % 24, minutes % 60) {
        (0, 0, 0) => tr("меньше минуты назад", "less than a minute ago").into(),
        (0, 0, m) => say!("{m} мин назад", "{m} min ago"),
        (0, h, m) => say!("{h} ч {m} мин назад", "{h} h {m} min ago"),
        (d, h, _) => say!("{d} дн. {h} ч назад", "{d} d {h} h ago"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn knows_command_user_and_rights() {
        let mut child = std::process::Command::new("ping")
            .args(["-n", "30", "127.0.0.1"])
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let list = sys::Collector::new().sample().unwrap().processes;
        // Ни один процесс, даже системный, не должен ничего сломать.
        for p in &list {
            collect(p.key);
        }
        let find = |pid| list.iter().position(|p| p.key.pid == pid).unwrap();
        let index = find(child.id());
        let info = collect(list[index].key);
        let mine = collect(list[find(std::process::id())].key);
        child.kill().unwrap();
        child.wait().unwrap();

        assert!(info.command.unwrap().ends_with("-n 30 127.0.0.1"));
        assert!(info.path.unwrap().to_lowercase().ends_with("\\ping.exe"));
        let me = std::env::var("USERNAME").unwrap();
        assert_eq!(info.user.unwrap().to_lowercase(), me.to_lowercase());
        // Обычный дочерний процесс получает те же права.
        assert_eq!(info.admin.unwrap(), mine.admin.unwrap());
        assert_eq!(model::parent(&list, index), Some(find(std::process::id())));
        assert!(started(list[index].key.created).ends_with("(меньше минуты назад)"));
        // Закрытый процесс не путается с новым под тем же номером.
        assert!(collect(list[index].key).command.is_none());
    }

    #[test]
    fn formats_time() {
        let text = |minutes: u64| elapsed(Duration::from_secs(minutes * 60));
        assert_eq!(text(0), "меньше минуты назад");
        assert_eq!(text(59), "59 мин назад");
        assert_eq!(text(125), "2 ч 5 мин назад");
        assert_eq!(text(3 * 1440 + 61), "3 дн. 1 ч назад");
        assert_eq!(started(0), "неизвестно");
    }
}
