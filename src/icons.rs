//! Значки программ: достаются из exe в фоне и только для строк, которые видны.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::ptr::null_mut;
use std::sync::Arc;
use std::sync::mpsc::{Receiver, Sender, channel};

use egui::{Color32, ColorImage, TextureHandle, TextureOptions};
use windows_sys::Win32::Graphics::Gdi::{
    BITMAPINFO, BITMAPINFOHEADER, DIB_RGB_COLORS, DeleteObject, GetDC, GetDIBits, HBITMAP,
    ReleaseDC,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    DestroyIcon, GetIconInfo, HICON, ICONINFO, PrivateExtractIconsW,
};

use crate::sys::{self, ProcKey};

/// Сторона значка в точках egui.
pub const SIZE: f32 = 16.0;
/// Обычный значок программы в imageres.dll.
const GENERIC: i32 = 11;

/// Чей значок нужен.
#[derive(Clone, PartialEq, Eq, Hash, Debug)]
pub enum IconId {
    Process(ProcKey),
    File(Arc<Path>),
}

struct Request {
    id: IconId,
    pixels: usize,
}

type Loaded = (IconId, TextureHandle);

#[derive(Default)]
pub struct Icons {
    worker: Option<(Sender<Request>, Receiver<Loaded>)>,
    /// `None` — значок уже запрошен, но ещё не готов.
    ready: HashMap<IconId, Option<TextureHandle>>,
    pixels: usize,
}

impl Icons {
    pub fn start(ctx: egui::Context) -> Self {
        let (request, requests) = channel();
        let (done, icons) = channel();
        std::thread::spawn(move || work(&ctx, &requests, &done));
        Self { worker: Some((request, icons)), ..Self::default() }
    }

    pub fn get(&self, id: &IconId) -> Option<&TextureHandle> {
        self.ready.get(id)?.as_ref()
    }

    pub fn is_requested(&self, id: &IconId) -> bool {
        self.ready.contains_key(id)
    }

    /// При другом масштабе экрана значки нужны другого размера.
    pub fn set_scale(&mut self, scale: f32) {
        let pixels = (SIZE * scale).round().max(1.0) as usize;
        if pixels != self.pixels {
            self.pixels = pixels;
            self.ready.clear();
        }
    }

    pub fn request(&mut self, ids: Vec<IconId>) {
        let Some((worker, _)) = &self.worker else { return };
        let pixels = self.pixels;
        for id in ids {
            if worker.send(Request { id: id.clone(), pixels }).is_ok() {
                self.ready.insert(id, None);
            }
        }
    }

    /// Для картинок в описании: у выдуманного процесса значок настоящей программы.
    #[cfg(test)]
    pub fn pretend(&mut self, ctx: &egui::Context, id: IconId, path: &str) {
        self.set_scale(1.0);
        let generic = format!("{}\\System32\\imageres.dll", std::env::var("WINDIR").unwrap());
        if let Some(image) = extract(path, 0, self.pixels).or_else(|| extract(&generic, GENERIC, self.pixels)) {
            self.ready.insert(id, Some(ctx.load_texture("icon", image, TextureOptions::NEAREST)));
        }
    }

    pub fn receive(&mut self) {
        if let Some((_, icons)) = &self.worker {
            for (id, icon) in icons.try_iter() {
                self.ready.insert(id, Some(icon));
            }
        }
    }

    pub fn forget_closed(&mut self, alive: impl Iterator<Item = ProcKey>) {
        if !self.ready.is_empty() {
            let alive: HashSet<ProcKey> = alive.collect();
            self.ready.retain(|id, _| match id {
                IconId::Process(key) => alive.contains(key),
                IconId::File(_) => true,
            });
        }
    }
}

fn work(ctx: &egui::Context, requests: &Receiver<Request>, done: &Sender<Loaded>) {
    let windir = std::env::var("WINDIR").unwrap_or_else(|_| "C:\\Windows".into());
    let generic_path = format!("{windir}\\System32\\imageres.dll");
    // Пустой путь — общий значок для процессов без своего.
    let mut cache: HashMap<(String, usize), TextureHandle> = HashMap::new();
    while let Ok(first) = requests.recv() {
        for Request { id, pixels } in std::iter::once(first).chain(requests.try_iter()) {
            let path = match &id {
                IconId::Process(key) => sys::image_path(*key).unwrap_or_default(),
                IconId::File(path) => path.display().to_string(),
            };
            let icon = cache
                .entry((path, pixels))
                .or_insert_with_key(|(path, _)| {
                    let image = (!path.is_empty())
                        .then(|| extract(path, 0, pixels))
                        .flatten()
                        .or_else(|| extract(&generic_path, GENERIC, pixels))
                        .unwrap_or_else(|| {
                            ColorImage::filled([pixels, pixels], Color32::TRANSPARENT)
                        });
                    ctx.load_texture("icon", image, TextureOptions::NEAREST)
                })
                .clone();
            if done.send((id, icon)).is_err() {
                return;
            }
        }
        ctx.request_repaint();
    }
}

