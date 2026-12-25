//! Мини-окно поверх остальных: кадры в секунду, загрузка процессора, памяти, видеокарты и другое.
//!
//! Никогда не забирает фокус, поэтому игре не мешает. Его можно перетащить мышью, а можно
//! сделать так, чтобы щелчки проходили сквозь него.
//! Поверх игры в настоящем полноэкранном режиме Windows чужие окна не показывает.

use std::cell::OnceCell;
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, SIZE, WPARAM};
use windows_sys::Win32::Graphics::Gdi::{
    AC_SRC_ALPHA, AC_SRC_OVER, ANTIALIASED_QUALITY, BITMAPINFO, BITMAPINFOHEADER, BLENDFUNCTION,
    CreateCompatibleDC, CreateDIBSection, CreateFontIndirectW, DIB_RGB_COLORS, DeleteDC,
    DeleteObject, FW_SEMIBOLD, GdiFlush, GetMonitorInfoW, GetTextExtentPoint32W, HDC, LOGFONTW,
    MONITOR_DEFAULTTONULL, MONITOR_DEFAULTTOPRIMARY, MONITORINFO, MonitorFromPoint, SelectObject,
    SetBkMode, SetTextColor, TRANSPARENT, TextOutW,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::HiDpi::GetDpiForWindow;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyMenu, DispatchMessageW,
    GWL_EXSTYLE, GetCursorPos, GetMessageW, GetWindowLongW, GetWindowRect, HTCAPTION, HWND_TOPMOST, MA_NOACTIVATE, MF_STRING,
    MSG, PostMessageW, RegisterClassW, SC_RESTORE, SW_HIDE, SW_SHOWNOACTIVATE, SWP_NOACTIVATE,
    SWP_NOSIZE, SetForegroundWindow, SetWindowLongW, SetWindowPos, ShowWindow, TPM_NONOTIFY, TPM_RETURNCMD,
    TPM_RIGHTBUTTON, TrackPopupMenu, ULW_ALPHA, UpdateLayeredWindow, WM_APP, WM_CLOSE,
    WM_DISPLAYCHANGE, WM_EXITSIZEMOVE, WM_MOUSEACTIVATE, WM_NCHITTEST, WM_NCLBUTTONDBLCLK,
    WM_NCRBUTTONUP, WM_NULL, WM_SYSCOMMAND, WNDCLASSW, WS_EX_LAYERED, WS_EX_NOACTIVATE,
    WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT,
    WS_POPUP,
};

use crate::graphs::{clock, mem_percent, speed};
use crate::lang::{Text, tr};
use crate::load::{Gpu, Net};
use crate::sys::Snapshot;

pub const TITLE: Text = Text("Мини-окно", "Mini window");

/// Пришли новые цифры, либо окно включили или выключили.
const UPDATE: u32 = WM_APP + 1;

const OPEN: usize = 1;
const HIDE: usize = 2;

const BACK: [u32; 3] = [20, 24, 32];
const LABEL: [u32; 3] = [165, 172, 184];
const VALUE: [u32; 3] = [255, 255, 255];
const HIGH: [u32; 3] = [255, 120, 100];

/// Что можно показать, в том же порядке, что и на полоске.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Item {
    Fps,
    Cpu,
    CpuClock,
    Memory,
    Gpu,
    GpuTemperature,
    GpuClock,
    Disk,
    Net,
}

/// Название для настроек и для файла с ними.
pub const ITEMS: [(Item, Text, &str); 9] = [
    (Item::Fps, Text("Кадры в секунду (FPS)", "Frames per second (FPS)"), "fps"),
    (Item::Cpu, Text("Процессор", "Processor"), "cpu"),
    (Item::CpuClock, Text("Частота процессора", "Processor clock"), "cpu_clock"),
    (Item::Memory, Text("Память", "Memory"), "memory"),
    (Item::Gpu, Text("Видеокарта", "Graphics"), "gpu"),
    (Item::GpuTemperature, Text("Температура видеокарты", "Graphics temperature"), "gpu_temperature"),
    (Item::GpuClock, Text("Частота видеокарты", "Graphics clock"), "gpu_clock"),
    (Item::Disk, Text("Диск", "Disk"), "disk"),
    (Item::Net, Text("Сеть", "Network"), "net"),
];

