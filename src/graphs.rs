//! Графики нагрузки за последнюю минуту и их плавное движение.

use std::collections::VecDeque;
use std::time::Duration;

use egui::{
    Align, Align2, Color32, CursorIcon, FontId, Label, Layout, Mesh, Painter, Pos2, Rect, RichText, Sense, Stroke,
    StrokeKind, Ui, Vec2,
};

use crate::lang::{say, tr};
use crate::sys::Snapshot;

/// Сколько секунд видно на графике.
pub const SPAN: usize = 60;
const HEIGHT: f32 = 86.0;
/// График сети не увеличивает мелкий фоновый обмен до целой горы.
pub const MIN_SPEED: f32 = 100.0 * 1024.0;

pub const CPU: Color32 = Color32::from_rgb(56, 142, 222);
pub const MEMORY: Color32 = Color32::from_rgb(160, 98, 210);
pub const DISK: Color32 = Color32::from_rgb(70, 168, 86);
pub const NET: Color32 = Color32::from_rgb(206, 146, 36);
pub const GPU: Color32 = Color32::from_rgb(222, 88, 146);

/// Пауза между кадрами, пока графики просто ползут. Они сдвигаются на несколько пикселей
/// в секунду, поэтому чаще рисовать незачем.
const CALM_FRAME: Duration = Duration::from_millis(50);

type History = VecDeque<f32>;

#[derive(Default)]
pub struct Graphs {
    cpu: History,
    memory: History,
    disk: History,
    net: History,
    gpu: History,
    /// По одной истории на поток процессора.
    cores: Vec<History>,
    pub show_cores: bool,
    /// На сколько замеров график отстаёт от последнего. Плавно убывает до нуля.
    lag: f32,
    /// Верх графика сети, байт/с. Плавно идёт к нужному.
    net_top: f32,
}

impl Graphs {
    pub fn add(&mut self, snapshot: &Snapshot) {
        if !snapshot.has_rates {
            return;
        }
        push(&mut self.cpu, snapshot.cpu);
        push(&mut self.memory, mem_percent(snapshot));
        if !snapshot.cores.is_empty() {
            self.cores.resize_with(snapshot.cores.len(), History::new);
            for (history, value) in self.cores.iter_mut().zip(&snapshot.cores) {
                push(history, *value);
            }
        }
        let load = &snapshot.load;
        for (history, value) in [
            (&mut self.disk, load.disk.map(|d| d.busy)),
            (&mut self.net, load.net.map(|n| (n.down + n.up) as f32)),
            (&mut self.gpu, load.gpu.map(|g| g.busy)),
        ] {
            if let Some(value) = value {
                push(history, value);
            }
        }
        // Пока окно свёрнуто, замеры копятся: догонять их все незачем.
        self.lag = (self.lag + 1.0).min(2.0);
    }

    /// Сдвигает графики на прошедшее время. Возвращает, через сколько нужен следующий кадр;
    /// `None`, если движение закончено.
    pub fn advance(&mut self, seconds: f32, animate: bool) -> Option<Duration> {
        let top = scale(self.net.iter().copied().fold(MIN_SPEED, f32::max));
        if !animate || self.net_top == 0.0 {
            self.net_top = top;
        }
        if !animate {
            self.lag = 0.0;
            return None;
        }
        // Замер в секунду: столько же проезжает график. Лишнее отставание сокращается быстрее.
        self.lag = (self.lag - seconds * self.lag.max(1.0)).max(0.0);
        self.net_top = approach(self.net_top, top, seconds, top * 0.002);
        if self.net_top != top {
            // Смена масштаба — движение быстрое, ему нужны все кадры.
            return Some(Duration::ZERO);
        }
        (self.lag > 0.0).then_some(CALM_FRAME)
    }

