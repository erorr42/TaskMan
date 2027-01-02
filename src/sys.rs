//! Работа с Windows: снимок процессов, завершение, приоритет.

use std::collections::{HashMap, HashSet};
use std::ffi::c_void;
use std::mem::size_of;
use std::sync::Arc;
use std::time::Instant;

use crate::cycles;
use crate::lang::{Text, say, tr};
use crate::launches::Seen;
use crate::load::Load;
use crate::sign::Origin;

use windows_sys::Wdk::System::SystemInformation::{
    NtQuerySystemInformation, SystemProcessorPerformanceInformation,
};
use windows_sys::Win32::Foundation::{
    CloseHandle, FILETIME, GetLastError, HANDLE, HWND, LPARAM,
    RtlNtStatusToDosError,
};
use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
use windows_sys::Win32::System::Threading::{
    ALL_PROCESSOR_GROUPS, GetActiveProcessorCount,
    GetExitCodeProcess, GetPriorityClass, GetProcessAffinityMask, GetProcessTimes, IsProcessCritical, OpenProcess, QueryFullProcessImageNameW,
    SetPriorityClass, SetProcessAffinityMask, TerminateProcess,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetWindowThreadProcessId, IsHungAppWindow, IsWindowVisible,
};
use windows_sys::core::BOOL;

const SYSTEM_PROCESS_INFORMATION_CLASS: i32 = 5;
const STATUS_INFO_LENGTH_MISMATCH: i32 = 0xC000_0004_u32 as i32;

const PROCESS_TERMINATE: u32 = 0x0001;
const PROCESS_SUSPEND_RESUME: u32 = 0x0800;
const PROCESS_SET_INFORMATION: u32 = 0x0200;
const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;

pub const ALREADY_GONE: Text = Text("процесс уже завершился", "the process has already ended");
const STILL_ACTIVE: u32 = 259;

pub const PRIORITIES: [(u32, Text); 5] = [
    (0x80, Text("Высокий", "High")),
    (0x8000, Text("Выше среднего", "Above normal")),
    (0x20, Text("Обычный", "Normal")),
    (0x4000, Text("Ниже среднего", "Below normal")),
    (0x40, Text("Низкий", "Low")),
];

/// PID Windows использует повторно, поэтому процесс определяет пара PID + время запуска.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Default)]
pub struct ProcKey {
    pub pid: u32,
    pub created: i64,
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug, Default)]
pub enum Status {
    #[default]
    Running,
    /// Все потоки заморожены: так Windows экономит ресурсы на свёрнутых приложениях Store.
    Suspended,
    /// Окно программы не отвечает.
    Hung,
}

impl Status {
    pub fn text(self) -> &'static str {
        match self {
            Self::Running => "",
            Self::Suspended => tr("Приостановлен", "Suspended"),
            Self::Hung => tr("Не отвечает", "Not responding"),
        }
    }
}

/// Пустая строка в сведениях означает, что они ещё не прочитаны или недоступны.
#[derive(Clone, Debug, Default)]
pub struct Process {
    pub key: ProcKey,
    pub parent: u32,
    pub name: Arc<str>,
    /// Понятное название; пока оно неизвестно, совпадает с именем файла.
    pub title: Arc<str>,
    /// Доля всего процессора, 0..100.
    pub cpu: f32,
    /// Частный рабочий набор, байты.
    pub memory: u64,
    /// Чтение и запись, байт/с.
    pub io: f64,
    pub threads: u32,
    pub handles: u32,
    pub status: Status,
    /// Загрузка видеокарты, 0..100; `None`, если Windows её не показывает.
    pub gpu: Option<f32>,
    /// Приём и отдача по сети, байт/с; `None` без прав администратора.
    pub net: Option<[f64; 2]>,
    /// `None`, пока файл не проверен.
    pub origin: Option<Origin>,
    pub publisher: Arc<str>,
    pub user: Arc<str>,
    pub command: Arc<str>,
}

#[derive(Clone, Default)]
pub struct Snapshot {
    pub processes: Vec<Process>,
    pub cpu: f32,
    /// Загрузка каждого потока процессора, 0..100. В первом замере пусто.
    pub cores: Vec<f32>,
    pub mem_used: u64,
    pub mem_total: u64,
    /// Загрузка и скорости посчитаны; в самом первом замере их ещё нет.
    pub has_rates: bool,
    pub load: Load,
}

