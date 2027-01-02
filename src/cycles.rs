//! Счётчик тактов процессора. По нему видно, сколько программа работала на самом деле.
//!
//! Обычное время Windows бывает занижено в разы: если программа переходит с ядра на ядро,
//! часть её работы никуда не записывается. Такты Windows считает для каждого процесса точно.
//! Они годятся, только если счётчик идёт ровно, а Windows считает в тех же единицах: это
//! проверяется один раз при запуске. Не подошли — остаётся обычное время.

use std::sync::OnceLock;
use std::time::{Duration, Instant};

use windows_sys::Win32::System::Threading::GetCurrentThread;
use windows_sys::Win32::System::WindowsProgramming::QueryThreadCycleTime;

#[cfg(target_arch = "x86")]
use std::arch::x86::{__cpuid, _rdtsc};
#[cfg(target_arch = "x86_64")]
use std::arch::x86_64::{__cpuid, _rdtsc};

fn counter() -> u64 {
    // SAFETY: эта команда есть у всех процессоров, на которых запускается Windows 10.
    unsafe { _rdtsc() }
}

/// Показания счётчика. `None`, если верить ему нельзя.
pub fn now() -> Option<u64> {
    static GOOD: OnceLock<bool> = OnceLock::new();
    GOOD.get_or_init(|| is_steady() && is_shared()).then(counter)
}

/// Счётчик идёт с одной скоростью и при ускорении, и во сне ядра.
fn is_steady() -> bool {
    const ABOUT_POWER: u32 = 0x8000_0007;
    __cpuid(0x8000_0000).eax >= ABOUT_POWER && __cpuid(ABOUT_POWER).edx & 1 << 8 != 0
}

/// Windows считает такты потоков в тех же единицах. Занятый поток должен получить их столько же.
fn is_shared() -> bool {
    let thread = || {
        let mut cycles = 0;
        // SAFETY: псевдодескриптор своего потока действителен всегда.
        (unsafe { QueryThreadCycleTime(GetCurrentThread(), &mut cycles) } != 0).then_some(cycles)
    };
    let mut best = 0.0f64;
    // Поток могут прервать, и тогда тактов у него меньше. Поэтому попыток несколько.
    for _ in 0..12 {
        let (Some(before), from) = (thread(), counter()) else { return false };
        let begin = Instant::now();
        while begin.elapsed() < Duration::from_micros(300) {
            std::hint::spin_loop();
        }
        let (Some(after), to) = (thread(), counter()) else { return false };
        let ratio = after.saturating_sub(before) as f64 / to.saturating_sub(from).max(1) as f64;
        best = best.max(ratio);
        if (0.97..1.03).contains(&ratio) {
            return true;
        }
    }
    (0.9..1.1).contains(&best)
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::sys::Handle;
    use windows_sys::Win32::Foundation::FILETIME;
    use windows_sys::Win32::System::Threading::GetProcessTimes;
    use windows_sys::Win32::System::WindowsProgramming::QueryProcessCycleTime;

    /// Какую часть одного ядра процесс занимает. На виртуальной машине без счётчика — по времени Windows.
    pub fn load(process: &Handle, time: Duration) -> f64 {
        let cycles = || {
            let mut cycles = 0;
            // SAFETY: дескриптор действителен, указатель ведёт на локальную переменную.
            assert!(unsafe { QueryProcessCycleTime(process.0, &mut cycles) } != 0);
            cycles
        };
        let worked = || {
            let mut times = [FILETIME::default(); 4];
            let [created, exited, kernel, user] = &mut times;
            // SAFETY: дескриптор действителен, указатели ведут на локальные переменные.
            assert!(unsafe { GetProcessTimes(process.0, created, exited, kernel, user) } != 0);
            let long = |t: &FILETIME| u64::from(t.dwHighDateTime) << 32 | u64::from(t.dwLowDateTime);
            (long(&times[2]) + long(&times[3])) as f64 / 1e7
        };
        let (start, seconds) = (Instant::now(), worked());
        let (from, before) = (now(), cycles());
        std::thread::sleep(time);
        let (after, to) = (cycles(), now());
        match from.zip(to) {
            Some((from, to)) => (after - before) as f64 / (to - from) as f64,
            None => (worked() - seconds) / start.elapsed().as_secs_f64(),
        }
    }

    #[test]
    fn check_is_quick_and_stable() {
        let start = Instant::now();
        let good = is_steady() && is_shared();
        assert!(start.elapsed() < Duration::from_millis(500));
        assert_eq!(now().is_some(), good);
        if let (Some(a), Some(b)) = (now(), now()) {
            assert!(b >= a);
        }
        println!("такты годятся: {good}");
    }
}
