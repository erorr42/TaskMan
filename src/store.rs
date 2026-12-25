//! Автозагрузка приложений из Microsoft Store.
//!
//! Состояние хранится там же, где его меняют «Параметры» Windows, поэтому галочки совпадают.

use std::path::{Path, PathBuf};
use std::ptr::null_mut;
use std::time::{SystemTime, UNIX_EPOCH};

use windows_sys::Win32::Foundation::ERROR_SUCCESS;
use windows_sys::Win32::Storage::Packaging::Appx::{
    GetPackagePathByFullName, GetPackagesByPackageFamily,
};
use windows_sys::Win32::System::Registry::{HKEY_CURRENT_USER, REG_DWORD, REG_QWORD};
use windows_sys::Win32::UI::Shell::SHLoadIndirectString;

use crate::lang::{Text, tr};
use crate::autostart::{Entry, Key, ONLY_YOU, Source, wide};

const MODEL: &str = "Software\\Classes\\Local Settings\\Software\\Microsoft\\Windows\\CurrentVersion\\AppModel";

const DISABLED_BY_USER: u32 = 1;
const ENABLED: u32 = 2;
const DISABLED_BY_POLICY: u32 = 3;
const ENABLED_BY_POLICY: u32 = 4;

pub fn list() -> Vec<Entry> {
    let root = format!("{MODEL}\\SystemAppData");
    let Some(apps) = Key::open(HKEY_CURRENT_USER, &root) else { return Vec::new() };
    let mut entries = Vec::new();
    for family in apps.subkeys() {
        let app = format!("{root}\\{family}");
        let Some(key) = Key::open(HKEY_CURRENT_USER, &app) else { continue };
        for task in key.subkeys() {
            let path = format!("{app}\\{task}");
            let Some(state) = state(&path) else { continue };
            // От удалённых приложений записи в реестре остаются, но запускать уже нечего.
            let Some(package) = full_name(&family) else { break };
            let folder = package_folder(&package);
            let program = folder.as_deref().and_then(|folder| program(folder, &task));
            let (file, arguments) = program.unzip();
            let command = match (&file, arguments) {
                (Some(file), Some(arguments)) => {
                    format!("{} {arguments}", file.display()).trim_end().to_owned()
                }
                _ => package.clone(),
            };
            entries.push(Entry {
                name: title(&package).unwrap_or_else(|| {
                    family.split('_').next().unwrap_or_default().to_owned()
                }),
                command,
                file,
                enabled: matches!(state, ENABLED | ENABLED_BY_POLICY),
                who: ONLY_YOU,
                place: Text("Store", "Store"),
                source: Source::Store(path),
            });
        }
    }
    entries
}

fn state(path: &str) -> Option<u32> {
    Key::open(HKEY_CURRENT_USER, path)?.number("State")
}

pub fn set_enabled(path: &str, enabled: bool) -> Result<(), String> {
    if let Some(DISABLED_BY_POLICY | ENABLED_BY_POLICY) = state(path) {
        return Err(tr("это задано администратором компьютера", "this is set by the computer administrator").into());
    }
    let key = Key::create(HKEY_CURRENT_USER, path)?;
    // Дополнительные отметки те же, что ставит Windows.
    if enabled {
        key.set("UserEnabledStartupOnce", REG_DWORD, &1u32.to_le_bytes())?;
    } else {
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
        key.set("LastDisabledTime", REG_QWORD, &now.to_le_bytes())?;
    }
    let state = if enabled { ENABLED } else { DISABLED_BY_USER };
    key.set("State", REG_DWORD, &state.to_le_bytes())
}

/// Полное имя установленного пакета, вместе с версией.
fn full_name(family: &str) -> Option<String> {
    let family = wide(family);
    let (mut count, mut length) = (0, 0);
    // SAFETY: первый вызов только узнаёт размеры, во втором буферы им соответствуют.
    unsafe {
        let none = null_mut();
        GetPackagesByPackageFamily(family.as_ptr(), &mut count, none, &mut length, null_mut());
        if count == 0 || length == 0 {
            return None;
        }
        let mut names = vec![null_mut(); count as usize];
        let mut buffer = vec![0u16; length as usize];
        let code = GetPackagesByPackageFamily(
            family.as_ptr(),
            &mut count,
            names.as_mut_ptr(),
            &mut length,
            buffer.as_mut_ptr(),
        );
        (code == ERROR_SUCCESS).then(|| until_zero(&buffer))
    }
}

fn package_folder(package: &str) -> Option<PathBuf> {
    let mut buffer = vec![0u16; 1024];
    let mut length = buffer.len() as u32;
    // SAFETY: имя завершено нулём, длина равна размеру буфера.
    let code = unsafe {
        GetPackagePathByFullName(wide(package).as_ptr(), &mut length, buffer.as_mut_ptr())
    };
    (code == ERROR_SUCCESS).then(|| PathBuf::from(until_zero(&buffer)))
}