/// Раскладка SYSTEM_PROCESS_INFORMATION (в windows-sys часть полей скрыта как Reserved).
#[repr(C)]
#[derive(Clone, Copy)]
struct RawProcess {
    next_entry_offset: u32,
    number_of_threads: u32,
    working_set_private: i64,
    hard_fault_count: u32,
    threads_high_watermark: u32,
    cycle_time: u64,
    create_time: i64,
    user_time: i64,
    kernel_time: i64,
    name_len: u16,
    name_max_len: u16,
    name_ptr: *const u16,
    base_priority: i32,
    pid: usize,
    parent_pid: usize,
    handle_count: u32,
    session_id: u32,
    unique_process_key: usize,
    peak_virtual_size: usize,
    virtual_size: usize,
    page_fault_count: u32,
    peak_working_set: usize,
    working_set: usize,
    quota_peak_paged: usize,
    quota_paged: usize,
    quota_peak_non_paged: usize,
    quota_non_paged: usize,
    pagefile_usage: usize,
    peak_pagefile_usage: usize,
    private_page_count: usize,
    read_ops: i64,
    write_ops: i64,
    other_ops: i64,
    read_bytes: i64,
    write_bytes: i64,
    other_bytes: i64,
}

/// Раскладка SYSTEM_THREAD_INFORMATION. Потоки процесса лежат сразу за его записью.
#[repr(C)]
#[derive(Clone, Copy)]
struct RawThread {
    times: [i64; 3],
    wait_time: u32,
    start_address: usize,
    process: usize,
    thread: usize,
    priority: i32,
    base_priority: i32,
    context_switches: u32,
    state: u32,
    wait_reason: u32,
}

const THREAD_WAITING: u32 = 5;
const WAITS_SUSPENDED: u32 = 5;

/// Раскладка SYSTEM_PROCESSOR_PERFORMANCE_INFORMATION. Время в единицах по 100 нс.
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct RawCore {
    idle: i64,
    /// Вместе с бездействием.
    kernel: i64,
    user: i64,
    reserved: [i64; 2],
    interrupts: u32,
}

/// Windows отдаёт не больше 64 потоков процессора за раз.
const MAX_CORES: usize = 64;

struct Previous {
    cpu_time: i64,
    cycles: u64,
    io_bytes: i64,
    name: Arc<str>,
}

pub struct Collector {
    /// u64, чтобы буфер был выровнен как требует структура.
    buffer: Vec<u64>,
    previous: HashMap<ProcKey, Previous>,
    last: Option<Instant>,
    /// Показания счётчика тактов в прошлый раз, если ему можно верить.
    ticks: Option<u64>,
    cores: f64,
    core_times: Vec<RawCore>,
}

impl Collector {
    pub fn new() -> Self {
        Self {
            buffer: vec![0; 64 * 1024],
            previous: HashMap::new(),
            last: None,
            ticks: None,
            // Все группы процессоров: обычный способ видит не больше 64 потоков.
            // SAFETY: функция без условий.
            cores: f64::from(unsafe { GetActiveProcessorCount(ALL_PROCESSOR_GROUPS) }.max(1)),
            core_times: Vec::new(),
        }
    }

