//! Проверка окна без экрана: события подаются прямо в egui.

use super::*;
use egui::{Event, Modifiers, PointerButton, RawInput, Shape};
use std::process::{Child, Command, Stdio};

struct Harness {
    ctx: egui::Context,
    app: App,
    out: Output,
    texts: Vec<(String, Pos2)>,
    time: f64,
    /// Через сколько окно само попросило следующий кадр.
    pause: Duration,
    dropped: Vec<egui::DroppedFileHandle>,
    hovered: Vec<egui::HoveredFile>,
    /// О чём программа попросила окно.
    commands: Vec<egui::ViewportCommand>,
}

impl Harness {
    fn new(snapshot: Snapshot) -> Self {
        let (out, samples) = feed();
        let (wake, _) = channel();
        assert!(out.send(Ok(snapshot)));
        let mut h = Self {
            ctx: egui::Context::default(),
            app: App::with_channels(samples, wake),
            out,
            texts: Vec::new(),
            time: 0.0,
            pause: Duration::MAX,
            dropped: Vec::new(),
            hovered: Vec::new(),
            commands: Vec::new(),
        };
        h.settle();
        h
    }

    fn frame(&mut self, events: Vec<Event>) {
        // Дольше 0,8 с между нажатием и отпусканием egui считает удержанием, а не щелчком.
        self.time += 0.2;
        let input = RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(930.0, 680.0))),
            time: Some(self.time),
            dropped_files: std::mem::take(&mut self.dropped),
            hovered_files: self.hovered.clone(),
            events,
            ..Default::default()
        };
        let mut output = self.ctx.run_ui(input, |ui| self.app.show(ui));
        self.pause = output.viewport_output.values().map(|v| v.repaint_delay).min().unwrap();
        self.commands.extend(output.viewport_output.values().flat_map(|v| v.commands.clone()));
        self.texts.clear();
        for clipped in output.shapes.drain(..) {
            gather(&clipped.shape, &mut self.texts);
        }
        // Текстуры в тесте никуда не загружаются.
        output.textures_delta.clear();
    }

    fn settle(&mut self) {
        for _ in 0..3 {
            self.frame(vec![]);
        }
    }

    fn wait_for(&mut self, text: &str) {
        for _ in 0..500 {
            self.frame(vec![]);
            if self.shows(text) {
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!("не дождались «{text}»: {:?}", self.texts);
    }

    fn position(&self, text: &str) -> Pos2 {
        let found = self.texts.iter().rev().find(|(t, _)| t == text);
        found.unwrap_or_else(|| panic!("нет «{text}» среди {:?}", self.texts)).1
    }

    fn shows(&self, part: &str) -> bool {
        self.texts.iter().any(|(t, _)| t.contains(part))
    }

    /// Кнопки верхней полосы без надписей, их находим по имени.
    fn press(&mut self, id: &str) {
        let button = self.ctx.read_response(egui::Id::unique(id));
        self.click_at(button.unwrap_or_else(|| panic!("нет кнопки {id}")).rect.center(), PointerButton::Primary);
    }

    fn click_with(&mut self, text: &str, button: PointerButton) {
        self.click_at(self.position(text), button);
    }

    fn click_at(&mut self, pos: Pos2, button: PointerButton) {
        let press = |pressed| Event::PointerButton {
            pos,
            button,
            pressed,
            modifiers: Modifiers::NONE,
        };
        self.frame(vec![Event::PointerMoved(pos)]);
        self.frame(vec![press(true)]);
        self.frame(vec![press(false)]);
        self.settle();
    }

    fn click(&mut self, text: &str) {
        self.click_with(text, PointerButton::Primary);
    }

    fn key(&mut self, key: Key, modifiers: Modifiers) {
        let press = Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers,
        };
        self.frame(vec![Event::ModifiersChanged(modifiers), press]);
        self.frame(vec![Event::ModifiersChanged(Modifiers::NONE)]);
        self.settle();
    }

    fn order(&self) -> Vec<u32> {
        let list = &self.app.snapshot.processes;
        self.app.rows.rows.iter().map(|r| list[r.index].key.pid).collect()
    }
}

fn gather(shape: &Shape, texts: &mut Vec<(String, Pos2)>) {
    match shape {
        Shape::Text(t) => texts.push((
            t.galley.text().to_owned(),
            t.pos + t.galley.rect.center().to_vec2(),
        )),
        Shape::Vec(list) => list.iter().for_each(|s| gather(s, texts)),
        _ => {}
    }
}

fn process(pid: u32, parent: u32, name: &str, cpu: f32, memory: u64) -> Process {
    Process {
        key: ProcKey { pid, created: pid as i64 },
        parent,
        name: name.into(),
        title: name.into(),
        cpu,
        memory,
        threads: 1,
        ..Default::default()
    }
}

fn fake() -> Snapshot {
    Snapshot {
        processes: vec![
            process(900_010, 0, "alpha.exe", 1.0, 300 << 20),
            process(900_020, 900_010, "beta.exe", 7.0, 100 << 20),
            process(900_030, 0, "gamma.exe", 3.0, 200 << 20),
        ],
        cpu: 11.0,
        cores: vec![31.0, 32.0, 33.0, 34.0],
        mem_used: 4 << 30,
        mem_total: 8 << 30,
        has_rates: true,
        load: load::Load::default(),
    }
}

fn victim() -> (Child, Snapshot, String) {
    let child = Command::new("ping")
        .args(["-n", "30", "127.0.0.1"])
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    let mut snapshot = Collector::new().sample().unwrap();
    snapshot.processes.retain(|p| p.key.pid == child.id());
    let pid = child.id().to_string();
    (child, snapshot, pid)
}

#[test]
fn header_click_changes_sorting() {
    let mut h = Harness::new(fake());
    assert_eq!(h.order(), [900_020, 900_030, 900_010]);
    h.click("Память");
    // «Память» есть и над графиком; position берёт последнюю, то есть заголовок таблицы.
    assert_eq!(h.order(), [900_010, 900_030, 900_020]);
    h.click("Память ▼");
    assert_eq!(h.order(), [900_020, 900_030, 900_010]);
}

#[test]
fn search_and_tree_work() {
    let mut h = Harness::new(fake());
    h.click("Дерево");
    assert_eq!(h.order(), [900_030, 900_010, 900_020]);
    h.click("▼");
    assert_eq!(h.order(), [900_030, 900_010]);

    h.key(Key::F, Modifiers::COMMAND);
    h.frame(vec![Event::Text("BETA".into())]);
    h.settle();
    assert_eq!(h.order(), [900_020]);
    h.click("Очистить");
    assert_eq!(h.order(), [900_030, 900_010]);
}

#[test]
fn group_row_opens_and_closes() {
    let mut snapshot = fake();
    snapshot.processes[1].name = "alpha.exe".into();
    snapshot.processes[1].title = "alpha.exe".into();
    let mut h = Harness::new(snapshot);
    // 1 % + 7 %, 300 + 100 МБ; PID у общей строки нет.
    assert!(h.shows("alpha.exe (2)") && h.shows("8.0%") && h.shows("400.0 МБ"));
    assert!(!h.shows("900010") && !h.shows("900020"));

    h.click("alpha.exe (2)");
    assert!(h.shows("900010") && h.shows("900020"));
    h.click("900020");
    assert_eq!(h.app.selected.map(|k| k.pid), Some(900_020));

    // Сворачивание снимает выделение: Delete не должен действовать на скрытую строку.
    h.click("▼");
    assert!(!h.shows("900020") && h.app.selected.is_none());

    h.click("Группы");
    assert!(h.shows("900010") && !h.shows("alpha.exe (2)"));
}

