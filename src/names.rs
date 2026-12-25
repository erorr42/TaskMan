//! Понятные названия программ («Google Chrome» вместо chrome.exe), издатели, а если попросят,
//! ещё пользователи и параметры запуска. Всё читается в фоне, чтобы не задерживать список.

use std::collections::{HashMap, HashSet};
use std::ffi::c_void;
use std::ptr::null_mut;
use std::sync::Arc;
use std::sync::mpsc::{Receiver, Sender, channel};

use windows_sys::Win32::Storage::FileSystem::{
    GetFileVersionInfoSizeW, GetFileVersionInfoW, VerQueryValueW,
};

use crate::details;
use crate::sys::{self, ProcKey, Process};

/// Две строки о процессе: название и издатель либо пользователь и параметры запуска.
type Pair = (Arc<str>, Arc<str>);

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Program,
    Launch,
}

type Request = (Kind, Vec<ProcKey>);
type Loaded = (Kind, Vec<(ProcKey, Pair)>);

#[derive(Default)]
struct Known {
    requested: HashSet<ProcKey>,
    pairs: HashMap<ProcKey, Pair>,
}

#[derive(Default)]
pub struct Names {
    worker: Option<(Sender<Request>, Receiver<Loaded>)>,
    programs: Known,
    launches: Known,
}

impl Names {
    pub fn start(ctx: egui::Context) -> Self {
        let (request, requests) = channel();
        let (done, names) = channel();
        std::thread::spawn(move || work(&ctx, &requests, &done));
        Self { worker: Some((request, names)), ..Self::default() }
    }

    /// Запрашивает сведения о новых процессах и забывает закрывшиеся.
    /// Пользователь и параметры нужны только тогда, когда показаны их столбцы.
    pub fn update(&mut self, processes: &[Process], launches: bool) {
        let Some((worker, _)) = &self.worker else { return };
        let alive: HashSet<ProcKey> = processes.iter().map(|p| p.key).collect();
        let wanted = [
            (Kind::Program, &mut self.programs, true),
            (Kind::Launch, &mut self.launches, launches),
        ];
        for (kind, known, on) in wanted {
            if !on {
                *known = Known::default();
                continue;
            }
            known.pairs.retain(|key, _| alive.contains(key));
            let new: Vec<ProcKey> = alive.difference(&known.requested).copied().collect();
            known.requested.clone_from(&alive);
            if !new.is_empty() {
                let _ = worker.send((kind, new));
            }
        }
    }

    /// `true`, если пришло что-то новое.
    pub fn receive(&mut self) -> bool {
        let Some((_, loaded)) = &self.worker else { return false };
        let mut any = false;
        for (kind, pairs) in loaded.try_iter() {
            let known = match kind {
                Kind::Program => &mut self.programs,
                Kind::Launch => &mut self.launches,
            };
            known.pairs.extend(pairs);
            any = true;
        }
        any
    }

    pub fn get(&self, key: ProcKey) -> Option<&Arc<str>> {
        self.programs.pairs.get(&key).map(|(title, _)| title).filter(|t| !t.is_empty())
    }

    pub fn apply(&self, processes: &mut [Process]) {
        for p in processes {
            if let Some((title, publisher)) = self.programs.pairs.get(&p.key) {
                if !title.is_empty() {
                    p.title = Arc::clone(title);
                }
                p.publisher = Arc::clone(publisher);
            }
            if let Some((user, command)) = self.launches.pairs.get(&p.key) {
                p.user = Arc::clone(user);
                p.command = Arc::clone(command);
            }
        }
    }
}

fn work(ctx: &egui::Context, requests: &Receiver<Request>, done: &Sender<Loaded>) {
    let mut cache: HashMap<String, Pair> = HashMap::new();
    while let Ok((kind, keys)) = requests.recv() {
        let pairs: Vec<(ProcKey, Pair)> = keys
            .into_iter()
            .filter_map(|key| {
                let pair = match kind {
                    Kind::Launch => details::launch(key)?,
                    Kind::Program => cache
                        .entry(sys::image_path(key)?)
                        .or_insert_with_key(|path| properties(path))
                        .clone(),
                };
                Some((key, pair))
            })
            .collect();
        if !pairs.is_empty() {
            if done.send((kind, pairs)).is_err() {
                return;
            }
            ctx.request_repaint();
        }
    }
}

