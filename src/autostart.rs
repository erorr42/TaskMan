//! Автозагрузка: реестр (`Run`) и папки «Автозагрузка».
//!
//! Программа отключается так же, как в диспетчере Windows: запись остаётся на месте,
//! а отметка ставится в `StartupApproved`. Поэтому включить её обратно можно в любой момент.

use std::path::{Path, PathBuf};
use std::ptr::{null, null_mut};
use std::time::{SystemTime, UNIX_EPOCH};

use windows_sys::Win32::Foundation::{ERROR_ACCESS_DENIED, ERROR_SUCCESS, MAX_PATH};
use windows_sys::Win32::System::Com::CoTaskMemFree;
use windows_sys::Win32::System::Environment::ExpandEnvironmentStringsW;
use windows_sys::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, KEY_READ, KEY_SET_VALUE, KEY_WOW64_64KEY, REG_BINARY,
    REG_EXPAND_SZ, REG_SZ, RegCloseKey, RegCreateKeyExW, RegEnumValueW, RegOpenKeyExW,
    RegQueryValueExW, RegSetValueExW,
};
use windows_sys::Win32::UI::Shell::{
    FOLDERID_CommonStartup, FOLDERID_Startup, SHGetKnownFolderPath,
};
use windows_sys::core::GUID;

use crate::{shortcut, sys};

const APPROVED: &str = "Software\\Microsoft\\Windows\\CurrentVersion\\Explorer\\StartupApproved";

/// Иначе 32-битной программе Windows показала бы другую часть реестра.
const VIEW: u32 = KEY_WOW64_64KEY;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Root {
    User,
    Machine,
}

impl Root {
    fn key(self) -> HKEY {
        match self {
            Self::User => HKEY_CURRENT_USER,
            Self::Machine => HKEY_LOCAL_MACHINE,
        }
    }
}

#[derive(Clone, Debug)]
pub struct Entry {
    pub name: String,
    pub command: String,
    /// Файл программы, если его удалось определить.
    pub file: Option<PathBuf>,
    pub enabled: bool,
    pub for_all_users: bool,
    root: Root,
    /// Где хранится отметка о включении и под каким именем.
    approved_key: String,
    approved_name: String,
}

pub fn list() -> Vec<Entry> {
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
    entries.sort_by_cached_key(|e| e.name.to_lowercase());
    entries
}

pub fn set_enabled(entry: &Entry, enabled: bool) -> Result<(), String> {
    let key = Key::create(entry.root.key(), &entry.approved_key)?;
    // Формат Windows: чётный первый байт — включено, нечётный — отключено,
    // с пятого байта — время отключения.
    let mut data = [0u8; 12];
    data[0] = if enabled { 2 } else { 3 };
    if !enabled {
        let since_unix = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
        let filetime = since_unix.as_nanos() as u64 / 100 + 116_444_736_000_000_000;
        data[4..].copy_from_slice(&filetime.to_le_bytes());
    }
    let name = wide(&entry.approved_name);
    // SAFETY: имя завершено нулём, размер данных совпадает с буфером.
    check(unsafe {
        RegSetValueExW(key.0, name.as_ptr(), 0, REG_BINARY, data.as_ptr(), data.len() as u32)
    })
}

fn from_registry(root: Root, run: &str, approved_key: &str) -> Vec<Entry> {
    let Some(key) = Key::open(root.key(), run) else { return Vec::new() };
    key.strings()
        .into_iter()
        .map(|(name, command)| Entry {
            file: program(&command),
            enabled: is_enabled(root, approved_key, &name),
            for_all_users: root == Root::Machine,
            root,
            approved_key: approved_key.to_owned(),
            approved_name: name.clone(),
            name: if name.is_empty() { "(без имени)".into() } else { name },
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
                for_all_users: root == Root::Machine,
                root,
                approved_key: approved_key.to_owned(),
                approved_name: file_name,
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
fn program(command: &str) -> Option<PathBuf> {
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

fn expand(text: &str) -> String {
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

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain([0]).collect()
}

fn check(code: u32) -> Result<(), String> {
    match code {
        ERROR_SUCCESS => Ok(()),
        ERROR_ACCESS_DENIED => Err("запустите диспетчер от имени администратора".into()),
        _ => Err(sys::describe(code)),
    }
}

struct Key(HKEY);

impl Key {
    fn open(root: HKEY, path: &str) -> Option<Self> {
        let mut key = null_mut();
        // SAFETY: путь завершён нулём, key — локальная переменная.
        let code = unsafe { RegOpenKeyExW(root, wide(path).as_ptr(), 0, KEY_READ | VIEW, &mut key) };
        (code == ERROR_SUCCESS).then_some(Self(key))
    }

    fn create(root: HKEY, path: &str) -> Result<Self, String> {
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
            if code != ERROR_SUCCESS {
                break;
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

    fn first_byte(&self, name: &str) -> Option<u8> {
        let mut data = [0u8; MAX_PATH as usize];
        let mut size = data.len() as u32;
        // SAFETY: имя завершено нулём, size равен размеру буфера.
        let code = unsafe {
            RegQueryValueExW(
                self.0,
                wide(name).as_ptr(),
                null(),
                null_mut(),
                data.as_mut_ptr(),
                &mut size,
            )
        };
        (code == ERROR_SUCCESS && size > 0).then_some(data[0])
    }
}

impl Drop for Key {
    fn drop(&mut self) {
        // SAFETY: раздел открыт нами и закрывается один раз.
        unsafe { RegCloseKey(self.0) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows_sys::Win32::System::Registry::RegDeleteTreeW;

    /// Свой раздел реестра на время теста: настоящая автозагрузка не меняется.
    struct Sandbox(String);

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
        let sandbox = Sandbox(format!("Software\\taskman-test-{}", std::process::id()));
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
    fn finds_program_in_command() {
        let path = |c| program(c).unwrap().display().to_string();
        assert_eq!(path("\"C:\\a b\\x.exe\" -min"), "C:\\a b\\x.exe");
        assert_eq!(path("C:\\a b\\x.EXE -min"), "C:\\a b\\x.EXE");
        assert_eq!(path("rundll32 foo,bar"), "rundll32");
        assert!(program("  ").is_none());
    }

    #[test]
    fn reads_real_entries_without_changes() {
        for entry in list() {
            assert!(!entry.name.is_empty() && !entry.command.is_empty());
        }
    }
}