#[test]
fn arrows_walk_through_list_and_groups() {
    let mut snapshot = fake();
    snapshot.processes[1].name = "alpha.exe".into();
    snapshot.processes[1].title = "alpha.exe".into();
    for pid in 1..60 {
        snapshot.processes.push(process(pid, 0, &format!("p{pid:02}.exe"), 0.0, 1));
    }
    let mut h = Harness::new(snapshot);
    let press = |h: &mut Harness, key| h.key(key, Modifiers::NONE);
    let chosen = |h: &Harness| (h.app.selected.map(|k| k.pid), h.app.selected_group.is_some());
    // Наверху группа: она выделяется целиком, а раскрывается стрелкой вправо или Enter.
    press(&mut h, Key::ArrowDown);
    assert_eq!(chosen(&h), (None, true));
    assert!(!h.shows("900020"));
    press(&mut h, Key::ArrowRight);
    assert!(h.shows("900020"));
    press(&mut h, Key::ArrowDown);
    assert_eq!(chosen(&h), (Some(900_020), false));
    press(&mut h, Key::ArrowLeft);
    assert_eq!(chosen(&h), (None, true));
    press(&mut h, Key::ArrowLeft);
    assert!(!h.shows("900020") && chosen(&h) == (None, true));

    // Delete спрашивает обо всей группе.
    press(&mut h, Key::Delete);
    assert!(h.shows("Завершить все процессы alpha.exe? Всего: 2"), "{:?}", h.texts);
    // Пока открыт вопрос, стрелки список не трогают.
    press(&mut h, Key::ArrowDown);
    assert_eq!(chosen(&h), (None, true));
    h.click("Отмена");

    // Последней строки сначала не видно, список прокручивается к ней сам.
    let last = h.app.rows.rows.last().unwrap().index;
    let last = h.app.snapshot.processes[last].key.pid;
    assert!(!h.shows(&format!("p{last:02}.exe")));
    press(&mut h, Key::End);
    assert!(chosen(&h) == (Some(last), false) && h.shows(&format!("p{last:02}.exe")));
    press(&mut h, Key::PageUp);
    assert!(chosen(&h).0.is_some_and(|pid| pid != last));
    press(&mut h, Key::Home);
    press(&mut h, Key::ArrowUp);
    assert_eq!(chosen(&h), (None, true));

    // В поле поиска стрелки остаются стрелками.
    h.key(Key::F, Modifiers::COMMAND);
    press(&mut h, Key::ArrowDown);
    assert_eq!(chosen(&h), (None, true));
}

#[test]
fn arrows_open_and_close_branches() {
    let mut h = Harness::new(fake());
    h.click("Дерево");
    h.click("900010");
    for (key, order, selected) in [
        (Key::ArrowLeft, &[900_030, 900_010][..], 900_010),
        (Key::ArrowRight, &[900_030, 900_010, 900_020], 900_010),
        (Key::ArrowDown, &[900_030, 900_010, 900_020], 900_020),
        (Key::ArrowLeft, &[900_030, 900_010, 900_020], 900_010),
    ] {
        h.key(key, Modifiers::NONE);
        assert_eq!((h.order().as_slice(), h.app.selected.unwrap().pid), (order, selected), "{key:?}");
    }
    h.key(Key::Enter, Modifiers::NONE);
    assert!(h.shows("Кто запустил"));
}

/// Настоящие службы этого компьютера. Ничего не запускается и не останавливается.
#[test]
fn services_are_listed_and_found_by_process() {
    let mut h = Harness::new(Collector::new().sample().unwrap());
    let list = h.app.snapshot.processes.clone();
    let manager = services::manager(&list).unwrap();
    let host = list.iter().find(|p| p.parent == manager && !services::inside(p.key.pid).is_empty()).unwrap();
    let title = services::inside(host.key.pid).remove(0);

    // Из списка процессов видно, какие службы внутри.
    h.app.apply(Action::Services("узел".into(), vec![host.key]));
    h.wait_for(&title);
    assert!(h.shows("Только узел") && h.shows("Работает") && h.shows("нужны права администратора"));
    h.click(&title);
    // Без прав администратора кнопка не нажимается.
    h.click("Остановить");
    assert!(!h.shows("Остановить службу"));
    h.click("Только узел  ×");
    h.click("Название или PID");
    h.frame(vec![Event::Text("RpcSs".into())]);
    h.settle();
    let rpc = h.texts.iter().filter(|t| t.0 == "Вместе с Windows").count();
    assert_eq!(rpc, 1, "{:?}", h.texts);

    // И обратно: от службы к процессу.
    let at = h.position("Вместе с Windows");
    h.click_at(at, PointerButton::Secondary);
    h.click("Показать процесс");
    assert!(h.app.tab == Tab::Processes && h.app.rows.matched >= 1);
}

#[test]
fn stopping_service_asks_first() {
    let mut h = Harness::new(fake());
    h.app.is_admin = true;
    let ctx = h.ctx.clone();
    h.app.open_tab(&ctx, Tab::Services);
    h.wait_for("Работает");
    // Ищем любую, которую можно остановить, и передумываем.
    let running: Vec<Pos2> = h.texts.iter().filter(|t| t.0 == "Работает").map(|t| t.1).collect();
    for at in running {
        h.click_at(at, PointerButton::Primary);
        h.click("Остановить");
        if h.shows("Остановить службу") {
            assert!(h.shows("могут перестать работать"));
            h.click("Отмена");
            assert!(!h.shows("Остановить службу") && h.app.message.is_none());
            return;
        }
    }
    panic!("на экране нет ни одной службы, которую можно остановить");
}

#[test]
fn delete_asks_first_and_cancel_keeps_process() {
    let (mut child, snapshot, pid) = victim();
    let mut h = Harness::new(snapshot);
    h.click(&pid);
    assert!(h.shows("PING.EXE") && h.app.path.is_some());
    h.key(Key::Delete, Modifiers::NONE);
    assert!(h.shows("Завершить PING.EXE"));
    h.click("Отмена");
    assert!(h.app.confirm.is_none());
    assert!(child.try_wait().unwrap().is_none());

    h.click("Завершить процесс");
    h.click("Завершить");
    assert_eq!(child.wait().unwrap().code(), Some(1));
    assert!(h.shows("Завершено процессов: 1"));

    // Процесс исчез из снимка — выделение сбрасывается.
    assert!(h.out.send(Ok(Snapshot::default())));
    h.settle();
    assert!(h.app.selected.is_none());
}

#[test]
fn whole_group_is_terminated_after_confirmation() {
    let (mut first, mut snapshot, _) = victim();
    let (mut second, other, _) = victim();
    let (mut third, outsider, _) = victim();
    snapshot.processes.extend(other.processes);
    // Третий такой же процесс под другим именем: в группу он не входит.
    snapshot.processes.extend(outsider.processes);
    snapshot.processes[2].name = "other.exe".into();
    snapshot.processes[2].title = "other.exe".into();
    let mut h = Harness::new(snapshot);

    h.click_with("PING.EXE (2)", PointerButton::Secondary);
    h.click("Завершить все процессы (2)");
    assert!(h.shows("Завершить все процессы PING.EXE? Всего: 2"));
    h.click("Отмена");
    assert!(first.try_wait().unwrap().is_none() && second.try_wait().unwrap().is_none());

    h.click_with("PING.EXE (2)", PointerButton::Secondary);
    h.click("Завершить все процессы (2)");
    // Один процесс закрылся сам, пока окно ждало ответа: это не ошибка.
    first.kill().unwrap();
    first.wait().unwrap();
    h.click("Завершить");
    assert_eq!(second.wait().unwrap().code(), Some(1));
    assert!(h.shows("Завершено процессов: 2"));
    let untouched = third.try_wait().unwrap().is_none();
    third.kill().unwrap();
    third.wait().unwrap();
    assert!(untouched);
}

#[derive(Debug)]
struct Dropped(std::path::PathBuf);

impl egui::DroppedFile for Dropped {
    fn path(&self) -> &std::path::Path {
        &self.0
    }

    fn bytes(&self) -> Result<Vec<u8>, String> {
        Err("не нужно".into())
    }
}

#[test]
fn dropped_folder_shows_holder_and_frees_it() {
    let folder = locks::tests::Folder::new("drop");
    let (mut child, _) = locks::tests::run_from(&folder);
    let mut h = Harness::new(fake());
    h.click("Кто держит файл");
    assert!(h.shows("Перетащите сюда"));
    h.click("Процессы");

    // Бросаем папку, находясь на другой вкладке.
    h.dropped = vec![Arc::new(Dropped(folder.0.clone()))];
    h.frame(vec![]);
    h.wait_for("Мешают процессы: 1");
    assert!(h.shows("занят.exe") && h.shows(&child.id().to_string()));

    h.click("Завершить");
    assert!(child.try_wait().unwrap().is_none(), "завершён без подтверждения");
    h.click("Завершить");
    assert_eq!(child.wait().unwrap().code(), Some(1));
    // После завершения папка проверяется заново сама.
    h.wait_for("Свободно");
    std::fs::remove_dir_all(&folder.0).unwrap();
}

#[test]
fn graph_shows_value_under_pointer() {
    let mut h = Harness::new(fake());
    let mut second = fake();
    second.cpu = 73.0;
    assert!(h.out.send(Ok(second)));
    h.settle();
    // Правый край графика процессора — последний замер, на шаг левее — предыдущий.
    let step = 173.2 / (graphs::SPAN - 1) as f32;
    let title = h.position("Процессор");
    let right = 8.0 + 173.0;
    for (x, text) in [(right, "73% сейчас"), (right - step, "11%, 1 с назад")] {
        h.frame(vec![Event::PointerMoved(Pos2::new(x, title.y + 50.0))]);
        h.settle();
        assert!(h.shows(text), "нет «{text}»: {:?}", h.texts);
    }
    // Там, где истории ещё нет, подписи нет.
    h.frame(vec![Event::PointerMoved(Pos2::new(30.0, title.y + 50.0))]);
    h.settle();
    assert!(!h.shows(" с назад"));
}