pub const SIZES: [(u32, Text); 4] = [
    (85, Text("Мелкий", "Small")),
    (100, Text("Обычный", "Normal")),
    (135, Text("Крупный", "Large")),
    (180, Text("Огромный", "Huge")),
];

/// Прозрачнее нельзя: на светлом фоне белые цифры пропали бы.
pub const MAX_TRANSPARENCY: u32 = 80;

/// Как выглядит полоска.
#[derive(Clone, PartialEq, Debug)]
pub struct Look {
    pub items: Vec<Item>,
    /// Размер в процентах, один из `SIZES`.
    pub size: u32,
    /// Прозрачность фона в процентах.
    pub transparency: u32,
    /// Щелчки достаются тому, что под полоской.
    pub pass_clicks: bool,
}

impl Default for Look {
    fn default() -> Self {
        let items = vec![Item::Cpu, Item::Memory, Item::Gpu, Item::GpuTemperature];
        Self { items, size: 100, transparency: 20, pass_clicks: false }
    }
}

/// Последние показания; `None` — данных нет.
#[derive(Clone, Default)]
struct Readings {
    fps: Option<f32>,
    cpu: f32,
    cpu_clock: Option<f64>,
    memory: f32,
    gpu: Option<Gpu>,
    disk: Option<f32>,
    net: Option<Net>,
}

#[derive(Clone, PartialEq, Debug)]
struct Figure {
    label: &'static str,
    value: String,
    /// Самое длинное значение: место под него занято всегда, чтобы полоска не дёргалась.
    widest: &'static str,
    high: bool,
}

/// Общее у окна программы, фонового потока, значка и самого мини-окна.
#[derive(Default)]
pub struct Overlay {
    on: AtomicBool,
    /// Левый верхний угол на экране, если окно уже передвигали.
    place: Mutex<Option<[i32; 2]>>,
    readings: Mutex<Readings>,
    look: Mutex<Look>,
    /// Главное окно программы; 0, пока его нет.
    main: AtomicIsize,
    started: AtomicBool,
    /// Само мини-окно; 0, пока его нет.
    window: AtomicIsize,
}

impl Overlay {
    pub fn is_on(&self) -> bool {
        self.on.load(Ordering::Relaxed)
    }

    pub fn set(self: &Arc<Self>, on: bool) {
        self.on.store(on, Ordering::Relaxed);
        self.refresh();
    }

    pub fn place(&self) -> Option<[i32; 2]> {
        *lock(&self.place)
    }

    pub fn set_place(&self, place: Option<[i32; 2]>) {
        *lock(&self.place) = place;
    }

    pub fn look(&self) -> Look {
        lock(&self.look).clone()
    }

    pub fn set_look(self: &Arc<Self>, look: Look) {
        *lock(&self.look) = look;
        if self.is_on() {
            self.refresh();
        }
    }

    pub fn wants_fps(&self) -> bool {
        self.is_on() && lock(&self.look).items.contains(&Item::Fps)
    }

    pub fn update(self: &Arc<Self>, snapshot: &Snapshot, fps: Option<f32>, main: isize) {
        self.main.store(main, Ordering::Relaxed);
        *lock(&self.readings) = readings(snapshot, fps);
        if self.is_on() {
            self.refresh();
        }
    }

    /// Окно создаётся при первом включении: пока оно не нужно, оно ничего не стоит.
    fn refresh(self: &Arc<Self>) {
        let window = self.window.load(Ordering::Relaxed);
        if window != 0 {
            // SAFETY: сообщение без указателей; окно живёт до конца программы.
            unsafe { PostMessageW(window as HWND, UPDATE, 0, 0) };
        } else if self.is_on()
            && self.main.load(Ordering::Relaxed) != 0
            && !self.started.swap(true, Ordering::Relaxed)
        {
            let overlay = Arc::clone(self);
            std::thread::spawn(move || run(overlay));
        }
    }
}

