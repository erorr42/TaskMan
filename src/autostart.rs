//! Автозагрузка: реестр (`Run`), папки «Автозагрузка», приложения Store и Планировщик.
//!
//! Обычная программа отключается так же, как в диспетчере Windows: запись остаётся на месте,
//! а отметка ставится в `StartupApproved`. Поэтому включить её обратно можно в любой момент.

use std::path::{Path, PathBuf};
use std::ptr::{null, null_mut};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::{SystemTime, UNIX_EPOCH};

use windows_sys::Win32::Foundation::{ERROR_ACCESS_DENIED, ERROR_MORE_DATA, ERROR_SUCCESS};
use windows_sys::Win32::System::Com::CoTaskMemFree;
use windows_sys::Win32::System::Environment::ExpandEnvironmentStringsW;
use windows_sys::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, KEY_READ, KEY_SET_VALUE, KEY_WOW64_64KEY, REG_BINARY, REG_DWORD,
    REG_EXPAND_SZ, REG_SZ, RegCloseKey, RegCreateKeyExW, RegEnumKeyExW, RegEnumValueW, RegOpenKeyExW,
    RegQueryValueExW, RegSetValueExW,
};
use windows_sys::Win32::UI::Shell::{
    FOLDERID_CommonStartup, FOLDERID_Startup, SHGetKnownFolderPath,
};
use windows_sys::core::GUID;

use crate::lang::{Text, say, tr};
use crate::{shortcut, store, sys, tasks};

const APPROVED: &str = "Software\\Microsoft\\Windows\\CurrentVersion\\Explorer\\StartupApproved";

/// Иначе 32-битной программе Windows показала бы другую часть реестра.
const VIEW: u32 = KEY_WOW64_64KEY;

pub const ONLY_YOU: Text = Text("только вы", "only you");
pub const EVERYONE: Text = Text("все пользователи", "all users");
pub const NEED_ADMIN: Text = Text("запустите TaskMan от имени администратора", "run TaskMan as administrator");

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Root {
    User,
    Machine,
}

impl Root {
    fn who(self) -> Text {
        match self {
            Self::User => ONLY_YOU,
            Self::Machine => EVERYONE,
        }
    }

    fn key(self) -> HKEY {
        match self {
            Self::User => HKEY_CURRENT_USER,
            Self::Machine => HKEY_LOCAL_MACHINE,
        }
    }
}

#[derive(Clone, PartialEq, Debug)]
pub struct Entry {
    pub name: String,
    pub command: String,
    /// Файл программы, если его удалось определить.
    pub file: Option<PathBuf>,
    pub enabled: bool,
    pub who: Text,
    /// Откуда запись, для показа.
    pub place: Text,
    pub source: Source,
}

impl Entry {
    /// По этой строке запись узнают между запусками. Команды здесь нет: после обновления
    /// программы она часто другая.
    pub fn id(&self) -> String {
        let id = match &self.source {
            Source::Approved { root, key, name } => format!("{root:?}|{key}|{name}"),
            Source::Store(path) => format!("Store|{path}"),
            Source::Task(path) => format!("Task|{path}"),
        };
        id.replace(['\r', '\n'], " ")
    }
}

/// Где меняется отметка о включении.
#[derive(Clone, PartialEq, Debug)]
pub enum Source {
    /// Раздел `StartupApproved` и имя записи в нём.
    Approved { root: Root, key: String, name: String },
    /// Раздел приложения Store.
    Store(String),
    /// Путь задания.
    Task(String),
}

/// Что изменилось после очередной просьбы.
pub struct Loaded {
    pub entries: Vec<Entry>,
    /// Удача или ошибка и текст для пользователя.
    pub message: Option<(bool, String)>,
}

/// Читает и меняет автозагрузку в фоне: Планировщик отвечает не сразу.
pub struct Loader {
    ask: Sender<Option<(Entry, bool)>>,
    done: Receiver<Loaded>,
    waiting: usize,
}