    pub fn show(&mut self, ui: &mut Ui, s: &Snapshot) {
        let gap = ui.spacing().item_spacing.x;
        ui.spacing_mut().item_spacing.x = 12.0;
        let threads: u32 = s.processes.iter().map(|p| p.threads).sum();
        let percent = |v: f32| format!("{v:.0}%");
        let missing = || tr("нет данных", "no data").to_owned();
        let dash = || "–".to_owned();
        let load = &s.load;
        let mut toggled = false;
        ui.columns(5, |c| {
            let graph = |title, color, history| Graph {
                title,
                color,
                history,
                lag: self.lag,
                top: 100.0,
                describe: &percent,
                opened: None,
            };
            let detail = say!("потоков: {threads}", "threads: {threads}");
            let detail = match load.cpu_clock {
                Some(hz) => format!("{}, {detail}", clock(hz)),
                None => detail,
            };
            let cpu = Graph { opened: Some(self.show_cores), ..graph(tr("Процессор", "Processor"), CPU, &self.cpu) };
            toggled = cpu.show(&mut c[0], &percent(s.cpu), &detail);

            let detail = of(s.mem_used, s.mem_total);
            let value = percent(mem_percent(s));
            graph(tr("Память", "Memory"), MEMORY, &self.memory).show(&mut c[1], &value, &detail);

            let value = load.disk.map_or_else(dash, |d| percent(d.busy));
            let detail = load.disk.map_or_else(missing, |d| pair(tr("чтение", "read"), d.read, tr("запись", "write"), d.write));
            graph(tr("Диск", "Disk"), DISK, &self.disk).show(&mut c[2], &value, &detail);

            let value = load.net.map_or_else(dash, |n| speed(n.down + n.up));
            let detail = load.net.map_or_else(missing, |n| pair("↓", n.down, "↑", n.up));
            let net = Graph {
                top: self.net_top,
                describe: &|v| speed(f64::from(v)),
                ..graph(tr("Сеть", "Network"), NET, &self.net)
            };
            net.show(&mut c[3], &value, &detail);

            let value = load.gpu.map_or_else(dash, |g| percent(g.busy));
            let detail = load.gpu.map_or_else(missing, |g| {
                let sensors = [g.temperature.map(|t| format!("{t:.0} °C")), g.clock.map(clock)];
                let memory = match g.memory_total {
                    0 => tr("без своей памяти", "no memory of its own").into(),
                    total => say!("память {}", "memory {}", of(g.memory_used, total)),
                };
                let parts: Vec<String> = sensors.into_iter().flatten().chain([memory]).collect();
                parts.join(", ")
            });
            graph(tr("Видеокарта", "Graphics"), GPU, &self.gpu).show(&mut c[4], &value, &detail);
        });
        ui.spacing_mut().item_spacing.x = gap;
        self.show_cores ^= toggled;
        if self.show_cores {
            self.core_grid(ui);
        }
    }

    /// Маленькие графики всех потоков процессора. Номера с нуля, как в Windows.
    fn core_grid(&self, ui: &mut Ui) {
        const GAP: f32 = 6.0;
        if self.cores.is_empty() {
            return;
        }
        let (columns, rows) = grid(self.cores.len());
        let height = if rows > 2 { 24.0 } else { 40.0 };
        let total = rows as f32 * (height + GAP) - GAP;
        ui.add_space(4.0);
        let (area, _) =
            ui.allocate_exact_size(Vec2::new(ui.available_width(), total), Sense::hover());
        let width = (area.width() + GAP) / columns as f32 - GAP;
        let (weak, strong) = (ui.visuals().weak_text_color(), ui.visuals().strong_text_color());
        for (i, history) in self.cores.iter().enumerate() {
            let cell = Vec2::new((i % columns) as f32, (i / columns) as f32);
            let corner = area.min + cell * (Vec2::new(width, height) + Vec2::splat(GAP));
            let rect = Rect::from_min_size(corner, Vec2::new(width, height));
            let painter = ui.painter_at(rect);
            painter.rect_filled(rect, 3.0, ui.visuals().extreme_bg_color);
            let describe = |v: f32| format!("{v:.0}%");
            let graph = Graph {
                title: "",
                color: CPU,
                history,
                lag: self.lag,
                top: 100.0,
                describe: &describe,
                opened: None,
            };
            graph.plot(&painter, rect, 1.0);
            let font = FontId::proportional(10.5);
            let left = rect.min + Vec2::new(4.0, 1.0);
            painter.text(left, Align2::LEFT_TOP, i, font.clone(), weak);
            let value = history.back().map_or_else(String::new, |v| describe(*v));
            let right = rect.right_top() + Vec2::new(-4.0, 1.0);
            painter.text(right, Align2::RIGHT_TOP, value, font, strong);
        }
    }
}