#[test]
fn friendly_title_is_shown_and_named_in_dialog() {
    let mut snapshot = fake();
    snapshot.processes[1].title = "Бета Плеер".into();
    let mut h = Harness::new(snapshot);
    assert!(h.shows("Бета Плеер") && !h.shows("beta.exe") && h.shows("alpha.exe"));
    h.click("Бета Плеер");
    h.key(Key::Delete, Modifiers::NONE);
    assert!(h.shows("Завершить Бета Плеер (beta.exe, PID 900020)?"), "{:?}", h.texts);
}

#[test]
fn menu_offers_file_location() {
    let mut h = Harness::new(fake());
    h.click_with("alpha.exe", PointerButton::Secondary);
    // Такого процесса нет, поэтому Проводник в тесте не открывается.
    h.click(OPEN_LOCATION.get());
    assert!(h.shows("не удалось узнать, где лежит файл"), "{:?}", h.texts);
}

#[test]
fn paste_goes_to_search() {
    let mut h = Harness::new(fake());
    h.key(Key::F, Modifiers::COMMAND);
    h.frame(vec![Event::Paste("gam".into())]);
    h.settle();
    assert_eq!(h.app.search, "gam");
    assert_eq!(h.order(), [900_030]);
}

#[test]
fn file_over_window_shows_hint() {
    let mut h = Harness::new(fake());
    assert!(!h.shows("Отпустите"));
    h.hovered = vec![egui::HoveredFile::default()];
    h.settle();
    assert!(h.shows("Отпустите"));
    h.hovered.clear();
    h.settle();
    assert!(!h.shows("Отпустите"));
}

#[test]
fn saved_view_is_restored() {
    let mut h = Harness::new(fake());
    h.click("Память");
    h.click("Дерево");
    let saved = h.app.prefs([1000.0, 700.0]);
    let mut next = Harness::new(fake());
    next.app.use_prefs(&saved);
    next.settle();
    assert_eq!(next.app.prefs([1000.0, 700.0]), saved);
    assert_eq!((saved.sort, saved.mode), (SortBy::Memory, Mode::Tree));
    assert_eq!(next.order(), h.order());
}

#[test]
fn restored_window_catches_up_at_once() {
    let mut h = Harness::new(fake());
    for cpu in 0..100 {
        assert!(h.out.send(Ok(Snapshot { cpu: cpu as f32, ..fake() })));
    }
    h.settle();
    assert_eq!(h.order(), [900_020, 900_030, 900_010]);
    assert!(h.shows("99%"));
    // График за время, пока окно было свёрнуто, не прервался.
    h.frame(vec![Event::PointerMoved(Pos2::new(8.0 + 173.2 / 2.0, 100.0))]);
    h.settle();
    assert!(h.shows("30 с назад") || h.shows("29 с назад"), "{:?}", h.texts);
}

/// Саму кнопку тест не нажимает: она показала бы запрос Windows.
#[test]
fn admin_button_is_offered_only_without_rights() {
    let hint = |h: &mut Harness| {
        let at = h.ctx.read_response(egui::Id::unique("admin")).unwrap().rect.center();
        h.frame(vec![Event::PointerMoved(at)]);
        for _ in 0..6 {
            h.frame(vec![]);
        }
    };
    let mut h = Harness::new(fake());
    hint(&mut h);
    assert!(h.shows("Перезапустить от имени администратора"), "{:?}", h.texts);
    h.app.is_admin = true;
    h.click("Кто держит файл");
    assert!(h.shows("перетаскивание не работает"));
    hint(&mut h);
    assert!(h.shows("запущена от имени администратора") && !h.shows("Перезапустить"));
    h.press("admin");
    assert!(!h.app.restarting.load(Ordering::Relaxed));
}

#[test]
fn window_buttons_work_even_over_dialog() {
    use egui::ViewportCommand::{Close, Maximized, Minimized};
    let mut h = Harness::new(fake());
    h.click("beta.exe");
    h.key(Key::Delete, Modifiers::NONE);
    for (id, expected) in
        [("minimize", Minimized(true)), ("maximize", Maximized(true)), ("close", Close)]
    {
        h.commands.clear();
        h.press(id);
        assert!(h.commands.contains(&expected), "{id}: {:?}", h.commands);
        assert!(h.app.confirm.is_some(), "диалог закрылся сам");
    }
}

#[test]
fn top_buttons_change_view_and_are_remembered() {
    let mut h = Harness::new(fake());
    h.press("graphs");
    assert!(!h.shows("Процессор") && h.shows("beta.exe"));
    h.press("pin");
    let top = egui::ViewportCommand::WindowLevel(egui::WindowLevel::AlwaysOnTop);
    assert!(h.commands.contains(&top));
    assert!(!h.app.prefs([900.0, 680.0]).overlay);
    h.press("overlay");
    h.click("Показывать мини-окно");
    h.click("Частота видеокарты");
    h.click("Крупный");
    h.click("Пропускать щелчки сквозь полоску");
    h.click("Кадры в секунду (FPS)");
    assert!(h.shows("Для FPS нужны права") && h.shows("снимите эту галочку"));
    h.press("overlay");
    let saved = h.app.prefs([900.0, 680.0]);
    let look = &saved.overlay_look;
    assert!(look.pass_clicks && look.size == 135 && look.items.contains(&overlay::Item::GpuClock));
    assert!(saved.on_top && !saved.graphs && saved.overlay);
    let mut next = Harness::new(fake());
    next.app.use_prefs(&saved);
    next.settle();
    assert!(!next.shows("Процессор") && next.app.on_top);
    assert_eq!(next.app.prefs([900.0, 680.0]).overlay_look, saved.overlay_look);
    next.press("overlay");
    next.click("Показывать мини-окно");
    next.press("overlay");
    assert!(!next.app.prefs([900.0, 680.0]).overlay);
    next.press("graphs");
    assert!(next.shows("Процессор"));
}

/// За пустое место полосы окно таскают, а кнопки и вкладки остаются кнопками.
#[test]
fn caption_leaves_buttons_alone() {
    let mut h = Harness::new(fake());
    let caption = |h: &Harness| h.ctx.data(|d| d.get_temp::<title::Caption>(title::Caption::id())).unwrap();
    let c = caption(&h);
    let solid = |c: &title::Caption, at: Pos2| c.buttons.iter().any(|b| b.contains(at));
    for id in ["close", "maximize", "minimize", "admin", "pin", "overlay", "game", "graphs", "columns"] {
        let at = h.ctx.read_response(egui::Id::unique(id)).unwrap().rect.center();
        assert!(c.bar.contains(at) && solid(&c, at), "{id}");
    }
    assert!(solid(&c, h.position("Автозагрузка")));
    // Между последней вкладкой и первой кнопкой.
    let gap = Pos2::new(h.ctx.read_response(egui::Id::unique("columns")).unwrap().rect.left() - 2.0, 20.0);
    assert!(!solid(&c, gap) && !solid(&c, Pos2::new(12.0, 20.0)));
    // Щелчок по полосе должен закрыть открытое меню.
    h.press("columns");
    assert!(solid(&caption(&h), gap));
}

#[test]
fn columns_are_chosen_in_menu() {
    let mut snapshot = fake();
    snapshot.processes[1].publisher = "Acme".into();
    snapshot.processes[1].gpu = Some(12.5);
    snapshot.processes[1].status = sys::Status::Hung;
    let mut h = Harness::new(snapshot);
    assert!(h.shows("12.5%") && !h.shows("Acme") && !h.shows("Не отвечает"));

    h.click_with("PID", PointerButton::Secondary);
    h.click("Издатель");
    // Меню остаётся открытым, даже если спрятать столбец, на котором его открыли.
    h.click("PID");
    h.click("Состояние");
    h.click("Память в процентах");
    h.click_at(Pos2::new(300.0, 640.0), PointerButton::Primary);
    assert!(h.shows("Acme") && h.shows("Не отвечает"));
    assert!(!h.texts.iter().any(|(t, _)| t == "PID"));
    assert!(!h.shows("900020") && h.shows("1.2%") && !h.shows("100.0 МБ"), "{:?}", h.texts);
    assert!(h.app.shared.want_hung.load(Ordering::Relaxed));

    // Если спрятать столбец, по которому сортировали, порядок остаётся понятным.
    h.press("columns");
    h.click("ЦП");
    assert_eq!((h.app.sort, h.app.descending), (SortBy::Name, false));
    assert_eq!(h.order(), [900_010, 900_020, 900_030]);

    let saved = h.app.prefs([900.0, 680.0]);
    let mut next = Harness::new(fake());
    next.app.use_prefs(&saved);
    next.settle();
    assert_eq!(next.app.prefs([900.0, 680.0]), saved);
    assert!(next.shows("Издатель") && next.shows("Имя ▲"));
}