impl Loader {
    pub fn start(ctx: egui::Context) -> Self {
        let (ask, requests) = channel::<Option<(Entry, bool)>>();
        let (answer, done) = channel();
        std::thread::spawn(move || {
            for request in requests {
                let message = request.map(|(entry, enabled)| toggle(&entry, enabled));
                let (entries, error) = list();
                let message = message.or(error.map(|e| (false, e)));
                if answer.send(Loaded { entries, message }).is_err() {
                    return;
                }
                ctx.request_repaint();
            }
        });
        Self { ask, done, waiting: 0 }
    }

    /// Просьбы выполняются по очереди; без записи список просто читается заново.
    pub fn request(&mut self, change: Option<(Entry, bool)>) {
        if self.ask.send(change).is_ok() {
            self.waiting += 1;
        }
    }

    pub fn is_waiting(&self) -> bool {
        self.waiting > 0
    }

    pub fn receive(&mut self) -> Option<Loaded> {
        let loaded = self.done.try_recv().ok()?;
        self.waiting -= 1;
        Some(loaded)
    }
}

fn toggle(entry: &Entry, enabled: bool) -> (bool, String) {
    let state = if enabled { tr("включена", "on") } else { tr("отключена", "off") };
    match set_enabled(entry, enabled) {
        Ok(()) => (true, say!("{}: автозагрузка {state}", "{}: startup is {state}", entry.name)),
        Err(error) => (false, format!("{}: {error}", entry.name)),
    }
}

/// Все записи и ошибка, если часть их прочитать не удалось.
pub fn list() -> (Vec<Entry>, Option<String>) {
    const RUN: &str = "Software\\Microsoft\\Windows\\CurrentVersion\\Run";
    const RUN32: &str = "Software\\WOW6432Node\\Microsoft\\Windows\\CurrentVersion\\Run";
    let mut entries = Vec::new();
    for (root, run, approved) in [
        (Root::User, RUN, "Run"),
        (Root::Machine, RUN, "Run"),
        (Root::Machine, RUN32, "Run32"),
    ] {
        entries.extend(from_registry(root, run, &format!("{APPROVED}\\{approved}")));
    }
    for (root, id) in [(Root::User, FOLDERID_Startup), (Root::Machine, FOLDERID_CommonStartup)] {
        if let Some(folder) = known_folder(&id) {
            entries.extend(from_folder(root, &folder, &format!("{APPROVED}\\StartupFolder")));
        }
    }
    entries.extend(store::list());
    let error = tasks::list().map(|tasks| entries.extend(tasks)).err();
    entries.sort_by_cached_key(|e| e.name.to_lowercase());
    (entries, error)
}

fn set_enabled(entry: &Entry, enabled: bool) -> Result<(), String> {
    let (root, key, name) = match &entry.source {
        Source::Approved { root, key, name } => (root, key, name),
        Source::Store(path) => return store::set_enabled(path, enabled),
        Source::Task(path) => return tasks::set_enabled(path, enabled),
    };
    // Формат Windows: чётный первый байт — включено, нечётный — отключено,
    // с пятого байта — время отключения.
    let mut data = [0u8; 12];
    data[0] = if enabled { 2 } else { 3 };
    if !enabled {
        let since_unix = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
        let filetime = since_unix.as_nanos() as u64 / 100 + 116_444_736_000_000_000;
        data[4..].copy_from_slice(&filetime.to_le_bytes());
    }
    Key::create(root.key(), key)?.set(name, REG_BINARY, &data)
}

fn from_registry(root: Root, run: &str, approved_key: &str) -> Vec<Entry> {
    let Some(key) = Key::open(root.key(), run) else { return Vec::new() };
    key.strings()
        .into_iter()
        .map(|(name, command)| Entry {
            file: program(&command),
            enabled: is_enabled(root, approved_key, &name),
            who: root.who(),
            place: Text("реестр", "Registry"),
            source: Source::Approved { root, key: approved_key.to_owned(), name: name.clone() },
            name: if name.is_empty() { tr("(без имени)", "(no name)").into() } else { name },
            command,
        })
        .collect()
}

