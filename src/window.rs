//! Окно: события winit передаются в egui, готовый кадр выводится через GDI.

use std::cell::Cell;
use std::time::{Duration, Instant};

use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows_sys::Win32::Graphics::Dwm::{
    DWMWA_TRANSITIONS_FORCEDISABLED, DwmSetWindowAttribute,
};
use windows_sys::Win32::Graphics::Gdi::{
    BITMAPINFO, BITMAPINFOHEADER, DIB_RGB_COLORS, GetDC, GetMonitorInfoW, HDC,
    MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromWindow, ReleaseDC, SetDIBitsToDevice,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CallWindowProcW, DefWindowProcW, GWLP_WNDPROC, GetSystemMetrics, SM_CXICON, SM_CXSMICON,
    SW_SHOWMAXIMIZED, SYSTEM_METRICS_INDEX, SetWindowLongPtrW, ShowWindow, WM_ERASEBKGND, WNDPROC,
};
use winit::application::ApplicationHandler;
use winit::dpi::{LogicalSize, PhysicalSize};
use winit::event::{KeyEvent, StartCause, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop};
use winit::keyboard::{KeyCode, ModifiersState, PhysicalKey};
use winit::platform::windows::{IconExtWindows, WindowAttributesExtWindows};
use winit::window::{Icon, Window, WindowId};

use crate::raster::{Area, Canvas};
use crate::shell;

pub struct Settings {
    pub title: &'static str,
    /// Размер не развёрнутого окна.
    pub size: [f64; 2],
    pub maximized: bool,
    pub min_size: [f64; 2],
    /// Номер значка в ресурсах exe.
    pub icon: u16,
}

/// Пауза между кадрами: мышь присылает до тысячи событий в секунду, рисовать каждое незачем.
/// Кратна обновлению экрана, чтобы движение было ровным: 60 кадров на 60 и 120 Гц, 82 на 164 Гц.
fn frame_time(refresh_millihertz: Option<u32>) -> Duration {
    let refresh = f64::from(refresh_millihertz.unwrap_or(60_000)) / 1000.0;
    let every = (refresh / 59.0).floor().max(1.0);
    // Чуть раньше срока: лучше подождать экран, чем пропустить его обновление.
    Duration::from_secs_f64((every / refresh * 0.995).clamp(0.005, 0.05))
}

/// Просьба перерисовать окно к указанному моменту.
struct Repaint(Instant);

struct Runner<F> {
    settings: Settings,
    ctx: egui::Context,
    on_open: Option<Box<dyn FnOnce(isize)>>,
    ui: F,
    open: Option<Open>,
    deadline: Option<Instant>,
    last_frame: Option<Instant>,
    frame: Duration,
    /// Кадр попросили мы сами, а не Windows.
    ours: bool,
    modifiers: ModifiersState,
}

struct Open {
    window: Window,
    hwnd: isize,
    input: egui_winit::State,
    canvas: Canvas,
    shown: bool,
    /// Когда кадр последний раз выводился целиком.
    whole: Instant,
}

/// Показывает окно и работает, пока его не закроют. Возвращает последний размер окна
/// и было ли оно развёрнуто.
pub fn run(
    settings: Settings,
    ctx: egui::Context,
    on_open: impl FnOnce(isize) + 'static,
    ui: impl FnMut(&mut egui::Ui),
) -> Result<([f64; 2], bool), winit::error::EventLoopError> {
    let event_loop = EventLoop::<Repaint>::with_user_event().build()?;
    let proxy = event_loop.create_proxy();
    ctx.set_request_repaint_callback(move |info| {
        if let Some(when) = Instant::now().checked_add(info.delay) {
            let _ = proxy.send_event(Repaint(when));
        }
    });
    let mut runner = Runner {
        settings,
        ctx,
        on_open: Some(Box::new(on_open)),
        ui,
        open: None,
        deadline: None,
        last_frame: None,
        frame: frame_time(None),
        ours: false,
        modifiers: ModifiersState::empty(),
    };
    event_loop.run_app(&mut runner)?;
    Ok((runner.settings.size, runner.settings.maximized))
}

impl<F: FnMut(&mut egui::Ui)> Runner<F> {
    fn schedule(&mut self, when: Instant) {
        let when = self.last_frame.map_or(when, |last| when.max(last + self.frame));
        self.deadline = Some(self.deadline.map_or(when, |d| d.min(when)));
    }

    /// Окно могли перенести на экран с другой частотой.
    fn follow_monitor(&mut self) {
        if let Some(open) = &self.open {
            let monitor = open.window.current_monitor();
            self.frame = frame_time(monitor.and_then(|m| m.refresh_rate_millihertz()));
        }
    }