/// Все столбцы сразу не помещаются: таблица прокручивается вбок, имя не сжимается.
#[test]
fn many_columns_scroll_sideways() {
    let mut h = Harness::new(fake());
    h.app.columns = COLUMNS.iter().map(|c| c.0).collect();
    h.settle();
    let visible = |h: &Harness| h.texts.iter().any(|(t, at)| t == "Командная строка" && at.x < 900.0);
    assert!(!visible(&h));
    let delta = Vec2::new(-2000.0, 0.0);
    h.frame(vec![
        Event::PointerMoved(Pos2::new(400.0, 400.0)),
        Event::MouseWheel {
            unit: egui::MouseWheelUnit::Point,
            delta,
            phase: egui::TouchPhase::Move,
            source: egui::MouseWheelSource::Unknown,
            modifiers: Modifiers::NONE,
        },
    ]);
    for _ in 0..20 {
        h.frame(vec![]);
    }
    assert!(visible(&h), "{:?}", h.texts);
}

#[test]
fn shows_disk_net_and_gpu() {
    let mut h = Harness::new(fake());
    assert!(h.shows("нет данных"));
    let mut next = fake();
    next.load = load::Load {
        disk: Some(load::Disk { busy: 42.0, read: 3e6, write: 1e6 }),
        net: Some(load::Net { down: 2_097_152.0, up: 1_048_576.0 }),
        gpu: Some(load::Gpu { busy: 17.0, memory_used: 2 << 30, memory_total: 8 << 30, temperature: Some(57.0), clock: Some(1.9e9) }),
        cpu_clock: Some(3.8e9),
    };
    assert!(h.out.send(Ok(next)));
    h.settle();
    for text in ["42%", "чтение 2.9, запись 1.0 МБ/с", "3.0 МБ/с", "↓ 2.0, ↑ 1.0 МБ/с", "5.0 МБ/с",
        "17%", "57 °C, 1.9 ГГц, память 2.0 из 8.0 ГБ", "3.8 ГГц, потоков: 3"]
    {
        assert!(h.shows(text), "нет «{text}»: {:?}", h.texts);
    }
    assert!(!h.shows("нет данных"));
}

#[test]
fn click_on_cpu_graph_shows_cores() {
    let mut h = Harness::new(fake());
    assert!(!h.shows("33%"));
    h.click("► по ядрам");
    for text in ["31%", "32%", "33%", "34%"] {
        assert!(h.shows(text), "нет {text}: {:?}", h.texts);
    }
    assert!(h.app.prefs([900.0, 680.0]).cores);
    // Список остался на месте и работает.
    h.click("beta.exe");
    assert_eq!(h.app.selected.map(|k| k.pid), Some(900_020));
    h.click("▼ по ядрам");
    assert!(!h.shows("33%"));
    h.app.use_prefs(&Prefs { cores: true, ..Prefs::default() });
    h.settle();
    assert!(h.shows("33%"));
}

/// Плавность не должна мешать: щелчки работают сразу, а движение заканчивается.
#[test]
fn everything_works_with_animations() {
    let mut h = Harness::new(fake());
    use_style(&h.ctx, true);
    h.app.animate = true;
    h.click("Автозагрузка");
    assert_eq!(h.app.tab, Tab::Autostart);
    h.click("Процессы");
    h.click("beta.exe");
    h.key(Key::Enter, Modifiers::NONE);
    assert!(h.shows("Кто запустил"));
    h.click("Закрыть");
    h.click("Память");
    assert_eq!(h.order(), [900_010, 900_030, 900_020]);
    // Фоновые потоки ещё могут прислать значки и названия, но потом окно должно успокоиться.
    let quiet = (0..300).any(|_| {
        std::thread::sleep(Duration::from_millis(5));
        (0..20).for_each(|_| h.frame(vec![]));
        !h.ctx.has_requested_repaint()
    });
    assert!(quiet, "окно продолжает рисовать впустую");
}

/// В покое ползут только графики, и полная частота кадров им не нужна.
#[test]
fn idle_window_draws_rarely_and_wakes_up_at_once() {
    let mut h = Harness::new(fake());
    use_style(&h.ctx, true);
    h.app.animate = true;
    h.click("Память");
    for _ in 0..20 {
        h.frame(vec![]);
    }
    assert!(h.out.send(Ok(Snapshot { has_rates: true, ..fake() })));
    for _ in 0..4 {
        h.time -= 0.15;
        h.frame(vec![]);
        assert!(h.pause >= Duration::from_millis(50) && h.pause < Duration::from_millis(60), "{:?}", h.pause);
    }
    // Смена вкладки снова идёт на полной частоте.
    let pos = h.position("Автозагрузка");
    for pressed in [true, false] {
        let button = PointerButton::Primary;
        h.time -= 0.15;
        h.frame(vec![
            Event::PointerMoved(pos),
            Event::PointerButton { pos, button, pressed, modifiers: Modifiers::NONE },
        ]);
    }
    assert_eq!(h.app.tab, Tab::Autostart);
    assert_eq!(h.pause, Duration::ZERO);
}

#[test]
fn heat_grows_with_load() {
    assert_eq!(heat(0.0), 0.0);
    assert_eq!(heat(0.001), 0.0);
    assert!(heat(0.05) > 0.1 && heat(0.05) < heat(0.3) && heat(0.3) < heat(1.0));
    assert_eq!(heat(7.0), 1.0);
}

#[test]
fn autostart_tab_lists_entries() {
    let mut h = Harness::new(fake());
    h.click("Автозагрузка");
    // Только просмотр: настоящие галочки тест не трогает.
    h.wait_for("Включено");
    assert!(h.shows(&format!("из {}", h.app.autostart.len())));
    assert!(h.shows("Откуда"));
    if let Some(entry) = h.app.autostart.first() {
        assert!(h.shows(&entry.name));
    }
}

#[test]
fn double_click_shows_details_and_follows_parent() {
    let mut h = Harness::new(fake());
    let pos = h.position("beta.exe");
    let press = |pressed| Event::PointerButton {
        pos,
        button: PointerButton::Primary,
        pressed,
        modifiers: Modifiers::NONE,
    };
    h.frame(vec![Event::PointerMoved(pos)]);
    h.frame(vec![press(true), press(false), press(true), press(false)]);
    h.settle();
    assert!(h.shows("Кто запустил") && h.shows("alpha.exe (PID 900010)"), "{:?}", h.texts);
    // Такого процесса на самом деле нет, поэтому сведений о нём Windows не даст.
    h.wait_for("нет доступа");

    h.click("alpha.exe (PID 900010)");
    assert!(h.shows("Windows"), "{:?}", h.texts);
    h.click("Закрыть");
    assert!(!h.shows("Кто запустил"));
}

#[test]
fn details_of_real_process_survive_its_end() {
    let (mut child, snapshot, pid) = victim();
    let mut h = Harness::new(snapshot);
    h.click(&pid);
    h.key(Key::Enter, Modifiers::NONE);
    h.wait_for("-n 30 127.0.0.1");
    h.click("Завершить");
    assert!(h.shows("Несохранённые данные"), "{:?}", h.texts);
    h.click("Отмена");
    assert!(child.try_wait().unwrap().is_none());

    h.key(Key::Enter, Modifiers::NONE);
    h.wait_for("-n 30 127.0.0.1");
    child.kill().unwrap();
    child.wait().unwrap();
    assert!(h.out.send(Ok(Snapshot::default())));
    h.settle();
    assert!(h.shows("Процесс уже завершился") && h.shows("-n 30 127.0.0.1"));
}

#[test]
fn context_menu_changes_priority() {
    let (mut child, snapshot, pid) = victim();
    let key = snapshot.processes[0].key;
    let mut h = Harness::new(snapshot);
    h.click_with(&pid, PointerButton::Secondary);
    h.click("Приоритет");
    h.click("Низкий");
    let actual = sys::priority(key);
    child.kill().unwrap();
    child.wait().unwrap();
    assert_eq!(actual, Some(0x40));
}

