//! Настройки между запусками: размер окна, сортировка и вид списка.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::game::{CHOICES, Choice};
use crate::lang;
use crate::model::{Mode, SortBy, group_key};
use crate::rules::{Alert, LOADS, MEMORY, MINUTES, Rule};
use crate::overlay::{ITEMS, Item, Look, MAX_TRANSPARENCY, SIZES};

/// Уже вкладки не поместились бы рядом с кнопками.
pub const MIN_SIZE: [f64; 2] = [925.0, 400.0];

#[derive(Clone, PartialEq, Debug)]
pub struct Prefs {
    pub size: [f64; 2],
    pub maximized: bool,
    pub sort: SortBy,
    pub descending: bool,
    pub mode: Mode,
    /// Показаны графики по ядрам.
    pub cores: bool,
    pub graphs: bool,
    pub on_top: bool,
    pub memory_percent: bool,
    pub columns: Vec<SortBy>,
    /// Мини-окно включено, и где оно стоит.
    pub overlay: bool,
    pub overlay_place: Option<[i32; 2]>,
    pub overlay_look: Look,
    pub english: bool,
    pub rules: Vec<Rule>,
    pub alert: Alert,
    /// Журнал запусков ловит и те, что короче секунды.
    pub quick: bool,
    /// Что делать с программами в игровом режиме, если выбрано не обычное.
    pub game: Vec<(Arc<str>, Choice)>,
}

impl Default for Prefs {
    fn default() -> Self {
        Self {
            size: [980.0, 680.0],
            maximized: false,
            sort: SortBy::Cpu,
            descending: true,
            mode: Mode::Groups,
            cores: false,
            graphs: true,
            on_top: false,
            memory_percent: false,
            columns: vec![
                SortBy::Name,
                SortBy::Pid,
                SortBy::Cpu,
                SortBy::Memory,
                SortBy::Io,
                SortBy::Gpu,
                SortBy::Threads,
            ],
            overlay: false,
            overlay_place: None,
            overlay_look: Look::default(),
            english: lang::windows_is_english(),
            rules: Vec::new(),
            alert: Alert::default(),
            quick: false,
            game: Vec::new(),
        }
    }
}

/// В том порядке, в каком столбцы стоят в таблице.
const SORTS: [(SortBy, &str); 16] = [
    (SortBy::Name, "name"),
    (SortBy::Status, "status"),
    (SortBy::Publisher, "publisher"),
    (SortBy::File, "file"),
    (SortBy::Pid, "pid"),
    (SortBy::User, "user"),
    (SortBy::Cpu, "cpu"),
    (SortBy::Memory, "memory"),
    (SortBy::Io, "io"),
    (SortBy::NetDown, "net_down"),
    (SortBy::NetUp, "net_up"),
    (SortBy::Gpu, "gpu"),
    (SortBy::Threads, "threads"),
    (SortBy::Handles, "handles"),
    (SortBy::Signature, "signature"),
    (SortBy::Command, "command"),
];
const MODES: [(Mode, &str); 3] =
    [(Mode::List, "list"), (Mode::Groups, "groups"), (Mode::Tree, "tree")];

pub fn path() -> Option<PathBuf> {
    Some(PathBuf::from(std::env::var_os("APPDATA")?).join("taskman").join("settings.txt"))
}

pub fn load(path: &Path) -> Prefs {
    std::fs::read_to_string(path).map(|text| parse(&text)).unwrap_or_default()
}

pub fn save(path: &Path, prefs: &Prefs) -> std::io::Result<()> {
    if let Some(folder) = path.parent() {
        std::fs::create_dir_all(folder)?;
    }
    std::fs::write(path, to_text(prefs))
}