    fn redraw(&mut self) {
        let ours = std::mem::take(&mut self.ours);
        let Some(open) = &mut self.open else { return };
        let mut size = open.window.inner_size();
        // У свёрнутого окна нулевой размер: рисовать нечего.
        if size.width == 0 || size.height == 0 {
            return;
        }
        // Развёрнутое окно должно помнить обычный размер, а не размер экрана.
        if open.shown {
            self.settings.maximized = open.window.is_maximized();
            if !self.settings.maximized {
                self.settings.size = size.to_logical::<f64>(open.window.scale_factor()).into();
            }
        }
        // Кадр сразу после открытия окна не задерживаем.
        self.last_frame = open.shown.then(Instant::now);
        let mut input = open.input.take_egui_input(&open.window);
        if !open.shown && self.settings.maximized {
            // Первый кадр готовится заранее, сразу в размере будущего развёрнутого окна.
            size = maximized_size(&open.window, open.hwnd).unwrap_or(size);
            let points = size.to_logical::<f32>(open.window.scale_factor());
            let points = egui::vec2(points.width, points.height);
            input.screen_rect = Some(egui::Rect::from_min_size(egui::Pos2::ZERO, points));
        }
        let mut output = self.ctx.run_ui(input, &mut self.ui);
        for command in &output.platform_output.commands {
            if let egui::OutputCommand::CopyText(text) = command {
                shell::set_clipboard_text(open.hwnd, text);
            }
        }
        open.input.handle_platform_output(&open.window, output.platform_output);

        open.canvas.resize(size.width as usize, size.height as usize);
        open.canvas.update_textures(&output.textures_delta);
        let primitives = self.ctx.tessellate(output.shapes, output.pixels_per_point);
        let changed = open.canvas.paint(primitives, output.pixels_per_point);
        open.canvas.free_textures(&output.textures_delta);
        output.textures_delta.clear();

        if !open.shown {
            open.shown = true;
            // Без анимации открытия список виден сразу, а не после плавного проявления.
            allow_animation(open.hwnd, false);
            show_with_content(&open.window, open.hwnd, &open.canvas, self.settings.maximized);
            allow_animation(open.hwnd, true);
        }
        // Обычно выводим только то, что изменилось. Раз в полсекунды и по просьбе Windows — всё:
        // содержимое окна могло пропасть.
        if !ours || !open.shown || open.whole.elapsed() > Duration::from_millis(500) {
            open.whole = Instant::now();
            present(open.hwnd, &open.canvas, open.canvas.whole());
        } else {
            present(open.hwnd, &open.canvas, changed);
        }

        let delay = output
            .viewport_output
            .values()
            .map(|v| v.repaint_delay)
            .min()
            .unwrap_or(Duration::MAX);
        if let Some(when) = Instant::now().checked_add(delay) {
            self.schedule(when);
        }
    }
}

impl<F: FnMut(&mut egui::Ui)> ApplicationHandler<Repaint> for Runner<F> {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.open.is_some() {
            return;
        }
        // Монитор мог смениться на меньший.
        let [mut w, mut h] = self.settings.size;
        if let Some(monitor) = event_loop.primary_monitor() {
            let screen = monitor.size().to_logical::<f64>(monitor.scale_factor());
            w = w.min(screen.width);
            h = h.min(screen.height);
        }
        let [min_w, min_h] = self.settings.min_size;
        // Окно появляется сразу с готовым кадром, без белой вспышки.
        let attributes = Window::default_attributes()
            .with_title(self.settings.title)
            .with_inner_size(LogicalSize::new(w, h))
            .with_min_inner_size(LogicalSize::new(min_w, min_h))
            .with_window_icon(icon(self.settings.icon, SM_CXSMICON))
            .with_taskbar_icon(icon(self.settings.icon, SM_CXICON))
            .with_visible(false);
        let window = match event_loop.create_window(attributes) {
            Ok(window) => window,
            Err(error) => {
                eprintln!("Не удалось создать окно: {error}");
                event_loop.exit();
                return;
            }
        };
        let hwnd = match window.window_handle().map(|h| h.as_raw()) {
            Ok(RawWindowHandle::Win32(h)) => h.hwnd.get(),
            _ => 0,
        };
        if let Some(on_open) = self.on_open.take() {
            on_open(hwnd);
        }
        let input = egui_winit::State::new(
            self.ctx.clone(),
            egui::ViewportId::ROOT,
            &window,
            Some(window.scale_factor() as f32),
            window.theme(),
            Some(2048),
        );
        self.open = Some(Open { window, hwnd, input, canvas: Canvas::default(), shown: false, whole: Instant::now() });
        self.follow_monitor();
        // Скрытому окну Windows не присылает запрос на рисование.
        self.redraw();
    }

    fn new_events(&mut self, _: &ActiveEventLoop, _: StartCause) {
        if self.deadline.is_some_and(|d| d <= Instant::now()) {
            self.deadline = None;
            if let Some(open) = &self.open {
                self.ours = true;
                open.window.request_redraw();
            }
        }
    }

    fn user_event(&mut self, _: &ActiveEventLoop, Repaint(when): Repaint) {
        self.schedule(when);
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        event_loop.set_control_flow(match self.deadline {
            Some(when) => ControlFlow::WaitUntil(when),
            None => ControlFlow::Wait,
        });
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, _: WindowId, event: WindowEvent) {
        match &event {
            WindowEvent::CloseRequested => return event_loop.exit(),
            WindowEvent::RedrawRequested => return self.redraw(),
            WindowEvent::Moved(_) | WindowEvent::ScaleFactorChanged { .. } => self.follow_monitor(),
            WindowEvent::ModifiersChanged(modifiers) => self.modifiers = modifiers.state(),
            WindowEvent::KeyboardInput { event, .. } if is_paste(event, self.modifiers) => {
                // egui-winit вставляет из своего буфера: кладём туда текст из буфера Windows.
                if let Some(open) = &mut self.open {
                    let text = shell::clipboard_text(open.hwnd).unwrap_or_default();
                    open.input.set_clipboard_text(text);
                }
            }
            _ => {}
        }
        if let Some(open) = &mut self.open
            && open.input.on_window_event(&open.window, &event).repaint
        {
            self.schedule(Instant::now());
        }
    }
}