/// Картинки для описания: `cargo test -- --ignored tests::pictures`, папка в TASKMAN_SHOT.
/// Для английского описания: TASKMAN_ENGLISH=1. Все данные выдуманы.
#[test]
#[ignore = "рисует картинки, а не проверяет"]
fn pictures() {
    let out = std::path::PathBuf::from(std::env::var("TASKMAN_SHOT").unwrap());
    lang::set_english(std::env::var_os("TASKMAN_ENGLISH").is_some());
    const SIZE: Vec2 = Vec2::new(980.0, 680.0);
    let windir = std::env::var("WINDIR").unwrap();
    // Файл, понятное название, процессор, память в МБ, чтение и запись, видеокарта, потоков.
    let programs: [(&str, Text, f32, u64, f64, f32, u32); 15] = [
        ("Magnify.exe", Text("Экранная лупа", "Magnifier"), 6.4, 1412, 9.0e5, 12.0, 24),
        ("WindowsPowerShell\\v1.0\\powershell.exe", Text("Windows PowerShell", "Windows PowerShell"), 2.2, 164, 2.5e6, 0.0, 31),
        ("WindowsPowerShell\\v1.0\\powershell.exe", Text("Windows PowerShell", "Windows PowerShell"), 0.9, 92, 4.0e4, 0.0, 23),
        ("dwm.exe", Text("Диспетчер окон рабочего стола", "Desktop Window Manager"), 2.3, 148, 0.0, 3.1, 18),
        ("..\\explorer.exe", Text("Проводник", "Windows Explorer"), 1.2, 186, 4.1e4, 0.4, 92),
        ("SearchIndexer.exe", Text("Индексатор службы Windows Search", "Windows Search Indexer"), 0.9, 64, 7.0e5, 0.0, 31),
        ("svchost.exe", Text("Хост-процесс для служб Windows", "Host Process for Windows Services"), 0.4, 211, 3.1e4, 0.0, 41),
        ("svchost.exe", Text("Хост-процесс для служб Windows", "Host Process for Windows Services"), 0.2, 128, 0.0, 0.0, 26),
        ("svchost.exe", Text("Хост-процесс для служб Windows", "Host Process for Windows Services"), 0.0, 47, 0.0, 0.0, 12),
        ("msinfo32.exe", Text("Сведения о системе", "System Information"), 0.2, 16, 1.2e4, 0.0, 8),
        ("cleanmgr.exe", Text("Очистка диска", "Disk Cleanup"), 1.6, 38, 1.9e7, 0.0, 11),
        ("mstsc.exe", Text("Подключение к удалённому рабочему столу", "Remote Desktop Connection"), 0.7, 96, 2.2e5, 0.9, 29),
        ("notepad.exe", Text("Блокнот", "Notepad"), 0.0, 24, 0.0, 0.0, 6),
        ("charmap.exe", Text("Таблица символов", "Character Map"), 0.0, 9, 0.0, 0.0, 3),
        ("RuntimeBroker.exe", Text("Runtime Broker", "Runtime Broker"), 0.1, 41, 0.0, 0.0, 7),
    ];
    let place = |name: &str| std::path::absolute(format!("{windir}\\System32\\{name}")).unwrap().display().to_string();
    let file = |name: &str| name.rsplit('\\').next().unwrap().to_owned();
    let snapshot = |t: f32, slow: bool| {
        let wave = |a: f32, b: f32, speed: f32| a + b * (t * speed).sin();
        let mut s = fake();
        s.processes = programs
            .iter()
            .enumerate()
            .map(|(n, &(name, title, cpu, memory, io, gpu, threads))| Process {
                title: title.get().into(),
                io,
                gpu: Some(gpu),
                threads,
                ..process(4100 + 316 * n as u32, 1, &file(name), if slow && n == 0 { 81.0 } else { cpu }, memory << if slow && n == 0 { 22 } else { 20 })
            })
            .collect();
        s.cpu = if slow { 96.0 } else { wave(34.0, 8.0, 0.35) + wave(0.0, 4.0, 1.3) };
        s.cores = (0..12).map(|n| (wave(35.0, 20.0, 0.3 + n as f32 * 0.07) + n as f32 * 2.0).clamp(2.0, 100.0)).collect();
        (s.mem_used, s.mem_total) = (((if slow { 14.6 } else { 11.2 }) * f64::from(1 << 30)) as u64, 16 << 30);
        let (read, write) = (f64::from(wave(3.2e7, 1.6e7, 0.5).max(0.0)), f64::from(wave(1.8e7, 9.0e6, 0.8).max(0.0)));
        s.load = load::Load {
            disk: Some(load::Disk { busy: wave(28.0, 14.0, 0.5), read, write }),
            net: Some(load::Net { down: f64::from(wave(2.4e6, 1.7e6, 0.4)), up: f64::from(wave(3.0e5, 1.8e5, 0.6)) }),
            gpu: Some(load::Gpu { busy: wave(71.0, 12.0, 0.25), memory_used: 6 << 30, memory_total: 12 << 30, temperature: Some(64.0), clock: Some(2.4e9) }),
            cpu_clock: Some(4.3e9),
        };
        s
    };
    for (theme, name) in [(Theme::Dark, "dark"), (Theme::Light, "light"), (Theme::Dark, "slow"), (Theme::Dark, "launches"), (Theme::Light, "history"), (Theme::Dark, "game")] {
        let mut h = Harness::new(snapshot(0.0, false));
        use_windows_font(&h.ctx);
        use_style(&h.ctx, false);
        h.ctx.set_theme(theme);
        for (n, (name, title, ..)) in programs.iter().enumerate() {
            let key = h.app.snapshot.processes[n].key;
            h.app.icons.pretend(&h.ctx, IconId::Process(key), &place(name));
            h.app.titles.insert(file(name).into(), title.get().into());
        }
        let mut canvas = raster::Canvas::default();
        canvas.resize(SIZE.x as usize, SIZE.y as usize);
        match name {
            "slow" => h.app.doctor.open = true,
            "game" => {
                let sync = tr("Облачный диск", "Cloud drive");
                let rows = [
                    ("game.exe", "Star Harvest", 18.0, 5320),
                    ("browser.exe", tr("Браузер", "Browser"), 7.0, 1910),
                    ("editor.exe", tr("Фоторедактор", "Photo editor"), 3.0, 1480),
                    ("discord.exe", "Discord", 1.0, 410),
                    ("spotify.exe", "Spotify", 1.0, 260),
                    ("sync.exe", sync, 3.0, 230),
                    ("mail.exe", tr("Почта", "Mail"), 0.0, 190),
                    ("printer.exe", tr("Помощник принтера", "Printer helper"), 0.0, 85),
                ];
                h.app.game = Some(game::Dialog::pretend("game.exe", &rows));
                for file in ["sync.exe", "printer.exe"] {
                    rules::lock(&h.app.shared.game).choose(&file.into(), game::Choice::Freeze);
                }
            }
            "history" => {
                h.app.tab = Tab::History;
                let now = journal::minute_now();
                let mut journal = rules::lock(&h.app.shared.journal);
                for minute in (0..52).filter(|minute| !(20..26).contains(minute)) {
                    let mut s = snapshot(minute as f32, false);
                    let part = (0.6 + 0.4 * (minute as f32 * 0.31).sin()).clamp(0.0, 1.0);
                    s.cpu = 8.0 + 62.0 * part;
                    s.processes.iter_mut().for_each(|p| p.cpu *= 0.4 + 2.2 * part);
                    journal.add(&s, now - 52 + minute);
                }
            }
            "launches" => {
                (h.app.tab, h.app.history.launches) = (Tab::History, true);
                h.app.shared.quick.store(true, Ordering::Relaxed);
                let second = 10_000_000;
                let start = journal::minute_now() * 600_000_000 + 116_444_736_000_000_000 - 300 * second;
                // Номер, когда запущен, когда закрыт, кем, файл и командная строка.
                let list: [(u32, i64, i64, u32, &str, &str); 9] = [
                    (21, 3, 0, 5, "Magnify.exe", "Magnify.exe"),
                    (22, 41, 47, 6, "cleanmgr.exe", "cleanmgr.exe /autoclean /d C:"),
                    (23, 98, 0, 5, "notepad.exe", "notepad.exe \"D:\\List.txt\""),
                    (24, 140, 141, 6, "WindowsPowerShell\\v1.0\\powershell.exe", "powershell.exe -WindowStyle Hidden -File sync.ps1"),
                    (25, 140, 141, 24, "conhost.exe", "conhost.exe 0x4"),
                    (26, 177, 0, 5, "mstsc.exe", "mstsc.exe /v:office"),
                    (27, 204, 212, 6, "SearchIndexer.exe", "SearchIndexer.exe /Embedding"),
                    (28, 231, 0, 5, "charmap.exe", "charmap.exe"),
                    (29, 260, 261, 6, "wscript.exe", "wscript.exe C:\\Tools\\check.vbs"),
                ];
                let mut log = rules::lock(&h.app.shared.launches);
                for time in 0..280 {
                    let alive = list.iter().filter(|l| l.1 <= time && (l.2 == 0 || time < l.2));
                    let mut seen = vec![
                        launches::Seen { key: ProcKey { pid: 5, created: 1 }, parent: 0, name: "explorer.exe".into() },
                        launches::Seen { key: ProcKey { pid: 6, created: 2 }, parent: 0, name: "svchost.exe".into() },
                    ];
                    seen.extend(alive.map(|l| launches::Seen {
                        key: ProcKey { pid: l.0, created: start + l.1 * second + i64::from(l.0) },
                        parent: l.3,
                        name: file(l.4).into(),
                    }));
                    let ended = start + time * second - 3_700_000;
                    log.step(seen, ended, |key| {
                        let about = list.iter().find(|l| l.0 == key.pid).unwrap();
                        (Some(place(about.4)), about.5.into())
                    });
                }
                for (_, _, _, _, name, _) in list {
                    let path = place(name);
                    h.app.icons.pretend(&h.ctx, IconId::File(Arc::from(std::path::Path::new(&path))), &path);
                }
            }
            _ => {}
        }
        for i in 0..75 {
            assert!(h.out.send(Ok(snapshot(i as f32, name == "slow"))));
            h.time += 1.0;
            let input = RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, SIZE)),
                time: Some(h.time),
                ..Default::default()
            };
            let mut output = h.ctx.run_ui(input, |ui| h.app.show(ui));
            canvas.update_textures(&output.textures_delta);
            let shapes = h.ctx.tessellate(output.shapes, output.pixels_per_point);
            canvas.paint(shapes, output.pixels_per_point);
            canvas.free_textures(&output.textures_delta);
            output.textures_delta.clear();
        }
        let mut ppm = format!("P6 {} {} 255\n", SIZE.x, SIZE.y).into_bytes();
        ppm.extend(canvas.pixels().iter().flat_map(|p| [(p >> 16) as u8, (p >> 8) as u8, *p as u8]));
        std::fs::write(out.join(format!("{name}.ppm")), ppm).unwrap();
    }
}

