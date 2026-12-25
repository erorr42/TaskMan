//! Запуск новой задачи: программы, папки, файла или адреса, как в окне «Выполнить».

use std::path::Path;
use std::ptr::null_mut;
use std::sync::atomic::Ordering;

use egui::{Align, Key, Layout, RichText};
use windows_sys::Win32::Foundation::ERROR_CANCELLED;
use windows_sys::Win32::System::Environment::ExpandEnvironmentStringsW;

use crate::lang::{Text, say, tr};
use crate::{App, shell, sys};

pub const START: Text = Text("Запустить…", "Run…");

/// Открытое окошко запуска.
#[derive(Default)]
pub struct Run {
    command: String,
    admin: bool,
    /// Поле ввода уже получило фокус.
    focused: bool,
}

impl App {
    pub fn open_run(&mut self) {
        self.run = Some(Run { command: self.last_command.clone(), ..Run::default() });
    }

    pub fn run_dialog(&mut self, ctx: &egui::Context) {
        let Some(run) = &mut self.run else { return };
        let mut decision = None;
        let is_admin = self.is_admin;
        let modal = egui::Modal::new(egui::Id::unique("run")).show(ctx, |ui| {
            ui.set_width(460.0);
            ui.label(RichText::new(tr("Запустить новую задачу", "Run a new task")).size(16.0).strong());
            ui.add_space(6.0);
            let hint = tr("Программа, папка, файл или адрес сайта", "Program, folder, file or web address");
            let edit = egui::TextEdit::singleline(&mut run.command).hint_text(hint).desired_width(f32::INFINITY);
            let mut output = edit.show(ui);
            if !run.focused {
                run.focused = true;
                output.response.response.request_focus();
                // Прежняя команда выделена: новую можно печатать сразу.
                let all = egui::text::CCursorRange::select_all(&output.galley);
                output.state.cursor.set_char_range(Some(all));
                output.state.store(ctx, output.response.response.id);
            }
            if output.response.response.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter)) {
                decision = Some(true);
            }
            ui.label(RichText::new(tr("Например: explorer, notepad, C:\\Windows", "For example: explorer, notepad, C:\\Windows")).weak());
            ui.add_space(6.0);
            if is_admin {
                let note = tr(
                    "TaskMan запущен с правами администратора, программа получит их тоже.",
                    "TaskMan is running as administrator, the program will get these rights too.",
                );
                ui.colored_label(ui.visuals().warn_fg_color, note);
            } else {
                ui.checkbox(&mut run.admin, tr("С правами администратора", "As administrator"));
            }
            ui.add_space(10.0);
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if ui.button(tr("Отмена", "Cancel")).clicked() {
                    decision = Some(false);
                }
                let ready = !run.command.trim().is_empty();
                if ui.add_enabled(ready, egui::Button::new(tr("Запустить", "Run"))).clicked() {
                    decision = Some(true);
                }
            });
        });
        if modal.should_close() {
            decision.get_or_insert(false);
        }
        let Some(yes) = decision else { return };
        let Some(run) = self.run.take().filter(|r| yes && !r.command.trim().is_empty()) else { return };
        self.message = None;
        self.last_command = run.command.clone();
        let window = self.hwnd.load(Ordering::Relaxed);
        let (answers, wake, ctx) = (self.answers.0.clone(), self.wake.clone(), ctx.clone());
        // Windows может долго искать программу или ждать ответа о правах.
        std::thread::spawn(move || {
            match start(window, &run.command, run.admin && !is_admin) {
                // Новый процесс появится в списке сразу.
                Ok(()) => drop(wake.send(())),
                Err(error) => drop(answers.send((false, error))),
            }
            ctx.request_repaint();
        });
    }
}

