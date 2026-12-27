//! Значок с нагрузкой возле часов. Виден, только пока окно свёрнуто.
//!
//! Живёт в своём потоке со своим невидимым окном: туда Windows присылает щелчки по значку.

use std::cell::{Cell, OnceCell};
use std::collections::VecDeque;
use std::ptr::{null, null_mut};
use std::sync::mpsc::channel;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, SIZE, WPARAM};
use windows_sys::Win32::Graphics::Gdi::{
    ANTIALIASED_QUALITY, BITMAPINFO, BITMAPINFOHEADER, CreateBitmap, CreateCompatibleDC,
    CreateDIBSection, CreateFontIndirectW, DIB_RGB_COLORS, DeleteDC, DeleteObject, FW_BOLD,
    GdiFlush, GetTextExtentPoint32W, LOGFONTW, SelectObject, SetBkMode, SetTextColor, TRANSPARENT,
    TextOutW,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::Accessibility::{HWINEVENTHOOK, SetWinEventHook};
use windows_sys::Win32::UI::Shell::{
    NIF_ICON, NIF_INFO, NIF_MESSAGE, NIF_TIP, NIIF_RESPECT_QUIET_TIME, NIIF_WARNING, NIM_ADD,
    NIM_DELETE, NIM_MODIFY, NIN_BALLOONUSERCLICK, NOTIFYICONDATAW, Shell_NotifyIconW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreateIconIndirect, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyIcon,
    DestroyMenu, DispatchMessageW, EVENT_SYSTEM_MINIMIZEEND, EVENT_SYSTEM_MINIMIZESTART,
    GetCursorPos, GetMessageW, GetSystemMetrics, HICON, ICONINFO, IsIconic, MF_CHECKED, MF_STRING, MSG,
    PostMessageW, RegisterClassW, RegisterWindowMessageW, SC_RESTORE, SM_CXSMICON, SMTO_NORMAL,
    SendMessageTimeoutW, SetForegroundWindow, SetMenuDefaultItem, TPM_NONOTIFY, TPM_RETURNCMD,
    TPM_RIGHTBUTTON, TrackPopupMenu, WINEVENT_OUTOFCONTEXT, WM_APP, WM_CLOSE, WM_LBUTTONUP,
    WM_NULL, WM_RBUTTONUP, WM_SYSCOMMAND, WNDCLASSW, WS_EX_TOOLWINDOW, WS_POPUP,
};

use crate::lang::{say, tr};
use crate::graphs::{mem_percent, speed};
use crate::overlay::{self, Overlay};
use crate::sys::Snapshot;

/// Пришли новые цифры.
const UPDATE: u32 = WM_APP + 1;
/// Щелчок по значку; какой именно — в lParam.
const CLICK: u32 = WM_APP + 2;
/// Программа закрывается.
const REMOVE: u32 = WM_APP + 3;

const OPEN: usize = 1;
const CLOSE: usize = 2;
const OVERLAY: usize = 3;

#[derive(Clone, Default, PartialEq, Debug)]
struct Status {
    cpu: u32,
    tip: String,
    /// Заголовки и тексты уведомлений, которые ещё не показаны.
    notices: VecDeque<(String, String)>,
}

/// Сколько значок остаётся ради уведомления, если окно не свёрнуто. Без значка исчезло бы и оно.
const NOTICE: Duration = Duration::from_secs(20);

pub struct Tray {
    status: Arc<Mutex<Status>>,
    window: isize,
}

/// Всё в ячейках: во время вызовов Windows обработчик окна может быть вызван повторно.
struct State {
    main: isize,
    overlay: Arc<Overlay>,
    status: Arc<Mutex<Status>>,
    taskbar_created: u32,
    visible: Cell<bool>,
    noticed: Cell<Option<Instant>>,
    closing: Cell<bool>,
    /// Значок и число, которое на нём нарисовано.
    icon: Cell<(HICON, u32)>,
}

thread_local! {
    static STATE: OnceCell<State> = const { OnceCell::new() };
}

impl Tray {
    /// `main` — окно, за которым следит значок.
    pub fn start(main: isize, overlay: Arc<Overlay>) -> Option<Self> {
        let status = Arc::new(Mutex::new(Status::default()));
        let (ready, window) = channel();
        let shared = Arc::clone(&status);
        std::thread::spawn(move || run(main, overlay, shared, move |window| {
            let _ = ready.send(window);
        }));
        let window = window.recv().ok()?;
        Some(Self { status, window })
    }

    pub fn update(&self, snapshot: &Snapshot) {
        {
            let mut status = self.status.lock().unwrap_or_else(PoisonError::into_inner);
            (status.cpu, status.tip) = (snapshot.cpu.round() as u32, tip(snapshot));
        }
        // SAFETY: сообщение без указателей; окно живёт до конца программы.
        unsafe { PostMessageW(self.window as HWND, UPDATE, 0, 0) };
    }

    /// Уведомление Windows. Появится вместе со следующими цифрами.
    pub fn notify(&self, title: String, text: String) {
        self.status.lock().unwrap_or_else(PoisonError::into_inner).notices.push_back((title, text));
    }

    /// Без этого после выхода значок висел бы возле часов, пока на него не наведут мышь.
    pub fn remove(&self) {
        // SAFETY: как выше; ждём ответа не дольше секунды.
        unsafe {
            SendMessageTimeoutW(self.window as HWND, REMOVE, 0, 0, SMTO_NORMAL, 1000, null_mut());
        }
    }
}

fn run(main: isize, overlay: Arc<Overlay>, status: Arc<Mutex<Status>>, ready: impl FnOnce(isize)) {
    let class = wide("taskman-tray");
    // SAFETY: строки живы на время вызовов, обработчики имеют нужные сигнатуры,
    // состояние заполнено до создания окна и принадлежит этому же потоку.
    unsafe {
        STATE.with(|state| {
            let _ = state.set(State {
                main,
                overlay,
                status,
                taskbar_created: RegisterWindowMessageW(wide("TaskbarCreated").as_ptr()),
                visible: Cell::new(false),
                noticed: Cell::new(None),
                closing: Cell::new(false),
                icon: Cell::new((null_mut(), 0)),
            });
        });
        let instance = GetModuleHandleW(null());
        RegisterClassW(&WNDCLASSW {
            lpfnWndProc: Some(handle),
            hInstance: instance,
            lpszClassName: class.as_ptr(),
            ..Default::default()
        });
        // Обычное, но никогда не показанное окно: только такие узнают о перезапуске Проводника.
        let window = CreateWindowExW(
            WS_EX_TOOLWINDOW,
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
        WINDOW.set(window as isize);
        // Windows сама сообщает о сворачивании нашего окна, опрашивать его не нужно.
        SetWinEventHook(
            EVENT_SYSTEM_MINIMIZESTART,
            EVENT_SYSTEM_MINIMIZEEND,
            null_mut(),
            Some(minimized),
            std::process::id(),
            0,
            WINEVENT_OUTOFCONTEXT,
        );
        ready(window as isize);
        let mut message = MSG::default();
        while GetMessageW(&mut message, null_mut(), 0, 0) > 0 {
            DispatchMessageW(&message);
        }
    }
}

thread_local! {
    static WINDOW: Cell<isize> = const { Cell::new(0) };
}

unsafe extern "system" fn minimized(
    _: HWINEVENTHOOK,
    event: u32,
    window: HWND,
    _: i32,
    _: i32,
    _: u32,
    _: u32,
) {
    STATE.with(|state| {
        if let Some(state) = state.get().filter(|s| s.main == window as isize) {
            state.show(WINDOW.get() as HWND, event == EVENT_SYSTEM_MINIMIZESTART);
        }
    });
}

unsafe extern "system" fn handle(window: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    STATE.with(|state| {
        let Some(state) = state.get() else {
            // SAFETY: передаём сообщение как есть.
            return unsafe { DefWindowProcW(window, msg, w, l) };
        };
        match msg {
            UPDATE => state.show(window, state.is_minimized()),
            CLICK if [WM_LBUTTONUP, NIN_BALLOONUSERCLICK].contains(&(l as u32)) => state.open(),
            CLICK if l as u32 == WM_RBUTTONUP => state.menu(window),
            REMOVE => {
                state.closing.set(true);
                state.show(window, false);
            }
            _ if msg == state.taskbar_created => {
                // Проводник перезапустился и забыл все значки.
                let visible = state.visible.replace(false);
                state.show(window, visible);
            }
            // SAFETY: передаём сообщение как есть.
            _ => return unsafe { DefWindowProcW(window, msg, w, l) },
        }
        0
    })
}

impl State {
    fn is_minimized(&self) -> bool {
        // SAFETY: IsIconic допускает любой дескриптор.
        unsafe { IsIconic(self.main as HWND) != 0 }
    }

    fn show(&self, window: HWND, visible: bool) {
        let notice = self.status.lock().unwrap_or_else(PoisonError::into_inner).notices.pop_front();
        if notice.is_some() {
            self.noticed.set(Some(Instant::now()));
        }
        let noticed = self.noticed.get().is_some_and(|since| since.elapsed() < NOTICE);
        let visible = (visible || noticed) && !self.closing.get();
        let mut data = NOTIFYICONDATAW {
            cbSize: size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: window,
            uID: 1,
            uFlags: NIF_MESSAGE | NIF_ICON | NIF_TIP,
            uCallbackMessage: CLICK,
            ..Default::default()
        };
        if !visible {
            if self.visible.replace(false) {
                // SAFETY: структура заполнена, как требует функция.
                unsafe { Shell_NotifyIconW(NIM_DELETE, &data) };
            }
            return;
        }
        let status = self.status.lock().unwrap_or_else(PoisonError::into_inner).clone();
        let (old, shown) = self.icon.get();
        if old.is_null() || shown != status.cpu {
            // SAFETY: функция без условий.
            let side = unsafe { GetSystemMetrics(SM_CXSMICON) }.max(16) as usize;
            self.icon.set((to_icon(&draw(status.cpu, side), side), status.cpu));
        }
        data.hIcon = self.icon.get().0;
        data.szTip = fixed(&status.tip);
        let action = if self.visible.get() { NIM_MODIFY } else { NIM_ADD };
        // SAFETY: структура заполнена; прежний значок уже заменён и больше не нужен.
        unsafe {
            // Если Проводник занят, попробуем снова при следующем замере.
            self.visible.set(Shell_NotifyIconW(action, &data) != 0);
            if !old.is_null() && old != data.hIcon {
                DestroyIcon(old);
            }
        }
        if let Some((title, text)) = notice {
            data.uFlags = NIF_INFO;
            data.szInfoTitle = fixed(&title);
            data.szInfo = fixed(&text);
            data.dwInfoFlags = NIIF_WARNING | NIIF_RESPECT_QUIET_TIME;
            // SAFETY: структура заполнена, значок уже на месте.
            unsafe { Shell_NotifyIconW(NIM_MODIFY, &data) };
        }
    }

    fn open(&self) {
        // SAFETY: те же сообщения присылает панель задач; дескриптор может быть любым.
        unsafe {
            let main = self.main as HWND;
            // Развёрнутое на весь экран окно от этого сообщения стало бы обычным.
            if self.is_minimized() {
                PostMessageW(main, WM_SYSCOMMAND, SC_RESTORE as usize, 0);
            }
            // Тест не должен отбирать фокус у того, кто сейчас за компьютером.
            if !cfg!(test) {
                SetForegroundWindow(main);
            }
        }
    }

    fn menu(&self, window: HWND) {
        // SAFETY: меню создаётся и удаляется здесь же, строки живы до его закрытия.
        let chosen = unsafe {
            let menu = CreatePopupMenu();
            let (open, close) = (wide(tr("Открыть", "Open")), wide(tr("Закрыть программу", "Close the program")));
            AppendMenuW(menu, MF_STRING, OPEN, open.as_ptr());
            let mini = wide(overlay::TITLE.get());
            let mark = if self.overlay.is_on() { MF_CHECKED } else { MF_STRING };
            AppendMenuW(menu, mark, OVERLAY, mini.as_ptr());
            AppendMenuW(menu, MF_STRING, CLOSE, close.as_ptr());
            SetMenuDefaultItem(menu, OPEN as u32, 0);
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
            OPEN => self.open(),
            OVERLAY => self.overlay.set(!self.overlay.is_on()),
            // SAFETY: обычная просьба закрыться, как от крестика.
            CLOSE => unsafe {
                PostMessageW(self.main as HWND, WM_CLOSE, 0, 0);
            },
            _ => {}
        }
    }
}

fn tip(s: &Snapshot) -> String {
    let percent = |v: Option<f32>| v.map_or("–".to_owned(), |v| format!("{v:.0}%"));
    let net = s.load.net.map_or("–".to_owned(), |n| speed(n.down + n.up));
    say!(
        "Процессор {:.0}%, память {:.0}%\nДиск {}, видеокарта {}\nСеть {net}",
        "Processor {:.0}%, memory {:.0}%\nDisk {}, graphics {}\nNetwork {net}",
        s.cpu,
        mem_percent(s),
        percent(s.load.disk.map(|d| d.busy)),
        percent(s.load.gpu.map(|g| g.busy)),
    )
}

/// Число на тёмном квадрате, который снизу заполнен по уровню нагрузки. Пиксели 0xAARRGGBB.
fn draw(cpu: u32, side: usize) -> Vec<u32> {
    const BACK: [u32; 3] = [28, 34, 46];
    const LEVEL: [u32; 3] = [34, 104, 178];
    const HIGH: [u32; 3] = [190, 50, 50];
    let cpu = cpu.min(100);
    let text = digits(cpu, side);
    let level = side - (side * cpu as usize).div_ceil(100);
    let fill = if cpu >= 90 { HIGH } else { LEVEL };
    let mut pixels = vec![0; side * side];
    for (i, pixel) in pixels.iter_mut().enumerate() {
        let (x, y) = (i % side, i / side);
        let corner = |v: usize| v == 0 || v == side - 1;
        if corner(x) && corner(y) {
            continue;
        }
        let under = if y >= level { fill } else { BACK };
        // Сглаженная белая цифра поверх фона.
        let ink = text[i] & 0xFF;
        let [r, g, b] = under.map(|c| (c * (255 - ink) + 255 * ink) / 255);
        *pixel = 0xFF00_0000 | r << 16 | g << 8 | b;
    }
    pixels
}

/// Белое число по центру чёрного квадрата.
fn digits(number: u32, side: usize) -> Vec<u32> {
    let text: Vec<u16> = number.to_string().encode_utf16().collect();
    let info = bitmap_info(side);
    // SAFETY: все объекты создаются и удаляются здесь же, картинка ровно side на side пикселей.
    unsafe {
        let dc = CreateCompatibleDC(null_mut());
        let mut bits = null_mut();
        let bitmap = CreateDIBSection(dc, &info, DIB_RGB_COLORS, &mut bits, null_mut(), 0);
        if bitmap.is_null() {
            DeleteDC(dc);
            return vec![0; side * side];
        }
        let old = SelectObject(dc, bitmap.cast());
        SetBkMode(dc, TRANSPARENT as i32);
        SetTextColor(dc, 0x00FF_FFFF);
        // Самый крупный размер, при котором число помещается.
        for height in (6..=side as i32 * 7 / 8).rev() {
            let mut font = LOGFONTW {
                lfHeight: -height,
                lfWeight: FW_BOLD as i32,
                lfQuality: ANTIALIASED_QUALITY,
                ..Default::default()
            };
            for (to, from) in font.lfFaceName.iter_mut().zip("Segoe UI".encode_utf16()) {
                *to = from;
            }
            let font = CreateFontIndirectW(&font);
            let before = SelectObject(dc, font.cast());
            let mut size = SIZE::default();
            GetTextExtentPoint32W(dc, text.as_ptr(), text.len() as i32, &mut size);
            let fits = size.cx <= side as i32;
            if fits {
                let (x, y) = ((side as i32 - size.cx) / 2, (side as i32 - size.cy) / 2);
                TextOutW(dc, x, y, text.as_ptr(), text.len() as i32);
            }
            SelectObject(dc, before);
            DeleteObject(font.cast());
            if fits {
                break;
            }
        }
        GdiFlush();
        let pixels = std::slice::from_raw_parts(bits.cast::<u32>(), side * side).to_vec();
        SelectObject(dc, old);
        DeleteObject(bitmap.cast());
        DeleteDC(dc);
        pixels
    }
}

fn to_icon(pixels: &[u32], side: usize) -> HICON {
    let info = bitmap_info(side);
    let mask = vec![0u8; side.div_ceil(16) * 2 * side];
    // SAFETY: в картинке ровно side * side пикселей; значок хранит копии, картинки удаляем.
    unsafe {
        let mut bits = null_mut();
        let color = CreateDIBSection(null_mut(), &info, DIB_RGB_COLORS, &mut bits, null_mut(), 0);
        if color.is_null() {
            return null_mut();
        }
        bits.cast::<u32>().copy_from_nonoverlapping(pixels.as_ptr(), side * side);
        let mask = CreateBitmap(side as i32, side as i32, 1, 1, mask.as_ptr().cast());
        let icon = CreateIconIndirect(&ICONINFO {
            fIcon: 1,
            hbmMask: mask,
            hbmColor: color,
            ..Default::default()
        });
        DeleteObject(mask.cast());
        DeleteObject(color.cast());
        icon
    }
}

fn bitmap_info(side: usize) -> BITMAPINFO {
    BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: side as i32,
            biHeight: -(side as i32),
            biPlanes: 1,
            biBitCount: 32,
            ..Default::default()
        },
        ..Default::default()
    }
}

