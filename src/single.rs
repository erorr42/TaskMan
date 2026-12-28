//! Одно окно на всех: повторный запуск показывает уже открытое.
//!
//! Две копии мешали бы друг другу: вторая закрыла бы сеанс, по которому первая считает обмен
//! по сети, а историю всё равно может писать только одна.

use std::ptr::null;
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{ERROR_ALREADY_EXISTS, GetLastError, HWND};
use windows_sys::Win32::System::Threading::{CreateMutexW, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    AllowSetForegroundWindow, ChangeWindowMessageFilterEx, FindWindowW, GetWindowThreadProcessId, IsIconic,
    MSGFLT_ALLOW, PostMessageW, RegisterWindowMessageW, SW_RESTORE, SetForegroundWindow, ShowWindow, WM_CLOSE,
};

use crate::details::Token;
use crate::sys::Handle;

/// По этому имени класса новая копия находит окно прежней.
pub const CLASS: &str = "TaskMan main window";
/// Local — свой у каждого, кто вошёл в Windows.
const NAME: &str = "Local\\TaskMan is running";
/// Прежняя копия может ещё открываться или уже закрываться.
const PATIENCE: Duration = Duration::from_secs(3);

/// Метка «программа уже открыта»; живёт до закрытия программы.
pub struct Only {
    _mark: Option<Handle>,
}

/// `None` — окно уже есть, и оно показано. Обычную копию та, что запущена с правами
/// администратора, закрывает и заменяет собой, как после кнопки со щитом.
pub fn claim(is_admin: bool) -> Option<Only> {
    claim_as(NAME, CLASS, is_admin, PATIENCE)
}

fn claim_as(name: &str, class: &str, is_admin: bool, patience: Duration) -> Option<Only> {
    let start = Instant::now();
    let mut asked = false;
    loop {
        if let Some(mark) = mark(name) {
            return Some(Only { _mark: Some(mark) });
        }
        if let Some(window) = find(class) {
            if !is_admin || belongs_to_admin(window) {
                show(window);
                return None;
            }
            if !std::mem::replace(&mut asked, true) {
                // SAFETY: обычная просьба закрыться, как от крестика: настройки сохранятся.
                unsafe { PostMessageW(window, WM_CLOSE, 0, 0) };
            }
        }
        // Лучше второе окно, чем никакого: прежняя копия могла зависнуть.
        if start.elapsed() > patience {
            return Some(Only { _mark: None });
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Ставит метку. `None`, если она уже стоит.
fn mark(name: &str) -> Option<Handle> {
    // SAFETY: имя завершено нулём, дескриптор закроет Handle.
    unsafe {
        let mark = CreateMutexW(null(), 0, wide(name).as_ptr());
        let taken = GetLastError() == ERROR_ALREADY_EXISTS;
        // Метку копии с правами администратора обычной копии открыть не дадут: тогда она пустая.
        if mark.is_null() {
            return None;
        }
        let mark = Handle(mark);
        (!taken).then_some(mark)
    }
}

fn find(class: &str) -> Option<HWND> {
    // SAFETY: имя завершено нулём, заголовок может быть любым.
    let window = unsafe { FindWindowW(wide(class).as_ptr(), null()) };
    (!window.is_null()).then_some(window)
}

fn owner(window: HWND) -> u32 {
    let mut pid = 0;
    // SAFETY: функция допускает любой дескриптор, указатель ведёт на локальную переменную.
    unsafe { GetWindowThreadProcessId(window, &mut pid) };
    pid
}

fn belongs_to_admin(window: HWND) -> bool {
    // SAFETY: пустой дескриптор отбрасывается, остальные закроет Handle.
    let process = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, owner(window)) };
    if process.is_null() {
        return true;
    }
    Token::open(&Handle(process)).and_then(|token| token.is_admin()).unwrap_or(true)
}

fn show(window: HWND) {
    // SAFETY: сообщение без данных; вперёд окно выйдет само, мы это только разрешаем.
    unsafe {
        AllowSetForegroundWindow(owner(window));
        PostMessageW(window, message(), 0, 0);
    }
}

/// Номер просьбы показать окно, один у всех копий.
pub fn message() -> u32 {
    // SAFETY: имя завершено нулём.
    unsafe { RegisterWindowMessageW(wide("TaskMan show window").as_ptr()) }
}

/// Без этого окно с правами администратора не услышало бы обычную копию.
pub fn listen(window: HWND) {
    // SAFETY: окно принадлежит программе; дополнительный ответ не нужен.
    unsafe { ChangeWindowMessageFilterEx(window, message(), MSGFLT_ALLOW, std::ptr::null_mut()) };
}

/// Выводит своё окно вперёд.
pub fn come_forward(window: HWND) {
    // SAFETY: окно принадлежит этому потоку.
    unsafe {
        if IsIconic(window) != 0 {
            ShowWindow(window, SW_RESTORE);
        }
        SetForegroundWindow(window);
    }
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain([0]).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn second_copy_notices_the_first() {
        let name = format!("Local\\TaskMan test {}", std::process::id());
        let short = Duration::from_millis(120);
        let claim = || claim_as(&name, "TaskMan: такого окна нет", false, short);
        let first = claim().unwrap();
        assert!(first._mark.is_some());
        assert!(mark(&name).is_none());
        // Окна так и не нашлось: программа всё равно открывается, но без метки.
        let second = claim().unwrap();
        assert!(second._mark.is_none());
        drop(first);
        assert!(claim().unwrap()._mark.is_some());
    }
}
