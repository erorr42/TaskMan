//! История на диске: по файлу на сутки, новые минуты дописываются в конец.
//!
//! Если компьютер выключили посреди записи, испорченным окажется только хвост последнего файла:
//! он отбрасывается, остальное читается.

use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::{Seek, SeekFrom, Write};
use std::os::windows::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::journal::{Minute, Names, VALUES};

const HEAD: &[u8] = b"TaskMan history 1\n";
const NAME: u8 = b'N';
const PATH: u8 = b'P';
const MINUTE: u8 = b'M';
const DAY: i64 = 24 * 60;

pub type Paths = HashMap<Arc<str>, Arc<str>>;

pub struct Archive {
    folder: PathBuf,
    /// Открыт, пока пишем мы: вторая копия программы не испортит те же файлы.
    lock: Option<File>,
    today: Option<Today>,
}

/// Файл, в который сейчас дописываем.
struct Today {
    day: i64,
    file: File,
    /// Номера названий в этом файле и записанный путь.
    names: HashMap<Arc<str>, (u16, Option<Arc<str>>)>,
}

impl Archive {
    pub fn new(folder: PathBuf) -> Self {
        Self { folder, lock: None, today: None }
    }

    /// Читает минуты позже `after` и раньше `before`, от старых к новым.
    pub fn load(&self, after: i64, before: i64, names: &mut Names, paths: &mut Paths) -> Vec<Minute> {
        let mut minutes: Vec<Minute> = Vec::new();
        for (day, path) in self.files() {
            if day < after.div_euclid(DAY) {
                continue;
            }
            let Ok(bytes) = std::fs::read(path) else { continue };
            let content = parse(&bytes);
            let ids: Vec<Option<u16>> = content.names.iter().map(|(name, _)| names.id(name)).collect();
            for (name, path) in content.names {
                if let Some(path) = path {
                    paths.insert(name, path);
                }
            }
            for mut minute in content.minutes {
                if minute.time > after && minute.time < before {
                    let known = minute.programs.iter();
                    minute.programs =
                        known.filter_map(|(id, v)| Some((*ids.get(usize::from(*id))?.as_ref()?, *v))).collect();
                    minutes.push(minute);
                }
            }
        }
        // Программу могли закрыть и открыть в ту же минуту: остаётся более полная запись.
        minutes.sort_by_key(|m| (m.time, std::cmp::Reverse(m.samples)));
        minutes.dedup_by_key(|m| m.time);
        minutes
    }

    /// Дописывает минуты. При ошибке их можно передать ещё раз: повторы при чтении отбросятся.
    pub fn save<'a>(
        &mut self,
        minutes: impl Iterator<Item = &'a Minute>,
        names: &Names,
        paths: &Paths,
    ) -> std::io::Result<()> {
        let result = self.append(minutes, names, paths);
        if result.is_err() {
            // Мог записаться обрывок: при следующем открытии он отрежется.
            self.today = None;
        }
        result
    }

    fn append<'a>(
        &mut self,
        minutes: impl Iterator<Item = &'a Minute>,
        names: &Names,
        paths: &Paths,
    ) -> std::io::Result<()> {
        self.take_lock()?;
        let mut buffer = Vec::new();
        for minute in minutes {
            let day = minute.time.div_euclid(DAY);
            let today = match &mut self.today {
                Some(today) if today.day == day => today,
                other => {
                    if let Some(old) = other {
                        old.file.write_all(&buffer)?;
                        buffer.clear();
                    }
                    other.insert(Today::open(&file_name(&self.folder, day), day)?)
                }
            };
            today.encode(minute, names, paths, &mut buffer);
        }
        if let Some(today) = &mut self.today {
            today.file.write_all(&buffer)?;
        }
        Ok(())
    }

    fn take_lock(&mut self) -> std::io::Result<()> {
        if self.lock.is_none() {
            std::fs::create_dir_all(&self.folder)?;
            let path = self.folder.join("history.lock");
            let mut options = OpenOptions::new();
            options.write(true).create(true).truncate(false).share_mode(0);
            self.lock = Some(options.open(path)?);
        }
        Ok(())
    }

    /// Удаляет файлы за дни раньше `day`.
    pub fn forget_before(&mut self, day: i64) -> std::io::Result<()> {
        self.take_lock()?;
        for (_, path) in self.files().into_iter().filter(|(d, _)| *d < day) {
            std::fs::remove_file(path)?;
        }
        Ok(())
    }

    pub fn erase(&mut self) -> std::io::Result<()> {
        self.today = None;
        self.forget_before(i64::MAX)
    }

    /// Только наши файлы, по порядку дней.
    fn files(&self) -> Vec<(i64, PathBuf)> {
        let Ok(entries) = std::fs::read_dir(&self.folder) else { return Vec::new() };
        let mut list: Vec<(i64, PathBuf)> = entries
            .flatten()
            .filter_map(|entry| {
                let name = entry.file_name().into_string().ok()?;
                let day = name.strip_prefix("history-")?.strip_suffix(".bin")?.parse().ok()?;
                Some((day, entry.path()))
            })
            .collect();
        list.sort();
        list
    }
}

