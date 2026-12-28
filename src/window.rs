//! Окно: события winit передаются в egui, готовый кадр выводится через GDI.

use std::cell::RefCell;
use std::rc::Rc;
use std::time::{Duration, Instant};

use egui::ViewportCommand;
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows_sys::Win32::Graphics::Dwm::{
    DWMWA_BORDER_COLOR, DWMWA_TRANSITIONS_FORCEDISABLED, DwmGetWindowAttribute,
    DwmSetWindowAttribute,
};
use windows_sys::Win32::Graphics::Gdi::{
    BITMAPINFO, BITMAPINFOHEADER, DIB_RGB_COLORS, GetDC, GetMonitorInfoW, HDC,
    MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromWindow, ReleaseDC, ScreenToClient,
    SetDIBitsToDevice,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CallWindowProcW, DefWindowProcW, GWLP_WNDPROC, GetClientRect, GetSystemMetrics, HTBOTTOM,
    HTBOTTOMLEFT, HTBOTTOMRIGHT, HTCAPTION, HTCLIENT, HTLEFT, HTRIGHT, HTTOP, HTTOPLEFT,
    HTTOPRIGHT, IsZoomed, SM_CXICON, SM_CXSMICON, SW_SHOWMAXIMIZED, SYSTEM_METRICS_INDEX,
    SetWindowLongPtrW, ShowWindow, WM_ENDSESSION, WM_ERASEBKGND, WM_NCHITTEST, WNDPROC,
};
use winit::application::ApplicationHandler;
use winit::dpi::{LogicalSize, PhysicalSize};
use winit::error::OsError;
use winit::event::{KeyEvent, StartCause, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop};
use winit::keyboard::{KeyCode, ModifiersState, PhysicalKey};
use winit::platform::windows::{IconExtWindows, WindowAttributesExtWindows};
use winit::window::{Icon, Window, WindowId, WindowLevel};

use crate::raster::{Area, Canvas};
use crate::shell;
use crate::single;
use crate::title::Caption;

pub struct Settings {
    pub title: &'static str,
    /// Размер не развёрнутого окна.
    pub size: [f64; 2],
    pub maximized: bool,
    /// Держать поверх других окон.
    pub on_top: bool,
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
    on_end: Option<Rc<dyn Fn(Shape)>>,
    /// Почему окно не открылось.
    failed: Option<OsError>,
    ui: F,
    open: Option<Open>,
    deadline: Option<Instant>,
    last_frame: Option<Instant>,
    frame: Duration,
    /// Кадр попросили мы сами, а не Windows.
    ours: bool,
    modifiers: ModifiersState,
    /// Нажата наша кнопка «Закрыть».
    closing: bool,
}

struct Open {
    window: Window,
    hwnd: isize,
    input: egui_winit::State,
    canvas: Canvas,
    shown: bool,
    /// Windows 11 сама обводит окно тонкой линией, в Windows 10 её рисуем мы.
    draw_edge: bool,
    /// Когда кадр последний раз выводился целиком.
    whole: Instant,
}

/// Последний размер не развёрнутого окна и развёрнуто ли оно.
pub type Shape = ([f64; 2], bool);

