//! Сохранение истории в таблицу CSV, которую открывает Excel.

use std::ptr::null;
use std::sync::atomic::Ordering;
use std::sync::{Arc, PoisonError};

use windows_sys::Win32::Foundation::HWND;
use windows_sys::Win32::Globalization::{GetLocaleInfoEx, LOCALE_SDECIMAL, LOCALE_SLIST};
use windows_sys::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx, CoUninitialize};
use windows_sys::Win32::UI::Controls::Dialogs::{
    CommDlgExtendedError, GetSaveFileNameW, OFN_EXPLORER, OFN_HIDEREADONLY, OFN_NOCHANGEDIR,
    OFN_OVERWRITEPROMPT, OFN_PATHMUSTEXIST, OPENFILENAMEW,
};

use crate::App;
use crate::journal::minute_now;
use crate::lang::{say, tr};

/// Чем Excel на этом компьютере разделяет столбцы и дробную часть.
pub struct Format {
    pub separator: String,
    pub decimal: String,
}

impl Format {
    fn local() -> Self {
        let separator = locale(LOCALE_SLIST).unwrap_or_else(|| ";".into());
        let decimal = locale(LOCALE_SDECIMAL).unwrap_or_else(|| ".".into());
        // Одинаковыми они быть не должны: числа распались бы на два столбца.
        let separator = if separator == decimal { ";".into() } else { separator };
        Self { separator, decimal }
    }

    pub fn number(&self, value: f64) -> String {
        format!("{value:.2}").replace('.', &self.decimal)
    }

    pub fn text(&self, text: &str) -> String {
        // Имя файла может начинаться со знака, и Excel счёл бы его формулой.
        let guard = if text.starts_with(['=', '+', '-', '@']) { "'" } else { "" };
        if text.contains(['"', '\n', '\r']) || text.contains(&self.separator) {
            format!("\"{guard}{}\"", text.replace('"', "\"\""))
        } else {
            format!("{guard}{text}")
        }
    }
}

fn locale(kind: u32) -> Option<String> {
    let mut buffer = [0u16; 16];
    // SAFETY: размер буфера настоящий; null — настройки текущего пользователя.
    let length = unsafe { GetLocaleInfoEx(null(), kind, buffer.as_mut_ptr(), buffer.len() as i32) };
    let text = String::from_utf16_lossy(buffer.get(..usize::try_from(length).ok()?.checked_sub(1)?)?);
    (!text.is_empty()).then_some(text)
}

impl App {
    /// Спрашивает, куда сохранить, и пишет историю за `period` минут.
    pub fn export_history(&self, ctx: &egui::Context, period: i64) {
        let window = self.hwnd.load(Ordering::Relaxed);
        let (journal, answers, ctx) =
            (Arc::clone(&self.shared.journal), self.answers.0.clone(), ctx.clone());
        // Окно выбора файла ждёт пользователя, наше окно в это время продолжает рисовать.
        std::thread::spawn(move || {
            let answer = match ask_path(window) {
                Ok(None) => return,
                Ok(Some(path)) => {
                    let table = journal
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .csv(period, &Format::local());
                    // Метка в начале подсказывает Excel, что буквы в UTF-8.
                    match std::fs::write(&path, format!("\u{feff}{table}")) {
                        Ok(()) => (true, say!("История сохранена: {path}", "History saved: {path}")),
                        Err(e) => (false, say!("Не удалось сохранить: {e}", "Could not save: {e}")),
                    }
                }
                Err(code) => (false, say!("Не удалось сохранить: ошибка {code:#X}", "Could not save: error {code:#X}")),
            };
            let _ = answers.send(answer);
            ctx.request_repaint();
        });
    }
}

/// `None`, если пользователь передумал.
fn ask_path(window: isize) -> Result<Option<String>, u32> {
    let wide = |text: &str| text.encode_utf16().chain([0]).collect::<Vec<u16>>();
    let name = say!("История TaskMan {}.csv", "TaskMan history {}.csv", crate::journal::date(minute_now()));
    let mut file = wide(&name);
    file.resize(32_768, 0);
    let filter = wide(tr("Таблица CSV\0*.csv\0", "CSV table\0*.csv\0"));
    let extension = wide("csv");
    let mut dialog = OPENFILENAMEW {
        lStructSize: size_of::<OPENFILENAMEW>() as u32,
        hwndOwner: window as HWND,
        lpstrFilter: filter.as_ptr(),
        lpstrFile: file.as_mut_ptr(),
        nMaxFile: file.len() as u32,
        lpstrDefExt: extension.as_ptr(),
        Flags: OFN_EXPLORER | OFN_HIDEREADONLY | OFN_NOCHANGEDIR | OFN_OVERWRITEPROMPT | OFN_PATHMUSTEXIST,
        ..Default::default()
    };
    // SAFETY: все строки живут до конца вызова, размер буфера настоящий,
    // COM закрывается, только если открыт.
    unsafe {
        let com = CoInitializeEx(null(), COINIT_APARTMENTTHREADED as u32);
        let chosen = GetSaveFileNameW(&mut dialog) != 0;
        let error = if chosen { 0 } else { CommDlgExtendedError() };
        if com >= 0 {
            CoUninitialize();
        }
        match (chosen, error) {
            (true, _) => {
                let length = file.iter().position(|c| *c == 0).unwrap_or(file.len());
                Ok(Some(String::from_utf16_lossy(&file[..length])))
            }
            (false, 0) => Ok(None),
            (false, code) => Err(code),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cells_are_safe_for_excel() {
        let format = Format { separator: ";".into(), decimal: ",".into() };
        assert_eq!(format.number(1234.567), "1234,57");
        assert_eq!(format.text("game.exe"), "game.exe");
        assert_eq!(format.text("a;b \"c\""), "\"a;b \"\"c\"\"\"");
        assert_eq!(format.text("=1+1.exe"), "'=1+1.exe");
        let local = Format::local();
        assert!(local.separator != local.decimal && !local.separator.is_empty());
    }
}
