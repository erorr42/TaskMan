//! Права администратора: проверка и перезапуск с ними по просьбе пользователя.

use std::ptr::{null, null_mut};

use windows_sys::Win32::Foundation::{CloseHandle, ERROR_CANCELLED, GetLastError, HWND, LUID};
use windows_sys::Win32::Security::{
    AdjustTokenPrivileges, LUID_AND_ATTRIBUTES, LookupPrivilegeValueW, SE_DEBUG_NAME,
    SE_PRIVILEGE_ENABLED, TOKEN_ADJUST_PRIVILEGES, TOKEN_PRIVILEGES, TOKEN_QUERY,
};
use windows_sys::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx, CoUninitialize};
use windows_sys::Win32::System::Threading::{
    GetCurrentProcess, OpenProcess, OpenProcessToken, PROCESS_SYNCHRONIZE, WaitForSingleObject,
};
use windows_sys::Win32::UI::Shell::{SEE_MASK_NOASYNC, SHELLEXECUTEINFOW, ShellExecuteExW};
use windows_sys::Win32::UI::WindowsAndMessaging::{PostMessageW, SW_SHOWNORMAL, WM_CLOSE};

use crate::lang::{say, tr};
use crate::details::Token;
use crate::sys;

/// Новая копия ждёт закрытия старой, чтобы прочитать уже сохранённые настройки.
const AFTER: &str = "--after";

pub fn is_admin() -> bool {
    // SAFETY: функция без условий; этот дескриптор закрывать не нужно и не вредно.
    let me = sys::Handle(unsafe { GetCurrentProcess() });
    Token::open(&me).and_then(|token| token.is_admin()).unwrap_or(false)
}

/// Разрешает работать с процессами системы, как это делает диспетчер Windows.
/// Без прав администратора ничего не меняет.
pub fn allow_system_processes() {
    let mut token = null_mut();
    let mut id = LUID::default();
    // SAFETY: указатели ведут на локальные переменные, токен закрывается здесь же.
    unsafe {
        let access = TOKEN_ADJUST_PRIVILEGES | TOKEN_QUERY;
        if OpenProcessToken(GetCurrentProcess(), access, &mut token) == 0 {
            return;
        }
        if LookupPrivilegeValueW(null(), SE_DEBUG_NAME, &mut id) != 0 {
            let wanted = TOKEN_PRIVILEGES {
                PrivilegeCount: 1,
                Privileges: [LUID_AND_ATTRIBUTES { Luid: id, Attributes: SE_PRIVILEGE_ENABLED }],
            };
            AdjustTokenPrivileges(token, 0, &wanted, 0, null_mut(), null_mut());
        }
        CloseHandle(token);
    }
}

/// Запускает копию с правами администратора и закрывает это окно. Разрешение спрашивает Windows.
/// Ждёт ответа пользователя, поэтому не для потока окна.
pub fn restart(window: isize) -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let exe = wide(&exe.to_string_lossy());
    let arguments = wide(&format!("{AFTER} {}", std::process::id()));
    let verb = wide("runas");
    let mut info = SHELLEXECUTEINFOW {
        cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOASYNC,
        hwnd: window as HWND,
        lpVerb: verb.as_ptr(),
        lpFile: exe.as_ptr(),
        lpParameters: arguments.as_ptr(),
        nShow: SW_SHOWNORMAL,
        ..Default::default()
    };
    // SAFETY: строки живы до конца вызова, COM закрывается, только если открыт.
    let error = unsafe {
        let com = CoInitializeEx(null(), COINIT_APARTMENTTHREADED as u32);
        let error = (ShellExecuteExW(&mut info) == 0).then(|| GetLastError());
        if com >= 0 {
            CoUninitialize();
        }
        error
    };
    match error {
        None => {
            // SAFETY: обычная просьба закрыться, как от крестика: настройки сохранятся.
            unsafe { PostMessageW(window as HWND, WM_CLOSE, 0, 0) };
            Ok(())
        }
        Some(ERROR_CANCELLED) => Err(tr("Перезапуск отменён, права остались обычными", "Restart cancelled, still running without administrator rights").into()),
        Some(code) => Err(say!("Не удалось перезапустить: {}", "Could not restart: {}", sys::describe(code))),
    }
}

/// Если это перезапуск, ждёт закрытия прежней копии, но не дольше трёх секунд.
pub fn wait_for_previous(arguments: impl Iterator<Item = String>) {
    let Some(pid) = previous(arguments) else { return };
    // SAFETY: дескриптор проверен и закрывается здесь же.
    unsafe {
        let process = OpenProcess(PROCESS_SYNCHRONIZE, 0, pid);
        if !process.is_null() {
            WaitForSingleObject(process, 3000);
            CloseHandle(process);
        }
    }
}

fn previous(mut arguments: impl Iterator<Item = String>) -> Option<u32> {
    arguments.find(|a| a == AFTER)?;
    arguments.next()?.parse().ok()
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain([0]).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    #[test]
    fn waits_until_previous_copy_closes() {
        let arguments = |text: &str| {
            text.split(' ').map(str::to_owned).collect::<Vec<_>>().into_iter()
        };
        assert_eq!(previous(arguments("taskman.exe --after 42")), Some(42));
        assert_eq!(previous(arguments("taskman.exe --after")), None);
        assert_eq!(previous(arguments("taskman.exe --after x")), None);
        assert_eq!(previous(arguments("taskman.exe")), None);

        let mut child = std::process::Command::new("ping")
            .args(["-n", "30", "127.0.0.1"])
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let pid = child.id();
        let start = Instant::now();
        let closer = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(600));
            child.kill().unwrap();
            child
        });
        wait_for_previous(arguments(&format!("x --after {pid}")));
        let waited = start.elapsed();
        let mut child = closer.join().unwrap();
        assert!(waited >= Duration::from_millis(600), "{waited:?}");
        assert!(child.try_wait().unwrap().is_some());
    }

    #[test]
    fn asking_for_system_access_is_harmless() {
        let before = is_admin();
        allow_system_processes();
        assert_eq!(is_admin(), before);
    }
}
