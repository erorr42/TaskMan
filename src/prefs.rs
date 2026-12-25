//! Настройки между запусками: размер окна, сортировка и вид списка.

use std::path::{Path, PathBuf};

use crate::model::{Mode, SortBy};

pub const MIN_SIZE: [f64; 2] = [640.0, 400.0];

#[derive(Clone, PartialEq, Debug)]
pub struct Prefs {
    pub size: [f64; 2],
    pub maximized: bool,
    pub sort: SortBy,
    pub descending: bool,
    pub mode: Mode,
    /// Показаны графики по ядрам.
    pub cores: bool,
}

impl Default for Prefs {
    fn default() -> Self {
        Self {
            size: [900.0, 680.0],
            maximized: false,
            sort: SortBy::Cpu,
            descending: true,
            mode: Mode::Groups,
            cores: false,
        }
    }
}

const SORTS: [(SortBy, &str); 6] = [
    (SortBy::Name, "name"),
    (SortBy::Pid, "pid"),
    (SortBy::Cpu, "cpu"),
    (SortBy::Memory, "memory"),
    (SortBy::Io, "io"),
    (SortBy::Threads, "threads"),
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
            _ => {}
        }
    }
    prefs
}

fn to_text(prefs: &Prefs) -> String {
    let sort = SORTS.iter().find(|(s, _)| *s == prefs.sort).map_or("", |(_, name)| name);
    let mode = MODES.iter().find(|(m, _)| *m == prefs.mode).map_or("", |(_, name)| name);
    format!(
        "width={:.0}\nheight={:.0}\nmaximized={}\nsort={sort}\ndescending={}\nmode={mode}\ncores={}\n",
        prefs.size[0], prefs.size[1], prefs.maximized, prefs.descending, prefs.cores
    )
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
                let prefs = Prefs { size: [1000.0, 700.0], maximized: true, sort, descending: false, mode, cores: true };
                save(&file, &prefs).unwrap();
                assert_eq!(load(&file), prefs);
            }
        }
    }

    #[test]
    fn broken_file_gives_defaults() {
        let broken = "width=-5\nheight=NaN\nsort=???\ndescending=2\nmode\n\0\u{1}=x";
        assert_eq!(parse(broken), Prefs::default());
        assert_eq!(parse("width=99999999\nheight=inf").size, Prefs::default().size);
    }
}
