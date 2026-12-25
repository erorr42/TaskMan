//! Понятные названия программ («Google Chrome» вместо chrome.exe).
//! Берутся из свойств exe в фоне, чтобы не задерживать список.

use std::collections::{HashMap, HashSet};
use std::ffi::c_void;
use std::ptr::null_mut;
use std::sync::Arc;
use std::sync::mpsc::{Receiver, Sender, channel};

use windows_sys::Win32::Storage::FileSystem::{
    GetFileVersionInfoSizeW, GetFileVersionInfoW, VerQueryValueW,
};

use crate::sys::{self, ProcKey, Process};

type Loaded = Vec<(ProcKey, Arc<str>)>;

#[derive(Default)]
pub struct Names {
    worker: Option<(Sender<Vec<ProcKey>>, Receiver<Loaded>)>,
    requested: HashSet<ProcKey>,
    known: HashMap<ProcKey, Arc<str>>,
}

impl Names {
    pub fn start(ctx: egui::Context) -> Self {
        let (request, requests) = channel();
        let (done, names) = channel();
        std::thread::spawn(move || work(&ctx, &requests, &done));
        Self { worker: Some((request, names)), ..Self::default() }
    }

    /// Запрашивает названия новых процессов и забывает закрывшиеся.
    pub fn update(&mut self, processes: &[Process]) {
        let Some((worker, _)) = &self.worker else { return };
        let alive: HashSet<ProcKey> = processes.iter().map(|p| p.key).collect();
        self.known.retain(|key, _| alive.contains(key));
        let new: Vec<ProcKey> = alive.difference(&self.requested).copied().collect();
        self.requested = alive;
        if !new.is_empty() {
            let _ = worker.send(new);
        }
    }

    /// `true`, если пришли новые названия.
    pub fn receive(&mut self) -> bool {
        let Some((_, names)) = &self.worker else { return false };
        let before = self.known.len();
        self.known.extend(names.try_iter().flatten());
        self.known.len() != before
    }

    pub fn get(&self, key: ProcKey) -> Option<&Arc<str>> {
        self.known.get(&key)
    }

    pub fn apply(&self, processes: &mut [Process]) {
        for p in processes {
            if let Some(name) = self.known.get(&p.key) {
                p.title = Arc::clone(name);
            }
        }
    }
}

fn work(ctx: &egui::Context, requests: &Receiver<Vec<ProcKey>>, done: &Sender<Loaded>) {
    let mut cache: HashMap<String, Option<Arc<str>>> = HashMap::new();
    while let Ok(keys) = requests.recv() {
        let names: Loaded = keys
            .into_iter()
            .filter_map(|key| {
                let path = sys::image_path(key)?;
                let name = cache
                    .entry(path)
                    .or_insert_with_key(|path| description(path).map(Arc::from));
                Some((key, name.clone()?))
            })
            .collect();
        if !names.is_empty() {
            if done.send(names).is_err() {
                return;
            }
            ctx.request_repaint();
        }
    }
}

/// Поле «Описание файла» из свойств exe, на языке системы, если он там есть.
pub fn description(path: &str) -> Option<String> {
    let path = wide(&sys::native_path(path));
    // SAFETY: путь завершён нулём, размер буфера назвала сама функция.
    let data = unsafe {
        let size = GetFileVersionInfoSizeW(path.as_ptr(), null_mut());
        if size == 0 {
            return None;
        }
        // u32, чтобы буфер был выровнен.
        let mut data = vec![0u32; (size as usize).div_ceil(4)];
        if GetFileVersionInfoW(path.as_ptr(), 0, size, data.as_mut_ptr().cast()) == 0 {
            return None;
        }
        data
    };
    let listed = query(&data, "\\VarFileInfo\\Translation").map(|(at, bytes)| {
        // SAFETY: блок состоит из пар u16 и лежит внутри data; длина в байтах.
        let pairs = unsafe { std::slice::from_raw_parts(at.cast::<[u16; 2]>(), bytes as usize / 4) };
        pairs.to_vec()
    });
    // У части программ список языков неверный, поэтому пробуем и обычные сочетания.
    let usual = [[0x0409, 1200], [0x0409, 1252], [0x0409, 0]];
    listed.unwrap_or_default().into_iter().chain(usual).find_map(|[language, page]| {
        let block = format!("\\StringFileInfo\\{language:04X}{page:04X}\\FileDescription");
        let (at, length) = query(&data, &block)?;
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
    fn reads_description() {
        let windir = std::env::var("WINDIR").unwrap();
        let explorer = description(&format!("{windir}\\explorer.exe")).unwrap();
        assert!(!explorer.is_empty() && !explorer.ends_with(".exe"), "{explorer}");
        assert_eq!(description("C:\\нет такого файла.exe"), None);
        assert_eq!(description(&format!("{windir}\\win.ini")), None);
    }

    #[test]
    fn names_real_processes_in_background() {
        let mut processes = sys::Collector::new().sample().unwrap().processes;
        let mut names = Names::start(egui::Context::default());
        let start = std::time::Instant::now();
        names.update(&processes);
        while !names.receive() {
            assert!(start.elapsed().as_secs() < 20, "названия не пришли");
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        let elapsed = start.elapsed();
        names.apply(&mut processes);
        let named = processes.iter().filter(|p| p.title != p.name).count();
        println!("названо {named} из {} за {elapsed:?}", processes.len());
        assert!(named > 0);
        names.update(&[]);
        assert!(names.known.is_empty() && names.requested.is_empty());
    }
}