/// Непонятные и испорченные строки пропускаются: для них остаётся обычное значение.
fn parse(text: &str) -> Prefs {
    let mut prefs = Prefs::default();
    for (key, value) in text.lines().filter_map(|line| line.split_once('=')) {
        let value = value.trim();
        let side = |i: usize| {
            value.parse().ok().filter(|v| (MIN_SIZE[i]..=20_000.0).contains(v))
        };
        match key.trim() {
            "width" => prefs.size[0] = side(0).unwrap_or(prefs.size[0]),
            "height" => prefs.size[1] = side(1).unwrap_or(prefs.size[1]),
            "maximized" => prefs.maximized = value.parse().unwrap_or(prefs.maximized),
            "sort" => prefs.sort = find(&SORTS, value).unwrap_or(prefs.sort),
            "descending" => prefs.descending = value.parse().unwrap_or(prefs.descending),
            "mode" => prefs.mode = find(&MODES, value).unwrap_or(prefs.mode),
            "cores" => prefs.cores = value.parse().unwrap_or(prefs.cores),
            "graphs" => prefs.graphs = value.parse().unwrap_or(prefs.graphs),
            "on_top" => prefs.on_top = value.parse().unwrap_or(prefs.on_top),
            "memory_percent" => {
                prefs.memory_percent = value.parse().unwrap_or(prefs.memory_percent);
            }
            "overlay" => prefs.overlay = value.parse().unwrap_or(prefs.overlay),
            "overlay_place" => {
                let place = value.split_once(',').map(|(x, y)| (x.trim().parse(), y.trim().parse()));
                // Больше у экранов не бывает, а от огромных чисел сложение бы переполнилось.
                let fits = |v: &i32| (-100_000..=100_000).contains(v);
                if let Some((Ok(x), Ok(y))) = place {
                    prefs.overlay_place = Some([x, y]).filter(|p| p.iter().all(fits));
                }
            }
            "overlay_items" => {
                let shown: Vec<&str> = value.split(',').map(str::trim).collect();
                let known = |i: &(Item, _, &str)| shown.contains(&i.2).then_some(i.0);
                prefs.overlay_look.items = ITEMS.iter().filter_map(known).collect();
            }
            "overlay_size" => {
                let size = SIZES.iter().map(|s| s.0).find(|s| value.parse() == Ok(*s));
                prefs.overlay_look.size = size.unwrap_or(prefs.overlay_look.size);
            }
            "overlay_transparency" => {
                let part = value.parse().ok().filter(|v| *v <= MAX_TRANSPARENCY);
                prefs.overlay_look.transparency = part.unwrap_or(prefs.overlay_look.transparency);
            }
            "overlay_pass_clicks" => {
                let pass = value.parse().unwrap_or(prefs.overlay_look.pass_clicks);
                prefs.overlay_look.pass_clicks = pass;
            }
            "language" => match value {
                "ru" => prefs.english = false,
                "en" => prefs.english = true,
                _ => {}
            },
            // У каждого правила своя строка.
            "rule" => prefs.rules.extend(
                Rule::parse(value).filter(|new| prefs.rules.iter().all(|old| old.program != new.program)),
            ),
            "alert" => prefs.alert.on = value.parse().unwrap_or(prefs.alert.on),
            "alert_load" => {
                let known = value.parse().ok().filter(|v| LOADS.contains(v));
                prefs.alert.load = known.unwrap_or(prefs.alert.load);
            }
            "alert_minutes" => {
                let known = value.parse().ok().filter(|v| MINUTES.contains(v));
                prefs.alert.minutes = known.unwrap_or(prefs.alert.minutes);
            }
            "alert_memory" => prefs.alert.memory = value.parse().unwrap_or(prefs.alert.memory),
            "alert_memory_percent" => {
                let known = value.parse().ok().filter(|v| MEMORY.contains(v));
                prefs.alert.memory_percent = known.unwrap_or(prefs.alert.memory_percent);
            }
            "alert_startup" => prefs.alert.startup = value.parse().unwrap_or(prefs.alert.startup),
            // У каждой программы своя строка. Черта в имени файла невозможна.
            "game" => {
                let choice = |text: &str| CHOICES.iter().find(|(_, _, name)| *name == text).map(|(choice, ..)| *choice);
                let parts = value.split_once('|').and_then(|(program, text)| Some((program.trim(), choice(text.trim())?)));
                if let Some((program, choice)) = parts.filter(|(program, _)| !program.is_empty()) {
                    prefs.game.push((group_key(program), choice));
                }
            }
            "quick_launches" => prefs.quick = value.parse().unwrap_or(prefs.quick),
            "columns" => {
                let shown: Vec<&str> = value.split(',').map(str::trim).collect();
                // Без имени список не имеет смысла, оно показано всегда.
                let keep = |(by, name): &&(SortBy, &str)| *by == SortBy::Name || shown.contains(name);
                prefs.columns = SORTS.iter().filter(keep).map(|(by, _)| *by).collect();
            }
            _ => {}
        }
    }
    prefs
}