/// Цена кадра по этапам: cargo test --release -- --ignored --nocapture frame_cost
#[test]
#[ignore = "замер, а не проверка"]
fn frame_cost() {
    let mut collector = Collector::new();
    let start = std::time::Instant::now();
    for _ in 0..50 {
        collector.sample().unwrap();
    }
    println!("сбор данных: {:?}", start.elapsed() / 50);
    let start = std::time::Instant::now();
    for _ in 0..50 {
        collector.list().unwrap();
    }
    println!("только список для журнала запусков: {:?}", start.elapsed() / 50);

    let mut h = Harness::new(collector.sample().unwrap());
    use_windows_font(&h.ctx);
    use_style(&h.ctx, true);
    h.app.animate = true;
    let mut canvas = raster::Canvas::default();
    canvas.resize(900, 680);
    let mut total;
    let mut meter = Meter::new();
    let start = std::time::Instant::now();
    for _ in 0..20 {
        meter.read();
    }
    println!("диск, сеть, видеокарта: {:?}", start.elapsed() / 20);
    let snapshot = h.app.snapshot.clone();
    for _ in 0..60 {
        h.app.graphs.add(&snapshot);
    }
    for (start, cores) in [(10.0, false), (20.0, true)] {
        h.app.graphs.show_cores = cores;
        total = [Duration::ZERO; 3];
        for i in 0..220 {
            if i % 60 == 0 {
                h.app.graphs.add(&snapshot);
            }
            // Мышь над кнопками: движутся только графики.
            let pos = Pos2::new(500.0, 195.0);
            let input = RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(900.0, 680.0))),
                time: Some(start + i as f64 / 60.0),
                events: vec![Event::PointerMoved(pos)],
                ..Default::default()
            };
            let t0 = std::time::Instant::now();
            let output = h.ctx.run_ui(input, |ui| h.app.show(ui));
            let t1 = std::time::Instant::now();
            canvas.update_textures(&output.textures_delta);
            let primitives = h.ctx.tessellate(output.shapes, 1.0);
            let t2 = std::time::Instant::now();
            canvas.paint(primitives, 1.0);
            let t3 = std::time::Instant::now();
            if i >= 20 {
                total[0] += t1 - t0;
                total[1] += t2 - t1;
                total[2] += t3 - t2;
            }
        }
        println!("ядра {cores}; интерфейс, сетка, рисование: {:?}", total.map(|t| t / 200));
    }
}

fn has_russian(text: &str) -> bool {
    text.chars().any(|c| ('А'..='я').contains(&c) || c == 'ё' || c == 'Ё')
}

/// Обходит все вкладки, меню и окна по-английски и ищет непереведённое.
#[test]
fn english_leaves_no_russian_text() {
    let mut h = Harness::new(fake());
    let mut left = Vec::new();
    let check = |h: &Harness, left: &mut Vec<String>| {
        // На кнопке языка русское слово и должно быть.
        let texts = h.texts.iter().map(|t| &t.0).filter(|t| has_russian(t) && *t != "Русский");
        left.extend(texts.cloned());
    };
    h.click("English");
    let title = egui::ViewportCommand::Title("TaskMan".into());
    assert!(h.commands.contains(&title));
    assert!(h.shows("Processes: 3") && h.shows("Processor") && h.shows("100.0 MB"), "{:?}", h.texts);
    check(&h, &mut left);
    for id in ["minimize", "maximize", "close", "admin", "pin", "overlay", "game", "graphs", "columns"] {
        let at = h.ctx.read_response(egui::Id::unique(id)).unwrap().rect.center();
        h.frame(vec![Event::PointerMoved(at)]);
        for _ in 0..6 {
            h.frame(vec![]);
        }
        check(&h, &mut left);
    }
    h.press("overlay");
    h.click("Frames per second (FPS)");
    assert!(h.shows("Show the mini window") && h.shows("FPS needs"));
    check(&h, &mut left);
    h.press("overlay");
    h.press("columns");
    assert!(h.shows("Command line"));
    check(&h, &mut left);
    h.press("columns");
    h.click("Run…");
    h.settle();
    assert!(h.shows("Run a new task"));
    check(&h, &mut left);
    h.click("Cancel");
    h.app.open_limits("a".into(), vec![]);
    h.settle();
    assert!(h.shows("Limit a"));
    check(&h, &mut left);
    h.click("Cancel");
    h.click("Rules…");
    assert!(h.shows("There are no rules yet") && h.shows("Warn about"));
    check(&h, &mut left);
    h.app.rules().list = vec![rules::Rule::parse("beta.exe|25|3|32").unwrap()];
    h.settle();
    assert!(h.shows("no more than 25% of the processor, cores: 2, priority: Normal"), "{:?}", h.texts);
    check(&h, &mut left);
    h.click("Close");
    h.press("columns");
    h.press("columns");
    h.click_with("beta.exe", PointerButton::Secondary);
    assert!(h.shows("Freeze"));
    check(&h, &mut left);
    h.click("Details");
    assert!(h.shows("Started by"));
    check(&h, &mut left);
    h.click("Close");
    h.key(Key::Delete, Modifiers::NONE);
    assert!(h.shows("Unsaved data"));
    check(&h, &mut left);
    h.click("Cancel");
    h.press("game");
    assert!(h.shows("not started yet"));
    check(&h, &mut left);
    h.key(Key::Escape, Modifiers::NONE);
    h.click("Why is it slow?");
    assert!(h.shows("Watching the computer"));
    check(&h, &mut left);
    let mut bad = fake();
    (bad.cpu, bad.mem_used) = (97.0, 8 << 30);
    bad.load.disk = Some(load::Disk { busy: 99.0, read: 1.0, write: 1.0 });
    bad.load.gpu = Some(load::Gpu { busy: 99.0, temperature: Some(95.0), ..Default::default() });
    // Прежний спокойный замер должен уйти из среднего.
    for _ in 0..10 {
        assert!(h.out.send(Ok(bad.clone())));
        h.settle();
    }
    assert!(h.shows("The disk is 99% busy") && h.shows("Memory is 100% full"), "{:?}", h.texts);
    check(&h, &mut left);
    h.key(Key::Escape, Modifiers::NONE);
    h.click("History");
    h.click("Launches");
    assert!(h.shows("Nothing has been started yet"));
    check(&h, &mut left);
    h.click("Processor");
    for tab in ["Services", "Startup", "Locked files", "History"] {
        h.click(tab);
        check(&h, &mut left);
    }
    // Слово «Network» есть и на графике, поэтому без щелчка.
    let ctx = h.ctx.clone();
    h.app.open_tab(&ctx, Tab::Network);
    h.settle();
    assert!(h.shows("Connected to"));
    check(&h, &mut left);
    h.app.network.only = Some(("beta".into(), vec![]));
    h.settle();
    assert!(h.shows("Only beta") && h.shows("Nothing found"));
    check(&h, &mut left);
    assert!(left.is_empty(), "{left:?}");

    // Выбор сохраняется, и вернуться можно той же кнопкой.
    assert!(h.app.prefs([900.0, 680.0]).english);
    h.click("Русский");
    assert!(h.shows("Процессы") && !h.app.prefs([900.0, 680.0]).english);
}