fn lock<T>(value: &Mutex<T>) -> MutexGuard<'_, T> {
    value.lock().unwrap_or_else(PoisonError::into_inner)
}

fn readings(s: &Snapshot, fps: Option<f32>) -> Readings {
    Readings {
        fps,
        cpu: s.cpu,
        cpu_clock: s.load.cpu_clock,
        memory: mem_percent(s),
        gpu: s.load.gpu,
        disk: s.load.disk.map(|d| d.busy),
        net: s.load.net,
    }
}

fn figures(r: &Readings, items: &[Item]) -> Vec<Figure> {
    let mut list: Vec<Figure> = Vec::new();
    for item in ITEMS.iter().map(|i| i.0).filter(|i| items.contains(i)) {
        let label = match item {
            Item::Fps => "FPS",
            Item::Cpu | Item::CpuClock => tr("ЦП", "CPU"),
            Item::Memory => tr("Память", "Memory"),
            Item::Gpu | Item::GpuTemperature | Item::GpuClock => "GPU",
            Item::Disk => tr("Диск", "Disk"),
            Item::Net => "↓",
        };
        let percent = |v: f32| (format!("{v:.0}%"), "100%", v >= 90.0);
        let hertz = |v: f64| (clock(v), tr("9.9 ГГц", "9.9 GHz"), false);
        let widest = tr("1023 КБ/с", "1023 KB/s");
        let shown = match item {
            // Место занято всегда: иначе непонятно, почему кадров не видно.
            Item::Fps => Some((r.fps.map_or("–".into(), |v| format!("{v:.0}")), "999", false)),
            Item::Cpu => Some(percent(r.cpu)),
            Item::CpuClock => r.cpu_clock.map(hertz),
            Item::Memory => Some(percent(r.memory)),
            Item::Gpu => r.gpu.map(|g| percent(g.busy)),
            Item::GpuTemperature => r.gpu.and_then(|g| g.temperature).map(|t| {
                (format!("{t:.0} °C"), "100 °C", t >= 85.0)
            }),
            Item::GpuClock => r.gpu.and_then(|g| g.clock).map(hertz),
            Item::Disk => r.disk.map(percent),
            Item::Net => r.net.map(|n| (speed(n.down), widest, false)),
        };
        let Some((value, widest, high)) = shown else { continue };
        // Числа об одном и том же стоят рядом под общей подписью.
        let repeated = list.iter().any(|f| f.label == label);
        let label = if repeated { "" } else { label };
        list.push(Figure { label, value, widest, high });
        if let (Item::Net, Some(net)) = (item, r.net) {
            list.push(Figure { label: "↑", value: speed(net.up), widest, high: false });
        }
    }
    list
}

thread_local! {
    static STATE: OnceCell<Arc<Overlay>> = const { OnceCell::new() };
}

fn run(overlay: Arc<Overlay>) {
    let class = wide("taskman-overlay");
    STATE.with(|state| {
        let _ = state.set(Arc::clone(&overlay));
    });
    // SAFETY: строки живы на время вызовов, обработчик имеет нужную сигнатуру,
    // его состояние заполнено выше и принадлежит этому же потоку.
    unsafe {
        let instance = GetModuleHandleW(null());
        RegisterClassW(&WNDCLASSW {
            lpfnWndProc: Some(handle),
            hInstance: instance,
            lpszClassName: class.as_ptr(),
            ..Default::default()
        });
        let window = CreateWindowExW(
            WS_EX_LAYERED | WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
            class.as_ptr(),
            null(),
            WS_POPUP,
            0,
            0,
            0,
            0,
            null_mut(),
            null_mut(),
            instance,
            null(),
        );
        if window.is_null() {
            return;
        }
        overlay.window.store(window as isize, Ordering::Relaxed);
        // Не через очередь: выключить могли, пока окно создавалось.
        overlay.show(window);
        let mut message = MSG::default();
        while GetMessageW(&mut message, null_mut(), 0, 0) > 0 {
            DispatchMessageW(&message);
        }
    }
}