    /// Снимает все процессы одним системным вызовом.
    pub fn sample(&mut self) -> Result<Snapshot, String> {
        let filled = self.query()?;
        let now = Instant::now();
        let ticks = cycles::now();
        // После сна компьютера счётчик может начаться заново.
        let passed = ticks.zip(self.ticks).and_then(|(now, before)| now.checked_sub(before)).filter(|passed| *passed > 0);
        self.ticks = ticks;
        let cores = self.read_cores();
        let elapsed = self.last.map(|t| (now - t).as_secs_f64());
        self.last = Some(now);

        let mut processes = Vec::with_capacity(self.previous.len() + 16);
        let mut current = HashMap::with_capacity(self.previous.len() + 16);
        let (mut total_cpu, mut sum) = (0.0f32, 0.0f32);
        let base = self.buffer.as_ptr().cast::<u8>();
        let mut offset = 0usize;

        while offset + size_of::<RawProcess>() <= filled {
            // SAFETY: запись целиком лежит в заполненной ядром части буфера.
            let raw = unsafe { base.add(offset).cast::<RawProcess>().read_unaligned() };
            let key = ProcKey {
                pid: raw.pid as u32,
                created: raw.create_time,
            };
            let cpu_time = raw.user_time + raw.kernel_time;
            let io_bytes = raw.read_bytes.wrapping_add(raw.write_bytes);
            let prev = self.previous.get(&key);

            let (cpu, io) = match (prev, elapsed) {
                (Some(p), Some(dt)) if dt > 0.0 => (
                    match passed {
                        Some(passed) => raw.cycle_time.saturating_sub(p.cycles) as f64 / passed as f64,
                        // Время в единицах по 100 нс.
                        None => (cpu_time - p.cpu_time).max(0) as f64 / 1e7 / dt,
                    }
                    .min(self.cores) as f32
                        / self.cores as f32
                        * 100.0,
                    io_bytes.wrapping_sub(p.io_bytes).max(0) as f64 / dt,
                ),
                _ => (0.0, 0.0),
            };

            let name = match prev {
                Some(p) => Arc::clone(&p.name),
                None => read_name(&raw),
            };
            current.insert(
                key,
                Previous {
                    cpu_time,
                    cycles: raw.cycle_time,
                    io_bytes,
                    name: Arc::clone(&name),
                },
            );

            if key.pid == 0 {
                // PID 0 — «бездействие»: всё, что не он, и есть загрузка.
                if elapsed.is_some() && prev.is_some() {
                    // Тактов у спящего ядра нет, поэтому у бездействия верно только время.
                    let cpu = prev.zip(elapsed).map_or(0.0, |(p, dt)| {
                        ((cpu_time - p.cpu_time).max(0) as f64 / 1e7 / dt / self.cores * 100.0) as f32
                    });
                    total_cpu = (100.0 - cpu).clamp(0.0, 100.0);
                }
            } else {
                sum += cpu;
                processes.push(Process {
                    key,
                    parent: raw.parent_pid as u32,
                    title: Arc::clone(&name),
                    name,
                    cpu,
                    memory: raw.working_set_private.max(0) as u64,
                    io,
                    threads: raw.number_of_threads,
                    handles: raw.handle_count,
                    status: if self.is_suspended(offset, raw.number_of_threads, filled) {
                        Status::Suspended
                    } else {
                        Status::Running
                    },
                    ..Default::default()
                });
            }

            if raw.next_entry_offset == 0 {
                break;
            }
            offset += raw.next_entry_offset as usize;
        }
        self.previous = current;

        let (mem_used, mem_total) = memory_status();
        Ok(Snapshot {
            processes,
            // Время бывает занижено, а в сумме программ нет тех, что открылись и закрылись между замерами.
            cpu: total_cpu.max(sum).min(100.0),
            cores,
            mem_used,
            mem_total,
            has_rates: elapsed.is_some(),
            load: Load::default(),
        })
    }

    /// Заморожены ли все потоки процесса, запись о котором начинается с `offset`.
    fn is_suspended(&self, offset: usize, threads: u32, filled: usize) -> bool {
        let start = offset + size_of::<RawProcess>();
        let count = threads as usize;
        if count == 0 || start + count * size_of::<RawThread>() > filled {
            return false;
        }
        (0..count).all(|i| {
            // SAFETY: все записи лежат в заполненной части буфера, это проверено выше.
            let thread = unsafe {
                let base = self.buffer.as_ptr().cast::<u8>().add(start);
                base.cast::<RawThread>().add(i).read_unaligned()
            };
            thread.state == THREAD_WAITING && thread.wait_reason == WAITS_SUSPENDED
        })
    }

    /// Загрузка каждого потока процессора с прошлого вызова.
    fn read_cores(&mut self) -> Vec<f32> {
        let mut times = vec![RawCore::default(); MAX_CORES];
        let mut filled = 0u32;
        // SAFETY: указатель и размер описывают наш собственный буфер.
        let status = unsafe {
            NtQuerySystemInformation(
                SystemProcessorPerformanceInformation,
                times.as_mut_ptr().cast::<c_void>(),
                size_of_val(times.as_slice()) as u32,
                &mut filled,
            )
        };
        times.truncate(if status < 0 { 0 } else { filled as usize / size_of::<RawCore>() });
        let before = std::mem::replace(&mut self.core_times, times);
        if before.len() != self.core_times.len() {
            return Vec::new();
        }
        before.iter().zip(&self.core_times).map(|(a, b)| busy(a, b)).collect()
    }