/// Название приложения на языке системы.
fn title(package: &str) -> Option<String> {
    let key = Key::open(HKEY_CURRENT_USER, &format!("{MODEL}\\Repository\\Packages\\{package}"))?;
    let text = key.text("DisplayName")?;
    let text = if text.starts_with('@') { load_text(&text)? } else { text };
    (!text.trim().is_empty()).then_some(text)
}

/// Превращает ссылку вида `@{пакет?ms-resource://…}` в текст.
fn load_text(link: &str) -> Option<String> {
    let mut buffer = vec![0u16; 512];
    // SAFETY: ссылка завершена нулём, длина равна размеру буфера.
    let code = unsafe {
        let length = buffer.len() as u32;
        SHLoadIndirectString(wide(link).as_ptr(), buffer.as_mut_ptr(), length, null_mut())
    };
    (code >= 0).then(|| until_zero(&buffer))
}

fn program(folder: &Path, task: &str) -> Option<(PathBuf, String)> {
    let manifest = std::fs::read_to_string(folder.join("AppxManifest.xml")).ok()?;
    // Атрибуты бывают разбиты по строкам.
    let manifest = manifest.split_whitespace().collect::<Vec<_>>().join(" ");
    let (file, arguments) = startup_program(&manifest, task)?;
    Some((folder.join(file), arguments))
}

/// Какой файл пакета запускается заданием `task` и с какими параметрами.
fn startup_program(manifest: &str, task: &str) -> Option<(String, String)> {
    let before = &manifest[..manifest.find(&format!("TaskId=\"{task}\""))?];
    let tag = |start: usize| before[start..].split('>').next().unwrap_or_default();
    let extension = tag(before.rfind("Extension ")?);
    // Если файл не указан, запускается само приложение.
    let file = attribute(extension, "Executable")
        .or_else(|| attribute(tag(before.rfind("<Application ")?), "Executable"))?;
    Some((file, attribute(extension, "Parameters").unwrap_or_default()))
}

fn attribute(tag: &str, name: &str) -> Option<String> {
    let (_, rest) = tag.split_once(&format!("{name}=\""))?;
    let value = rest.split('"').next()?;
    let value = value.replace("&quot;", "\"").replace("&lt;", "<").replace("&gt;", ">");
    Some(value.replace("&amp;", "&"))
}

fn until_zero(text: &[u16]) -> String {
    let end = text.iter().position(|&c| c == 0).unwrap_or(text.len());
    String::from_utf16_lossy(&text[..end])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::autostart::tests::Sandbox;

    #[test]
    fn finds_program_in_manifest() {
        let manifest = r#"<Application Id="A" Executable="Main.exe"><Extensions>
            <uap5:Extension Category="windows.startupTask"><uap5:StartupTask TaskId="One"/></uap5:Extension>
            <desktop:Extension Category="windows.startupTask" Executable="app\B.exe" uap10:Parameters="/a &quot;b&quot;">
            <desktop:StartupTask TaskId="Two" Enabled="false" /></desktop:Extension>"#;
        let find = |task| startup_program(manifest, task);
        assert_eq!(find("One"), Some(("Main.exe".into(), String::new())));
        assert_eq!(find("Two"), Some(("app\\B.exe".into(), "/a \"b\"".into())));
        assert_eq!(find("Three"), None);
    }

    #[test]
    fn reads_manifest_with_line_breaks() {
        let folder = crate::locks::tests::Folder::new("manifest");
        let text = "<desktop:Extension\r\n  Category=\"windows.startupTask\"\r\n  Executable=\"a.exe\">\r\n\
                    <desktop:StartupTask\r\n  TaskId=\"T\"/>";
        std::fs::write(folder.0.join("AppxManifest.xml"), text).unwrap();
        assert_eq!(program(&folder.0, "T"), Some((folder.0.join("a.exe"), String::new())));
    }

    #[test]
    fn toggles_like_windows_settings() {
        let sandbox = Sandbox::new("store");
        let path = format!("{}\\App\\Task", sandbox.0);
        let key = Key::create(HKEY_CURRENT_USER, &path).unwrap();
        set_enabled(&path, true).unwrap();
        assert_eq!(state(&path), Some(ENABLED));
        set_enabled(&path, false).unwrap();
        assert_eq!(state(&path), Some(DISABLED_BY_USER));
        key.set("State", REG_DWORD, &DISABLED_BY_POLICY.to_le_bytes()).unwrap();
        assert!(set_enabled(&path, true).is_err());
        assert_eq!(state(&path), Some(DISABLED_BY_POLICY));
    }

    #[test]
    fn reads_real_apps_without_changes() {
        for entry in list() {
            println!("{} | {} | {}", entry.name, entry.command, entry.enabled);
            assert!(!entry.name.is_empty() && !entry.name.starts_with('@'));
        }
        assert_eq!(full_name("нет.такого_8wekyb3d8bbwe"), None);
    }
}
