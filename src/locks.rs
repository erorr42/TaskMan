//! Кто держит файл или папку и мешает их удалить.

use std::collections::HashMap;
use std::fs::OpenOptions;
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::AsRawHandle;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, channel};
use std::time::Duration;

use windows_sys::Wdk::Storage::FileSystem::{
    FileProcessIdsUsingFileInformation, NtQueryInformationFile,
};
use windows_sys::Win32::Storage::FileSystem::{
    FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES,
    FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
};
use windows_sys::Win32::System::IO::IO_STATUS_BLOCK;

use crate::lang::tr;
use crate::shortcut;
use crate::sys::{Collector, ProcKey};

const STATUS_INFO_LENGTH_MISMATCH: i32 = 0xC000_0004_u32 as i32;
/// Предел на случай, если перетащили целый диск.
const MAX_ITEMS: usize = 100_000;

pub struct Holder {
    pub key: ProcKey,
    pub name: String,
    /// Что именно открыто: первый найденный файл и сколько их всего.
    pub file: PathBuf,
    pub files: usize,
}

pub struct Report {
    pub holders: Vec<Holder>,
    pub checked: usize,
    /// Сколько файлов и папок открыть не удалось.
    pub skipped: usize,
    pub truncated: bool,
}

/// Проверка одного файла или папки; идёт в фоне.
pub struct Check {
    pub path: PathBuf,
    pub report: Option<Result<Report, String>>,
    result: Receiver<Result<Report, String>>,
}

impl Check {
    /// `delay` даёт только что завершённому процессу время отпустить файлы. Если компьютер занят,
    /// этого мало, поэтому с такой паузой проверка повторяется ещё дважды, пока кто-то мешает.
    pub fn start(ctx: &egui::Context, dropped: &Path, delay: Duration) -> Self {
        // Удаляют программу, а не ярлык: смотрим на то, куда он ведёт.
        let path = shortcut::target(dropped).unwrap_or_else(|| dropped.to_owned());
        let (done, result) = channel();
        let (ctx, target) = (ctx.clone(), path.clone());
        std::thread::spawn(move || {
            let pauses = [delay, Duration::from_secs(1), Duration::from_secs(2)];
            for pause in pauses.into_iter().take(if delay.is_zero() { 1 } else { pauses.len() }) {
                std::thread::sleep(pause);
                let report = find(&target);
                let busy = report.as_ref().is_ok_and(|r| !r.holders.is_empty());
                // Ошибка значит, что пользователь уже проверяет другой файл.
                let wanted = done.send(report).is_ok();
                ctx.request_repaint();
                if !busy || !wanted {
                    break;
                }
            }
        });
        Self { path, report: None, result }
    }

    pub fn receive(&mut self) {
        if let Ok(report) = self.result.try_recv() {
            self.report = Some(report);
        }
    }
}

fn find(path: &Path) -> Result<Report, String> {
    if let Err(error) = path.symlink_metadata() {
        return Err(match error.kind() {
            std::io::ErrorKind::NotFound => tr("файл или папка уже не существует", "the file or folder no longer exists").into(),
            _ => error.to_string(),
        });
    }
    let mut found: HashMap<u32, (PathBuf, usize)> = HashMap::new();
    let mut queue = vec![path.to_owned()];
    let (mut checked, mut skipped) = (0, 0);
    let mut buffer = vec![0usize; 256];
    while let Some(item) = queue.pop() {
        if checked + skipped >= MAX_ITEMS {
            break;
        }
        match users_of(&item, &mut buffer) {
            Some(pids) => {
                checked += 1;
                for pid in pids {
                    found.entry(pid).or_insert_with(|| (item.clone(), 0)).1 += 1;
                }
            }
            None => skipped += 1,
        }
        // По ссылкам на другие папки не ходим: их удаление не затрагивает.
        if item.symlink_metadata().is_ok_and(|m| m.is_dir()) {
            match std::fs::read_dir(&item) {
                Ok(items) => queue.extend(items.flatten().map(|i| i.path())),
                Err(_) => skipped += 1,
            }
        }
    }

    // Снимок делаем после проверки, чтобы номер процесса и имя относились к одному моменту.
    let snapshot = Collector::new().sample()?;
    let me = std::process::id();
    let mut holders: Vec<Holder> = snapshot
        .processes
        .iter()
        .filter(|p| p.key.pid != me)
        .filter_map(|p| {
            let (file, files) = found.remove(&p.key.pid)?;
            Some(Holder { key: p.key, name: p.name.to_string(), file, files })
        })
        .collect();
    holders.sort_by_key(|h| std::cmp::Reverse(h.files));
    Ok(Report { holders, checked, skipped, truncated: !queue.is_empty() })
}