/// «Описание файла» и «Организация» из свойств exe, на языке системы, если они там есть.
fn properties(path: &str) -> Pair {
    let Some(data) = version_info(path) else { return Pair::default() };
    let text = |name| field(&data, name).map(Arc::from).unwrap_or_default();
    (text("FileDescription"), text("CompanyName"))
}

fn version_info(path: &str) -> Option<Vec<u32>> {
    let path = wide(&sys::native_path(path));
    // SAFETY: путь завершён нулём, размер буфера назвала сама функция.
    unsafe {
        let size = GetFileVersionInfoSizeW(path.as_ptr(), null_mut());
        if size == 0 {
            return None;
        }
        // u32, чтобы буфер был выровнен.
        let mut data = vec![0u32; (size as usize).div_ceil(4)];
        if GetFileVersionInfoW(path.as_ptr(), 0, size, data.as_mut_ptr().cast()) == 0 {
            return None;
        }
        Some(data)
    }
}

fn field(data: &[u32], name: &str) -> Option<String> {
    let listed = query(data, "\\VarFileInfo\\Translation").map(|(at, bytes)| {
        // SAFETY: блок состоит из пар u16 и лежит внутри data; длина в байтах.
        let pairs = unsafe { std::slice::from_raw_parts(at.cast::<[u16; 2]>(), bytes as usize / 4) };
        pairs.to_vec()
    });
    // У части программ список языков неверный, поэтому пробуем и обычные сочетания.
    let usual = [[0x0409, 1200], [0x0409, 1252], [0x0409, 0]];
    listed.unwrap_or_default().into_iter().chain(usual).find_map(|[language, page]| {
        let block = format!("\\StringFileInfo\\{language:04X}{page:04X}\\{name}");
        let (at, length) = query(data, &block)?;
        // SAFETY: строка лежит внутри data, длина в символах.
        let text = unsafe { std::slice::from_raw_parts(at.cast::<u16>(), length as usize) };
        let text = text.split(|&c| c == 0).next().unwrap_or_default();
        let text = String::from_utf16_lossy(text);
        // Перевод строки сломал бы строку таблицы.
        let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
        (!text.is_empty()).then_some(text)
    })
}

fn query(data: &[u32], block: &str) -> Option<(*const c_void, u32)> {
    let (mut at, mut length) = (null_mut(), 0);
    let block = wide(block);
    // SAFETY: data заполнен GetFileVersionInfoW, имя блока завершено нулём.
    let ok = unsafe { VerQueryValueW(data.as_ptr().cast(), block.as_ptr(), &mut at, &mut length) };
    (ok != 0 && !at.is_null() && length > 0).then_some((at.cast_const(), length))
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain([0]).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_properties() {
        let windir = std::env::var("WINDIR").unwrap();
        let (explorer, publisher) = properties(&format!("{windir}\\explorer.exe"));
        assert!(!explorer.is_empty() && !explorer.ends_with(".exe"), "{explorer}");
        assert!(publisher.contains("Microsoft"), "{publisher}");
        assert_eq!(properties("C:\\нет такого файла.exe"), Pair::default());
        assert_eq!(properties(&format!("{windir}\\win.ini")), Pair::default());
    }

    #[test]
    fn names_real_processes_in_background() {
        let mut processes = sys::Collector::new().sample().unwrap().processes;
        let mut names = Names::start(egui::Context::default());
        let start = std::time::Instant::now();
        names.update(&processes, false);
        while !names.receive() {
            assert!(start.elapsed().as_secs() < 20, "названия не пришли");
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        let elapsed = start.elapsed();
        names.apply(&mut processes);
        let named = processes.iter().filter(|p| p.title != p.name).count();
        println!("названо {named} из {} за {elapsed:?}", processes.len());
        assert!(named > 0);
        assert!(processes.iter().any(|p| p.publisher.contains("Microsoft")));
        let me = |list: &[Process]| {
            let me = list.iter().find(|p| p.key.pid == std::process::id()).unwrap();
            (me.user.to_string(), me.command.to_string())
        };
        assert_eq!(me(&processes), Default::default(), "лишнее прочитано без просьбы");
        names.update(&processes, true);
        while !names.receive() {
            assert!(start.elapsed().as_secs() < 20, "сведения не пришли");
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        names.apply(&mut processes);
        let (user, command) = me(&processes);
        assert!(user.eq_ignore_ascii_case(&std::env::var("USERNAME").unwrap()));
        assert!(command.contains("taskman"), "{command}");

        names.update(&[], false);
        for known in [&names.programs, &names.launches] {
            assert!(known.pairs.is_empty() && known.requested.is_empty());
        }
    }
}