fn to_text(prefs: &Prefs) -> String {
    let sort = SORTS.iter().find(|(s, _)| *s == prefs.sort).map_or("", |(_, name)| name);
    let mode = MODES.iter().find(|(m, _)| *m == prefs.mode).map_or("", |(_, name)| name);
    let shown = SORTS.iter().filter(|(by, _)| prefs.columns.contains(by));
    let columns: Vec<&str> = shown.map(|(_, name)| *name).collect();
    let look = &prefs.overlay_look;
    let items = ITEMS.iter().filter(|i| look.items.contains(&i.0));
    let items: Vec<&str> = items.map(|i| i.2).collect();
    let place = prefs.overlay_place.map_or(String::new(), |[x, y]| format!("{x},{y}"));
    [
        ("width", format!("{:.0}", prefs.size[0])),
        ("height", format!("{:.0}", prefs.size[1])),
        ("maximized", prefs.maximized.to_string()),
        ("sort", sort.to_string()),
        ("descending", prefs.descending.to_string()),
        ("mode", mode.to_string()),
        ("cores", prefs.cores.to_string()),
        ("graphs", prefs.graphs.to_string()),
        ("on_top", prefs.on_top.to_string()),
        ("memory_percent", prefs.memory_percent.to_string()),
        ("columns", columns.join(",")),
        ("overlay", prefs.overlay.to_string()),
        ("overlay_place", place),
        ("overlay_items", items.join(",")),
        ("overlay_size", look.size.to_string()),
        ("overlay_transparency", look.transparency.to_string()),
        ("overlay_pass_clicks", look.pass_clicks.to_string()),
        ("language", if prefs.english { "en" } else { "ru" }.to_string()),
        ("alert", prefs.alert.on.to_string()),
        ("alert_load", prefs.alert.load.to_string()),
        ("alert_minutes", prefs.alert.minutes.to_string()),
        ("alert_memory", prefs.alert.memory.to_string()),
        ("alert_memory_percent", prefs.alert.memory_percent.to_string()),
        ("alert_startup", prefs.alert.startup.to_string()),
        ("quick_launches", prefs.quick.to_string()),
    ]
    .into_iter()
    .chain(prefs.rules.iter().map(|rule| ("rule", rule.to_text())))
    .chain(prefs.game.iter().map(|(program, choice)| {
        let name = CHOICES.iter().find(|(known, ..)| known == choice).map_or("", |(_, _, name)| name);
        ("game", format!("{program}|{name}"))
    }))
    .map(|(key, value)| format!("{key}={value}\n"))
    .collect()
}

fn find<T: Copy>(names: &[(T, &str)], text: &str) -> Option<T> {
    names.iter().find(|(_, name)| *name == text).map(|(value, _)| *value)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn survives_restart() {
        let folder = crate::locks::tests::Folder::new("prefs");
        let file = folder.0.join("новая папка").join("settings.txt");
        assert_eq!(load(&file), Prefs::default());
        for (sort, _) in SORTS {
            for (mode, _) in MODES {
                let prefs = Prefs {
                    size: [1000.0, 700.0],
                    maximized: true,
                    sort,
                    descending: false,
                    mode,
                    cores: true,
                    graphs: false,
                    on_top: true,
                    memory_percent: true,
                    columns: vec![SortBy::Name, SortBy::Gpu, SortBy::Command],
                    overlay: true,
                    overlay_place: Some([-1200, 40]),
                    overlay_look: Look {
                        items: vec![Item::Fps, Item::GpuClock, Item::Net],
                        size: 135,
                        transparency: 60,
                        pass_clicks: true,
                    },
                    english: true,
                    rules: ["a.exe|25|-|-", "b=1.exe|-|f|32"].iter().filter_map(|r| Rule::parse(r)).collect(),
                    alert: Alert { on: true, load: 25, minutes: 15, memory: true, memory_percent: 95, startup: false },
                    quick: true,
                    game: vec![("a=1.exe".into(), Choice::Freeze), ("discord.exe".into(), Choice::Quiet)],
                };
                assert_eq!(prefs.rules.len(), 2);
                save(&file, &prefs).unwrap();
                assert_eq!(load(&file), prefs);
            }
        }
    }

    #[test]
    fn broken_file_gives_defaults() {
        let broken = "width=-5\nheight=NaN\nsort=???\ndescending=2\nmode\n\0\u{1}=x";
        assert_eq!(parse(broken), Prefs::default());
        assert_eq!(parse("overlay_place=2147483647,0\noverlay=да\noverlay_size=7\noverlay_transparency=100"), Prefs::default());
        assert_eq!(parse("rule=???\nalert=да\nalert_load=1\nalert_minutes=0\nalert_memory=1\nalert_memory_percent=7\nalert_startup=\nquick_launches=x"), Prefs::default());
        assert_eq!(parse("game=\ngame=|freeze\ngame=a.exe|что"), Prefs::default());
        assert_eq!(parse("rule=a|5|-|-\nrule=A|9|-|-").rules.len(), 1);
        assert_eq!(parse("columns=???").columns, [SortBy::Name]);
        assert_eq!(parse("width=99999999\nheight=inf").size, Prefs::default().size);
    }
}
