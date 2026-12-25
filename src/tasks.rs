//! Задания Планировщика, которые срабатывают при входе в систему или включении компьютера.

use windows::Win32::Foundation::{E_ACCESSDENIED, VARIANT_BOOL};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx,
};
use windows::Win32::System::TaskScheduler::{
    IExecAction, ILogonTrigger, IRegisteredTask, ITaskDefinition, ITaskFolder, ITaskService,
    TASK_ENUM_HIDDEN, TASK_TRIGGER_BOOT, TASK_TRIGGER_LOGON, TASK_TRIGGER_TYPE2, TaskScheduler,
};
use windows::Win32::System::Variant::VARIANT;
use windows::core::{BSTR, Interface, Result};

use crate::lang::{Text, say, tr};
use crate::autostart::{EVERYONE, Entry, NEED_ADMIN, ONLY_YOU, Source, expand, program};

/// Задания самой Windows: их отключение может что-нибудь сломать.
const SYSTEM: &str = "\\Microsoft\\Windows";

pub fn list() -> std::result::Result<Vec<Entry>, String> {
    let mut entries = Vec::new();
    // SAFETY: обычные вызовы COM, все объекты живут внутри функции.
    unsafe {
        let root = connect().and_then(|s| s.GetFolder(&BSTR::from("\\")));
        let root = root.map_err(|e| say!("Планировщик не ответил: {}", "Task Scheduler did not respond: {}", e.message()))?;
        walk(&root, &mut entries);
    }
    Ok(entries)
}

pub fn set_enabled(path: &str, enabled: bool) -> std::result::Result<(), String> {
    // SAFETY: обычные вызовы COM.
    let done = unsafe {
        connect()
            .and_then(|s| s.GetFolder(&BSTR::from("\\")))
            .and_then(|root| root.GetTask(&BSTR::from(path)))
            .and_then(|task| task.SetEnabled(VARIANT_BOOL::from(enabled)))
    };
    done.map_err(|e| match e.code() {
        E_ACCESSDENIED => NEED_ADMIN.get().into(),
        _ => e.message(),
    })
}

unsafe fn connect() -> Result<ITaskService> {
    // SAFETY: повторная подготовка COM в том же потоке безвредна.
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let service: ITaskService = CoCreateInstance(&TaskScheduler, None, CLSCTX_INPROC_SERVER)?;
        let none = VARIANT::default();
        service.Connect(&none, &none, &none, &none)?;
        Ok(service)
    }
}

/// Недоступные папки и задания пропускаются: без прав администратора они есть почти всегда.
unsafe fn walk(folder: &ITaskFolder, entries: &mut Vec<Entry>) {
    // SAFETY: обычные вызовы COM, нумерация в коллекциях с единицы.
    unsafe {
        if folder.Path().is_ok_and(|path| path == SYSTEM) {
            return;
        }
        if let Ok(tasks) = folder.GetTasks(TASK_ENUM_HIDDEN.0) {
            for i in 1..=tasks.Count().unwrap_or(0) {
                if let Ok(task) = tasks.get_Item(&VARIANT::from(i)) {
                    entries.extend(read(&task).ok().flatten());
                }
            }
        }
        if let Ok(folders) = folder.GetFolders(0) {
            for i in 1..=folders.Count().unwrap_or(0) {
                if let Ok(folder) = folders.get_Item(&VARIANT::from(i)) {
                    walk(&folder, entries);
                }
            }
        }
    }
}

/// `None`, если задание не связано с запуском Windows.
unsafe fn read(task: &IRegisteredTask) -> Result<Option<Entry>> {
    // SAFETY: обычные вызовы COM.
    unsafe {
        let definition = task.Definition()?;
        let Some(who) = starts_with_windows(&definition)? else { return Ok(None) };
        let command = command(&definition)?;
        Ok(Some(Entry {
            name: short_name(&task.Name()?.to_string()),
            file: command.as_deref().and_then(program),
            command: command.unwrap_or_else(|| tr("внутренний компонент", "internal component").into()),
            enabled: task.Enabled()?.as_bool(),
            who,
            place: Text("Планировщик", "Scheduler"),
            source: Source::Task(task.Path()?.to_string()),
        }))
    }
}

/// Для кого срабатывает задание при запуске; `None`, если оно запускается иначе.
unsafe fn starts_with_windows(definition: &ITaskDefinition) -> Result<Option<Text>> {
    // SAFETY: обычные вызовы COM, указатели ведут на локальные переменные.
    unsafe {
        let triggers = definition.Triggers()?;
        let mut count = 0;
        triggers.Count(&mut count)?;
        let mut who = None;
        for i in 1..=count {
            let trigger = triggers.get_Item(i)?;
            let (mut kind, mut enabled) = (TASK_TRIGGER_TYPE2::default(), VARIANT_BOOL::default());
            trigger.Type(&mut kind)?;
            trigger.Enabled(&mut enabled)?;
            if !enabled.as_bool() {
                continue;
            }
            if kind == TASK_TRIGGER_BOOT {
                return Ok(Some(EVERYONE));
            }
            if kind == TASK_TRIGGER_LOGON {
                let mut user = BSTR::new();
                trigger.cast::<ILogonTrigger>()?.UserId(&mut user)?;
                if user.is_empty() {
                    return Ok(Some(EVERYONE));
                }
                who = Some(if is_me(&user.to_string()) { ONLY_YOU } else { Text("один пользователь", "one user") });
            }
        }
        Ok(who)
    }
}

/// `КОМПЬЮТЕР\имя` или просто `имя`.
fn is_me(user: &str) -> bool {
    let name = user.rsplit('\\').next().unwrap_or(user).to_lowercase();
    std::env::var("USERNAME").is_ok_and(|me| me.to_lowercase() == name)
}