unsafe extern "system" fn handle(window: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    let Some(overlay) = STATE.with(|state| state.get().cloned()) else {
        // SAFETY: передаём сообщение как есть.
        return unsafe { DefWindowProcW(window, msg, w, l) };
    };
    match msg {
        UPDATE | WM_DISPLAYCHANGE => overlay.show(window),
        // Windows сама таскает окно за «заголовок», а у нас это всё окно.
        WM_NCHITTEST => return HTCAPTION as LRESULT,
        WM_MOUSEACTIVATE => return MA_NOACTIVATE as LRESULT,
        WM_EXITSIZEMOVE => overlay.set_place(Some(corner(window))),
        WM_NCLBUTTONDBLCLK => overlay.open_main(),
        WM_NCRBUTTONUP => overlay.menu(window),
        WM_CLOSE => overlay.set(false),
        // SAFETY: передаём сообщение как есть.
        _ => return unsafe { DefWindowProcW(window, msg, w, l) },
    }
    0
}

impl Overlay {
    fn show(&self, window: HWND) {
        if !self.is_on() {
            // SAFETY: окно принадлежит этому потоку.
            unsafe { ShowWindow(window, SW_HIDE) };
            return;
        }
        // SAFETY: как выше. Ноль означает ошибку.
        let dpi = match unsafe { GetDpiForWindow(window) } {
            0 => 96,
            dpi => dpi,
        };
        let look = self.look();
        let figures = figures(&lock(&self.readings), &look.items);
        let scale = dpi as f32 / 96.0 * look.size as f32 / 100.0;
        let picture = draw(&figures, scale, look.transparency);
        let size = [picture.width as i32, picture.height as i32];
        let [x, y] = fit(self.place(), size);
        // SAFETY: окно принадлежит этому потоку.
        unsafe {
            if figures.is_empty() {
                ShowWindow(window, SW_HIDE);
                return;
            }
            let style = GetWindowLongW(window, GWL_EXSTYLE);
            let through = WS_EX_TRANSPARENT as i32;
            let wanted = if look.pass_clicks { style | through } else { style & !through };
            if wanted != style {
                SetWindowLongW(window, GWL_EXSTYLE, wanted);
            }
            present(window, &picture);
            // Игра могла встать выше, поэтому место наверху занимаем каждый раз.
            SetWindowPos(window, HWND_TOPMOST, x, y, 0, 0, SWP_NOSIZE | SWP_NOACTIVATE);
            ShowWindow(window, SW_SHOWNOACTIVATE);
        }
    }

    fn open_main(&self) {
        // SAFETY: те же сообщения присылает панель задач; дескриптор может быть любым.
        unsafe {
            let main = self.main.load(Ordering::Relaxed) as HWND;
            PostMessageW(main, WM_SYSCOMMAND, SC_RESTORE as usize, 0);
            if !cfg!(test) {
                SetForegroundWindow(main);
            }
        }
    }

    fn menu(self: &Arc<Self>, window: HWND) {
        // SAFETY: меню создаётся и удаляется здесь же, строки живы до его закрытия.
        let chosen = unsafe {
            let menu = CreatePopupMenu();
            let open = wide(tr("Открыть TaskMan", "Open TaskMan"));
            let hide = wide(tr("Убрать мини-окно", "Hide the mini window"));
            AppendMenuW(menu, MF_STRING, OPEN, open.as_ptr());
            AppendMenuW(menu, MF_STRING, HIDE, hide.as_ptr());
            let mut at = POINT::default();
            GetCursorPos(&mut at);
            // Иначе меню не закроется от щелчка мимо него.
            SetForegroundWindow(window);
            let flags = TPM_RETURNCMD | TPM_NONOTIFY | TPM_RIGHTBUTTON;
            let chosen = TrackPopupMenu(menu, flags, at.x, at.y, 0, window, null::<RECT>());
            PostMessageW(window, WM_NULL, 0, 0);
            DestroyMenu(menu);
            chosen as usize
        };
        match chosen {
            OPEN => self.open_main(),
            HIDE => self.set(false),
            _ => {}
        }
    }
}