/// Текст в отведённом Windows месте; последнее остаётся нулём.
fn fixed<const N: usize>(text: &str) -> [u16; N] {
    let mut place = [0; N];
    for (to, from) in place[..N - 1].iter_mut().zip(text.encode_utf16()) {
        *to = from;
    }
    place
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain([0]).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::load::{Disk, Gpu, Load, Net};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;
    use windows_sys::Win32::UI::Shell::{NOTIFYICONIDENTIFIER, Shell_NotifyIconGetRect};
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        DestroyWindow, GWL_STYLE, PM_REMOVE, PeekMessageW, SetWindowLongW, WS_MINIMIZE,
    };

    #[test]
    fn icon_shows_number_and_level() {
        for side in [16, 20, 24, 32] {
            for cpu in [0, 7, 42, 100, 250] {
                let pixels = draw(cpu, side);
                assert_eq!((pixels.len(), pixels[0]), (side * side, 0));
                let white = pixels.iter().filter(|p| **p & 0xFF_FFFF > 0xE0_E0E0).count();
                assert!(white > side / 4, "{cpu} на {side}: {white}");
                let icon = to_icon(&pixels, side);
                assert!(!icon.is_null());
                // SAFETY: значок только что создан.
                unsafe { DestroyIcon(icon) };
            }
            assert_ne!(draw(41, side), draw(42, side));
        }
    }

    #[test]
    fn tip_fits_windows_limit() {
        let snapshot = Snapshot {
            cpu: 100.0,
            mem_used: 1,
            mem_total: 1,
            load: Load {
                disk: Some(Disk { busy: 100.0, ..Default::default() }),
                net: Some(Net { down: 9e9, up: 9e9 }),
                gpu: Some(Gpu { busy: 100.0, ..Default::default() }),
                ..Default::default()
            },
            ..Default::default()
        };
        let text = tip(&snapshot);
        assert!(text.contains("Процессор 100%, память 100%") && text.contains("видеокарта 100%"));
        assert!(text.encode_utf16().count() < 128, "{text}");
        assert!(tip(&Snapshot::default()).contains("Диск –"));
    }

    static COMMAND: AtomicUsize = AtomicUsize::new(0);

    unsafe extern "system" fn fake_main(w: HWND, msg: u32, wp: WPARAM, l: LPARAM) -> LRESULT {
        if msg == WM_SYSCOMMAND {
            // Только запоминаем: настоящее восстановление показало бы окно на экране.
            COMMAND.store(wp, Ordering::Relaxed);
            return 0;
        }
        // SAFETY: передаём сообщение как есть.
        unsafe { DefWindowProcW(w, msg, wp, l) }
    }

    /// На мгновение показывает настоящий значок возле часов; окон не открывает.
    #[test]
    #[ignore = "меняет область уведомлений на экране"]
    fn real_icon_appears_restores_and_disappears() {
        let class = wide("taskman-test-main");
        // SAFETY: окно невидимо, создаётся и удаляется в этом потоке.
        let main = unsafe {
            RegisterClassW(&WNDCLASSW {
                lpfnWndProc: Some(fake_main),
                lpszClassName: class.as_ptr(),
                ..Default::default()
            });
            CreateWindowExW(
                0, class.as_ptr(), null(), WS_POPUP | WS_MINIMIZE, 0, 0, 0, 0,
                null_mut(), null_mut(), null_mut(), null(),
            )
        };
        let tray = Tray::start(main as isize, Arc::default()).unwrap();
        let on_screen = || {
            std::thread::sleep(Duration::from_millis(300));
            let id = NOTIFYICONIDENTIFIER {
                cbSize: size_of::<NOTIFYICONIDENTIFIER>() as u32,
                hWnd: tray.window as HWND,
                uID: 1,
                ..Default::default()
            };
            let mut place = RECT::default();
            // SAFETY: указатели ведут на локальные переменные.
            unsafe { Shell_NotifyIconGetRect(&id, &mut place) == 0 }
        };
        let before = on_screen();
        tray.update(&Snapshot { cpu: 42.0, ..Default::default() });
        let shown = on_screen();
        tray.update(&Snapshot { cpu: 43.0, ..Default::default() });
        let still = on_screen();
        // С уведомлением значок остаётся и при открытом окне.
        // SAFETY: окно создано этим потоком.
        unsafe { SetWindowLongW(main, GWL_STYLE, WS_POPUP as i32) };
        tray.update(&Snapshot::default());
        let hidden = !on_screen();
        let (title, text) = crate::rules::notice("проверка.exe", 91.0, &crate::rules::Alert::default());
        assert!(title.encode_utf16().count() < 64 && text.encode_utf16().count() < 256);
        tray.notify(title, text);
        tray.update(&Snapshot::default());
        let noticed = on_screen();
        // SAFETY: окно создано этим потоком.
        unsafe { SetWindowLongW(main, GWL_STYLE, (WS_POPUP | WS_MINIMIZE) as i32) };
        assert!(hidden && noticed);
        // SAFETY: сообщения идут нашим же окнам.
        unsafe {
            PostMessageW(tray.window as HWND, CLICK, 1, WM_LBUTTONUP as isize);
            std::thread::sleep(Duration::from_millis(200));
            let mut message = MSG::default();
            while PeekMessageW(&mut message, null_mut(), 0, 0, PM_REMOVE) != 0 {
                DispatchMessageW(&message);
            }
        }
        tray.remove();
        let removed = !on_screen();
        tray.update(&Snapshot::default());
        let stays_removed = !on_screen();
        // SAFETY: окно создано этим потоком.
        unsafe { DestroyWindow(main) };
        assert_eq!((before, shown, still, removed, stays_removed), (false, true, true, true, true));
        assert_eq!(COMMAND.load(Ordering::Relaxed), SC_RESTORE as usize);
    }
}