    /// Только кто сейчас работает, без нагрузки: для частых проверок.
    pub fn list(&mut self) -> Result<Vec<Seen>, String> {
        let filled = self.query()?;
        let base = self.buffer.as_ptr().cast::<u8>();
        let (mut list, mut offset) = (Vec::with_capacity(512), 0usize);
        let before = std::mem::take(&mut self.previous);
        while offset + size_of::<RawProcess>() <= filled {
            // SAFETY: запись целиком лежит в заполненной ядром части буфера.
            let raw = unsafe { base.add(offset).cast::<RawProcess>().read_unaligned() };
            let key = ProcKey { pid: raw.pid as u32, created: raw.create_time };
            let name = before.get(&key).map_or_else(|| read_name(&raw), |p| Arc::clone(&p.name));
            self.previous.insert(key, Previous { cpu_time: 0, cycles: 0, io_bytes: 0, name: Arc::clone(&name) });
            list.push(Seen { key, parent: raw.parent_pid as u32, name });
            if raw.next_entry_offset == 0 {
                break;
            }
            offset += raw.next_entry_offset as usize;
        }
        Ok(list)
    }

    fn query(&mut self) -> Result<usize, String> {
        for _ in 0..8 {
            let bytes = self.buffer.len() * 8;
            let mut needed = 0u32;
            // SAFETY: указатель и размер описывают наш собственный буфер.
            let status = unsafe {
                NtQuerySystemInformation(
                    SYSTEM_PROCESS_INFORMATION_CLASS,
                    self.buffer.as_mut_ptr().cast::<c_void>(),
                    bytes as u32,
                    &mut needed,
                )
            };
            if status == STATUS_INFO_LENGTH_MISMATCH {
                // Запас: между вызовами могут появиться новые процессы.
                let target = (needed as usize).max(bytes) + 64 * 1024;
                self.buffer.resize(target.div_ceil(8), 0);
                continue;
            }
            if status < 0 {
                return Err(say!("Windows не отдала список процессов (0x{status:08X})", "Windows did not return the process list (0x{status:08X})"));
            }
            return Ok((needed as usize).min(bytes));
        }
        Err(tr("Список процессов растёт быстрее, чем читается", "The process list grows faster than it can be read").into())
    }
}

/// Процессы, чьё видимое окно перестало отвечать.
pub fn hung_processes() -> HashSet<u32> {
    unsafe extern "system" fn check(window: HWND, found: LPARAM) -> BOOL {
        // SAFETY: функция вызывается только из EnumWindows ниже, пока множество живо.
        unsafe {
            if IsWindowVisible(window) != 0 && IsHungAppWindow(window) != 0 {
                let mut pid = 0;
                GetWindowThreadProcessId(window, &mut pid);
                (*(found as *mut HashSet<u32>)).insert(pid);
            }
        }
        1
    }
    let mut found = HashSet::new();
    // SAFETY: указатель на множество действителен до конца перебора.
    unsafe { EnumWindows(Some(check), (&raw mut found) as LPARAM) };
    found
}

fn busy(before: &RawCore, after: &RawCore) -> f32 {
    let all = after.kernel - before.kernel + after.user - before.user;
    if all <= 0 {
        return 0.0;
    }
    let idle = (after.idle - before.idle) as f64 / all as f64;
    ((1.0 - idle) * 100.0).clamp(0.0, 100.0) as f32
}

fn read_name(raw: &RawProcess) -> Arc<str> {
    if raw.name_ptr.is_null() || raw.name_len == 0 {
        return if raw.pid == 0 { tr("Бездействие системы", "System idle") } else { tr("Система", "System") }.into();
    }
    // SAFETY: ядро кладёт имя в тот же буфер, длина указана в байтах.
    let wide = unsafe { std::slice::from_raw_parts(raw.name_ptr, raw.name_len as usize / 2) };
    String::from_utf16_lossy(wide).into()
}

fn memory_status() -> (u64, u64) {
    let mut status = MEMORYSTATUSEX {
        dwLength: size_of::<MEMORYSTATUSEX>() as u32,
        ..Default::default()
    };
    // SAFETY: dwLength заполнен, как требует функция.
    if unsafe { GlobalMemoryStatusEx(&mut status) } == 0 {
        return (0, 0);
    }
    (status.ullTotalPhys - status.ullAvailPhys, status.ullTotalPhys)
}

pub struct Handle(pub HANDLE);

// SAFETY: дескриптор процесса или задания принадлежит всей программе, а не потоку.
unsafe impl Send for Handle {}