fn corner(window: HWND) -> [i32; 2] {
    let mut rect = RECT::default();
    // SAFETY: указатель ведёт на локальную переменную.
    unsafe { GetWindowRect(window, &mut rect) };
    [rect.left, rect.top]
}

/// Прежнее место, если оно ещё на экране; иначе верх главного экрана посередине.
fn fit(place: Option<[i32; 2]>, [width, height]: [i32; 2]) -> [i32; 2] {
    let mut info = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
    // SAFETY: размер структуры заполнен, как требует функция.
    unsafe {
        if let Some([x, y]) = place {
            let middle = POINT { x: x + width / 2, y: y + height / 2 };
            if !MonitorFromPoint(middle, MONITOR_DEFAULTTONULL).is_null() {
                return [x, y];
            }
        }
        let monitor = MonitorFromPoint(POINT::default(), MONITOR_DEFAULTTOPRIMARY);
        GetMonitorInfoW(monitor, &mut info);
    }
    let work = info.rcWork;
    [(work.left + work.right - width) / 2, work.top + 8]
}

struct Picture {
    width: usize,
    height: usize,
    /// 0xAARRGGBB, цвет уже умножен на непрозрачность.
    pixels: Vec<u32>,
}

fn draw(figures: &[Figure], scale: f32, transparency: u32) -> Picture {
    let back_alpha = 255 * (100 - transparency.min(MAX_TRANSPARENCY)) / 100;
    let px = |v: f32| (v * scale).round() as i32;
    let (margin, gap, space) = (px(10.0), px(14.0), px(5.0));
    let height = px(26.0).max(1);
    // SAFETY: контекст и шрифт создаются и удаляются здесь же.
    unsafe {
        let dc = CreateCompatibleDC(null_mut());
        let mut font = LOGFONTW {
            lfHeight: -px(14.0),
            lfWeight: FW_SEMIBOLD as i32,
            lfQuality: ANTIALIASED_QUALITY,
            ..Default::default()
        };
        for (to, from) in font.lfFaceName.iter_mut().zip("Segoe UI".encode_utf16()) {
            *to = from;
        }
        let font = CreateFontIndirectW(&font);
        let old = SelectObject(dc, font.cast());

        // Надпись, её место и цвет.
        let mut texts: Vec<(&str, i32, [u32; 3])> = Vec::new();
        let mut x = margin;
        for (i, figure) in figures.iter().enumerate() {
            if i > 0 {
                // Температура без подписи стоит ближе к своей видеокарте.
                x += if figure.label.is_empty() { gap / 2 } else { gap };
            }
            if !figure.label.is_empty() {
                texts.push((figure.label, x, LABEL));
                x += measure(dc, figure.label).cx + space;
            }
            texts.push((&figure.value, x, if figure.high { HIGH } else { VALUE }));
            x += measure(dc, figure.widest).cx;
        }
        let width = x + margin;
        let y = (height - measure(dc, "0").cy) / 2;
        let ink = text_mask(dc, &texts, y, width, height);
        SelectObject(dc, old);
        DeleteObject(font.cast());
        DeleteDC(dc);

        let radius = 7.0 * scale;
        let pixels = ink.iter().enumerate().map(|(i, ink)| {
            let (x, y) = (i as i32 % width, i as i32 / width);
            let color = texts.iter().rev().find(|t| t.1 <= x).map_or(VALUE, |t| t.2);
            let shape = rounded(x, y, width, height, radius);
            blend(ink & 0xFF, color, back_alpha, shape)
        });
        Picture { width: width as usize, height: height as usize, pixels: pixels.collect() }
    }
}