/// Настоящий процесс: останавливается из меню, показывает это в списке и просыпается обратно.
#[test]
fn freezes_process_from_menu() {
    let mut child = Command::new("ping")
        .args(["-n", "30", "127.0.0.1"])
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    let snapshot = Collector::new().sample().unwrap();
    let list = snapshot.processes.into_iter().filter(|p| p.key.pid == child.id()).collect();
    let mut h = Harness::new(Snapshot { processes: list, ..fake() });
    let name = h.app.snapshot.processes[0].title.to_string();
    h.click_with(&name, PointerButton::Secondary);
    h.click("Заморозить");
    let frozen = sys::tests::settled(child.id(), Status::Suspended);
    // Столбец появляется сам, чтобы о программе не забыли.
    let shown = h.shows("Приостановлен") && h.shows("Состояние") && h.shows("Заморожено:");
    h.click_with(&name, PointerButton::Secondary);
    h.click("Разморозить");
    let awake = sys::tests::settled(child.id(), Status::Running);
    let shown_awake = !h.shows("Приостановлен") && h.shows("Разморожено:");
    child.kill().unwrap();
    child.wait().unwrap();
    assert_eq!((frozen, awake), (Status::Suspended, Status::Running));
    assert!(shown && shown_awake, "{:?}", h.texts);
}

#[test]
fn history_shows_minute_after_click() {
    let mut h = Harness::new(fake());
    h.click("История");
    assert!(h.shows("Нет данных"));
    {
        let mut journal = h.app.shared.journal.lock().unwrap();
        for (minute, name, cpu) in [(1000, "game.exe", 80.0), (1001, "mail.exe", 20.0)] {
            let mut snapshot = fake();
            snapshot.has_rates = true;
            snapshot.cpu = cpu;
            snapshot.processes = vec![process(1, 0, name, cpu, 50 << 20)];
            journal.add(&snapshot, minute);
        }
    }
    h.app.titles.insert("game.exe".into(), "Игра".into());
    h.settle();
    assert!(h.shows("Игра") && h.shows("mail.exe") && h.shows("40.0%") && h.shows("80.0%"), "{:?}", h.texts);
    // Последняя минута у правого края графика.
    h.click_at(Pos2::new(920.0, 150.0), PointerButton::Primary);
    assert!(h.shows("mail.exe") && !h.shows("Игра") && h.shows("20.0%"), "{:?}", h.texts);
    h.click("За всё время");
    assert!(h.shows("Игра"));
    h.click("Память");
    assert!(h.shows("50.0 МБ"));
    h.click("7 дней");
    assert!(h.shows("50.0 МБ") && h.shows("Хранится 7 дней"));
    h.click("Стереть");
    h.click("Стереть всю историю без возврата");
    assert!(h.shows("История стёрта") && h.shows("Нет данных"), "{:?}", h.texts);
}

#[test]
fn launches_are_listed_and_searched() {
    use launches::Seen;
    let mut h = Harness::new(fake());
    h.click("История");
    h.click("Запуски");
    assert!(h.shows("Пока ничего не запускалось"), "{:?}", h.texts);
    let seen = |pid: u32, created: i64, parent: u32, name: &str| Seen { key: ProcKey { pid, created }, parent, name: name.into() };
    let start = 134_000_000_000_000_000;
    let about = |key: ProcKey| match key.pid {
        // Файла нет, поэтому Проводник в тесте не открывается.
        7 => (Some("C:\\нет такой папки\\flash.exe".to_owned()), "flash.exe --quiet".into()),
        _ => (None, "".into()),
    };
    {
        let mut log = rules::lock(&h.app.shared.launches);
        log.step(vec![seen(5, 1, 0, "explorer.exe")], start, about);
        log.step(vec![seen(5, 1, 0, "explorer.exe"), seen(7, start, 5, "flash.exe"), seen(8, start + 1, 99, "long.exe")], start + 1, about);
        log.step(vec![seen(5, 1, 0, "explorer.exe"), seen(8, start + 1, 99, "long.exe")], start + 4_000_000, about);
    }
    h.settle();
    for text in ["flash.exe", "explorer.exe", "0,4 с", "flash.exe --quiet", "long.exe", "работает", "уже закрыт", "Записей: 2"] {
        assert!(h.shows(text), "{text}: {:?}", h.texts);
    }
    h.click("flash.exe");
    assert!(h.shows("C:\\нет такой папки\\flash.exe"));
    h.click_with("flash.exe", PointerButton::Secondary);
    h.click("Показать в процессах");
    assert!(h.app.tab == Tab::History);
    h.click_at(Pos2::new(300.0, 640.0), PointerButton::Primary);
    h.app.history.filter = "QUIET".into();
    h.settle();
    assert!(h.shows("Записей: 1") && !h.shows("long.exe"), "{:?}", h.texts);
    h.app.history.filter.clear();
    h.click("Очистить");
    assert!(h.shows("Пока ничего не запускалось"));
    // Обратно к нагрузке.
    h.click("Память");
    assert!(!h.shows("Ловить запуски") && h.shows("Нет данных"), "{:?}", h.texts);
}

#[test]
fn doctor_explains_and_shows_the_culprit() {
    let mut busy = fake();
    (busy.cpu, busy.mem_used) = (97.0, 5 << 30);
    busy.processes[1].cpu = 80.0;
    let mut h = Harness::new(busy.clone());
    h.click("Почему тормозит?");
    assert!(h.shows("Смотрю на компьютер несколько секунд"), "{:?}", h.texts);
    for _ in 0..3 {
        assert!(h.out.send(Ok(busy.clone())));
        h.settle();
    }
    assert!(h.shows("Процессор занят на 97%") && h.shows("beta.exe: 80%"), "{:?}", h.texts);
    // Пока окошко открыто, клавиши списка не работают.
    h.app.selected = Some(busy.processes[0].key);
    h.key(Key::Delete, Modifiers::NONE);
    assert!(h.app.confirm.is_none());
    h.click("Показать в списке");
    assert!(!h.app.doctor.open && h.order() == [900_020], "{:?}", h.order());

    let mut h = Harness::new(fake());
    for _ in 0..3 {
        assert!(h.out.send(Ok(fake())));
        h.settle();
    }
    h.click("Почему тормозит?");
    assert!(h.shows("Сейчас ничего не мешает") && h.shows("память 50%"), "{:?}", h.texts);
    h.click("Закрыть");
    assert!(!h.shows("Сейчас ничего не мешает"));
}

/// Только окошко: включать режим в тесте нельзя, он коснулся бы программ того, кто за компьютером.
#[test]
fn game_mode_offers_and_remembers_choices() {
    let mut h = Harness::new(Collector::new().sample().unwrap());
    h.press("game");
    assert!(h.shows("Другие программы будут меньше мешать игре") && h.shows("ещё не запущена"), "{:?}", h.texts);
    assert!(!h.app.game_is_on());
    h.key(Key::Escape, Modifiers::NONE);
    assert!(!h.shows("Другие программы будут"));
    let program: Arc<str> = "a.exe".into();
    rules::lock(&h.app.shared.game).choose(&program, game::Choice::Freeze);
    let prefs = h.app.prefs([1000.0, 700.0]);
    assert_eq!(prefs.game, [(Arc::clone(&program), game::Choice::Freeze)]);
    let mut other = Harness::new(fake());
    other.app.use_prefs(&prefs);
    assert_eq!(rules::lock(&other.app.shared.game).choice(&program), game::Choice::Freeze);
}

#[test]
fn new_startup_item_is_marked() {
    let mut h = Harness::new(fake());
    h.click("Автозагрузка");
    h.wait_for("Включено");
    assert!(!h.texts.iter().any(|(text, _)| text == "новое"));
    if let Some(entry) = h.app.autostart.first() {
        rules::lock(&h.app.shared.fresh).insert(entry.id());
        h.settle();
        assert!(h.texts.iter().any(|(text, _)| text == "новое"), "{:?}", h.texts);
    }
}