impl Handle {
    /// Открывает процесс и убеждается, что PID не достался другому процессу.
    pub fn open(key: ProcKey, access: u32) -> Result<Self, String> {
        // SAFETY: обычный вызов WinAPI; дескриптор закроет Drop.
        let raw = unsafe { OpenProcess(access | PROCESS_QUERY_LIMITED_INFORMATION, 0, key.pid) };
        if raw.is_null() {
            return Err(last_error());
        }
        let handle = Self(raw);
        let zero = FILETIME {
            dwLowDateTime: 0,
            dwHighDateTime: 0,
        };
        let (mut created, mut exited, mut kernel, mut user) = (zero, zero, zero, zero);
        // SAFETY: все указатели ведут на локальные переменные.
        if unsafe { GetProcessTimes(raw, &mut created, &mut exited, &mut kernel, &mut user) } == 0 {
            return Err(last_error());
        }
        let actual =
            ((created.dwHighDateTime as u64) << 32 | created.dwLowDateTime as u64) as i64;
        if actual != key.created {
            return Err(ALREADY_GONE.get().into());
        }
        Ok(handle)
    }
}

impl Drop for Handle {
    fn drop(&mut self) {
        // SAFETY: дескриптор получен от OpenProcess и закрывается один раз.
        unsafe { CloseHandle(self.0) };
    }
}

pub fn last_error() -> String {
    // SAFETY: функция без условий.
    describe(unsafe { GetLastError() })
}

pub fn describe(code: u32) -> String {
    match code {
        5 => tr("нет доступа: нужны права администратора или процесс защищён Windows", "access denied: administrator rights are needed or the process is protected by Windows").into(),
        87 => ALREADY_GONE.get().into(),
        code => std::io::Error::from_raw_os_error(code as i32).to_string(),
    }
}

/// Запись о закрывшемся процессе живёт, пока его дескриптор держит кто-то ещё.
fn has_exited(handle: &Handle) -> bool {
    let mut code = STILL_ACTIVE;
    // SAFETY: дескриптор действителен, указатель ведёт на локальную переменную.
    let known = unsafe { GetExitCodeProcess(handle.0, &mut code) } != 0;
    known && code != STILL_ACTIVE
}

fn is_critical(handle: &Handle) -> Result<bool, String> {
    let mut critical = 0;
    // SAFETY: дескриптор действителен.
    if unsafe { IsProcessCritical(handle.0, &mut critical) } == 0 {
        return Err(last_error());
    }
    Ok(critical != 0)
}

#[link(name = "ntdll")]
unsafe extern "system" {
    fn NtSuspendProcess(process: HANDLE) -> i32;
    fn NtResumeProcess(process: HANDLE) -> i32;
}

/// Без этих частей Windows перестают работать экран, ввод или само окно диспетчера,
/// и разморозить их было бы уже нечем.
const NEVER_FREEZE: [&str; 8] = [
    "explorer.exe",
    "dwm.exe",
    "svchost.exe",
    "winlogon.exe",
    "sihost.exe",
    "ctfmon.exe",
    "fontdrvhost.exe",
    "conhost.exe",
];

fn is_part_of_windows(path: &str) -> bool {
    let windir = std::env::var("WINDIR").unwrap_or_else(|_| "C:\\Windows".into());
    let (path, folder) = (path.to_lowercase(), format!("{}\\", windir.to_lowercase()));
    let name = path.rsplit('\\').next().unwrap_or_default();
    path.starts_with(&folder) && NEVER_FREEZE.contains(&name)
}

/// Ошибка, если останавливать или замедлять этот процесс опасно: это часть Windows или мы сами.
pub fn refuse_windows(handle: &Handle, key: ProcKey) -> Result<(), String> {
    if has_exited(handle) {
        return Err(ALREADY_GONE.get().into());
    }
    if key.pid == std::process::id() {
        return Err(tr("это сам TaskMan", "this is TaskMan itself").into());
    }
    if is_critical(handle)? || image_path(key).is_none_or(|p| is_part_of_windows(&p)) {
        let text = tr(
            "это часть Windows, без неё компьютер может зависнуть",
            "this is a part of Windows, the computer could hang without it",
        );
        return Err(text.into());
    }
    Ok(())
}

/// Ядра, на которых работает процесс, и все, что есть: по биту на каждое.
pub fn affinity(key: ProcKey) -> Option<(usize, usize)> {
    let handle = Handle::open(key, 0).ok()?;
    let (mut own, mut all) = (0, 0);
    // SAFETY: дескриптор действителен, указатели ведут на локальные переменные.
    let ok = unsafe { GetProcessAffinityMask(handle.0, &mut own, &mut all) } != 0;
    // Ноль бывает у закрытых процессов и у тех, что заняли больше 64 ядер.
    (ok && own != 0).then_some((own, all))
}