fn start(window: isize, command: &str, admin: bool) -> Result<(), String> {
    let exists = |path: &str| path.contains(['\\', '/']) && Path::new(&sys::native_path(path)).exists();
    let (file, arguments) = split(&expand(command), exists);
    let home = std::env::var("USERPROFILE").unwrap_or_default();
    let verb = if admin { "runas" } else { "" };
    match shell::execute(window, verb, &sys::native_path(&file), &arguments, &home) {
        None => Ok(()),
        Some(ERROR_CANCELLED) => Err(tr("Запуск отменён", "Launch cancelled").into()),
        Some(code) => Err(say!("Не удалось запустить «{file}»: {}", "Could not run “{file}”: {}", sys::describe(code))),
    }
}

/// Отделяет программу от того, что ей передают. Путь с пробелами может быть и без кавычек.
fn split(command: &str, exists: impl Fn(&str) -> bool) -> (String, String) {
    let command = command.trim();
    let part = |file: &str, rest: &str| (file.trim().to_owned(), rest.trim().to_owned());
    if let Some(rest) = command.strip_prefix('"') {
        let (file, rest) = rest.split_once('"').unwrap_or((rest, ""));
        return part(file, rest);
    }
    if exists(command) {
        return part(command, "");
    }
    let spaces = || command.match_indices(' ').map(|(at, _)| command.split_at(at));
    let found = spaces().find(|(file, _)| exists(file)).or_else(|| spaces().next());
    found.map_or_else(|| part(command, ""), |(file, rest)| part(file, rest))
}

/// Подставляет значения вместо `%WINDIR%` и подобных.
fn expand(text: &str) -> String {
    let source: Vec<u16> = text.encode_utf16().chain([0]).collect();
    // SAFETY: строка завершена нулём, размер буфера настоящий.
    unsafe {
        let size = ExpandEnvironmentStringsW(source.as_ptr(), null_mut(), 0);
        let mut buffer = vec![0u16; size as usize];
        let written = ExpandEnvironmentStringsW(source.as_ptr(), buffer.as_mut_ptr(), size);
        if written == 0 || written > size {
            return text.to_owned();
        }
        String::from_utf16_lossy(&buffer[..written as usize - 1])
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::locks::tests::Folder;
    use std::time::{Duration, Instant};

    #[test]
    fn finds_program_and_its_arguments() {
        let exists = |p: &str| ["C:\\My Files\\a b.exe", "C:\\My Files"].contains(&p);
        for (command, file, rest) in [
            ("notepad", "notepad", ""),
            (" ping  -n 1 host ", "ping", "-n 1 host"),
            ("\"C:\\x y.exe\" /q \"1 2\"", "C:\\x y.exe", "/q \"1 2\""),
            ("\"C:\\x y.exe", "C:\\x y.exe", ""),
            ("C:\\My Files", "C:\\My Files", ""),
            ("C:\\My Files\\a b.exe -run", "C:\\My Files\\a b.exe", "-run"),
            ("https://example.com/", "https://example.com/", ""),
        ] {
            // «C:\My Files» тоже подходит, но целый путь к программе длиннее на одно слово.
            let found = split(command, |p| exists(p) && !(p == "C:\\My Files" && command != p));
            assert_eq!(found, (file.to_owned(), rest.to_owned()), "{command}");
        }
        let windows = std::env::var("WINDIR").unwrap();
        assert_eq!(expand("%WINDIR%\\я %нет-такой%"), format!("{windows}\\я %нет-такой%"));
    }

    #[test]
    fn starts_program_and_reports_missing_one() {
        let folder = Folder::new("run");
        let file = folder.0.join("готово.txt");
        start(0, &format!("cmd /c echo 1 > \"{}\"", file.display()), false).unwrap();
        let begin = Instant::now();
        while !file.exists() {
            assert!(begin.elapsed().as_secs() < 10, "программа не запустилась");
            std::thread::sleep(Duration::from_millis(10));
        }
        let error = start(0, "нет-такой-программы.exe -x", false).unwrap_err();
        assert!(error.starts_with("Не удалось запустить «нет-такой-программы.exe»"), "{error}");
    }
}
