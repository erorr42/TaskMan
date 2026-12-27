//! Сообщение о сбое. Консоли у программы нет, и без него она исчезала бы молча.
//!
//! Подробности дописываются в `crash.log` рядом с настройками, а человеку показывается окно.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::ptr::null_mut;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};

use windows_sys::Win32::System::SystemInformation::GetLocalTime;
use windows_sys::Win32::UI::WindowsAndMessaging::{MB_ICONERROR, MB_SETFOREGROUND, MessageBoxW};

use crate::lang::say;

/// Журнал больше этого начинается заново.
const LARGEST: u64 = 256 * 1024;

struct Watch {
    title: &'static str,
    file: Option<PathBuf>,
}

static WATCH: OnceLock<Watch> = OnceLock::new();

/// Следит за сбоями во всех потоках. `release` возвращает Windows то, что иначе осталось бы
/// после закрытия программы; ждать кого-либо ей нельзя: поток мог упасть, не отпустив замок.
pub fn watch(title: &'static str, file: Option<PathBuf>, release: fn()) {
    let _ = WATCH.set(Watch { title, file });
    std::panic::set_hook(Box::new(move |info| {
        static TELLING: AtomicBool = AtomicBool::new(false);
        if TELLING.swap(true, Ordering::SeqCst) {
            // О первом сбое ещё рассказывает другой поток. Программу закроет он, а не мы,
            // иначе окно с сообщением исчезло бы.
            while cfg!(panic = "abort") {
                std::thread::park();
            }
            return;
        }
        release();
        let thread = std::thread::current();
        tell(&format!("{}: {info}", thread.name().unwrap_or("?")));
        TELLING.store(false, Ordering::SeqCst);
    }));
}

/// Записывает сбой в журнал и показывает окно. Возвращается, когда его закроют.
pub fn tell(what: &str) {
    eprintln!("{what}");
    let watch = WATCH.get();
    let title = watch.map_or("", |watch| watch.title);
    let file = watch.and_then(|watch| watch.file.as_deref());
    let saved = file.filter(|file| write(file, what).is_ok());
    let text = message(title, what, saved);
    // В своём потоке: упавший мог быть потоком окна, и сообщения пришли бы в его обработчик.
    let window = std::thread::Builder::new().spawn(move || {
        let wide = |text: &str| text.encode_utf16().chain([0]).collect::<Vec<u16>>();
        let (text, title) = (wide(&text), wide(title));
        // SAFETY: строки завершены нулём и живы, пока окно открыто.
        unsafe { MessageBoxW(null_mut(), text.as_ptr(), title.as_ptr(), MB_ICONERROR | MB_SETFOREGROUND) };
    });
    if let Ok(window) = window {
        let _ = window.join();
    }
}

fn message(title: &str, what: &str, file: Option<&Path>) -> String {
    let more = file.map_or_else(String::new, |file| {
        say!("\n\nЗапись об этом: {}", "\n\nThis is recorded in: {}", file.display())
    });
    say!("{title} закрывается из-за ошибки.\n\n{what}{more}", "{title} is closing because of an error.\n\n{what}{more}")
}

fn write(file: &Path, what: &str) -> std::io::Result<()> {
    if let Some(folder) = file.parent() {
        std::fs::create_dir_all(folder)?;
    }
    let large = file.metadata().is_ok_and(|about| about.len() > LARGEST);
    let mut options = std::fs::OpenOptions::new();
    let mut log = options.create(true).write(true).append(!large).truncate(large).open(file)?;
    // SAFETY: функция только заполняет структуру.
    let now = unsafe {
        let mut now = std::mem::zeroed();
        GetLocalTime(&mut now);
        now
    };
    let version = env!("CARGO_PKG_VERSION");
    writeln!(
        log,
        "{}-{:02}-{:02} {:02}:{:02}:{:02}, {version}\n{what}\n",
        now.wYear, now.wMonth, now.wDay, now.wHour, now.wMinute, now.wSecond
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_what_happened() {
        let folder = std::env::temp_dir().join(format!("taskman-crash-{}", std::process::id()));
        let file = folder.join("inner").join("crash.log");
        write(&file, "первый").unwrap();
        write(&file, "второй").unwrap();
        let text = std::fs::read_to_string(&file).unwrap();
        assert!(text.contains("первый") && text.contains("второй"), "{text}");
        assert!(text.contains(env!("CARGO_PKG_VERSION")));

        std::fs::write(&file, vec![b'x'; LARGEST as usize + 1]).unwrap();
        write(&file, "третий").unwrap();
        let text = std::fs::read_to_string(&file).unwrap();
        std::fs::remove_dir_all(&folder).unwrap();
        assert!(text.contains("третий") && !text.contains('x'), "{} байт", text.len());
    }

    #[test]
    fn says_where_to_look() {
        let text = message("Имя", "причина", Some(Path::new("C:\\crash.log")));
        assert!(text.contains("Имя") && text.contains("причина") && text.contains("C:\\crash.log"));
        assert!(!message("Имя", "причина", None).contains("crash.log"));
    }
}