/// Столбцы и ряды: до 8 потоков в один ряд, до 32 в два, дальше по 16 в ряд.
fn grid(cores: usize) -> (usize, usize) {
    let rows = match cores {
        0..=8 => 1,
        9..=32 => 2,
        _ => cores.div_ceil(16),
    };
    (cores.div_ceil(rows).max(1), rows)
}

struct Graph<'a> {
    title: &'a str,
    color: Color32,
    history: &'a History,
    lag: f32,
    /// Значение у верхнего края.
    top: f32,
    describe: &'a dyn Fn(f32) -> String,
    /// Для графика, который раскрывается щелчком: раскрыт ли он.
    opened: Option<bool>,
}

impl Graph<'_> {
    /// `true`, если по графику щёлкнули.
    fn show(&self, ui: &mut Ui, value: &str, detail: &str) -> bool {
        ui.spacing_mut().item_spacing.x = 4.0;
        ui.horizontal(|ui| {
            ui.label(RichText::new(self.title).strong());
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.add(Label::new(RichText::new(value).strong()).truncate());
            });
        });
        let size = Vec2::new(ui.available_width(), HEIGHT);
        let sense = if self.opened.is_some() { Sense::click() } else { Sense::hover() };
        let (rect, mut response) = ui.allocate_exact_size(size, sense);
        if self.opened.is_some() {
            response = response.on_hover_cursor(CursorIcon::PointingHand);
        }
        self.paint(ui, rect, response.hover_pos());
        // В узком окне подпись обрезается, целиком она видна при наведении.
        ui.add(Label::new(RichText::new(detail).size(11.0).weak()).selectable(false).truncate());
        response.clicked()
    }

    /// Где на графике находится замер номер `i`. Новый выезжает из-за правого края,
    /// старый уходит за левый.
    fn point(&self, rect: Rect, i: usize, v: f32) -> Pos2 {
        let step = rect.width() / (SPAN - 1) as f32;
        let last = self.history.len().saturating_sub(1);
        Pos2::new(
            rect.right() - ((last - i) as f32 - self.lag) * step,
            egui::lerp(rect.bottom()..=rect.top() + 2.0, (v / self.top).clamp(0.0, 1.0)),
        )
    }

    /// Линия и заливка под ней.
    fn plot(&self, painter: &Painter, rect: Rect, width: f32) {
        let points: Vec<Pos2> =
            self.history.iter().enumerate().map(|(i, v)| self.point(rect, i, *v)).collect();
        area(painter, rect, points, width, self.color);
    }

    fn paint(&self, ui: &Ui, rect: Rect, pointer: Option<Pos2>) {
        let painter = ui.painter_at(rect);
        let visuals = ui.visuals();
        painter.rect_filled(rect, 4.0, visuals.extreme_bg_color);

        let step = rect.width() / (SPAN - 1) as f32;
        let last = self.history.len().saturating_sub(1);
        self.plot(&painter, rect, 1.5);

        let weak = visuals.weak_text_color();
        for quarter in 1..4 {
            let y = rect.bottom() - rect.height() * quarter as f32 / 4.0;
            painter.hline(rect.x_range(), y, Stroke::new(1.0, weak.gamma_multiply(0.25)));
        }
        let corner = rect.min + Vec2::new(4.0, 1.0);
        let small = FontId::proportional(10.5);
        painter.text(corner, Align2::LEFT_TOP, (self.describe)(self.top), small.clone(), weak);
        if let Some(opened) = self.opened {
            let text = if opened { tr("▼ по ядрам", "▼ by core") } else { tr("► по ядрам", "► by core") };
            let corner = rect.right_top() + Vec2::new(-4.0, 1.0);
            painter.text(corner, Align2::RIGHT_TOP, text, small, visuals.text_color());
        }

        let Some(pointer) = pointer else { return };
        let ago = ((rect.right() - pointer.x) / step + self.lag).round().max(0.0) as usize;
        // Слева, где истории ещё нет, показывать нечего.
        let Some(i) = last.checked_sub(ago).filter(|_| !self.history.is_empty()) else { return };
        let v = self.history[i];
        let at = self.point(rect, i, v);
        let text = match ago {
            0 => say!("{} сейчас", "{} now", (self.describe)(v)),
            ago => say!("{}, {ago} с назад", "{}, {ago} s ago", (self.describe)(v)),
        };
        mark(ui, &painter, rect, at, text, self.color);
    }
}