fn from_folder(root: Root, folder: &Path, approved_key: &str) -> Vec<Entry> {
    let Ok(items) = std::fs::read_dir(folder) else { return Vec::new() };
    items
        .flatten()
        .filter(|item| item.path().is_file() && item.file_name() != "desktop.ini")
        .map(|item| {
            let path = item.path();
            let file_name = item.file_name().to_string_lossy().into_owned();
            let target = shortcut::target(&path).unwrap_or_else(|| path.clone());
            Entry {
                name: path.file_stem().unwrap_or_default().to_string_lossy().into_owned(),
                command: target.display().to_string(),
                file: Some(target),
                enabled: is_enabled(root, approved_key, &file_name),
                who: root.who(),
                place: Text("папка", "Folder"),
                source: Source::Approved { root, key: approved_key.to_owned(), name: file_name },
            }
        })
        .collect()
}

fn is_enabled(root: Root, approved_key: &str, name: &str) -> bool {
    // Нет отметки — программа включена.
    Key::open(root.key(), approved_key)
        .and_then(|key| key.first_byte(name))
        .is_none_or(|byte| byte & 1 == 0)
}

/// Файл программы из командной строки: `"C:\a b\x.exe" -arg`, `C:\a b\x.exe -arg`, `x.exe`.
pub fn program(command: &str) -> Option<PathBuf> {
    let command = command.trim();
    let path = if let Some(rest) = command.strip_prefix('"') {
        rest.split('"').next()?
    } else {
        // Без кавычек путь может содержать пробелы: ищем конец по расширению.
        let end = command.to_ascii_lowercase().find(".exe").map(|i| i + 4);
        match end {
            Some(end) => &command[..end],
            None => command.split_whitespace().next()?,
        }
    };
    (!path.is_empty()).then(|| PathBuf::from(path))
}

fn known_folder(id: &GUID) -> Option<PathBuf> {
    let mut text = null_mut();
    // SAFETY: Windows выделяет строку с нулём на конце, освобождаем её мы.
    unsafe {
        let ok = SHGetKnownFolderPath(id, 0, null_mut(), &mut text) >= 0 && !text.is_null();
        let path = ok.then(|| {
            let length = (0..).take_while(|&i| *text.add(i) != 0).count();
            PathBuf::from(String::from_utf16_lossy(std::slice::from_raw_parts(text, length)))
        });
        CoTaskMemFree(text.cast());
        path
    }
}

pub fn expand(text: &str) -> String {
    const FOLDER: &str = "%programfiles%";
    let mut text = text.to_owned();
    // 32-битной программе на 64-битной Windows под этим именем дают папку с пометкой (x86).
    if let Ok(real) = std::env::var("ProgramW6432")
        && let Some(at) = text.to_ascii_lowercase().find(FOLDER)
    {
        text.replace_range(at..at + FOLDER.len(), &real);
    }
    let source = wide(&text);
    let mut buffer = vec![0u16; 32 * 1024];
    // SAFETY: обе строки — наши буферы, размер указан в символах.
    let length = unsafe {
        ExpandEnvironmentStringsW(source.as_ptr(), buffer.as_mut_ptr(), buffer.len() as u32)
    } as usize;
    if length == 0 || length > buffer.len() {
        return text;
    }
    String::from_utf16_lossy(&buffer[..length - 1])
}

pub fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain([0]).collect()
}

fn check(code: u32) -> Result<(), String> {
    match code {
        ERROR_SUCCESS => Ok(()),
        ERROR_ACCESS_DENIED => Err(NEED_ADMIN.get().into()),
        _ => Err(sys::describe(code)),
    }
}

pub struct Key(HKEY);

impl Key {
    pub fn open(root: HKEY, path: &str) -> Option<Self> {
        let mut key = null_mut();
        // SAFETY: путь завершён нулём, key — локальная переменная.
        let code = unsafe { RegOpenKeyExW(root, wide(path).as_ptr(), 0, KEY_READ | VIEW, &mut key) };
        (code == ERROR_SUCCESS).then_some(Self(key))
    }