fn file_name(folder: &Path, day: i64) -> PathBuf {
    folder.join(format!("history-{day}.bin"))
}

/// Первый день, который ещё нужен, если помнить минуты позже `after`.
pub fn first_day(after: i64) -> i64 {
    after.div_euclid(DAY)
}

impl Today {
    fn open(path: &Path, day: i64) -> std::io::Result<Self> {
        let bytes = std::fs::read(path).unwrap_or_default();
        let content = parse(&bytes);
        let mut file = OpenOptions::new().write(true).create(true).truncate(false).open(path)?;
        // Отрезаем недописанный хвост, иначе всё после него не прочиталось бы.
        file.set_len(content.length as u64)?;
        if content.length == 0 {
            file.write_all(HEAD)?;
        }
        file.seek(SeekFrom::End(0))?;
        let names = content.names.into_iter().zip(0..).map(|((name, path), id)| (name, (id, path)));
        Ok(Self { day, file, names: names.collect() })
    }

    fn encode(&mut self, minute: &Minute, names: &Names, paths: &Paths, out: &mut Vec<u8>) {
        let mut programs = Vec::with_capacity(minute.programs.len());
        for (id, values) in &minute.programs {
            let name = names.get(*id);
            if !self.names.contains_key(name) {
                let Ok(new) = u16::try_from(self.names.len()) else { continue };
                if !put_text(out, NAME, None, name) {
                    continue;
                }
                self.names.insert(Arc::clone(name), (new, None));
            }
            let Some((id, written)) = self.names.get_mut(name) else { continue };
            if let Some(path) = paths.get(name).filter(|p| written.as_ref() != Some(p))
                && put_text(out, PATH, Some(*id), path)
            {
                *written = Some(Arc::clone(path));
            }
            programs.push((*id, values));
        }
        out.push(MINUTE);
        out.extend(minute.time.to_le_bytes());
        out.extend(minute.samples.to_le_bytes());
        // Нет данных — это «не число».
        put_values(out, &minute.total.map(|v| v.unwrap_or(f32::NAN)));
        out.extend((programs.len() as u16).to_le_bytes());
        for (id, values) in programs {
            out.extend(id.to_le_bytes());
            put_values(out, values);
        }
    }
}

fn put_text(out: &mut Vec<u8>, kind: u8, id: Option<u16>, text: &str) -> bool {
    let Ok(length) = u16::try_from(text.len()) else { return false };
    out.push(kind);
    if let Some(id) = id {
        out.extend(id.to_le_bytes());
    }
    out.extend(length.to_le_bytes());
    out.extend(text.as_bytes());
    true
}

fn put_values(out: &mut Vec<u8>, values: &[f32; VALUES]) {
    values.iter().for_each(|v| out.extend(v.to_le_bytes()));
}