/// Показывает окно и работает, пока его не закроют. Возвращает последний вид окна.
/// `on_end` вызывается, когда Windows выключается: после этого она закрывает программу сама.
pub fn run(
    settings: Settings,
    ctx: egui::Context,
    on_open: impl FnOnce(isize) + 'static,
    on_end: impl Fn(Shape) + 'static,
    ui: impl FnMut(&mut egui::Ui),
) -> Result<Shape, Box<dyn std::error::Error>> {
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
        on_end: Some(Rc::new(on_end)),
        failed: None,
        ui,
        open: None,
        deadline: None,
        last_frame: None,
        frame: frame_time(None),
        ours: false,
        modifiers: ModifiersState::empty(),
        closing: false,
    };
    let result = event_loop.run_app(&mut runner);
    HOOK.with_borrow_mut(|h| {
        if let Some(hook) = h {
            hook.on_end = None;
        }
    });
    result?;
    if let Some(error) = runner.failed {
        return Err(error.into());
    }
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
        // У свёрнутого окна рисовать нечего, а размер у него не настоящий: запоминать его нельзя.
        if size.width == 0 || size.height == 0 || open.window.is_minimized() == Some(true) {
            return;
        }
        // Развёрнутое окно должно помнить обычный размер, а не размер экрана.
        if open.shown {
            self.settings.maximized = open.window.is_maximized();
            if !self.settings.maximized {
                self.settings.size = size.to_logical::<f64>(open.window.scale_factor()).into();
            }
            remember_shape((self.settings.size, self.settings.maximized));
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
        let maximized =
            if open.shown { open.window.is_maximized() } else { self.settings.maximized };
        input.viewports.entry(input.viewport_id).or_default().maximized = Some(maximized);
        let edge = open.draw_edge && !maximized;
        let ui = &mut self.ui;
        let mut output = self.ctx.run_ui(input, |root| {
            ui(root);
            if edge {
                draw_edge(root.ctx());
            }
        });
        set_caption(self.ctx.data(|d| d.get_temp(Caption::id())), output.pixels_per_point);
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
        // Сворачивание и разворачивание присылают новые события, поэтому это в самом конце.
        for command in output.viewport_output.into_values().flat_map(|v| v.commands) {
            match command {
                ViewportCommand::Close => self.closing = true,
                ViewportCommand::Title(title) => open.window.set_title(&title),
                ViewportCommand::Minimized(on) => open.window.set_minimized(on),
                ViewportCommand::Maximized(on) => open.window.set_maximized(on),
                ViewportCommand::WindowLevel(level) => {
                    let on_top = level == egui::WindowLevel::AlwaysOnTop;
                    open.window.set_window_level(window_level(on_top));
                }
                _ => {}
            }
        }
        if let Some(when) = Instant::now().checked_add(delay) {
            self.schedule(when);
        }
    }
}

