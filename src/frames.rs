//! Сколько кадров в секунду выводит программа. Для мини-окна поверх игр.
//!
//! Каждый показанный кадр Windows отмечает в журнале событий, том же, что и обмен по сети
//! (см. `traffic`). В саму игру программа не вмешивается, только считает эти отметки.

use std::collections::BTreeMap;
use std::sync::{Mutex, PoisonError};

use windows_sys::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowThreadProcessId};
use windows_sys::core::GUID;

/// DirectX 10, 11 и 12: Microsoft-Windows-DXGI
const DXGI: GUID = GUID::from_u128(0xca11c036_0102_4a2d_a6ad_f03cfed5d3c9);
/// DirectX 9: Microsoft-Windows-D3D9
const D3D9: GUID = GUID::from_u128(0x783aca0a_790e_4d7f_8451_aa850511c6b9);
/// Ядро: Microsoft-Windows-DxgKrnl. Здесь видны ещё Vulkan и OpenGL.
const KERNEL: GUID = GUID::from_u128(0x802ec45a_1e99_4b83_9920_87c98277ba9d);

pub struct Source {
    pub provider: GUID,
    pub keywords: u64,
    /// Номера нужных событий.
    pub events: &'static [u16],
    /// Без отбора по номерам событий было бы слишком много.
    pub only_filtered: bool,
}

pub const SOURCES: [Source; 3] = [
    Source { provider: DXGI, keywords: 0x2, events: &[42, 55], only_filtered: false },
    Source { provider: D3D9, keywords: 0x2, events: &[1], only_filtered: false },
    Source { provider: KERNEL, keywords: 0x1, events: &[184], only_filtered: true },
];

/// Кадры одного окна: сколько их и когда были первый и последний, в единицах по 100 нс.
#[derive(Clone, Copy, PartialEq, Debug)]
struct Run {
    count: u32,
    first: i64,
    last: i64,
}

impl Run {
    fn add(&mut self, time: i64) {
        self.count += 1;
        self.first = self.first.min(time);
        self.last = self.last.max(time);
    }

    /// По времени самих кадров: события приходят порциями, и по времени их прихода
    /// число прыгало бы.
    fn per_second(self) -> Option<f32> {
        let time = self.last - self.first;
        (self.count > 1 && time > 0).then(|| (f64::from(self.count - 1) * 1e7 / time as f64) as f32)
    }
}

/// Процесс, пришло ли событие из ядра, и окно или буфер, куда рисуют.
type Target = (u32, bool, u64);

static RUNS: Mutex<BTreeMap<Target, Run>> = Mutex::new(BTreeMap::new());

fn same(a: &GUID, b: &GUID) -> bool {
    (a.data1, a.data2, a.data3, a.data4) == (b.data1, b.data2, b.data3, b.data4)
}

/// `short` — указатели в событии по 4 байта, а не по 8.
pub fn record(provider: &GUID, event: u16, pid: u32, time: i64, data: &[u8], short: bool) {
    let Some(source) = SOURCES.iter().find(|s| same(&s.provider, provider)) else { return };
    if !source.events.contains(&event) {
        return;
    }
    if let Some((kernel, window)) = parse(source, data, short) {
        let mut runs = RUNS.lock().unwrap_or_else(PoisonError::into_inner);
        let run = runs.entry((pid, kernel, window)).or_insert(Run { count: 0, first: time, last: time });
        run.add(time);
    }
}

fn parse(source: &Source, data: &[u8], short: bool) -> Option<(bool, u64)> {
    let kernel = source.only_filtered;
    // Первым в событии ядра идёт номер контекста, 4 байта.
    let at = if kernel { 4 } else { 0 };
    let size = if short { 4 } else { 8 };
    let mut pointer = [0; 8];
    pointer[..size].copy_from_slice(data.get(at..at + size)?);
    if !kernel {
        let flags = u32::from_le_bytes(data.get(size..size + 4)?.try_into().ok()?);
        // DXGI_PRESENT_TEST: программа только спрашивает, видно ли её, кадра нет.
        if same(&source.provider, &DXGI) && flags & 1 != 0 {
            return None;
        }
    }
    Some((kernel, u64::from_le_bytes(pointer)))
}

/// Забирает накопленное и возвращает кадры в секунду у этого процесса.
pub fn take(pid: u32) -> Option<f32> {
    let runs = std::mem::take(&mut *RUNS.lock().unwrap_or_else(PoisonError::into_inner));
    rate(&runs, pid)
}

fn rate(runs: &BTreeMap<Target, Run>, pid: u32) -> Option<f32> {
    // Кадр DirectX виден ещё и в ядре, поэтому ядро нужно, только если DirectX молчит.
    [false, true].into_iter().find_map(|kernel| {
        let mine = runs.range((pid, kernel, 0)..=(pid, kernel, u64::MAX));
        // Окон бывает несколько, игра — самое быстрое.
        mine.filter_map(|(_, run)| run.per_second()).max_by(f32::total_cmp)
    })
}

/// Чьё окно сейчас впереди.
pub fn foreground() -> u32 {
    let mut pid = 0;
    // SAFETY: функция допускает любой дескриптор, указатель ведёт на локальную переменную.
    unsafe { GetWindowThreadProcessId(GetForegroundWindow(), &mut pid) };
    pid
}

#[cfg(test)]
mod tests {
    use super::*;

    fn event(pointer: u64, flags: u32) -> Vec<u8> {
        [&pointer.to_le_bytes()[..], &flags.to_le_bytes(), &[0; 12]].concat()
    }

    /// Номера процессов такие, каких не бывает.
    #[test]
    fn counts_frames_of_each_kind() {
        const GAME: u32 = 0xFFFF_FF01;
        const VULKAN: u32 = 0xFFFF_FF02;
        const OLD: u32 = 0xFFFF_FF03;
        let second = 10_000_000i64;
        for i in 0..=120 {
            let time = 5 * second + i * second / 120;
            record(&DXGI, 42, GAME, time, &event(7, 0), false);
            // Проверка видимости, другое событие и редкие кадры второго окна не мешают.
            record(&DXGI, 42, GAME, time, &event(7, 1), false);
            record(&DXGI, 43, GAME, time, &event(7, 0), false);
            if i % 60 == 0 {
                record(&DXGI, 55, GAME, time, &event(8, 0), false);
            }
            // Тот же кадр ещё раз, уже из ядра.
            for _ in 0..2 {
                record(&KERNEL, 184, GAME, time, &event(9, 0), false);
            }
            if i % 2 == 0 {
                let data = [&[1, 0, 0, 0][..], &9u64.to_le_bytes(), &[0; 20]].concat();
                record(&KERNEL, 184, VULKAN, time, &data, false);
            }
            if i % 4 == 0 {
                record(&D3D9, 1, OLD, time, &[5, 0, 0, 0, 1, 0, 0, 0], true);
            }
        }
        record(&DXGI, 42, 0xFFFF_FF04, 1, &[1, 2, 3], false);
        let runs = RUNS.lock().unwrap().clone();
        assert_eq!(rate(&runs, GAME), Some(120.0));
        assert_eq!(rate(&runs, VULKAN), Some(60.0));
        assert_eq!(rate(&runs, OLD), Some(30.0));
        assert_eq!(rate(&runs, 0xFFFF_FF04), None);
        assert_eq!(take(GAME), Some(120.0));
        assert_eq!(take(GAME), None);
    }
}