#[test]
fn history_tells_where_program_is() {
    let mut h = Harness::new(fake());
    {
        let mut journal = h.app.shared.journal.lock().unwrap();
        let mut snapshot = fake();
        snapshot.processes.push(process(5, 0, "closed.exe", 50.0, 1 << 20));
        // Файла нет, поэтому Проводник в тесте не открывается.
        let path = |key: ProcKey| (key.pid == 5).then(|| "C:\\нет такой папки\\closed.exe".to_owned());
        journal.learn_paths(&snapshot.processes, path);
        journal.add(&snapshot, 1000);
    }
    h.click("История");
    h.click("closed.exe");
    assert!(h.shows("C:\\нет такой папки\\closed.exe"), "{:?}", h.texts);
    h.click("beta.exe");
    assert!(h.shows("Где лежит файл, неизвестно") && !h.shows("нет такой папки"));

    h.click_with("closed.exe", PointerButton::Secondary);
    // Программа закрыта: среди процессов её нет, и эта кнопка не нажимается.
    h.click("Показать в процессах");
    assert!(h.app.tab == Tab::History);
    h.click_at(Pos2::new(300.0, 640.0), PointerButton::Primary);
    h.click_with("closed.exe", PointerButton::Secondary);
    h.click(OPEN_LOCATION.get());
    h.wait_for("файл программы не найден");

    h.click_with("beta.exe", PointerButton::Secondary);
    h.click("Показать в процессах");
    assert!(h.app.tab == Tab::Processes && h.shows("beta.exe") && !h.shows("alpha.exe"));
}

/// Настоящий занятый порт: находится по номеру, и видно, какая программа его держит.
#[test]
fn busy_port_leads_to_program() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port().to_string();
    let mut snapshot = fake();
    snapshot.processes.push(process(std::process::id(), 0, "сервер.exe", 0.0, 1));
    let mut h = Harness::new(snapshot);
    let ctx = h.ctx.clone();
    h.app.open_tab(&ctx, Tab::Network);
    h.settle();
    h.click("Порт, адрес или программа");
    h.frame(vec![Event::Text(port.clone())]);
    h.settle();
    assert!(h.shows("ждёт, только с этого компьютера") && h.shows(&port), "{:?}", h.texts);
    h.click_with("сервер.exe", PointerButton::Secondary);
    h.click("Завершить процесс");
    assert!(h.shows("Завершить сервер.exe"));
    h.click("Отмена");

    // Программа закрылась: со следующим замером строка исчезает сама.
    drop(listener);
    assert!(h.out.send(Ok(fake())));
    h.settle();
    assert!(h.shows(&format!("Порт {port} свободен")), "{:?}", h.texts);
}

#[test]
fn connections_of_one_program_open_from_list() {
    let _listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let mut snapshot = fake();
    snapshot.processes.push(process(std::process::id(), 0, "сервер.exe", 0.0, 1));
    let mut h = Harness::new(snapshot);
    h.click_with("сервер.exe", PointerButton::Secondary);
    h.click("Подключения");
    assert!(h.app.tab == Tab::Network && h.shows("Только сервер.exe"), "{:?}", h.texts);
    let rows = |h: &Harness| h.texts.iter().filter(|t| t.0 == "TCP" || t.0 == "UDP").count();
    let mine = rows(&h);
    assert!(mine > 0 && h.shows("ждёт, только с этого компьютера"));
    h.click("Только сервер.exe  ×");
    assert!(rows(&h) > mine);
}

#[test]
fn network_use_is_shown_and_summed() {
    let mut snapshot = fake();
    for (i, net) in [[3_145_728.0, 0.0], [1_048_576.0, 524_288.0]].into_iter().enumerate() {
        snapshot.processes[i].name = "app.exe".into();
        snapshot.processes[i].title = "app.exe".into();
        snapshot.processes[i].net = Some(net);
    }
    let mut h = Harness::new(snapshot);
    h.app.columns = vec![SortBy::Name, SortBy::NetDown, SortBy::NetUp];
    h.settle();
    assert!(h.shows("4.0 МБ/с") && h.shows("512 КБ/с") && h.shows("–"), "{:?}", h.texts);
    h.click("Приём");
    assert!(h.shows("Приём ▼"));
    assert_eq!(&*h.app.rows.groups[h.app.rows.rows[0].index].total.name, "app.exe");
}

/// Подпись настоящей программы Windows: в столбце и в подробностях.
#[test]
fn signature_is_shown_in_column_and_details() {
    let (mut child, snapshot, _) = victim();
    let mut h = Harness::new(snapshot);
    h.press("columns");
    h.click("Подпись");
    h.press("columns");
    h.wait_for("Microsoft Windows");
    let key = h.app.snapshot.processes[0].key;
    h.app.apply(Action::Details(key));
    h.wait_for("файл не изменён");
    child.kill().unwrap();
    child.wait().unwrap();
}

#[test]
fn new_task_is_started_from_dialog() {
    let mut h = Harness::new(fake());
    h.click("Запустить…");
    h.settle();
    assert!(h.shows("Запустить новую задачу") && h.shows("С правами администратора"));
    // Пустую команду запускать нечего.
    h.click("Запустить");
    assert!(h.shows("Запустить новую задачу"));
    h.click("Программа, папка, файл или адрес сайта");
    h.frame(vec![Event::Text("нет-такой-программы.exe".into())]);
    h.key(Key::Enter, Modifiers::NONE);
    h.wait_for("Не удалось запустить «нет-такой-программы.exe»");
    assert!(h.app.run.is_none());
    // Прежняя команда остаётся, а новая печатается вместо неё.
    h.click("Запустить…");
    h.settle();
    assert!(h.shows("нет-такой-программы.exe"));
    h.frame(vec![Event::Text("другая".into())]);
    h.settle();
    assert!(h.shows("другая") && !h.texts.iter().any(|t| t.0 == "нет-такой-программы.exe"), "{:?}", h.texts);
    h.click("Отмена");
    assert!(h.app.run.is_none());
    h.app.is_admin = true;
    h.click("Запустить…");
    h.settle();
    assert!(h.shows("программа получит их тоже") && !h.shows("С правами администратора"));
}

#[test]
fn program_is_limited_from_menu() {
    let (mut child, snapshot, _) = victim();
    let key = snapshot.processes[0].key;
    let mut h = Harness::new(snapshot);
    let open = |h: &mut Harness| {
        h.click_with("PING.EXE", PointerButton::Secondary);
        h.click(LIMIT.get());
        h.settle();
        assert!(h.shows("Ограничить PING.EXE"), "{:?}", h.texts);
    };
    open(&mut h);
    h.click("25%");
    h.click("Ни одного");
    h.click("Применить");
    assert!(h.shows("Выберите хотя бы одно ядро"), "применилось без ядер");
    h.click("0");
    h.click("Применить");
    assert!(h.shows("PING.EXE: не больше 25% процессора, ядер: 1"), "{:?}", h.texts);
    assert_eq!(lock(&h.app.shared.limits).get(key), Some(25));
    assert_eq!(sys::affinity(key).map(|a| a.0), Some(1));
    open(&mut h);
    h.click("Без предела");
    h.click("Все");
    h.click("Применить");
    assert!(h.shows("PING.EXE: предел снят, все ядра"), "{:?}", h.texts);
    assert_eq!(lock(&h.app.shared.limits).get(key), None);

    // Правило: сохраняется, видно в списке и снимается вместе с пределом.
    open(&mut h);
    h.click("10%");
    h.click("Так же при каждом запуске ping.exe");
    h.click("Применить");
    assert!(h.shows("не больше 10% процессора, так будет при каждом запуске"), "{:?}", h.texts);
    assert_eq!(h.app.prefs([900.0, 680.0]).rules[0].percent, Some(10));
    // Приоритет запоминается отдельно и дальше меняется вместе с выбором.
    h.click_with("PING.EXE", PointerButton::Secondary);
    h.click("Приоритет");
    h.click("При каждом запуске");
    assert_eq!(h.app.rules().list[0].priority, sys::priority(key));
    h.app.apply(Action::Priority(key, sys::PRIORITIES[3].0, "ниже"));
    assert_eq!(h.app.rules().list[0].priority, Some(sys::PRIORITIES[3].0));
    h.click("Правила…");
    assert!(h.shows("ping.exe") && h.shows("не больше 10% процессора, приоритет"), "{:?}", h.texts);
    h.click("Удалить");
    assert!(h.shows("Правил пока нет") && h.app.rules().list.is_empty());
    assert_eq!(lock(&h.app.shared.limits).get(key), None);
    h.click("Предупреждать о долгой нагрузке");
    h.click("25%");
    h.click("1");
    let alert = h.app.prefs([900.0, 680.0]).alert;
    assert_eq!((alert.on, alert.load, alert.minutes), (true, 25, 1));
    h.click("Закрыть");
    assert!(!h.app.show_rules);
    child.kill().unwrap();
    child.wait().unwrap();
}
