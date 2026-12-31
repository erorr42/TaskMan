//! Верхняя полоса окна: вкладки, быстрые кнопки и свои кнопки «Свернуть», «Развернуть», «Закрыть».

use egui::{
    Area, Color32, CornerRadius, Id, Order, Painter, Pos2, Rect, Response, Sense, Shape, Stroke,
    StrokeKind, Ui, Vec2, ViewportCommand, WindowLevel, pos2, vec2,
};

use crate::lang::tr;
use crate::model::SortBy;
use crate::tabs::Tab;
use crate::overlay;
use crate::{ACCENT, App, KILL_COLOR};

const HEIGHT: f32 = 40.0;
const TOOL: f32 = 34.0;
const CONTROL: f32 = 42.0;

/// За какие места полосы можно таскать окно: за всё, кроме кнопок.
#[derive(Clone, Debug)]
pub struct Caption {
    pub bar: Rect,
    pub buttons: Vec<Rect>,
}

impl Caption {
    pub fn id() -> Id {
        Id::unique("caption")
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Look {
    Plain,
    /// Включено: рисуется цветом выделения.
    On,
    Off,
    Close,
}

type Draw = fn(&Painter, Pos2, Stroke);

impl App {
    pub fn title_bar(&mut self, ui: &mut Ui) {
        let size = vec2(ui.available_width(), HEIGHT);
        let (bar, _) = ui.allocate_exact_size(size, Sense::hover());
        logo(ui.painter(), pos2(bar.left() + 21.0, bar.center().y));

        let mut right = bar.right();
        let mut place = |width: f32| {
            right -= width;
            Rect::from_min_size(pos2(right, bar.top()), vec2(width, HEIGHT))
        };
        let controls = [place(CONTROL + 2.0), place(CONTROL), place(CONTROL)];
        let line = place(9.0).center().x;
        let tools = [(); 6].map(|()| place(TOOL));

        let tabs = Rect::from_min_max(
            pos2(bar.left() + 40.0, bar.top()),
            pos2(tools[5].left() - 4.0, bar.bottom()),
        );
        let builder = egui::UiBuilder::new()
            .max_rect(tabs)
            .layout(egui::Layout::left_to_right(egui::Align::Center));
        let tabs = ui.scope_builder(builder, |ui| self.tab_bar(ui)).inner;

        let color = ui.visuals().widgets.noninteractive.bg_stroke.color;
        ui.painter().vline(line, bar.center().y - 8.0..=bar.center().y + 8.0, (1.0, color));
        self.tools(ui, tools);
        window_buttons(ui.ctx(), controls);

        let mut buttons = vec![tabs];
        buttons.extend(controls.into_iter().chain(tools));
        // Щелчок мимо открытого меню должен закрыть меню, а не достаться рамке окна.
        if egui::Popup::is_any_open(ui.ctx()) {
            buttons = vec![bar];
        }
        ui.data_mut(|d| d.insert_temp(Caption::id(), Caption { bar, buttons }));
    }

    fn tools(&mut self, ui: &mut Ui, [admin, pin, mini, game, graphs, columns]: [Rect; 6]) {
        self.admin_button(ui, admin);

        let (look, hint) = match self.game_is_on() {
            true => (Look::On, tr("Игровой режим включён", "Game mode is on")),
            false => (Look::Plain, tr("Игровой режим: другие программы не мешают игре", "Game mode: other programs do not disturb the game")),
        };
        if button(ui, "game", game, hint, look, draw_gamepad).clicked() {
            self.open_game();
        }

        let (look, hint) = match self.on_top {
            true => (Look::On, tr("Не держать поверх других окон", "Stop keeping on top")),
            false => (Look::Plain, tr("Держать поверх других окон", "Keep on top of other windows")),
        };
        if button(ui, "pin", pin, hint, look, draw_pin).clicked() {
            self.on_top = !self.on_top;
            let level =
                if self.on_top { WindowLevel::AlwaysOnTop } else { WindowLevel::Normal };
            ui.send_viewport_cmd(ViewportCommand::WindowLevel(level));
        }

        let shown = self.shared.overlay.is_on();
        let look = match shown {
            true => Look::On,
            false => Look::Plain,
        };
        let hint = tr(
            "Мини-окно с нагрузкой поверх игр и других программ",
            "A mini window with the load on top of games and other programs",
        );
        let response = button(ui, "overlay", mini, hint, look, draw_overlay);
        egui::Popup::menu(&response)
            .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
            .show(|ui| self.overlay_menu(ui));

        // Эти две кнопки относятся только к списку процессов.
        let here = self.tab == Tab::Processes;
        let (look, hint) = match self.show_graphs {
            true => (Look::On, tr("Скрыть графики", "Hide graphs")),
            false => (Look::Plain, tr("Показать графики", "Show graphs")),
        };
        let look = if here { look } else { Look::Off };
        if button(ui, "graphs", graphs, hint, look, draw_graphs).clicked() {
            self.show_graphs = !self.show_graphs;
            ui.request_repaint();
        }
        let look = if here { Look::Plain } else { Look::Off };
        let response = button(ui, "columns", columns, tr("Выбрать столбцы", "Choose columns"), look, draw_columns);
        egui::Popup::menu(&response)
            .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
            .show(|ui| self.column_menu(ui));
    }

    fn overlay_menu(&mut self, ui: &mut Ui) {
        // Иначе длинные пояснения растянули бы меню на весь экран.
        ui.set_width(320.0);
        let overlay = &self.shared.overlay;
        let mut on = overlay.is_on();
        if ui.checkbox(&mut on, tr("Показывать мини-окно", "Show the mini window")).changed() {
            overlay.set(on);
        }
        ui.separator();
        let mut look = overlay.look();
        let before = look.clone();
        for (item, title, _) in overlay::ITEMS {
            let mut shown = look.items.contains(&item);
            if ui.checkbox(&mut shown, title.get()).changed() {
                match shown {
                    true => look.items.push(item),
                    false => look.items.retain(|i| *i != item),
                }
            }
        }
        if look.items.contains(&overlay::Item::Fps) && !self.is_admin {
            let note = tr(
                "Для FPS нужны права администратора: нажмите на щит вверху",
                "FPS needs administrator rights: press the shield above",
            );
            let note = egui::RichText::new(note).color(ui.visuals().warn_fg_color);
            // Меню растягивает строки по ширине, а здесь слова разъехались бы.
            ui.with_layout(egui::Layout::top_down(egui::Align::Min), |ui| ui.label(note));
        }
        ui.separator();
        ui.horizontal(|ui| {
            for (size, title) in overlay::SIZES {
                ui.selectable_value(&mut look.size, size, title.get());
            }
        });
        let slider = egui::Slider::new(&mut look.transparency, 0..=overlay::MAX_TRANSPARENCY).suffix("%");
        ui.add(slider.text(tr("прозрачность фона", "background transparency")));
        ui.separator();
        ui.checkbox(&mut look.pass_clicks, tr("Пропускать щелчки сквозь полоску", "Let clicks pass through"));
        let note = match look.pass_clicks {
            true => tr("Чтобы передвинуть полоску, снимите эту галочку.", "To move the strip, clear this checkbox."),
            false => tr("Полоску можно перетащить мышью.", "Drag the strip to move it."),
        };
        ui.label(egui::RichText::new(note).weak());
        if look != before {
            overlay.set_look(look);
        }
    }

    /// Какие столбцы показывать и в чём измерять память.
    pub fn column_menu(&mut self, ui: &mut Ui) {
        ui.set_min_width(190.0);
        let before = self.columns.clone();
        for (column, title) in crate::COLUMNS {
            if column == SortBy::Name {
                continue;
            }
            let mut on = self.columns.contains(&column);
            if ui.checkbox(&mut on, title.get()).changed() {
                // Порядок столбцов всегда один и тот же.
                let old = std::mem::take(&mut self.columns);
                let keep = |c: &SortBy| if *c == column { on } else { old.contains(c) };
                self.columns = crate::COLUMNS.iter().map(|c| c.0).filter(keep).collect();
                if !on && self.sort == column {
                    (self.sort, self.descending) = (SortBy::Name, false);
                    self.dirty = true;
                }
            }
        }
        ui.separator();
        ui.checkbox(&mut self.memory_percent, tr("Память в процентах", "Memory as a percentage"));
        if self.columns != before {
            self.want_columns(ui.ctx());
            ui.request_repaint();
        }
    }
}

/// Рисуются поверх диалогов: закрыть или свернуть окно можно всегда.
fn window_buttons(ctx: &egui::Context, [close, maximize, minimize]: [Rect; 3]) {
    let maximized = ctx.input(|i| i.viewport().maximized.unwrap_or(false));
    let all = close.union(minimize);
    Area::new(Id::unique("window_buttons"))
        .order(Order::Tooltip)
        .interactable(true)
        .fixed_pos(all.min)
        .constrain(false)
        .show(ctx, |ui| {
            ui.set_min_size(all.size());
            if button(ui, "minimize", minimize, tr("Свернуть", "Minimize"), Look::Plain, draw_minimize).clicked() {
                ui.send_viewport_cmd(ViewportCommand::Minimized(true));
            }
            let (hint, draw): (_, Draw) = match maximized {
                true => (tr("Свернуть в окно", "Restore"), draw_restore),
                false => (tr("Развернуть", "Maximize"), draw_maximize),
            };
            if button(ui, "maximize", maximize, hint, Look::Plain, draw).clicked() {
                ui.send_viewport_cmd(ViewportCommand::Maximized(!maximized));
            }
            if button(ui, "close", close, tr("Закрыть", "Close"), Look::Close, draw_close).clicked() {
                ui.send_viewport_cmd(ViewportCommand::Close);
            }
        });
}

/// Щелчок принимает вся высота полосы, а подсвечивается плитка поменьше.
fn button(ui: &Ui, id: &str, rect: Rect, hint: &str, look: Look, draw: Draw) -> Response {
    let enabled = look != Look::Off;
    let sense = if enabled { Sense::click() } else { Sense::hover() };
    let response = ui.interact(rect, Id::unique(id), sense);
    response.widget_info(|| {
        egui::WidgetInfo::labeled(egui::Role::Button, enabled, hint)
    });
    let hover = ui.ctx().animate_bool(response.id, enabled && response.hovered());
    let held = enabled && response.is_pointer_button_down_on();
    let visuals = ui.visuals();
    let tile = Rect::from_center_size(rect.center(), vec2(rect.width() - 4.0, 28.0));
    let fill = match look {
        Look::Close => KILL_COLOR,
        _ => visuals.text_color().gamma_multiply(if held { 0.22 } else { 0.13 }),
    };
    if hover > 0.0 {
        ui.painter().rect_filled(tile, 8.0, fill.gamma_multiply(hover));
    }
    let focused = ui.input(|i| i.focused);
    let color = match look {
        Look::Off => visuals.weak_text_color().gamma_multiply(0.45),
        Look::On => ACCENT,
        Look::Close if hover > 0.5 => Color32::WHITE,
        _ if hover > 0.5 || focused => visuals.text_color(),
        _ => visuals.weak_text_color(),
    };
    draw(ui.painter(), sharp(ui, rect.center()), Stroke::new(1.4, color));
    if enabled { response.on_hover_text(hint) } else { response }
}

/// Середина пикселя: тонкие прямые линии остаются чёткими.
fn sharp(ui: &Ui, at: Pos2) -> Pos2 {
    let scale = ui.pixels_per_point();
    let round = |v: f32| ((v * scale).floor() + 0.5) / scale;
    pos2(round(at.x), round(at.y))
}

pub fn admin_tool(ui: &Ui, rect: Rect, hint: &str, is_admin: bool, waiting: bool) -> Response {
    match (is_admin, waiting) {
        (true, _) => button(ui, "admin", rect, hint, Look::On, draw_shield_on),
        (_, true) => button(ui, "admin", rect, hint, Look::Off, draw_shield),
        _ => button(ui, "admin", rect, hint, Look::Plain, draw_shield),
    }
}

fn line(p: &Painter, c: Pos2, points: &[(f32, f32)], stroke: Stroke) {
    p.add(Shape::line(points.iter().map(|&(x, y)| c + vec2(x, y)).collect(), stroke));
}

fn frame(p: &Painter, c: Pos2, size: Vec2, radius: impl Into<CornerRadius>, stroke: Stroke) {
    p.rect_stroke(Rect::from_center_size(c, size), radius, stroke, StrokeKind::Middle);
}

fn draw_minimize(p: &Painter, c: Pos2, s: Stroke) {
    line(p, c, &[(-5.0, 0.0), (5.0, 0.0)], s);
}

fn draw_maximize(p: &Painter, c: Pos2, s: Stroke) {
    frame(p, c, Vec2::splat(10.0), 2.0, s);
}

fn draw_restore(p: &Painter, c: Pos2, s: Stroke) {
    frame(p, c + vec2(-1.0, 1.0), Vec2::splat(8.0), 1.5, s);
    line(p, c, &[(-2.0, -5.0), (3.0, -5.0), (4.5, -4.5), (5.0, -3.0), (5.0, 2.0)], s);
}

fn draw_close(p: &Painter, c: Pos2, s: Stroke) {
    line(p, c, &[(-4.5, -4.5), (4.5, 4.5)], s);
    line(p, c, &[(-4.5, 4.5), (4.5, -4.5)], s);
}

fn draw_columns(p: &Painter, c: Pos2, s: Stroke) {
    frame(p, c, vec2(14.0, 12.0), 3.0, s);
    line(p, c, &[(-2.0, -6.0), (-2.0, 6.0)], s);
    line(p, c, &[(3.0, -6.0), (3.0, 6.0)], s);
}

fn draw_overlay(p: &Painter, c: Pos2, s: Stroke) {
    frame(p, c, vec2(15.0, 12.0), 3.0, s);
    let strip = Rect::from_center_size(c + vec2(0.0, -2.0), vec2(9.0, 3.0));
    p.rect_filled(strip, 1.0, s.color);
}

fn draw_gamepad(p: &Painter, c: Pos2, s: Stroke) {
    frame(p, c, vec2(16.0, 10.0), 5.0, s);
    line(p, c, &[(-6.0, 0.0), (-2.0, 0.0)], s);
    line(p, c, &[(-4.0, -2.0), (-4.0, 2.0)], s);
    p.circle_filled(c + vec2(3.0, 1.0), 1.1, s.color);
    p.circle_filled(c + vec2(5.5, -1.0), 1.1, s.color);
}

fn draw_graphs(p: &Painter, c: Pos2, s: Stroke) {
    line(p, c, &[(-7.0, -6.0), (-7.0, 6.0), (7.0, 6.0)], s);
    line(p, c, &[(-4.0, 2.0), (-1.0, -2.0), (2.0, 1.0), (6.0, -5.0)], s);
}

fn draw_pin(p: &Painter, c: Pos2, s: Stroke) {
    line(p, c, &[(-3.5, -6.5), (3.5, -6.5)], s);
    line(p, c, &[(-2.5, -6.5), (-2.5, -1.5), (-5.0, 1.5), (5.0, 1.5), (2.5, -1.5), (2.5, -6.5)], s);
    line(p, c, &[(0.0, 1.5), (0.0, 7.0)], s);
}

const SHIELD: [(f32, f32); 9] = [
    (0.0, -7.0),
    (5.5, -5.0),
    (5.5, 0.0),
    (4.0, 4.0),
    (0.0, 7.0),
    (-4.0, 4.0),
    (-5.5, 0.0),
    (-5.5, -5.0),
    (0.0, -7.0),
];

fn draw_shield(p: &Painter, c: Pos2, s: Stroke) {
    line(p, c, &SHIELD, s);
}

fn draw_shield_on(p: &Painter, c: Pos2, s: Stroke) {
    let points = SHIELD[..8].iter().map(|&(x, y)| c + vec2(x, y)).collect();
    p.add(Shape::convex_polygon(points, s.color, s));
    line(p, c, &[(-2.5, 0.0), (-0.5, 2.0), (3.0, -2.0)], Stroke::new(1.6, Color32::WHITE));
}

/// Тот же пульс, что на значке программы.
fn logo(p: &Painter, c: Pos2) {
    let tile = Rect::from_center_size(c, Vec2::splat(22.0));
    p.rect_filled(tile, 6.0, Color32::from_rgb(36, 42, 52));
    let pulse = [(-8.0, 1.0), (-4.5, 1.0), (-2.0, -5.5), (1.5, 6.0), (4.0, 1.0), (8.0, 1.0)];
    line(p, c, &pulse, Stroke::new(1.8, ACCENT));
}