fn window_level(on_top: bool) -> WindowLevel {
    if on_top { WindowLevel::AlwaysOnTop } else { WindowLevel::Normal }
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
            .with_window_level(window_level(self.settings.on_top))
            .with_class_name(single::CLASS)
            // Верхнюю полосу рисует сама программа, тень и анимации остаются от Windows.
            .with_decorations(false)
            .with_undecorated_shadow(true)
            .with_visible(false);
        let window = match event_loop.create_window(attributes) {
            Ok(window) => window,
            Err(error) => {
                self.failed = Some(error);
                return event_loop.exit();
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
        self.open = Some(Open { window, hwnd, input, canvas: Canvas::default(), shown: false, draw_edge: !has_system_edge(hwnd), whole: Instant::now() });
        take_over(hwnd, self.on_end.take());
        remember_shape((self.settings.size, self.settings.maximized));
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
            WindowEvent::RedrawRequested => {
                self.redraw();
                if self.closing {
                    event_loop.exit();
                }
                return;
            }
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

/// Умеет ли Windows обводить окно сама. Так умеет только Windows 11.
fn has_system_edge(hwnd: isize) -> bool {
    let mut color = 0u32;
    // SAFETY: указатель и размер описывают локальную переменную.
    unsafe {
        let size = size_of::<u32>() as u32;
        let value = (&raw mut color).cast();
        DwmGetWindowAttribute(hwnd as HWND, DWMWA_BORDER_COLOR as u32, value, size) >= 0
    }
}

fn draw_edge(ctx: &egui::Context) {
    let layer = egui::LayerId::new(egui::Order::Debug, egui::Id::unique("edge"));
    let pixel = 1.0 / ctx.pixels_per_point();
    let mut rect = ctx.content_rect();
    // Самый нижний ряд пикселей у окна без рамки не виден.
    rect.max.y -= pixel;
    let color = ctx.global_style().visuals.widgets.noninteractive.bg_stroke.color;
    let stroke = egui::Stroke::new(pixel, color);
    ctx.layer_painter(layer).rect_stroke(rect, 0.0, stroke, egui::StrokeKind::Inside);
}

/// Что нужно нашему обработчику сообщений окна.
struct Hook {
    /// Обработчик winit.
    previous: WNDPROC,
    /// Готовый кадр. Заполнен только на время показа окна.
    opening: Option<*const Canvas>,
    zones: Zones,
    on_end: Option<Rc<dyn Fn(Shape)>>,
    shape: Shape,
    /// Этим сообщением повторный запуск просит показать окно.
    show: u32,
}

/// Полоса, за которую окно таскают, и кнопки на ней. В пикселях от угла окна.
#[derive(Default)]
struct Zones {
    bar: Option<egui::Rect>,
    buttons: Vec<egui::Rect>,
    /// Толщина края, за который меняют размер.
    edge: f32,
}

impl Zones {
    /// Чем считать точку окна. Windows сама таскает окно за «заголовок», разворачивает его
    /// двойным щелчком и меняет размер за «края».
    fn part(&self, x: f32, y: f32, width: f32, height: f32, maximized: bool) -> u32 {
        if !maximized {
            let (left, right) = (x < self.edge, x >= width - self.edge);
            let (top, bottom) = (y < self.edge, y >= height - self.edge);
            match (left, right, top, bottom) {
                (true, _, true, _) => return HTTOPLEFT,
                (_, true, true, _) => return HTTOPRIGHT,
                (true, _, _, true) => return HTBOTTOMLEFT,
                (_, true, _, true) => return HTBOTTOMRIGHT,
                (true, ..) => return HTLEFT,
                (_, true, ..) => return HTRIGHT,
                (_, _, true, _) => return HTTOP,
                (.., true) => return HTBOTTOM,
                _ => {}
            }
        }
        let at = egui::pos2(x, y);
        let on_button = self.buttons.iter().any(|b| b.contains(at));
        match self.bar.is_some_and(|bar| bar.contains(at)) && !on_button {
            true => HTCAPTION,
            false => HTCLIENT,
        }
    }
}

thread_local! {
    static HOOK: RefCell<Option<Hook>> = const { RefCell::new(None) };
}

/// Ставит свой обработчик перед обработчиком winit.
fn take_over(hwnd: isize, on_end: Option<Rc<dyn Fn(Shape)>>) {
    // SAFETY: окно принадлежит этому потоку, обработчик имеет нужную сигнатуру,
    // а прежний адрес вернула сама Windows. Пока HOOK пуст, сообщений обработчику не будет:
    // они приходят только в этот же поток.
    unsafe {
        let ours = window_proc as *const () as usize;
        let previous = SetWindowLongPtrW(hwnd as HWND, GWLP_WNDPROC, ours as _);
        let previous = std::mem::transmute::<usize, WNDPROC>(previous as usize);
        let hook = Hook { previous, opening: None, zones: Zones::default(), on_end, shape: Shape::default(), show: single::message() };
        HOOK.with_borrow_mut(|h| *h = Some(hook));
        single::listen(hwnd as HWND);
    }
}

fn set_caption(caption: Option<Caption>, scale: f32) {
    let Some(caption) = caption else { return };
    let zones = Zones {
        bar: Some(caption.bar * scale),
        buttons: caption.buttons.into_iter().map(|b| b * scale).collect(),
        edge: 5.0 * scale,
    };
    HOOK.with_borrow_mut(|h| {
        if let Some(hook) = h {
            hook.zones = zones;
        }
    });
}

fn remember_shape(shape: Shape) {
    HOOK.with_borrow_mut(|h| {
        if let Some(hook) = h {
            hook.shape = shape;
        }
    });
}

fn set_opening(canvas: Option<*const Canvas>) {
    HOOK.with_borrow_mut(|h| {
        if let Some(hook) = h {
            hook.opening = canvas;
        }
    });
}

/// Показ окна занимает у Windows около 20 мс, и всё это время оно уже видно.
/// Поэтому кадр выводится изнутри показа, когда система просит закрасить фон.
fn show_with_content(window: &Window, hwnd: isize, canvas: &Canvas, maximized: bool) {
    set_opening(Some(canvas));
    if maximized {
        // winit умеет разворачивать только видимое окно, было бы заметно мигание.
        // SAFETY: окно принадлежит этому потоку.
        unsafe { ShowWindow(hwnd as HWND, SW_SHOWMAXIMIZED) };
    }
    window.set_visible(true);
    set_opening(None);
}

unsafe extern "system" fn window_proc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    let state = HOOK.with_borrow(|h| h.as_ref().map(|hook| (hook.previous, hook.opening)));
    let show = HOOK.with_borrow(|h| h.as_ref().map_or(0, |hook| hook.show));
    // SAFETY: указатель на кадр верен, пока он записан в HOOK; для WM_ERASEBKGND
    // wParam — контекст рисования этого окна; прежний обработчик вернула Windows.
    unsafe {
        match state {
            Some((_, Some(canvas))) if msg == WM_ERASEBKGND => {
                blit(w as HDC, &*canvas, (*canvas).whole());
                1
            }
            Some(_) if msg == WM_NCHITTEST => {
                // Координаты со знаком: слева от главного экрана они отрицательные.
                let mut at = POINT { x: i32::from(l as i16), y: i32::from((l >> 16) as i16) };
                let mut client = RECT::default();
                ScreenToClient(hwnd, &mut at);
                GetClientRect(hwnd, &mut client);
                let maximized = IsZoomed(hwnd) != 0;
                let part = HOOK.with_borrow(|h| {
                    h.as_ref().map_or(HTCLIENT, |hook| {
                        let (width, height) = (client.right as f32, client.bottom as f32);
                        hook.zones.part(at.x as f32, at.y as f32, width, height, maximized)
                    })
                });
                part as LRESULT
            }
            Some(_) if msg == show && show != 0 => {
                single::come_forward(hwnd);
                0
            }
            // Windows выключается. После ответа программы может уже не быть, до конца `main` она не дойдёт.
            Some(_) if msg == WM_ENDSESSION && w != 0 => {
                let end = HOOK.with_borrow(|h| h.as_ref().and_then(|h| Some((h.on_end.clone()?, h.shape))));
                if let Some((on_end, shape)) = end {
                    on_end(shape);
                }
                0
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

    #[test]
    fn window_is_dragged_and_resized_by_its_parts() {
        let rect = |x, w| egui::Rect::from_min_size(egui::pos2(x, 0.0), egui::vec2(w, 40.0));
        let zones =
            Zones { bar: Some(rect(0.0, 900.0)), buttons: vec![rect(856.0, 44.0)], edge: 5.0 };
        let part = |x, y, maximized| zones.part(x, y, 900.0, 600.0, maximized);
        for (x, y, expected) in [
            (400.0, 20.0, HTCAPTION),
            (880.0, 20.0, HTCLIENT),
            (400.0, 300.0, HTCLIENT),
            (1.0, 1.0, HTTOPLEFT),
            (899.0, 1.0, HTTOPRIGHT),
            (1.0, 599.0, HTBOTTOMLEFT),
            (899.0, 599.0, HTBOTTOMRIGHT),
            (1.0, 300.0, HTLEFT),
            (899.0, 300.0, HTRIGHT),
            (400.0, 1.0, HTTOP),
            (400.0, 599.0, HTBOTTOM),
        ] {
            assert_eq!(part(x, y, false), expected, "{x},{y}");
        }
        // У развёрнутого окна краёв нет: угол экрана попадает прямо в «Закрыть».
        assert_eq!(part(899.0, 0.0, true), HTCLIENT);
        assert_eq!(part(1.0, 1.0, true), HTCAPTION);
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