/// Белые буквы на чёрном: яркость точки показывает, насколько она закрыта буквой.
///
/// # Safety
/// `dc` — действующий контекст с выбранным шрифтом.
unsafe fn text_mask(dc: HDC, texts: &[(&str, i32, [u32; 3])], y: i32, width: i32, height: i32) -> Vec<u32> {
    let count = (width * height) as usize;
    let mut bits = null_mut();
    // SAFETY: картинка ровно width на height точек, она удаляется здесь же.
    unsafe {
        let info = bitmap_info(width, height);
        let bitmap = CreateDIBSection(dc, &info, DIB_RGB_COLORS, &mut bits, null_mut(), 0);
        if bitmap.is_null() {
            return vec![0; count];
        }
        let old = SelectObject(dc, bitmap.cast());
        SetBkMode(dc, TRANSPARENT as i32);
        SetTextColor(dc, 0x00FF_FFFF);
        for (text, x, _) in texts {
            let text: Vec<u16> = text.encode_utf16().collect();
            TextOutW(dc, *x, y, text.as_ptr(), text.len() as i32);
        }
        GdiFlush();
        let pixels = std::slice::from_raw_parts(bits.cast::<u32>(), count).to_vec();
        SelectObject(dc, old);
        DeleteObject(bitmap.cast());
        pixels
    }
}

/// # Safety
/// `dc` — действующий контекст рисования.
unsafe fn measure(dc: HDC, text: &str) -> SIZE {
    let text: Vec<u16> = text.encode_utf16().collect();
    let mut size = SIZE::default();
    // SAFETY: длина строки настоящая.
    unsafe { GetTextExtentPoint32W(dc, text.as_ptr(), text.len() as i32, &mut size) };
    size
}

/// Насколько точка внутри прямоугольника со скруглёнными углами, 0..1.
fn rounded(x: i32, y: i32, width: i32, height: i32, radius: f32) -> f32 {
    let from_edge = |at: i32, size: i32| {
        let at = at as f32 + 0.5;
        (radius - at.min(size as f32 - at)).max(0.0)
    };
    let (dx, dy) = (from_edge(x, width), from_edge(y, height));
    (radius + 0.5 - dx.hypot(dy)).clamp(0.0, 1.0)
}

fn blend(ink: u32, color: [u32; 3], back_alpha: u32, shape: f32) -> u32 {
    let shape = (shape * 255.0).round() as u32;
    let mix = |over: u32, under: u32| (over * ink + under * (255 - ink)) / 255;
    let alpha = mix(255, back_alpha) * shape / 255;
    let part = |i: usize| mix(color[i], BACK[i] * back_alpha / 255) * shape / 255;
    alpha << 24 | part(0) << 16 | part(1) << 8 | part(2)
}

/// # Safety
/// `window` — окно со свойством WS_EX_LAYERED.
unsafe fn present(window: HWND, picture: &Picture) {
    let (width, height) = (picture.width as i32, picture.height as i32);
    let info = bitmap_info(width, height);
    // SAFETY: в картинке ровно width * height точек; всё созданное удаляется здесь же.
    unsafe {
        let dc = CreateCompatibleDC(null_mut());
        let mut bits = null_mut();
        let bitmap = CreateDIBSection(dc, &info, DIB_RGB_COLORS, &mut bits, null_mut(), 0);
        if !bitmap.is_null() {
            let pixels = &picture.pixels;
            bits.cast::<u32>().copy_from_nonoverlapping(pixels.as_ptr(), pixels.len());
            let old = SelectObject(dc, bitmap.cast());
            let blend = BLENDFUNCTION {
                BlendOp: AC_SRC_OVER as u8,
                SourceConstantAlpha: 255,
                AlphaFormat: AC_SRC_ALPHA as u8,
                ..Default::default()
            };
            let (size, from) = (SIZE { cx: width, cy: height }, POINT::default());
            UpdateLayeredWindow(window, null_mut(), null(), &size, dc, &from, 0, &blend, ULW_ALPHA);
            SelectObject(dc, old);
            DeleteObject(bitmap.cast());
        }
        DeleteDC(dc);
    }
}

