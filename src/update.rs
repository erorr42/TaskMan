//! Есть ли новая версия. Спрашивает у GitHub, только когда нажмут кнопку.

use std::ffi::c_void;
use std::ptr::{null, null_mut};
use std::sync::mpsc::{Receiver, channel};

use egui::Ui;
use windows_sys::Win32::Foundation::GetLastError;
use windows_sys::Win32::Networking::WinHttp::{
    INTERNET_DEFAULT_HTTPS_PORT, WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY, WINHTTP_DISABLE_REDIRECTS,
    WINHTTP_FLAG_SECURE, WINHTTP_OPTION_DISABLE_FEATURE, WINHTTP_QUERY_LOCATION, WinHttpCloseHandle,
    WinHttpConnect, WinHttpOpen, WinHttpOpenRequest, WinHttpQueryHeaders, WinHttpReceiveResponse,
    WinHttpSendRequest, WinHttpSetOption, WinHttpSetTimeouts,
};

use crate::lang::{say, tr};

const VERSION: &str = env!("CARGO_PKG_VERSION");
const SITE: &str = "github.com";

pub struct Update {
    /// Репозиторий на GitHub: `владелец/название`.
    repo: &'static str,
    /// Ответ, которого ещё ждём.
    waiting: Option<Receiver<Result<String, String>>>,
    /// Версия новее этой, если она есть.
    new: Option<String>,
}

impl Update {
    pub fn new(repo: &'static str) -> Self {
        Self { repo, waiting: None, new: None }
    }

    /// Что ответил GitHub: удача или нет и текст для пользователя.
    pub fn receive(&mut self) -> Option<(bool, String)> {
        let answer = self.waiting.as_ref()?.try_recv().ok()?;
        self.waiting = None;
        Some(match answer {
            Ok(tag) if is_newer(&tag, VERSION) => {
                let text = say!("Вышла версия {tag}, у вас {VERSION}", "Version {tag} is out, you have {VERSION}");
                self.new = Some(tag);
                (true, text)
            }
            Ok(_) => (true, say!("У вас последняя версия: {VERSION}", "You have the latest version: {VERSION}")),
            Err(error) => (false, say!("Не удалось узнать о новой версии: {error}", "Could not check for a new version: {error}")),
        })
    }

    /// Номер версии, он же кнопка проверки. Когда нашлась новая — кнопка ведёт к ней:
    /// возвращается адрес, который нужно открыть в браузере.
    /// `alone` — кнопка стоит там, где без подписи её не узнать.
    pub fn button(&mut self, ui: &mut Ui, alone: bool) -> Option<String> {
        let (title, hint) = match &self.new {
            Some(tag) => (
                say!("Скачать {tag}", "Get {tag}"),
                tr("Открыть страницу с новой версией", "Open the page of the new version"),
            ),
            None if self.waiting.is_some() => (tr("Проверяю…", "Checking…").to_owned(), ""),
            None => (
                match alone {
                    true => say!("Проверить новую версию (сейчас {VERSION})", "Check for a new version (now {VERSION})"),
                    false => say!("Версия {VERSION}", "Version {VERSION}"),
                },
                tr(
                    "Проверить, нет ли новой версии. Программа спросит об этом GitHub, сама она в интернет не выходит.",
                    "Check for a new version. The program will ask GitHub; it never goes online by itself.",
                ),
            ),
        };
        let button = egui::Button::new(title).frame_when_inactive(alone || self.new.is_some());
        let button = if alone { button } else { button.small() };
        let response = ui.add_enabled(self.waiting.is_none(), button).on_hover_text(hint);
        if response.clicked() {
            if self.new.is_some() {
                return Some(format!("https://{SITE}/{}/releases/latest", self.repo));
            }
            let (answer, waiting) = channel();
            let (ctx, repo) = (ui.ctx().clone(), self.repo);
            std::thread::spawn(move || {
                let _ = answer.send(latest(repo));
                ctx.request_repaint();
            });
            self.waiting = Some(waiting);
        }
        None
    }
}

struct Handle(*mut c_void);

impl Handle {
    fn check(raw: *mut c_void) -> Result<Self, String> {
        if raw.is_null() { Err(last_error()) } else { Ok(Self(raw)) }
    }
}

impl Drop for Handle {
    fn drop(&mut self) {
        // SAFETY: дескриптор получен от WinHTTP и закрывается один раз.
        unsafe { WinHttpCloseHandle(self.0) };
    }
}

fn last_error() -> String {
    // SAFETY: функция без условий.
    explain(unsafe { GetLastError() })
}