    pub fn create(root: HKEY, path: &str) -> Result<Self, String> {
        let mut key = null_mut();
        // SAFETY: путь завершён нулём, необязательные параметры пусты.
        check(unsafe {
            RegCreateKeyExW(
                root,
                wide(path).as_ptr(),
                0,
                null(),
                0,
                KEY_SET_VALUE | VIEW,
                null(),
                &mut key,
                null_mut(),
            )
        })?;
        Ok(Self(key))
    }

    /// Все текстовые значения раздела; `%ПЕРЕМЕННЫЕ%` раскрыты там, где это делает Windows.
    fn strings(&self) -> Vec<(String, String)> {
        let mut result = Vec::new();
        let mut name = vec![0u16; 16 * 1024];
        let mut data = vec![0u16; 32 * 1024];
        for index in 0.. {
            let mut name_length = name.len() as u32;
            let mut size = (data.len() * 2) as u32;
            let mut kind = 0;
            // SAFETY: размеры соответствуют буферам: имя в символах, данные в байтах.
            let code = unsafe {
                RegEnumValueW(
                    self.0,
                    index,
                    name.as_mut_ptr(),
                    &mut name_length,
                    null(),
                    &mut kind,
                    data.as_mut_ptr().cast(),
                    &mut size,
                )
            };
            match code {
                ERROR_SUCCESS => {}
                // Не поместилось огромное значение: это не команда, но за ним могут быть и другие.
                ERROR_MORE_DATA => continue,
                _ => break,
            }
            let text = &data[..size as usize / 2];
            let end = text.iter().position(|&c| c == 0).unwrap_or(text.len());
            let text = String::from_utf16_lossy(&text[..end]);
            let text = match kind {
                REG_SZ => text,
                REG_EXPAND_SZ => expand(&text),
                _ => continue,
            };
            // Пустая запись ничего не запускает.
            if !text.trim().is_empty() {
                let name = String::from_utf16_lossy(&name[..name_length as usize]);
                result.push((name, text));
            }
        }
        result
    }

    pub fn subkeys(&self) -> Vec<String> {
        let mut result = Vec::new();
        // Имя раздела не бывает длиннее 255 символов.
        let mut name = [0u16; 256];
        for index in 0.. {
            let mut length = name.len() as u32;
            // SAFETY: длина равна размеру буфера, остальные сведения не нужны.
            let code = unsafe {
                RegEnumKeyExW(
                    self.0,
                    index,
                    name.as_mut_ptr(),
                    &mut length,
                    null(),
                    null_mut(),
                    null_mut(),
                    null_mut(),
                )
            };
            if code != ERROR_SUCCESS {
                break;
            }
            result.push(String::from_utf16_lossy(&name[..length as usize]));
        }
        result
    }

    fn value(&self, name: &str) -> Option<(u32, Vec<u8>)> {
        let mut data = vec![0u8; 4096];
        let (mut size, mut kind) = (data.len() as u32, 0);
        // SAFETY: имя завершено нулём, size равен размеру буфера.
        let code = unsafe {
            RegQueryValueExW(
                self.0,
                wide(name).as_ptr(),
                null(),
                &mut kind,
                data.as_mut_ptr(),
                &mut size,
            )
        };
        data.truncate(size as usize);
        (code == ERROR_SUCCESS).then_some((kind, data))
    }

    fn first_byte(&self, name: &str) -> Option<u8> {
        self.value(name)?.1.first().copied()
    }

    pub fn number(&self, name: &str) -> Option<u32> {
        match self.value(name)? {
            (REG_DWORD, data) => Some(u32::from_le_bytes(data.try_into().ok()?)),
            _ => None,
        }
    }

    pub fn text(&self, name: &str) -> Option<String> {
        let (REG_SZ, data) = self.value(name)? else { return None };
        let text: Vec<u16> = data
            .as_chunks::<2>()
            .0
            .iter()
            .map(|pair| u16::from_le_bytes(*pair))
            .take_while(|&c| c != 0)
            .collect();
        Some(String::from_utf16_lossy(&text))
    }

    pub fn set(&self, name: &str, kind: u32, data: &[u8]) -> Result<(), String> {
        let name = wide(name);
        // SAFETY: имя завершено нулём, размер данных совпадает с буфером.
        check(unsafe {
            RegSetValueExW(self.0, name.as_ptr(), 0, kind, data.as_ptr(), data.len() as u32)
        })
    }
}