#[derive(Default)]
struct Content {
    names: Vec<(Arc<str>, Option<Arc<str>>)>,
    minutes: Vec<Minute>,
    /// До какого места файл цел; 0, если он не наш.
    length: usize,
}

struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn bytes(&mut self, count: usize) -> Option<&'a [u8]> {
        let (head, rest) = self.0.split_at_checked(count)?;
        self.0 = rest;
        Some(head)
    }

    fn array<const N: usize>(&mut self) -> Option<[u8; N]> {
        self.bytes(N)?.try_into().ok()
    }

    fn short(&mut self) -> Option<u16> {
        self.array().map(u16::from_le_bytes)
    }

    fn text(&mut self) -> Option<Arc<str>> {
        let length = self.short()?;
        std::str::from_utf8(self.bytes(length.into())?).ok().map(Arc::from)
    }

    fn values(&mut self) -> Option<[f32; VALUES]> {
        let mut values = [0.0; VALUES];
        for value in &mut values {
            *value = f32::from_le_bytes(self.array()?);
        }
        Some(values)
    }

    fn record(&mut self, content: &mut Content) -> Option<()> {
        match self.array::<1>()?[0] {
            NAME => content.names.push((self.text()?, None)),
            PATH => {
                let id = usize::from(self.short()?);
                let path = self.text()?;
                content.names.get_mut(id)?.1 = Some(path);
            }
            MINUTE => {
                let time = i64::from_le_bytes(self.array()?);
                let samples = u32::from_le_bytes(self.array()?);
                let total = self.values()?.map(|v| v.is_finite().then_some(v));
                let mut programs = Vec::new();
                for _ in 0..self.short()? {
                    programs.push((self.short()?, self.values()?));
                }
                if programs.iter().any(|(_, values)| values.iter().any(|v| !v.is_finite())) {
                    return None;
                }
                content.minutes.push(Minute { time, samples, total, programs: programs.into() });
            }
            _ => return None,
        }
        Some(())
    }
}

