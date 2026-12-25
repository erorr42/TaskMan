//! Плавное появление строк и плавная смена подсветки.

use std::collections::HashMap;

use crate::graphs::approach;
use crate::model::Rows;
use crate::sys::{ProcKey, Process};

/// За сколько секунд проявляется новое.
pub const FADE: f64 = 0.18;

/// Строка процесса или общая строка группы.
type RowId = (ProcKey, bool);

struct Seen {
    since: f64,
    /// Показанная яркость подсветки процессора, памяти и видеокарты.
    heat: Option<[f32; 3]>,
}

#[derive(Default)]
pub struct Motion {
    rows: HashMap<RowId, Seen>,
    /// Когда появилась последняя новая строка.
    last: Option<f64>,
}

impl Motion {
    /// Запоминает, какие строки появились только что. Самый первый список виден сразу.
    pub fn update(&mut self, rows: &Rows, processes: &[Process], now: f64) {
        let first = self.rows.is_empty();
        let mut old = std::mem::take(&mut self.rows);
        for row in &rows.rows {
            let key = if row.is_group { rows.groups[row.index].total.key } else { processes[row.index].key };
            let id = (key, row.is_group);
            let seen = old.remove(&id).unwrap_or_else(|| {
                if !first {
                    self.last = Some(now);
                }
                Seen { since: if first { f64::NEG_INFINITY } else { now }, heat: None }
            });
            self.rows.insert(id, seen);
        }
    }

    pub fn is_fading(&self, now: f64) -> bool {
        self.last.is_some_and(|last| now - last < FADE)
    }

    pub fn opacity(&self, id: RowId, now: f64) -> f32 {
        self.rows.get(&id).map_or(1.0, |seen| fade(now - seen.since))
    }

    /// Яркость подсветки на этом кадре; `seconds` — время с прошлого.
    pub fn heat(&mut self, id: RowId, target: [f32; 3], seconds: f32, animate: bool) -> [f32; 3] {
        let Some(seen) = self.rows.get_mut(&id) else { return target };
        let shown = match seen.heat {
            Some(shown) if animate => {
                std::array::from_fn(|i| approach(shown[i], target[i], seconds, 0.004))
            }
            _ => target,
        };
        seen.heat = Some(shown);
        shown
    }
}

/// Прозрачность через `age` секунд после появления: быстро в начале, мягко в конце.
pub fn fade(age: f64) -> f32 {
    let left = 1.0 - (age / FADE).clamp(0.0, 1.0) as f32;
    1.0 - left * left
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fade_grows_to_full() {
        assert_eq!((fade(0.0), fade(FADE), fade(f64::INFINITY)), (0.0, 1.0, 1.0));
        assert!(fade(FADE * 0.5) > 0.5);
    }
}