fn is_paste(event: &KeyEvent, modifiers: ModifiersState) -> bool {
    // По месту клавиши, чтобы Ctrl+V работал и в русской раскладке.
    let is_v = event.physical_key == PhysicalKey::Code(KeyCode::KeyV)
        || matches!(&event.logical_key, winit::keyboard::Key::Character(c) if c.eq_ignore_ascii_case("v"));
    let is_insert = event.physical_key == PhysicalKey::Code(KeyCode::Insert);
    let is_paste_key = event.physical_key == PhysicalKey::Code(KeyCode::Paste);
    event.state.is_pressed()
        && (is_v && modifiers.control_key()
            || is_insert && modifiers.shift_key()
            || is_paste_key)
}

fn icon(id: u16, metric: SYSTEM_METRICS_INDEX) -> Option<Icon> {
    // SAFETY: функция без условий.
    let side = unsafe { GetSystemMetrics(metric) } as u32;
    Icon::from_resource(id, Some(PhysicalSize::new(side, side))).ok()
}

fn allow_animation(hwnd: isize, allow: bool) {
    let disabled = i32::from(!allow);
    // SAFETY: указатель и размер описывают локальную переменную типа BOOL.
    // Ошибка не важна: окно просто откроется с анимацией.
    unsafe {
        DwmSetWindowAttribute(
            hwnd as HWND,
            DWMWA_TRANSITIONS_FORCEDISABLED as u32,
            (&raw const disabled).cast(),
            size_of::<i32>() as u32,
        );
    }
}

/// Размер содержимого окна, если его развернуть: рабочая область экрана без заголовка.
fn maximized_size(window: &Window, hwnd: isize) -> Option<PhysicalSize<u32>> {
    let mut info = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
    // SAFETY: размер структуры заполнен, как требует функция.
    let ok = unsafe {
        let monitor = MonitorFromWindow(hwnd as HWND, MONITOR_DEFAULTTONEAREST);
        GetMonitorInfoW(monitor, &mut info)
    };
    let (outer, inner) = (window.outer_size(), window.inner_size());
    // Рамка по бокам и снизу одинаковая, у развёрнутого окна она уходит за край экрана.
    let title = (outer.height - inner.height).saturating_sub(outer.width - inner.width);
    let work = info.rcWork;
    let height = ((work.bottom - work.top) as u32).checked_sub(title)?;
    (ok != 0).then(|| PhysicalSize::new((work.right - work.left) as u32, height))
}

thread_local! {
    /// Прежний обработчик окна и готовый кадр. Заполнено только на время показа окна.
    static OPENING: Cell<Option<(WNDPROC, *const Canvas)>> = const { Cell::new(None) };
}

/// Показ окна занимает у Windows около 20 мс, и всё это время оно уже видно.
/// Поэтому кадр выводится изнутри показа, когда система просит закрасить фон.
fn show_with_content(window: &Window, hwnd: isize, canvas: &Canvas, maximized: bool) {
    // SAFETY: окно принадлежит этому потоку, обработчик имеет нужную сигнатуру,
    // а winit возвращается на место сразу после показа. canvas живёт дольше вызова.
    unsafe {
        let ours = first_paint as *const () as usize;
        let previous = SetWindowLongPtrW(hwnd as HWND, GWLP_WNDPROC, ours as _);
        let show = || {
            if maximized {
                // winit умеет разворачивать только видимое окно, было бы заметно мигание.
                ShowWindow(hwnd as HWND, SW_SHOWMAXIMIZED);
            }
            window.set_visible(true);
        };
        if previous == 0 {
            show();
            return;
        }
        OPENING.set(Some((std::mem::transmute::<usize, WNDPROC>(previous as usize), canvas)));
        show();
        SetWindowLongPtrW(hwnd as HWND, GWLP_WNDPROC, previous);
        OPENING.set(None);
    }
}