fn bitmap_info(width: i32, height: i32) -> BITMAPINFO {
    BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: width,
            // Минус: строки идут сверху вниз.
            biHeight: -height,
            biPlanes: 1,
            biBitCount: 32,
            ..Default::default()
        },
        ..Default::default()
    }
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain([0]).collect()
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::load::{Gpu, Load};
    use std::time::{Duration, Instant};
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GWL_EXSTYLE, GetForegroundWindow, GetWindowLongW, IsWindowVisible, SendMessageW,
    };

    fn snapshot(cpu: f32, temperature: Option<f32>) -> Snapshot {
        let gpu = Some(Gpu { busy: 18.0, temperature, ..Default::default() });
        let load = Load { gpu, ..Default::default() };
        Snapshot { cpu, mem_used: 41, mem_total: 100, load, ..Default::default() }
    }

    fn usual(s: &Snapshot) -> Vec<Figure> {
        figures(&readings(s, None), &Look::default().items)
    }

    /// Всё, что можно показать.
    pub fn full_picture(scale: f32, transparency: u32) -> (usize, usize, Vec<u32>) {
        let r = Readings {
            fps: Some(143.6),
            cpu: 23.0,
            cpu_clock: Some(4.1e9),
            memory: 41.0,
            gpu: Some(Gpu { busy: 97.0, temperature: Some(57.0), clock: Some(2.6e9), ..Default::default() }),
            disk: Some(5.0),
            net: Some(Net { down: 3.4e6, up: 1.5e5 }),
        };
        let p = draw(&figures(&r, &ITEMS.map(|i| i.0)), scale, transparency);
        (p.width, p.height, p.pixels)
    }

    pub fn picture(cpu: f32, scale: f32) -> (usize, usize, Vec<u32>) {
        let p = draw(&usual(&snapshot(cpu, Some(57.0))), scale, 20);
        (p.width, p.height, p.pixels)
    }

    #[test]
    fn shows_figures_and_warns_about_high_ones() {
        let texts = |s: &Snapshot| -> Vec<(String, bool)> {
            usual(s).into_iter().map(|f| (format!("{} {}", f.label, f.value), f.high)).collect()
        };
        let expected = [("ЦП 95%", true), ("Память 41%", false), ("GPU 18%", false), (" 57 °C", false)];
        assert_eq!(texts(&snapshot(95.0, Some(57.0))), expected.map(|(t, high)| (t.to_owned(), high)));
        assert_eq!(usual(&snapshot(1.0, None)).len(), 3);
        assert_eq!(usual(&Snapshot::default()).len(), 2);
        assert!(usual(&snapshot(1.0, Some(90.0)))[3].high);
    }

    #[test]
    fn shows_only_chosen_figures() {
        let texts = |r: &Readings, items: &[Item]| -> Vec<String> {
            figures(r, items).into_iter().map(|f| format!("{} {}", f.label, f.value)).collect()
        };
        let mut r = readings(&snapshot(20.0, Some(57.0)), Some(143.6));
        r.cpu_clock = Some(4.1e9);
        r.net = Some(Net { down: 2_097_152.0, up: 1024.0 });
        // Порядок всегда один, а частота без загрузки всё равно подписана.
        assert_eq!(texts(&r, &[Item::GpuTemperature, Item::Fps, Item::CpuClock]), ["FPS 144", "ЦП 4.1 ГГц", "GPU 57 °C"]);
        assert_eq!(texts(&r, &[Item::Cpu, Item::CpuClock, Item::Net]), ["ЦП 20%", " 4.1 ГГц", "↓ 2.0 МБ/с", "↑ 1 КБ/с"]);
        r.fps = None;
        assert_eq!(texts(&r, &[Item::Fps, Item::Disk]), ["FPS –"]);
        assert!(texts(&r, &[]).is_empty());
    }

    #[test]
    fn picture_keeps_its_size_and_has_text() {
        for scale in [1.0, 1.25, 2.0] {
            let (width, height, pixels) = picture(5.0, scale);
            assert_eq!(pixels.len(), width * height);
            assert_eq!(picture(100.0, scale).0, width, "полоска дёргается");
            assert_eq!(pixels[0] >> 24, 0, "угол не скруглён");
            assert!(full_picture(scale, MAX_TRANSPARENCY).0 > width);
            assert!(pixels.iter().filter(|p| **p == 0xFFFF_FFFF).count() > 20);
            // Цвет не ярче непрозрачности: иначе Windows покажет его неверно.
            assert!(pixels.iter().all(|p| [16, 8, 0].iter().all(|s| (p >> s & 0xFF) <= p >> 24)));
        }
    }

    #[test]
    fn lost_place_returns_to_screen() {
        let size = [300, 26];
        let usual = fit(None, size);
        assert_eq!(fit(Some([-90_000, 50]), size), usual);
        assert_eq!(fit(Some(usual), size), usual);
    }

    /// Настоящее мини-окно. Показано на долю секунды и далеко за краем экрана не бывает,
    /// поэтому проверяется то, что важно игре: оно не забирает фокус и выключается сразу.
    #[test]
    fn turns_on_and_off_without_taking_focus() {
        let overlay = Arc::new(Overlay::default());
        overlay.set(true);
        assert!(!overlay.started.load(Ordering::Relaxed), "главного окна ещё нет");
        overlay.update(&snapshot(20.0, Some(57.0)), None, 1);
        let wait = |expected: bool| {
            let start = Instant::now();
            loop {
                let window = overlay.window.load(Ordering::Relaxed) as HWND;
                // SAFETY: функция допускает любой дескриптор.
                if (unsafe { IsWindowVisible(window) } != 0) == expected {
                    return window;
                }
                assert!(start.elapsed().as_secs() < 5, "не дождались: {expected}");
                std::thread::sleep(Duration::from_millis(5));
            }
        };
        let window = wait(true);
        // SAFETY: окно живо до конца программы, сообщения без указателей.
        unsafe {
            assert_ne!(GetForegroundWindow(), window);
            let style = GetWindowLongW(window, GWL_EXSTYLE) as u32;
            assert_eq!(style & WS_EX_TOPMOST, WS_EX_TOPMOST);
            assert_eq!(SendMessageW(window, WM_MOUSEACTIVATE, 0, 0), MA_NOACTIVATE as LRESULT);
            assert_eq!(SendMessageW(window, WM_NCHITTEST, 0, 0), HTCAPTION as LRESULT);
            // Конец перетаскивания запоминает место.
            SendMessageW(window, WM_EXITSIZEMOVE, 0, 0);
        }
        assert_eq!(overlay.place(), Some(corner(window)));
        overlay.set(false);
        wait(false);
        // Выключенное окно новые цифры не возвращают.
        overlay.update(&snapshot(30.0, None), None, 1);
        std::thread::sleep(Duration::from_millis(50));
        wait(false);
        overlay.set(true);
        assert_eq!(wait(true), window);
        // Щелчки проходят насквозь, и это можно вернуть. Полоска крупнее, но та же.
        assert!(!overlay.wants_fps());
        for pass_clicks in [true, false] {
            let items = vec![Item::Fps, Item::Memory];
            overlay.set_look(Look { items, size: 180, pass_clicks, ..Look::default() });
            // SAFETY: ждём, пока окно обработает уже отправленное ему сообщение.
            let style = unsafe {
                SendMessageW(window, WM_NULL, 0, 0);
                SendMessageW(window, UPDATE, 0, 0);
                GetWindowLongW(window, GWL_EXSTYLE) as u32
            };
            assert_eq!(style & WS_EX_TRANSPARENT != 0, pass_clicks);
            assert!(overlay.wants_fps());
        }
        overlay.set_look(Look { items: vec![], ..Look::default() });
        wait(false);
        overlay.set(false);
        wait(false);
    }
}