unsafe fn command(definition: &ITaskDefinition) -> Result<Option<String>> {
    // SAFETY: обычные вызовы COM, указатели ведут на локальные переменные.
    unsafe {
        let actions = definition.Actions()?;
        let mut count = 0;
        actions.Count(&mut count)?;
        for i in 1..=count {
            let Ok(action) = actions.get_Item(i)?.cast::<IExecAction>() else { continue };
            let (mut path, mut arguments) = (BSTR::new(), BSTR::new());
            action.Path(&mut path)?;
            action.Arguments(&mut arguments)?;
            // Путь с пробелами в кавычках: так его отличить от параметров.
            let path = expand(path.to_string().trim().trim_matches('"'));
            let path = if path.contains(' ') { format!("\"{path}\"") } else { path };
            return Ok(Some(format!("{path} {arguments}").trim_end().to_owned()));
        }
        Ok(None)
    }
}

/// Без длинных номеров, которые программы дописывают в конец.
fn short_name(name: &str) -> String {
    let end = name.find("-S-1-5-").or_else(|| name.find('{')).unwrap_or(name.len());
    let short = name[..end].trim_end_matches([' ', '-', '_']);
    if short.is_empty() { name } else { short }.to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::System::TaskScheduler::{TASK_CREATE, TASK_LOGON_INTERACTIVE_TOKEN};

    fn definition(service: &ITaskService, triggers: &str) -> ITaskDefinition {
        let xml = format!(
            "<Task version=\"1.2\" xmlns=\"http://schemas.microsoft.com/windows/2004/02/mit/task\">\
             <Triggers>{triggers}</Triggers><Actions><Exec><Command>%WINDIR%\\a b\\x.exe</Command>\
             <Arguments>/q</Arguments></Exec></Actions></Task>"
        );
        // SAFETY: задание существует только в памяти.
        unsafe {
            let definition = service.NewTask(0).unwrap();
            definition.SetXmlText(&BSTR::from(xml)).unwrap();
            definition
        }
    }

    #[test]
    fn recognizes_startup_tasks() {
        // SAFETY: задания существуют только в памяти.
        unsafe {
            let service = connect().unwrap();
            let who = |triggers: &str| starts_with_windows(&definition(&service, triggers)).unwrap();
            let me = std::env::var("USERNAME").unwrap();
            assert_eq!(who("<LogonTrigger/>"), Some(EVERYONE));
            assert_eq!(who("<BootTrigger/>"), Some(EVERYONE));
            let mine = format!("<LogonTrigger><UserId>PC\\{me}</UserId></LogonTrigger>");
            assert_eq!(who(&mine), Some(ONLY_YOU));
            assert_eq!(who("<LogonTrigger><Enabled>false</Enabled></LogonTrigger>"), None);
            assert_eq!(who("<IdleTrigger/>"), None);
            assert_eq!(who(""), None);

            let windir = std::env::var("WINDIR").unwrap();
            let command = command(&definition(&service, "")).unwrap().unwrap();
            assert_eq!(command, format!("\"{windir}\\a b\\x.exe\" /q"));
        }
    }

    /// Временное задание без условий запуска: само оно никогда не сработает.
    #[test]
    fn toggles_own_task() {
        struct Temporary(ITaskFolder, String);
        impl Drop for Temporary {
            fn drop(&mut self) {
                // SAFETY: удаляется только задание, созданное этим тестом.
                let _ = unsafe { self.0.DeleteTask(&BSTR::from(&self.1), 0) };
            }
        }
        // SAFETY: обычные вызовы COM.
        unsafe {
            let service = connect().unwrap();
            let root = service.GetFolder(&BSTR::from("\\")).unwrap();
            let name = format!("taskman-test-{}", std::process::id());
            let none = VARIANT::default();
            let task = root
                .RegisterTaskDefinition(
                    &BSTR::from(&name),
                    &definition(&service, ""),
                    TASK_CREATE.0,
                    &none,
                    &none,
                    TASK_LOGON_INTERACTIVE_TOKEN,
                    &none,
                )
                .unwrap();
            let guard = Temporary(root, name);
            let path = format!("\\{}", guard.1);
            assert!(task.Enabled().unwrap().as_bool() && read(&task).unwrap().is_none());
            set_enabled(&path, false).unwrap();
            assert!(!guard.0.GetTask(&BSTR::from(&path)).unwrap().Enabled().unwrap().as_bool());
            set_enabled(&path, true).unwrap();
            assert!(guard.0.GetTask(&BSTR::from(&path)).unwrap().Enabled().unwrap().as_bool());
        }
        assert!(set_enabled("\\taskman-нет-такого", true).is_err());
    }

    #[test]
    fn reads_real_tasks_without_changes() {
        let start = std::time::Instant::now();
        let list = list().unwrap();
        println!("{:?}", start.elapsed());
        for entry in list {
            println!("{} | {} | {} | {}", entry.name, entry.command, entry.who.get(), entry.enabled);
            let Source::Task(path) = &entry.source else { panic!() };
            assert!(!entry.name.is_empty() && !path.starts_with("\\Microsoft\\Windows\\"));
        }
    }

    #[test]
    fn hides_long_numbers() {
        assert_eq!(short_name("OneDrive Startup Task-S-1-5-21-29-1001"), "OneDrive Startup Task");
        assert_eq!(short_name("Updater1.0{C4DED569-BAC9}"), "Updater1.0");
        assert_eq!(short_name("{C4DED569}"), "{C4DED569}");
    }
}