unsafe extern "system" fn first_paint(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    // SAFETY: OPENING заполнено до конца показа, указатель на кадр в это время верен;
    // для WM_ERASEBKGND wParam — контекст рисования этого окна.
    unsafe {
        match OPENING.get() {
            Some((_, canvas)) if msg == WM_ERASEBKGND => {
                blit(w as HDC, &*canvas, (*canvas).whole());
                1
            }
            Some((previous, _)) => CallWindowProcW(previous, hwnd, msg, w, l),
            None => DefWindowProcW(hwnd, msg, w, l),
        }
    }
}

fn present(hwnd: isize, canvas: &Canvas, area: Area) {
    if area.is_empty() {
        return;
    }
    // SAFETY: контекст получен для этого же окна и сразу освобождается.
    unsafe {
        let dc = GetDC(hwnd as HWND);
        if !dc.is_null() {
            blit(dc, canvas, area);
            ReleaseDC(hwnd as HWND, dc);
        }
    }
}

/// # Safety
/// `dc` должен быть действующим контекстом рисования, `area` — лежать внутри кадра.
unsafe fn blit(dc: HDC, canvas: &Canvas, area: Area) {
    let (width, _) = canvas.size();
    let height = area.y1 - area.y0;
    let rows = &canvas.pixels()[area.y0 as usize * width..area.y1 as usize * width];
    let info = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: width as i32,
            // Минус: строки идут сверху вниз.
            biHeight: -height,
            biPlanes: 1,
            biBitCount: 32,
            ..Default::default()
        },
        ..Default::default()
    };
    // SAFETY: в rows ровно height строк по width пикселей, по 4 байта каждый.
    unsafe {
        SetDIBitsToDevice(
            dc,
            area.x0,
            area.y0,
            (area.x1 - area.x0) as u32,
            height as u32,
            area.x0,
            0,
            0,
            height as u32,
            rows.as_ptr().cast(),
            &info,
            DIB_RGB_COLORS,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows_sys::Win32::Graphics::Gdi::{
        CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, SelectObject,
    };

    #[test]
    fn frames_match_the_screen() {
        let per_second = |hertz: u32| 1.0 / frame_time(Some(hertz * 1000)).as_secs_f64();
        for (hertz, frames) in [(60, 60.0), (120, 60.0), (144, 72.0), (164, 82.0), (240, 60.0)] {
            assert!((per_second(hertz) - frames).abs() < 1.0, "{hertz}: {}", per_second(hertz));
        }
        assert_eq!(frame_time(None), frame_time(Some(60_000)));
    }

    /// Вывод по частям даёт ту же картинку, что и целиком. Рисуем в память, без окна.
    #[test]
    fn part_lands_in_its_place() {
        let mut canvas = Canvas::default();
        canvas.resize(8, 6);
        for (i, pixel) in canvas.pixels_mut().iter_mut().enumerate() {
            *pixel = i as u32 + 1;
        }
        let area = Area { x0: 2, y0: 1, x1: 5, y1: 4 };
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: 8,
                biHeight: -6,
                biPlanes: 1,
                biBitCount: 32,
                ..Default::default()
            },
            ..Default::default()
        };
        // SAFETY: картинка 8 на 6 создаётся, читается и удаляется здесь же.
        let shown = unsafe {
            let dc = CreateCompatibleDC(std::ptr::null_mut());
            let mut bits = std::ptr::null_mut();
            let null = std::ptr::null_mut();
            let bitmap = CreateDIBSection(dc, &info, DIB_RGB_COLORS, &mut bits, null, 0);
            let old = SelectObject(dc, bitmap.cast());
            blit(dc, &canvas, area);
            let shown = std::slice::from_raw_parts(bits.cast::<u32>(), 48).to_vec();
            SelectObject(dc, old);
            DeleteObject(bitmap.cast());
            DeleteDC(dc);
            shown
        };
        for (i, pixel) in shown.iter().enumerate() {
            let (x, y) = (i as i32 % 8, i as i32 / 8);
            let inside = (2..5).contains(&x) && (1..4).contains(&y);
            assert_eq!(*pixel & 0xFF_FFFF, if inside { i as u32 + 1 } else { 0 }, "{x},{y}");
        }
    }
}
