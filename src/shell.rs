//! Проводник и буфер обмена Windows.

use crate::lang::{say, tr};
use std::ptr::{null, null_mut};

use windows_sys::Win32::Foundation::{GetLastError, HWND};
use windows_sys::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx, CoUninitialize};
use windows_sys::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, GetClipboardData, OpenClipboard, SetClipboardData,
};
use windows_sys::Win32::System::Memory::{
    GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock,
};
use windows_sys::Win32::UI::Shell::{
    ILCreateFromPathW, ILFree, SEE_MASK_FLAG_NO_UI, SEE_MASK_NOASYNC, SHELLEXECUTEINFOW,
    SHOpenFolderAndSelectItems, ShellExecuteExW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{SW_HIDE, SW_SHOWNORMAL};

const CF_UNICODETEXT: u32 = 13;

/// Запускает программу или открывает файл, папку, адрес. Возвращает код ошибки Windows.
/// Может ждать ответа пользователя о правах, поэтому не для потока окна.
pub fn execute(window: isize, verb: &str, file: &str, arguments: &str, folder: &str) -> Option<u32> {
    let [verb, file, arguments, folder] =
        [verb, file, arguments, folder].map(|t| t.encode_utf16().chain([0]).collect::<Vec<u16>>());
    let given = |text: &[u16]| if text.len() > 1 { text.as_ptr() } else { null() };
    let mut info = SHELLEXECUTEINFOW {
        cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
        // Об ошибке расскажем сами.
        fMask: SEE_MASK_NOASYNC | SEE_MASK_FLAG_NO_UI,
        hwnd: window as HWND,
        lpVerb: given(&verb),
        lpFile: file.as_ptr(),
        lpParameters: given(&arguments),
        lpDirectory: given(&folder),
        nShow: if cfg!(test) { SW_HIDE } else { SW_SHOWNORMAL },
        ..Default::default()
    };
    // SAFETY: строки живы до конца вызова, COM закрывается, только если открыт.
    unsafe {
        let com = CoInitializeEx(null(), COINIT_APARTMENTTHREADED as u32);
        let error = (ShellExecuteExW(&mut info) == 0).then(|| GetLastError());
        if com >= 0 {
            CoUninitialize();
        }
        error
    }
}

/// Открывает папку в Проводнике и выделяет в ней файл. Может занять время, поэтому не для потока окна.
pub fn show_in_folder(path: &str) -> Result<(), String> {
    let path: Vec<u16> = path.encode_utf16().chain([0]).collect();
    // SAFETY: путь завершён нулём; список освобождается один раз, COM закрывается, только если открыт.
    let code = unsafe {
        let com = CoInitializeEx(null(), COINIT_APARTMENTTHREADED as u32);
        let item = ILCreateFromPathW(path.as_ptr());
        let code = (!item.is_null()).then(|| {
            let code = SHOpenFolderAndSelectItems(item, 0, null(), 0);
            ILFree(item);
            code
        });
        if com >= 0 {
            CoUninitialize();
        }
        code
    };
    match code {
        Some(code) if code >= 0 => Ok(()),
        Some(code) => Err(say!("Проводник не открыл папку (0x{code:08X})", "Explorer did not open the folder (0x{code:08X})")),
        None => Err(tr("файл программы не найден", "the program file was not found").into()),
    }
}

struct Clipboard;

impl Clipboard {
    fn open(hwnd: isize) -> Option<Self> {
        // SAFETY: закроет Drop. Буфер на мгновение может занять другая программа.
        (0..5).find_map(|attempt| {
            if attempt > 0 {
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            (unsafe { OpenClipboard(hwnd as HWND) } != 0).then_some(Self)
        })
    }
}

impl Drop for Clipboard {
    fn drop(&mut self) {
        // SAFETY: буфер открыт этим же потоком.
        unsafe { CloseClipboard() };
    }
}

pub fn clipboard_text(hwnd: isize) -> Option<String> {
    let _open = Clipboard::open(hwnd)?;
    // SAFETY: память принадлежит буферу и не меняется, пока он открыт; читаем не дальше её размера.
    unsafe {
        let memory = GetClipboardData(CF_UNICODETEXT);
        if memory.is_null() {
            return None;
        }
        let at = GlobalLock(memory).cast::<u16>();
        if at.is_null() {
            return None;
        }
        let text = std::slice::from_raw_parts(at, GlobalSize(memory) / 2);
        let text = String::from_utf16_lossy(text.split(|&c| c == 0).next().unwrap_or_default());
        GlobalUnlock(memory);
        Some(text)
    }
}

pub fn set_clipboard_text(hwnd: isize, text: &str) {
    let text: Vec<u16> = text.encode_utf16().chain([0]).collect();
    let Some(_open) = Clipboard::open(hwnd) else { return };
    // SAFETY: выделено ровно под текст; после SetClipboardData памятью владеет Windows.
    unsafe {
        let memory = GlobalAlloc(GMEM_MOVEABLE, size_of_val(&text[..]));
        let at = if memory.is_null() { null_mut() } else { GlobalLock(memory).cast::<u16>() };
        if !at.is_null() {
            at.copy_from_nonoverlapping(text.as_ptr(), text.len());
            GlobalUnlock(memory);
            EmptyClipboard();
            SetClipboardData(CF_UNICODETEXT, memory);
        }
    }
}