/// Номера процессов, у которых открыт этот файл или папка.
fn users_of(path: &Path, buffer: &mut Vec<usize>) -> Option<Vec<u32>> {
    // Доступ только к свойствам: так открывается даже полностью занятый файл.
    let file = OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
        .ok()?;
    for _ in 0..8 {
        let mut status = IO_STATUS_BLOCK::default();
        // SAFETY: дескриптор действителен, размер в байтах совпадает с буфером.
        let code = unsafe {
            NtQueryInformationFile(
                file.as_raw_handle(),
                &mut status,
                buffer.as_mut_ptr().cast(),
                size_of_val(&buffer[..]) as u32,
                FileProcessIdsUsingFileInformation,
            )
        };
        if code == STATUS_INFO_LENGTH_MISMATCH {
            buffer.resize(buffer.len() * 4, 0);
            continue;
        }
        if code < 0 {
            return None;
        }
        // Раскладка: число (u32 с выравниванием до 8 байт), затем сами номера.
        let count = (buffer[0] as u32 as usize).min(buffer.len() - 1);
        return Some(buffer[1..=count].iter().map(|&pid| pid as u32).collect());
    }
    None
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use std::process::{Child, Command, Stdio};

    /// Временная папка, которую тест создал сам и сам удаляет.
    pub struct Folder(pub PathBuf);

    impl Folder {
        pub fn new(name: &str) -> Self {
            let id = std::process::id();
            let path = std::env::temp_dir().join(format!("taskman-test-{name}-{id}"));
            std::fs::create_dir_all(path.join("внутри")).unwrap();
            Self(path)
        }
    }

    impl Drop for Folder {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// Копия ping.exe, запущенная из папки: её файл занят, пока она работает.
    pub fn run_from(folder: &Folder) -> (Child, PathBuf) {
        let exe = folder.0.join("внутри").join("занят.exe");
        let windir = std::env::var("WINDIR").unwrap();
        std::fs::copy(format!("{windir}\\System32\\ping.exe"), &exe).unwrap();
        let child = Command::new(&exe)
            .args(["-n", "30", "127.0.0.1"])
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        (child, exe)
    }

    fn stop(mut child: Child) {
        child.kill().unwrap();
        child.wait().unwrap();
    }

    #[test]
    fn finds_running_program_by_file_and_by_folder() {
        let folder = Folder::new("exe");
        let (child, exe) = run_from(&folder);
        for path in [&exe, &folder.0] {
            let report = find(path).unwrap();
            let pids: Vec<u32> = report.holders.iter().map(|h| h.key.pid).collect();
            assert!(pids.contains(&child.id()), "{path:?}: {pids:?}");
            let holder = report.holders.iter().find(|h| h.key.pid == child.id()).unwrap();
            assert_eq!(holder.file, exe);
        }
        stop(child);
        assert!(find(&folder.0).unwrap().holders.is_empty());
    }

    #[test]
    fn checks_again_if_file_is_released_late() {
        let folder = Folder::new("late");
        let (child, _) = run_from(&folder);
        let mut check = Check::start(&egui::Context::default(), &folder.0, Duration::from_millis(1));
        let mut child = Some(child);
        let start = std::time::Instant::now();
        loop {
            check.receive();
            match &check.report {
                Some(Ok(r)) if r.holders.is_empty() => break,
                // Первая проверка ещё застала процесс.
                Some(_) => child.take().into_iter().for_each(stop),
                None => {}
            }
            assert!(start.elapsed().as_secs() < 10, "повторной проверки не было");
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(child.is_none());
    }

    #[test]
    fn finds_open_file_and_working_directory() {
        let folder = Folder::new("open");
        let file = folder.0.join("документ.txt");
        std::fs::write(&file, "x").unwrap();
        // PowerShell открывает файл без общего доступа и живёт в этой папке.
        let script = format!(
            "$f=[IO.File]::Open('{}','Open','ReadWrite','None'); 'ok'; Start-Sleep 30",
            file.display()
        );
        let mut child = Command::new("powershell")
            .args(["-NoProfile", "-Command", &script])
            .current_dir(folder.0.join("внутри"))
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut line = [0u8; 2];
        std::io::Read::read_exact(child.stdout.as_mut().unwrap(), &mut line).unwrap();
        let holds = |path: &Path| {
            find(path).unwrap().holders.iter().any(|h| h.key.pid == child.id())
        };
        let (by_file, by_directory) = (holds(&file), holds(&folder.0.join("внутри")));
        stop(child);
        assert!(by_file, "открытый файл не найден");
        assert!(by_directory, "рабочая папка не найдена");
    }

    #[test]
    fn follows_shortcut_and_reports_missing_file() {
        let folder = Folder::new("lnk");
        let (exe, link) = (folder.0.join("цель.exe"), folder.0.join("ярлык.lnk"));
        std::fs::write(&exe, "x").unwrap();
        // WScript.Shell в нерусской Windows не принимает русские имена, поэтому их ставит Shell.Application.
        let plain = folder.0.join("link.lnk");
        let script = format!(
            "$s=(New-Object -ComObject WScript.Shell).CreateShortcut('{0}'); $s.TargetPath=$env:ComSpec; $s.Save(); \
             $l=(New-Object -ComObject Shell.Application).NameSpace('{1}').ParseName('link.lnk').GetLink; \
             $l.Path='{2}'; $l.Save('{0}')",
            plain.display(),
            folder.0.display(),
            exe.display()
        );
        let status = Command::new("powershell").args(["-NoProfile", "-Command", &script]).status();
        assert!(status.unwrap().success());
        std::fs::rename(&plain, &link).unwrap();
        let target = shortcut::target(&link).unwrap();
        assert_eq!(target.canonicalize().unwrap(), exe.canonicalize().unwrap());
        assert!(shortcut::target(&exe).is_none());
        assert!(find(&folder.0.join("нет")).is_err());
    }
}