/// Обычная таблица ошибок Windows ошибок WinHTTP не знает.
fn explain(code: u32) -> String {
    match code {
        12002 => tr("GitHub не ответил", "GitHub did not respond").into(),
        12007 | 12029 | 12030 => tr("нет связи с GitHub", "no connection to GitHub").into(),
        12175 => tr("не удалось установить защищённое соединение", "could not make a secure connection").into(),
        code => say!("ошибка {code}", "error {code}"),
    }
}

/// Номер последней версии. Страница `releases/latest` ничего не показывает, а только отсылает
/// к нужной: `…/releases/tag/v1.2.3`. Этого адреса достаточно, саму страницу не загружаем.
fn latest(repo: &str) -> Result<String, String> {
    let wide = |text: &str| text.encode_utf16().chain([0]).collect::<Vec<u16>>();
    let ok = |done: i32| if done == 0 { Err(last_error()) } else { Ok(()) };
    let (agent, site) = (wide(env!("CARGO_PKG_NAME")), wide(SITE));
    let (verb, page) = (wide("HEAD"), wide(&format!("/{repo}/releases/latest")));
    // SAFETY: строки завершены нулём и живы до конца функции, каждый дескриптор проверен,
    // а закрываются они в обратном порядке. Размеры буферов настоящие.
    let address = unsafe {
        let session = Handle::check(WinHttpOpen(
            agent.as_ptr(), WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY, null(), null(), 0,
        ))?;
        ok(WinHttpSetTimeouts(session.0, 10_000, 10_000, 10_000, 10_000))?;
        let connection =
            Handle::check(WinHttpConnect(session.0, site.as_ptr(), INTERNET_DEFAULT_HTTPS_PORT, 0))?;
        let request = Handle::check(WinHttpOpenRequest(
            connection.0, verb.as_ptr(), page.as_ptr(), null(), null(), null(), WINHTTP_FLAG_SECURE,
        ))?;
        let stay = WINHTTP_DISABLE_REDIRECTS;
        ok(WinHttpSetOption(request.0, WINHTTP_OPTION_DISABLE_FEATURE, (&raw const stay).cast(), 4))?;
        ok(WinHttpSendRequest(request.0, null(), 0, null(), 0, 0, 0))?;
        ok(WinHttpReceiveResponse(request.0, null_mut()))?;
        let mut address = [0u16; 1024];
        let mut size = size_of_val(&address) as u32;
        let found = WinHttpQueryHeaders(
            request.0, WINHTTP_QUERY_LOCATION, null(), address.as_mut_ptr().cast(), &mut size, null_mut(),
        );
        // Без этого заголовка GitHub ответил чем-то другим: выпусков нет или он недоступен.
        if found == 0 { String::new() } else { String::from_utf16_lossy(&address[..size as usize / 2]) }
    };
    version_in(&address).ok_or_else(|| tr("GitHub ответил не так, как ожидалось", "GitHub gave an unexpected answer").into())
}

fn version_in(address: &str) -> Option<String> {
    let (_, tag) = address.split_once("/releases/tag/")?;
    let version = tag.strip_prefix('v').unwrap_or(tag);
    numbers(version).map(|_| version.to_owned())
}

/// Только цифры и точки: всё остальное из сети на экран не попадает.
fn numbers(version: &str) -> Option<Vec<u32>> {
    version.split('.').map(|part| part.parse().ok()).collect()
}

fn is_newer(new: &str, old: &str) -> bool {
    match (numbers(new), numbers(old)) {
        (Some(new), Some(old)) => new > old,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compares_versions_as_numbers() {
        for (new, old, expected) in [
            ("0.1.1", "0.1.0", true),
            ("0.10.0", "0.9.9", true),
            ("1.0", "0.9.9", true),
            ("0.1.0", "0.1.0", false),
            ("0.1.0", "0.2.0", false),
            ("0.2.0-beta", "0.1.0", false),
            ("", "0.1.0", false),
        ] {
            assert_eq!(is_newer(new, old), expected, "{new} и {old}");
        }
    }

    #[test]
    fn finds_version_in_address() {
        let find = |address| version_in(address);
        assert_eq!(find("https://github.com/a/b/releases/tag/v1.20.3").as_deref(), Some("1.20.3"));
        assert_eq!(find("https://github.com/a/b/releases/tag/2.0").as_deref(), Some("2.0"));
        for other in ["", "https://github.com/a/b/releases", "https://github.com/a/b/releases/tag/<b>"] {
            assert_eq!(find(other), None, "{other}");
        }
    }

    /// cargo test -- --ignored asks_github
    #[test]
    #[ignore = "нужен интернет"]
    fn asks_github() {
        let version = latest(crate::REPO).unwrap();
        println!("последняя версия: {version}");
        assert!(numbers(&version).is_some_and(|v| v.len() == 3));
        assert!(latest("erorr42/нет-такого").is_err());
    }
}