impl Drop for Key {
    fn drop(&mut self) {
        // SAFETY: раздел открыт нами и закрывается один раз.
        unsafe { RegCloseKey(self.0) };
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use windows_sys::Win32::System::Registry::RegDeleteTreeW;

    /// Свой раздел реестра на время теста: настоящая автозагрузка не меняется.
    pub struct Sandbox(pub String);

    impl Sandbox {
        pub fn new(name: &str) -> Self {
            Self(format!("Software\\taskman-test-{name}-{}", std::process::id()))
        }
    }

    impl Drop for Sandbox {
        fn drop(&mut self) {
            // SAFETY: удаляется только раздел, созданный этим тестом.
            unsafe { RegDeleteTreeW(HKEY_CURRENT_USER, wide(&self.0).as_ptr()) };
        }
    }

    #[test]
    fn finds_real_program_files() {
        let real = std::env::var("ProgramW6432").or_else(|_| std::env::var("ProgramFiles"));
        assert_eq!(expand("\"%ProgramFiles%\\a.exe\" /x"), format!("\"{}\\a.exe\" /x", real.unwrap()));
        assert_eq!(expand("%WINDIR%\\a"), format!("{}\\a", std::env::var("WINDIR").unwrap()));
    }

    #[test]
    fn disables_and_enables_like_windows() {
        let sandbox = Sandbox::new("run");
        let run = format!("{}\\Run", sandbox.0);
        let approved = format!("{}\\Approved", sandbox.0);
        let key = Key::create(HKEY_CURRENT_USER, &run).unwrap();
        let value = wide("%WINDIR%\\explorer.exe -x");
        let name = wide("Тест");
        // SAFETY: размер указан в байтах вместе с нулём.
        let code = unsafe {
            let size = value.len() as u32 * 2;
            RegSetValueExW(key.0, name.as_ptr(), 0, REG_EXPAND_SZ, value.as_ptr().cast(), size)
        };
        assert_eq!(code, ERROR_SUCCESS);

        let read = || from_registry(Root::User, &run, &approved).pop().unwrap();
        let entry = read();
        assert_eq!((entry.name.as_str(), entry.enabled), ("Тест", true));
        assert!(entry.file.unwrap().is_file());

        set_enabled(&read(), false).unwrap();
        assert!(!read().enabled);
        set_enabled(&read(), true).unwrap();
        assert!(read().enabled);
    }

    #[test]
    fn huge_value_does_not_hide_others() {
        let sandbox = Sandbox::new("huge");
        let key = Key::create(HKEY_CURRENT_USER, &sandbox.0).unwrap();
        let command = |text: &str| wide(text).iter().flat_map(|c| c.to_le_bytes()).collect::<Vec<u8>>();
        key.set("а", REG_SZ, &command("first.exe")).unwrap();
        key.set("б", REG_SZ, &command(&"x".repeat(70_000))).unwrap();
        key.set("в", REG_SZ, &command("last.exe")).unwrap();
        let mut names: Vec<_> = Key::open(HKEY_CURRENT_USER, &sandbox.0).unwrap().strings();
        names.sort();
        let names: Vec<_> = names.iter().map(|(name, _)| name.as_str()).collect();
        assert_eq!(names, ["а", "в"]);
    }

    #[test]
    fn finds_program_in_command() {
        let path = |c| program(c).unwrap().display().to_string();
        assert_eq!(path("\"C:\\a b\\x.exe\" -min"), "C:\\a b\\x.exe");
        assert_eq!(path("C:\\a b\\x.EXE -min"), "C:\\a b\\x.EXE");
        assert_eq!(path("rundll32 foo,bar"), "rundll32");
        assert!(program("  ").is_none());
    }

    #[test]
    fn reads_real_entries_without_changes() {
        let (entries, error) = list();
        assert_eq!(error, None);
        for entry in entries {
            assert!(!entry.name.is_empty() && !entry.command.is_empty());
        }
    }
}