pub fn set_affinity(key: ProcKey, cores: usize) -> Result<(), String> {
    let handle = Handle::open(key, PROCESS_SET_INFORMATION)?;
    // SAFETY: дескриптор открыт с правом PROCESS_SET_INFORMATION.
    if unsafe { SetProcessAffinityMask(handle.0, cores) } == 0 {
        let error = last_error();
        return Err(if has_exited(&handle) { ALREADY_GONE.get().into() } else { error });
    }
    Ok(())
}

/// Останавливает все потоки процесса или пускает их дальше. Память процесса остаётся как была.
pub fn set_frozen(key: ProcKey, frozen: bool) -> Result<(), String> {
    if key.pid == std::process::id() {
        let text = tr("TaskMan не может заморозить сам себя", "TaskMan cannot freeze itself");
        return Err(text.into());
    }
    let handle = Handle::open(key, PROCESS_SUSPEND_RESUME)?;
    if frozen {
        refuse_windows(&handle, key)?;
    } else if has_exited(&handle) {
        return Err(ALREADY_GONE.get().into());
    }
    // SAFETY: дескриптор открыт с правом PROCESS_SUSPEND_RESUME.
    let status = unsafe {
        if frozen { NtSuspendProcess(handle.0) } else { NtResumeProcess(handle.0) }
    };
    // SAFETY: функция без условий, переводит один код ошибки в другой.
    if status < 0 { Err(describe(unsafe { RtlNtStatusToDosError(status) })) } else { Ok(()) }
}

/// Кто из этих процессов так и не проснулся: его остановил кто-то ещё.
pub fn still_frozen(keys: &[ProcKey]) -> Vec<ProcKey> {
    let mut left = keys.to_vec();
    // Потокам нужно мгновение, чтобы снова пойти.
    for _ in 0..5 {
        if left.is_empty() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
        let Ok(snapshot) = Collector::new().sample() else { return Vec::new() };
        let asleep = |p: &&Process| p.status == Status::Suspended;
        let asleep: HashSet<_> = snapshot.processes.iter().filter(asleep).map(|p| p.key).collect();
        left.retain(|key| asleep.contains(key));
    }
    left
}

pub fn terminate(key: ProcKey) -> Result<(), String> {
    let handle = Handle::open(key, PROCESS_TERMINATE)?;
    if is_critical(&handle)? {
        return Err(tr("это критический процесс, без него Windows аварийно остановится", "this is a critical process, Windows would crash without it").into());
    }
    // SAFETY: дескриптор открыт с правом PROCESS_TERMINATE.
    if unsafe { TerminateProcess(handle.0, 1) } == 0 {
        let error = last_error();
        // Для уже закрывшегося процесса Windows отвечает «нет доступа».
        return Err(if has_exited(&handle) { ALREADY_GONE.get().into() } else { error });
    }
    Ok(())
}

pub fn priority(key: ProcKey) -> Option<u32> {
    let handle = Handle::open(key, 0).ok()?;
    // SAFETY: дескриптор действителен.
    Some(unsafe { GetPriorityClass(handle.0) }).filter(|p| *p != 0)
}

pub fn set_priority(key: ProcKey, class: u32) -> Result<(), String> {
    let handle = Handle::open(key, PROCESS_SET_INFORMATION)?;
    // SAFETY: дескриптор открыт с правом PROCESS_SET_INFORMATION.
    if unsafe { SetPriorityClass(handle.0, class) } == 0 {
        return Err(last_error());
    }
    Ok(())
}

pub fn image_path(key: ProcKey) -> Option<String> {
    let handle = Handle::open(key, 0).ok()?;
    let mut buffer = vec![0u16; 1024];
    let mut len = buffer.len() as u32;
    // SAFETY: len равен размеру буфера в символах.
    let ok = unsafe { QueryFullProcessImageNameW(handle.0, 0, buffer.as_mut_ptr(), &mut len) };
    (ok != 0).then(|| String::from_utf16_lossy(&buffer[..len as usize]))
}

/// 32-битной программе на 64-битной Windows вместо System32 подставляют другую папку.
/// Возвращает путь, по которому виден настоящий файл.
pub fn native_path(path: &str) -> String {
    let replaced = cfg!(target_pointer_width = "32")
        && std::env::var_os("PROCESSOR_ARCHITEW6432").is_some();
    let windir = std::env::var("WINDIR").unwrap_or_else(|_| "C:\\Windows".into());
    match replaced {
        true => sysnative(path, &windir),
        false => path.to_owned(),
    }
}