/// Линия и заливка под ней.
pub fn area(painter: &Painter, rect: Rect, points: Vec<Pos2>, width: f32, color: Color32) {
    if points.len() < 2 {
        return;
    }
    let mut fill = Mesh::default();
    for (i, p) in points.iter().enumerate() {
        // Чем выше точка, тем гуще цвет под ней.
        let height = (rect.bottom() - p.y) / rect.height();
        fill.colored_vertex(*p, color.gamma_multiply(0.18 + 0.4 * height));
        fill.colored_vertex(Pos2::new(p.x, rect.bottom()), color.gamma_multiply(0.06));
        if i > 0 {
            let n = i as u32 * 2;
            fill.add_triangle(n - 2, n - 1, n);
            fill.add_triangle(n - 1, n, n + 1);
        }
    }
    painter.add(fill);
    painter.line(points, Stroke::new(width, color));
}

/// Вертикальная линия через точку графика и подпись рядом с ней.
pub fn mark(ui: &Ui, painter: &Painter, rect: Rect, at: Pos2, text: String, color: Color32) {
    let visuals = ui.visuals();
    let strong = visuals.strong_text_color();
    painter.vline(at.x, rect.y_range(), Stroke::new(1.0, strong.gamma_multiply(0.5)));
    painter.circle_filled(at, 3.0, color);
    let galley = painter.layout_no_wrap(text, FontId::proportional(12.5), strong);
    let frame = galley.size() + Vec2::new(10.0, 6.0);
    // Подпись держится рядом с линией, но не выходит за край графика.
    let x = if at.x + 8.0 + frame.x > rect.right() { at.x - 8.0 - frame.x } else { at.x + 8.0 };
    let x = x.clamp(rect.left(), (rect.right() - frame.x).max(rect.left()));
    let place = Rect::from_min_size(Pos2::new(x, rect.top() + 6.0), frame);
    painter.rect_filled(place, 4.0, visuals.window_fill);
    painter.rect_stroke(place, 4.0, visuals.window_stroke, StrokeKind::Inside);
    painter.galley(place.min + Vec2::new(5.0, 3.0), galley, strong);
}

/// Плавно приближает значение к цели; ближе `snap` сразу становится ей равным.
pub fn approach(value: f32, target: f32, seconds: f32, snap: f32) -> f32 {
    let next = target + (value - target) * (-seconds * 8.0).exp();
    if (next - target).abs() <= snap { target } else { next }
}

/// Запас в две точки: одна выезжает справа, другая ещё видна у левого края.
fn push(history: &mut History, value: f32) {
    if history.len() == SPAN + 2 {
        history.pop_front();
    }
    history.push_back(value);
}

/// Ближайшее сверху круглое число: 1, 2 или 5 с нулями, в КБ/с или МБ/с.
pub fn scale(speed: f32) -> f32 {
    let unit = if speed > 1000.0 * 1024.0 { 1024.0 * 1024.0 } else { 1024.0 };
    let value = speed / unit;
    let power = 10f32.powf(value.log10().floor());
    let round = [1.0, 2.0, 5.0].into_iter().find(|n| n * power >= value * 0.999).unwrap_or(10.0);
    round * power * unit
}