/// Достаёт из файла значок нужного размера.
fn extract(path: &str, index: i32, pixels: usize) -> Option<ColorImage> {
    // Функция принимает путь только в буфере на MAX_PATH символов.
    let path = sys::native_path(path);
    let mut wide = [0u16; 260];
    let length = path.encode_utf16().count();
    if length >= wide.len() {
        return None;
    }
    for (to, from) in wide.iter_mut().zip(path.encode_utf16()) {
        *to = from;
    }
    let mut icon: HICON = null_mut();
    let side = pixels as i32;
    // SAFETY: путь завершён нулём, icon — место ровно под один значок.
    let count = unsafe {
        PrivateExtractIconsW(wide.as_ptr(), index, side, side, &mut icon, null_mut(), 1, 0)
    };
    if count == 0 || count == u32::MAX || icon.is_null() {
        return None;
    }
    let image = to_image(icon, pixels);
    // SAFETY: значок создан вызовом выше и больше не нужен.
    unsafe { DestroyIcon(icon) };
    image
}

fn to_image(icon: HICON, pixels: usize) -> Option<ColorImage> {
    let mut info = ICONINFO::default();
    // SAFETY: значок действителен, info — локальная переменная.
    if unsafe { GetIconInfo(icon, &mut info) } == 0 {
        return None;
    }
    let color = read_bitmap(info.hbmColor, pixels);
    let mask = read_bitmap(info.hbmMask, pixels);
    // SAFETY: GetIconInfo отдаёт копии картинок, освобождать их должны мы.
    unsafe {
        DeleteObject(info.hbmColor.cast());
        DeleteObject(info.hbmMask.cast());
    }
    let (color, mask) = (color?, mask?);
    // У старых значков прозрачность хранится только в маске: белое — прозрачно.
    let has_alpha = color.iter().any(|p| p >> 24 != 0);
    let image = color
        .iter()
        .zip(&mask)
        .map(|(p, m)| {
            let alpha = match has_alpha {
                true => (p >> 24) as u8,
                false if m & 0x00FF_FFFF == 0 => 255,
                false => 0,
            };
            Color32::from_rgba_unmultiplied((p >> 16) as u8, (p >> 8) as u8, *p as u8, alpha)
        })
        .collect();
    Some(ColorImage::new([pixels, pixels], image))
}

fn read_bitmap(bitmap: HBITMAP, pixels: usize) -> Option<Vec<u32>> {
    if bitmap.is_null() {
        return None;
    }
    let mut info = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: pixels as i32,
            biHeight: -(pixels as i32),
            biPlanes: 1,
            biBitCount: 32,
            ..Default::default()
        },
        ..Default::default()
    };
    let mut data = vec![0u32; pixels * pixels];
    // SAFETY: в буфере ровно pixels строк по pixels точек, как указано в info.
    let lines = unsafe {
        let dc = GetDC(null_mut());
        let lines = GetDIBits(
            dc,
            bitmap,
            0,
            pixels as u32,
            data.as_mut_ptr().cast(),
            &mut info,
            DIB_RGB_COLORS,
        );
        ReleaseDC(null_mut(), dc);
        lines
    };
    (lines as usize == pixels).then_some(data)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loads_in_background_and_reloads_for_new_scale() {
        let me = sys::Collector::new().sample().unwrap().processes;
        let key = me.iter().find(|p| p.key.pid == std::process::id()).unwrap().key;
        let id = IconId::Process(key);
        let mut icons = Icons::start(egui::Context::default());
        for (scale, side) in [(1.0, 16), (1.5, 24)] {
            icons.set_scale(scale);
            assert!(!icons.is_requested(&id));
            icons.request(vec![id.clone()]);
            assert!(icons.is_requested(&id));
            for _ in 0..200 {
                icons.receive();
                if icons.get(&id).is_some() {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            assert_eq!(icons.get(&id).unwrap().resolution(), [side, side]);
        }
        icons.forget_closed(std::iter::empty());
        assert!(!icons.is_requested(&id));
    }

    #[test]
    fn extracts_icons_of_requested_size() {
        let windir = std::env::var("WINDIR").unwrap();
        for (path, index) in [("explorer.exe", 0), ("System32\\imageres.dll", GENERIC)] {
            for side in [16, 24] {
                let image = extract(&format!("{windir}\\{path}"), index, side).unwrap();
                assert_eq!(image.resolution(), [side, side]);
                let visible = image.pixels().iter().filter(|p| p.a() > 0).count();
                assert!(visible > side * side / 4, "{path}: {visible}");
            }
        }
        assert!(extract("C:\\нет такого файла.exe", 0, 16).is_none());
        assert!(extract(&"x".repeat(300), 0, 16).is_none());
    }
}