fn sysnative(path: &str, windir: &str) -> String {
    let system = format!("{windir}\\System32\\");
    match path.get(..system.len()) {
        Some(start) if start.eq_ignore_ascii_case(&system) => {
            format!("{windir}\\Sysnative\\{}", &path[system.len()..])
        }
        _ => path.to_owned(),
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use std::process::{Child, Command, Stdio};
    use std::time::Duration;

    fn sleeper() -> Child {
        Command::new("ping")
            .args(["-n", "30", "127.0.0.1"])
            .stdout(Stdio::null())
            .spawn()
            .unwrap()
    }

    fn find(snapshot: &Snapshot, pid: u32) -> Option<&Process> {
        snapshot.processes.iter().find(|p| p.key.pid == pid)
    }

    #[test]
    fn raw_layout_matches_windows() {
        let layout = [
            std::mem::offset_of!(RawProcess, name_ptr),
            std::mem::offset_of!(RawProcess, pid),
            std::mem::offset_of!(RawProcess, read_bytes),
            size_of::<RawProcess>(),
        ];
        let expected = match size_of::<usize>() {
            8 => [0x40, 0x50, 0xE8, 0x100],
            _ => [0x3C, 0x44, 0xA0, 0xB8],
        };
        assert_eq!(layout, expected);
        let thread = [std::mem::offset_of!(RawThread, state), size_of::<RawThread>()];
        assert_eq!(thread, if size_of::<usize>() == 8 { [0x44, 0x50] } else { [0x34, 0x40] });
    }

    #[test]
    fn real_system_files_are_visible() {
        let find = |path| sysnative(path, "C:\\Windows");
        assert_eq!(find("c:\\windows\\system32\\a\\b.exe"), "C:\\Windows\\Sysnative\\a\\b.exe");
        for other in ["C:\\Windows\\explorer.exe", "C:\\Windows\\System32", "D:\\Программа.exe", ""] {
            assert_eq!(find(other), other);
        }
        // Эта программа есть только в настоящей папке, 32-битной копии у неё нет.
        let windir = std::env::var("WINDIR").unwrap();
        let path = native_path(&format!("{windir}\\System32\\smss.exe"));
        assert!(std::path::Path::new(&path).is_file(), "{path}");
    }

    #[test]
    fn measures_own_cpu_load() {
        let mut collector = Collector::new();
        collector.sample().unwrap();
        let start = Instant::now();
        while start.elapsed() < Duration::from_millis(600) {
            std::hint::black_box(0);
        }
        let snapshot = collector.sample().unwrap();
        let me = find(&snapshot, std::process::id()).unwrap();
        let one_core = 100.0 / collector.cores as f32;
        // По тактам занятое ядро видно целиком, обычное время Windows бывает занижено.
        let least = if cycles::now().is_some() { 0.8 } else { 0.2 };
        assert!(me.cpu > one_core * least, "cpu = {} из {one_core}", me.cpu);
        assert!(me.memory > 0 && me.threads > 0);
        assert!(snapshot.cpu > 0.0 && snapshot.mem_used < snapshot.mem_total);
    }

    #[test]
    fn measures_every_core() {
        assert_eq!(size_of::<RawCore>(), 48);
        let before = RawCore { idle: 100, kernel: 150, user: 50, ..Default::default() };
        let after = RawCore { idle: 175, kernel: 235, user: 65, ..Default::default() };
        assert_eq!(busy(&before, &after), 25.0);
        assert_eq!(busy(&after, &after), 0.0);

        let mut collector = Collector::new();
        assert!(collector.sample().unwrap().cores.is_empty());
        std::thread::sleep(Duration::from_millis(500));
        let snapshot = collector.sample().unwrap();
        assert_eq!(snapshot.cores.len(), collector.cores as usize);
        assert!(snapshot.cores.iter().all(|c| (0.0..=100.0).contains(c)));
        // Среднее по потокам — это общая загрузка; счётчики Windows обновляются не одновременно.
        let average = snapshot.cores.iter().sum::<f32>() / snapshot.cores.len() as f32;
        // По тактам общее бывает больше: они точнее времени ядер.
        assert!(average < snapshot.cpu + 15.0, "{average} и {}", snapshot.cpu);
    }

    /// Поток останавливается, только когда до него дойдёт очередь на процессоре.
    /// Ждёт этого до двух секунд и возвращает последнее состояние процесса.
    pub fn settled(pid: u32, expected: Status) -> Status {
        let start = Instant::now();
        loop {
            let status = find(&Collector::new().sample().unwrap(), pid).unwrap().status;
            if status == expected || start.elapsed().as_secs() >= 2 {
                return status;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }

    #[test]
    fn notices_suspended_process() {
        // Процесс создаётся остановленным и ни разу не запускается.
        const CREATE_SUSPENDED: u32 = 4;
        use std::os::windows::process::CommandExt;
        let mut child = Command::new("ping").creation_flags(CREATE_SUSPENDED).spawn().unwrap();
        let status = settled(child.id(), Status::Suspended);
        let snapshot = Collector::new().sample().unwrap();
        let me = find(&snapshot, std::process::id()).unwrap();
        child.kill().unwrap();
        child.wait().unwrap();
        assert_eq!((status, me.status), (Status::Suspended, Status::Running));
        assert!(me.handles > 0);
        assert!(!hung_processes().contains(&std::process::id()));
    }

    #[test]
    fn freezes_and_wakes_process() {
        let mut child = Command::new("ping")
            .args(["-n", "30", "127.0.0.1"])
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        // Пока процесс только запускается, Windows ещё добавляет ему потоки, и они
        // не остановлены. Первые байты вывода значат, что запуск закончен.
        let mut output = child.stdout.take().unwrap();
        std::io::Read::read_exact(&mut output, &mut [0; 8]).unwrap();
        let find_child = || {
            let snapshot = Collector::new().sample().unwrap();
            find(&snapshot, child.id()).cloned().unwrap()
        };
        let key = find_child().key;
        let frozen = set_frozen(key, true);
        let asleep = settled(child.id(), Status::Suspended);
        // Остановлен дважды: одного раза, чтобы разбудить, не хватит.
        set_frozen(key, true).unwrap();
        set_frozen(key, false).unwrap();
        let left = still_frozen(&[key]);
        set_frozen(key, false).unwrap();
        let awake = still_frozen(&[key]);
        child.kill().unwrap();
        child.wait().unwrap();
        assert_eq!((frozen, asleep), (Ok(()), Status::Suspended));
        assert_eq!((left, awake), (vec![key], vec![]));
        assert_eq!(set_frozen(key, true).unwrap_err(), ALREADY_GONE.get());
    }

    /// Проверяется только отказ: настоящий Проводник тест не трогает.
    #[test]
    fn does_not_freeze_windows_or_itself() {
        let windir = std::env::var("WINDIR").unwrap();
        assert!(is_part_of_windows(&format!("{windir}\\explorer.exe")));
        assert!(is_part_of_windows(&format!("{windir}\\System32\\DWM.exe")));
        assert!(!is_part_of_windows(&format!("{windir}\\System32\\notepad.exe")));
        assert!(!is_part_of_windows("D:\\Games\\explorer.exe"));
        let snapshot = Collector::new().sample().unwrap();
        let me = find(&snapshot, std::process::id()).unwrap().key;
        assert!(set_frozen(me, true).unwrap_err().contains("сам себя"));
    }

    #[test]
    fn terminates_only_the_exact_process() {
        let mut child = sleeper();
        let snapshot = Collector::new().sample().unwrap();
        let key = find(&snapshot, child.id()).unwrap().key;

        let reused = ProcKey { created: key.created + 1, ..key };
        assert!(terminate(reused).is_err());
        assert!(child.try_wait().unwrap().is_none());

        terminate(key).unwrap();
        assert_eq!(child.wait().unwrap().code(), Some(1));
        assert_eq!(terminate(key).unwrap_err(), ALREADY_GONE.get());
    }

    #[test]
    fn chooses_cores() {
        let mut child = Command::new("ping").args(["-n", "30", "127.0.0.1"]).stdout(Stdio::null()).spawn().unwrap();
        let key = Collector::new().sample().unwrap().processes.iter().find(|p| p.key.pid == child.id()).unwrap().key;
        let (own, all) = affinity(key).unwrap();
        assert_eq!(own, all);
        set_affinity(key, 1).unwrap();
        assert_eq!(affinity(key), Some((1, all)));
        child.kill().unwrap();
        child.wait().unwrap();
        assert_eq!(set_affinity(key, 1).unwrap_err(), ALREADY_GONE.get());
    }

    #[test]
    fn changes_priority_and_reads_path() {
        let mut child = sleeper();
        let snapshot = Collector::new().sample().unwrap();
        let key = find(&snapshot, child.id()).unwrap().key;
        set_priority(key, 0x4000).unwrap();
        assert_eq!(priority(key), Some(0x4000));
        assert!(image_path(key).unwrap().to_lowercase().ends_with("ping.exe"));
        terminate(key).unwrap();
        child.wait().unwrap();
    }
}