pub fn mem_percent(s: &Snapshot) -> f32 {
    if s.mem_total == 0 { 0.0 } else { s.mem_used as f32 / s.mem_total as f32 * 100.0 }
}

fn of(used: u64, total: u64) -> String {
    let gib = |bytes: u64| bytes as f64 / 1024.0 / 1024.0 / 1024.0;
    say!("{:.1} из {:.1} ГБ", "{:.1} of {:.1} GB", gib(used), gib(total))
}

/// Частота процессора или видеокарты.
pub fn clock(hz: f64) -> String {
    match hz {
        1e9.. => say!("{:.1} ГГц", "{:.1} GHz", hz / 1e9),
        _ => say!("{:.0} МГц", "{:.0} MHz", hz / 1e6),
    }
}

/// Две скорости в общих единицах, чтобы их было легко сравнить.
fn pair(first: &str, a: f64, second: &str, b: f64) -> String {
    let mib = 1024.0 * 1024.0;
    if a.max(b) < mib {
        say!("{first} {:.0}, {second} {:.0} КБ/с", "{first} {:.0}, {second} {:.0} KB/s", (a / 1024.0).ceil(), (b / 1024.0).ceil())
    } else {
        say!("{first} {:.1}, {second} {:.1} МБ/с", "{first} {:.1}, {second} {:.1} MB/s", a / mib, b / mib)
    }
}

pub fn speed(bytes: f64) -> String {
    if bytes < 1024.0 * 1024.0 {
        say!("{:.0} КБ/с", "{:.0} KB/s", (bytes / 1024.0).ceil())
    } else {
        say!("{:.1} МБ/с", "{:.1} MB/s", bytes / 1024.0 / 1024.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scale_is_round_and_not_lower() {
        let kib = 1024.0;
        assert_eq!(scale(100.0 * kib), 100.0 * kib);
        assert_eq!(scale(130.0 * kib), 200.0 * kib);
        assert_eq!(scale(700.0 * kib), 1000.0 * kib);
        assert_eq!(scale(3.0 * kib * kib), 5.0 * kib * kib);
        for i in 1..2000 {
            let speed = MIN_SPEED + i as f32 * 90_000.0;
            assert!(scale(speed) >= speed * 0.998 && scale(speed) <= speed * 2.6, "{speed}");
        }
    }

    #[test]
    fn grid_has_room_for_every_core() {
        assert_eq!(grid(4), (4, 1));
        assert_eq!(grid(12), (6, 2));
        assert_eq!(grid(16), (8, 2));
        assert_eq!(grid(64), (16, 4));
        for n in 1..=64 {
            let (columns, rows) = grid(n);
            assert!(columns * rows >= n && columns <= 16 && rows <= 4, "{n}");
        }
    }

    #[test]
    fn graph_glides_and_stops() {
        let mut graphs = Graphs::default();
        let snapshot = Snapshot { has_rates: true, ..Snapshot::default() };
        graphs.add(&snapshot);
        let mut previous = graphs.lag;
        let mut frames = 0;
        while let Some(pause) = graphs.advance(1.0 / 60.0, true) {
            assert_eq!(pause, CALM_FRAME);
            assert!(graphs.lag < previous);
            previous = graphs.lag;
            frames += 1;
        }
        assert!((58..=61).contains(&frames), "{frames}");
        // Без анимации новый замер виден сразу.
        graphs.add(&snapshot);
        assert!(graphs.advance(0.016, false).is_none() && graphs.lag == 0.0);
        for _ in 0..200 {
            graphs.add(&snapshot);
        }
        assert_eq!(graphs.cpu.len(), SPAN + 2);
        assert!(graphs.lag <= 2.0);
        // Меняется масштаб сети: нужны все кадры.
        let mut busy = snapshot.clone();
        busy.load.net = Some(crate::load::Net { down: 9e6, up: 0.0 });
        graphs.advance(0.016, true);
        graphs.add(&busy);
        assert_eq!(graphs.advance(0.016, true), Some(Duration::ZERO));
    }
}