fn parse(bytes: &[u8]) -> Content {
    let mut content = Content::default();
    let Some(rest) = bytes.strip_prefix(HEAD) else { return content };
    let mut reader = Reader(rest);
    content.length = HEAD.len();
    while reader.record(&mut content).is_some() {
        content.length = bytes.len() - reader.0.len();
    }
    content
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::locks::tests::Folder;

    fn minute(time: i64, samples: u32, programs: &[(u16, f32)]) -> Minute {
        Minute {
            time,
            samples,
            total: [Some(time as f32), None, Some(0.5), None, Some(1.0)],
            programs: programs.iter().map(|&(id, v)| (id, [v, 1.0, 2.0, 3.0, 4.0])).collect(),
        }
    }

    fn names(list: &[&str]) -> Names {
        let mut names = Names::default();
        for name in list {
            names.id(&Arc::from(*name)).unwrap();
        }
        names
    }

    fn read(folder: &Folder) -> (Vec<Minute>, Names, Paths) {
        // Номера в памяти другие, чем в файле.
        let (mut names, mut paths) = (names(&["лишняя.exe"]), Paths::new());
        let minutes = Archive::new(folder.0.clone()).load(0, 1_000_000, &mut names, &mut paths);
        (minutes, names, paths)
    }

    #[test]
    fn survives_restart_and_broken_tail() {
        let folder = Folder::new("archive");
        let list = names(&["игра.exe", "mail.exe"]);
        let paths = Paths::from([("игра.exe".into(), "D:\\Игры\\игра.exe".into())]);
        let first = [minute(1438, 60, &[(0, 50.0), (1, 2.0)]), minute(1439, 60, &[(1, 3.0)]), minute(1440, 20, &[(0, 9.0)])];
        let mut archive = Archive::new(folder.0.clone());
        archive.save(first.iter(), &list, &paths).unwrap();
        // Вторая копия программы писать туда же не может.
        assert!(Archive::new(folder.0.clone()).save(first.iter(), &list, &paths).is_err());
        drop(archive);

        // Выключили посреди записи.
        let file = file_name(&folder.0, 1);
        let mut bytes = std::fs::read(&file).unwrap();
        bytes.extend([MINUTE, 1, 2, 3]);
        std::fs::write(&file, bytes).unwrap();
        // Новый запуск: та же минута ещё раз и следующая, названия под другими номерами.
        let list = names(&["mail.exe", "игра.exe"]);
        let more = [minute(1440, 35, &[(1, 8.0)]), minute(1441, 60, &[(1, 7.0), (0, 1.0)])];
        Archive::new(folder.0.clone()).save(more.iter(), &list, &paths).unwrap();

        let (minutes, names, paths) = read(&folder);
        let programs = |m: &Minute| -> Vec<(&str, f32)> {
            m.programs.iter().map(|(id, v)| (&**names.get(*id), v[0])).collect()
        };
        let found: Vec<_> = minutes.iter().map(|m| (m.time, m.samples, programs(m))).collect();
        assert_eq!(found, [
            (1438, 60, vec![("игра.exe", 50.0), ("mail.exe", 2.0)]),
            (1439, 60, vec![("mail.exe", 3.0)]),
            (1440, 35, vec![("игра.exe", 8.0)]),
            (1441, 60, vec![("игра.exe", 7.0), ("mail.exe", 1.0)]),
        ]);
        assert_eq!(minutes[0].total, [Some(1438.0), None, Some(0.5), None, Some(1.0)]);
        assert_eq!(paths.get("игра.exe").map(|p| &**p), Some("D:\\Игры\\игра.exe"));
    }

    #[test]
    fn removes_only_own_old_files() {
        let folder = Folder::new("archive_old");
        let list = names(&["a"]);
        let mut archive = Archive::new(folder.0.clone());
        let days = [minute(5, 1, &[(0, 1.0)]), minute(DAY + 5, 1, &[]), minute(2 * DAY + 5, 1, &[])];
        archive.save(days.iter(), &list, &Paths::new()).unwrap();
        let other = folder.0.join("history-мои заметки.bin");
        std::fs::write(&other, "x").unwrap();
        archive.forget_before(1).unwrap();
        assert_eq!(read(&folder).0.len(), 2);
        archive.erase().unwrap();
        assert!(read(&folder).0.is_empty() && other.exists());
        // После стирания запись продолжается.
        archive.save(days[2..].iter(), &list, &Paths::new()).unwrap();
        assert_eq!(read(&folder).0.len(), 1);
    }

    /// Неделя работы с тридцатью заметными программами каждую минуту.
    #[test]
    fn week_is_small_and_quick() {
        let folder = Folder::new("archive_week");
        let list: Vec<String> = (0..200).map(|i| format!("program{i}.exe")).collect();
        let list = names(&list.iter().map(String::as_str).collect::<Vec<_>>());
        let programs = |t: i64| (0..30).map(|i| (((t + i * 7) % 200) as u16, i as f32)).collect::<Vec<_>>();
        let week: Vec<Minute> = (0..7 * DAY).map(|t| minute(t, 60, &programs(t))).collect();
        Archive::new(folder.0.clone()).save(week.iter(), &list, &Paths::new()).unwrap();
        let archive = Archive::new(folder.0.clone());
        let size: u64 = archive.files().iter().map(|(_, p)| p.metadata().unwrap().len()).sum();
        let start = std::time::Instant::now();
        assert_eq!(read(&folder).0.len() as i64, 7 * DAY - 1);
        println!("неделя: {} КБ, чтение {:?}", size / 1024, start.elapsed());
        assert!(size < 10 << 20);
    }

    #[test]
    fn garbage_is_ignored() {
        for bytes in [&b""[..], b"???", HEAD, &[HEAD, b"M\xFF"].concat(), &[HEAD, b"P\x09\x00\x01\x00a"].concat()] {
            assert!(parse(bytes).minutes.is_empty());
        }
    }
}
