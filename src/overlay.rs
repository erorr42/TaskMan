//! Мини-окно поверх остальных: загрузка процессора, памяти и видеокарты.
//!
//! Никогда не забирает фокус, поэтому игре не мешает. Его можно перетащить мышью.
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
    GetCursorPos, GetMessageW, GetWindowRect, HTCAPTION, HWND_TOPMOST, MA_NOACTIVATE, MF_STRING,
    MSG, PostMessageW, RegisterClassW, SC_RESTORE, SW_HIDE, SW_SHOWNOACTIVATE, SWP_NOACTIVATE,
    SWP_NOSIZE, SetForegroundWindow, SetWindowPos, ShowWindow, TPM_NONOTIFY, TPM_RETURNCMD,
    TPM_RIGHTBUTTON, TrackPopupMenu, ULW_ALPHA, UpdateLayeredWindow, WM_APP, WM_CLOSE,
    WM_DISPLAYCHANGE, WM_EXITSIZEMOVE, WM_MOUSEACTIVATE, WM_NCHITTEST, WM_NCLBUTTONDBLCLK,
    WM_NCRBUTTONUP, WM_NULL, WM_SYSCOMMAND, WNDCLASSW, WS_EX_LAYERED, WS_EX_NOACTIVATE,
    WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
};

use crate::graphs::mem_percent;
use crate::lang::{Text, tr};
use crate::sys::Snapshot;

pub const TITLE: Text = Text("Мини-окно", "Mini window");

/// Пришли новые цифры, либо окно включили или выключили.
const UPDATE: u32 = WM_APP + 1;

const OPEN: usize = 1;
const HIDE: usize = 2;

const BACK: [u32; 3] = [20, 24, 32];
/// Непрозрачность фона, 0..255: игра немного просвечивает.
const BACK_ALPHA: u32 = 205;
const LABEL: [u32; 3] = [165, 172, 184];
const VALUE: [u32; 3] = [255, 255, 255];
const HIGH: [u32; 3] = [255, 120, 100];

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
    figures: Mutex<Vec<Figure>>,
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

    pub fn update(self: &Arc<Self>, snapshot: &Snapshot, main: isize) {
        self.main.store(main, Ordering::Relaxed);
        *lock(&self.figures) = figures(snapshot);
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

fn figures(s: &Snapshot) -> Vec<Figure> {
    let percent = |label, value: f32| Figure {
        label,
        value: format!("{value:.0}%"),
        widest: "100%",
        high: value >= 90.0,
    };
    let mut list =
        vec![percent(tr("ЦП", "CPU"), s.cpu), percent(tr("Память", "Memory"), mem_percent(s))];
    if let Some(gpu) = s.load.gpu {
        list.push(percent("GPU", gpu.busy));
        if let Some(degrees) = gpu.temperature {
            let value = format!("{degrees:.0} °C");
            list.push(Figure { label: "", value, widest: "100 °C", high: degrees >= 85.0 });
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
        let picture = draw(&lock(&self.figures), dpi as f32 / 96.0);
        let size = [picture.width as i32, picture.height as i32];
        let [x, y] = fit(self.place(), size);
        // SAFETY: окно принадлежит этому потоку.
        unsafe {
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

fn draw(figures: &[Figure], scale: f32) -> Picture {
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
            blend(ink & 0xFF, color, shape)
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

fn blend(ink: u32, color: [u32; 3], shape: f32) -> u32 {
    let shape = (shape * 255.0).round() as u32;
    let mix = |over: u32, under: u32| (over * ink + under * (255 - ink)) / 255;
    let alpha = mix(255, BACK_ALPHA) * shape / 255;
    let part = |i: usize| mix(color[i], BACK[i] * BACK_ALPHA / 255) * shape / 255;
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

    pub fn picture(cpu: f32, scale: f32) -> (usize, usize, Vec<u32>) {
        let p = draw(&figures(&snapshot(cpu, Some(57.0))), scale);
        (p.width, p.height, p.pixels)
    }

    #[test]
    fn shows_figures_and_warns_about_high_ones() {
        let texts = |s: &Snapshot| -> Vec<(String, bool)> {
            figures(s).into_iter().map(|f| (format!("{} {}", f.label, f.value), f.high)).collect()
        };
        let expected = [("ЦП 95%", true), ("Память 41%", false), ("GPU 18%", false), (" 57 °C", false)];
        assert_eq!(texts(&snapshot(95.0, Some(57.0))), expected.map(|(t, high)| (t.to_owned(), high)));
        assert_eq!(figures(&snapshot(1.0, None)).len(), 3);
        assert_eq!(figures(&Snapshot::default()).len(), 2);
        assert!(figures(&snapshot(1.0, Some(90.0)))[3].high);
    }

    #[test]
    fn picture_keeps_its_size_and_has_text() {
        for scale in [1.0, 1.25, 2.0] {
            let (width, height, pixels) = picture(5.0, scale);
            assert_eq!(pixels.len(), width * height);
            assert_eq!(picture(100.0, scale).0, width, "полоска дёргается");
            assert_eq!(pixels[0] >> 24, 0, "угол не скруглён");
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
        overlay.update(&snapshot(20.0, Some(57.0)), 1);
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
        overlay.update(&snapshot(30.0, None), 1);
        std::thread::sleep(Duration::from_millis(50));
        wait(false);
        overlay.set(true);
        assert_eq!(wait(true), window);
        overlay.set(false);
        wait(false);
    }
}
