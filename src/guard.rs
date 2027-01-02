//! Следит, не добавила ли какая-нибудь программа себя в автозагрузку.
//!
//! Известные записи лежат в `startup.txt` рядом с настройками. При первом запуске
//! запоминается всё, что уже есть, и ничего не сообщается.

use std::collections::BTreeSet;
use std::path::Path;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use crate::autostart::{self, Entry};
use crate::lang::say;
use crate::rules::lock;
use crate::tray::Tray;
use crate::{Shared, prefs};

/// Первая проверка — когда окно уже открылось, дальше изредка: чтение занимает доли секунды.
const FIRST: Duration = Duration::from_secs(5);
const AGAIN: Duration = Duration::from_secs(300);

/// Сравнивает записи с известными. Возвращает новые и то, что нужно запомнить.
/// `whole` — прочитано всё: только тогда можно забыть исчезнувшее.
fn compare<'a>(entries: &'a [Entry], known: Option<&BTreeSet<String>>, whole: bool) -> (Vec<&'a Entry>, BTreeSet<String>) {
    let mut now: BTreeSet<String> = entries.iter().map(Entry::id).collect();
    let Some(known) = known else { return (Vec::new(), now) };
    let new = entries.iter().filter(|entry| !known.contains(&entry.id())).collect();
    if !whole {
        now.extend(known.iter().cloned());
    }
    (new, now)
}

fn read(path: &Path) -> Option<BTreeSet<String>> {
    Some(std::fs::read_to_string(path).ok()?.lines().map(str::to_owned).collect())
}

fn write(path: &Path, known: &BTreeSet<String>) -> std::io::Result<()> {
    if let Some(folder) = path.parent() {
        std::fs::create_dir_all(folder)?;
    }
    std::fs::write(path, known.iter().fold(String::new(), |text, id| text + id + "\n"))
}

/// Заголовок и текст уведомления.
fn notice(new: &[&Entry]) -> (String, String) {
    let names: Vec<&str> = new.iter().take(3).map(|entry| entry.name.as_str()).collect();
    let more = new.len() - names.len();
    let mut text = names.join(", ");
    if more > 0 {
        text += &say!(" и ещё {more}", " and {more} more");
    }
    (
        say!("Новое в автозагрузке", "New startup item"),
        say!("Теперь вместе с Windows запускается: {text}. Отключить можно на вкладке «Автозагрузка».", "Now starts with Windows: {text}. You can turn it off on the “Startup” tab."),
    )
}

/// Один проход: сообщает о новом и запоминает его.
fn check(shared: &Shared, path: &Path, tray: Option<&Tray>) {
    let (entries, error) = autostart::list();
    let known = read(path);
    let (new, now) = compare(&entries, known.as_ref(), error.is_none());
    if !new.is_empty() {
        // Без значка сказать некому: попробуем в следующий раз, не запоминая.
        let Some(tray) = tray else { return };
        let (title, text) = notice(&new);
        tray.notify(title, text);
        lock(&shared.fresh).extend(new.iter().map(|entry| entry.id()));
    }
    if known.as_ref() != Some(&now) {
        // Не записалось — в следующий раз сообщим ещё раз, это не страшно.
        let _ = write(path, &now);
    }
}

pub fn start(shared: Shared, tray: Arc<OnceLock<Tray>>) {
    let Some(path) = prefs::path().map(|file| file.with_file_name("startup.txt")) else { return };
    std::thread::spawn(move || {
        std::thread::sleep(FIRST);
        loop {
            if lock(&shared.rules).alert.startup {
                check(&shared, &path, tray.get());
            }
            std::thread::sleep(AGAIN);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::autostart::{Root, Source};
    use crate::lang::Text;

    fn entry(name: &str, command: &str) -> Entry {
        Entry {
            name: name.into(),
            command: command.into(),
            file: None,
            enabled: true,
            who: autostart::ONLY_YOU,
            place: Text("реестр", "Registry"),
            source: Source::Approved { root: Root::User, key: "Run".into(), name: name.into() },
        }
    }

    #[test]
    fn tells_only_about_new_entries() {
        let folder = crate::locks::tests::Folder::new("guard");
        let file = folder.0.join("a").join("startup.txt");
        let old = [entry("Почта", "mail.exe"), entry("b=1|c", "b.exe")];
        // Первый раз: запоминаем молча.
        assert!(read(&file).is_none());
        let (new, known) = compare(&old, None, true);
        assert!(new.is_empty() && known.len() == 2);
        write(&file, &known).unwrap();
        assert_eq!(read(&file), Some(known));

        // Обновилась команда — это не новая программа.
        let next = [entry("Почта", "mail2.exe"), entry("Игра", "game.exe"), entry("b=1|c", "b.exe")];
        let known = read(&file).unwrap();
        let (new, now) = compare(&next, Some(&known), true);
        assert_eq!(new.iter().map(|e| e.name.as_str()).collect::<Vec<_>>(), ["Игра"]);
        assert!(notice(&new).1.contains("Игра"));

        // Планировщик не ответил: пропавшее не забываем, иначе потом сообщили бы о нём снова.
        assert_eq!(compare(&next[..1], Some(&now), false), (vec![], now.clone()));
        assert_eq!(compare(&next[..1], Some(&now), true).1.len(), 1);
    }

    #[test]
    fn long_list_is_shortened() {
        let list: Vec<Entry> = (0..5).map(|n| entry(&format!("p{n}"), "")).collect();
        let text = notice(&list.iter().collect::<Vec<_>>()).1;
        assert!(text.contains("p0, p1, p2 и ещё 2"), "{text}");
    }
}
