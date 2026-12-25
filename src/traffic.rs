//! Сколько принимает и отправляет каждая программа.
//!
//! Windows сообщает об этом через свой журнал событий (ETW) и только администратору. Приходят
//! номер процесса и размер порции; что именно передаётся и куда, программа не смотрит.
//!
//! Через этот же сеанс считаются кадры для мини-окна, см. `frames`.

use std::collections::BTreeMap;
use std::ffi::c_void;
use std::mem::size_of;
use std::ptr::null;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, PoisonError};
use std::time::Instant;

use windows_sys::Win32::Foundation::ERROR_ALREADY_EXISTS;
use windows_sys::Win32::System::Diagnostics::Etw::{
    CONTROLTRACE_HANDLE, CloseTrace, ControlTraceW, EVENT_CONTROL_CODE_ENABLE_PROVIDER,
    ENABLE_TRACE_PARAMETERS, ENABLE_TRACE_PARAMETERS_VERSION_2, EVENT_CONTROL_CODE_DISABLE_PROVIDER,
    EVENT_FILTER_DESCRIPTOR, EVENT_FILTER_TYPE_EVENT_ID, EVENT_HEADER_FLAG_32_BIT_HEADER,
    EVENT_RECORD, EVENT_TRACE_CONTROL_FLUSH, EVENT_TRACE_CONTROL_STOP, EVENT_TRACE_LOGFILEW,
    EVENT_TRACE_PROPERTIES, EVENT_TRACE_REAL_TIME_MODE, EnableTraceEx2, OpenTraceW,
    PROCESS_TRACE_MODE_EVENT_RECORD, PROCESS_TRACE_MODE_REAL_TIME, ProcessTrace, StartTraceW,
    TRACE_LEVEL_INFORMATION, WNODE_FLAG_TRACED_GUID,
};
use windows_sys::core::GUID;

use crate::frames;
use crate::sys::Process;

/// Имя постоянное: если прошлый раз программу закрыли принудительно, сеанс остался в Windows,
/// и по имени его можно найти и закрыть.
const SESSION: &str = "TaskMan network";
/// Microsoft-Windows-Kernel-Network
const PROVIDER: GUID = GUID::from_u128(0x7dd42a49_5329_4832_8dfd_43d979153a88);
/// События об обмене по IPv4 и IPv6.
const KEYWORDS: u64 = 0x10 | 0x20;

/// Принято и отправлено с прошлого замера, по номерам процессов.
static BYTES: Mutex<BTreeMap<u32, [u64; 2]>> = Mutex::new(BTreeMap::new());
/// Открытый сеанс; 0, если его нет.
static CURRENT: AtomicU64 = AtomicU64::new(0);
static RUNNING: AtomicBool = AtomicBool::new(false);

pub struct Traffic {
    last: Instant,
    /// Кадры сейчас считаются.
    frames: bool,
}

impl Traffic {
    /// Без прав администратора вернёт ошибку Windows.
    pub fn start() -> Result<Self, u32> {
        let name = wide(SESSION);
        let mut session = CONTROLTRACE_HANDLE::default();
        // SAFETY: имя завершено нулём, после свойств есть место для него, указатели настоящие.
        unsafe {
            let mut open =
                || StartTraceW(&mut session, name.as_ptr(), Properties::new().as_mut_ptr());
            let mut error = open();
            if error == ERROR_ALREADY_EXISTS {
                control(0, EVENT_TRACE_CONTROL_STOP);
                error = open();
            }
            if error != 0 {
                return Err(error);
            }
            CURRENT.store(session.Value, Ordering::Relaxed);
            let on = EVENT_CONTROL_CODE_ENABLE_PROVIDER;
            let level = TRACE_LEVEL_INFORMATION as u8;
            let error = EnableTraceEx2(session, &PROVIDER, on, level, KEYWORDS, 0, 0, null());
            if error != 0 {
                stop();
                return Err(error);
            }
        }
        RUNNING.store(true, Ordering::Relaxed);
        std::thread::spawn(listen);
        Ok(Self { last: Instant::now(), frames: false })
    }

    /// Записывает каждому процессу его скорости за время с прошлого вызова.
    pub fn split(&mut self, processes: &mut [Process]) {
        let bytes = std::mem::take(&mut *BYTES.lock().unwrap_or_else(PoisonError::into_inner));
        // Просим отдать накопленное: к следующему замеру оно уже придёт.
        control(CURRENT.load(Ordering::Relaxed), EVENT_TRACE_CONTROL_FLUSH);
        let now = Instant::now();
        let seconds = (now - self.last).as_secs_f64().max(0.001);
        self.last = now;
        if RUNNING.load(Ordering::Relaxed) {
            share(&bytes, seconds, processes);
        }
    }
}

impl Traffic {
    /// Кадры считаются, только пока их показывает мини-окно.
    pub fn watch_frames(&mut self, on: bool) {
        if std::mem::replace(&mut self.frames, on) == on {
            return;
        }
        for source in &frames::SOURCES {
            // Игра может не пользоваться этим видом графики, поэтому ошибка здесь не важна.
            let error = enable(source, on, true);
            if error != 0 && !source.only_filtered {
                enable(source, on, false);
            }
        }
    }
}

fn enable(source: &frames::Source, on: bool, filtered: bool) -> u32 {
    let session = CONTROLTRACE_HANDLE { Value: CURRENT.load(Ordering::Relaxed) };
    let code = if on { EVENT_CONTROL_CODE_ENABLE_PROVIDER } else { EVENT_CONTROL_CODE_DISABLE_PROVIDER };
    let level = TRACE_LEVEL_INFORMATION as u8;
    let ids = only(source.events);
    let mut filter = EVENT_FILTER_DESCRIPTOR {
        Ptr: ids.as_ptr() as u64,
        Size: size_of_val(&ids[..]) as u32,
        Type: EVENT_FILTER_TYPE_EVENT_ID,
    };
    let parameters = ENABLE_TRACE_PARAMETERS {
        Version: ENABLE_TRACE_PARAMETERS_VERSION_2,
        EnableFilterDesc: &mut filter,
        FilterDescCount: 1,
        ..Default::default()
    };
    let parameters = if filtered && on { &raw const parameters } else { null() };
    // SAFETY: отбор и его список живы до конца вызова, размеры настоящие.
    unsafe {
        EnableTraceEx2(session, &source.provider, code, level, source.keywords, 0, 0, parameters)
    }
}

/// EVENT_FILTER_EVENT_ID: признак «только эти», их число и сами номера.
fn only(events: &[u16]) -> Vec<u16> {
    [1, events.len() as u16].into_iter().chain(events.iter().copied()).collect()
}

fn share(bytes: &BTreeMap<u32, [u64; 2]>, seconds: f64, processes: &mut [Process]) {
    for p in processes {
        let bytes = bytes.get(&p.key.pid).copied().unwrap_or_default();
        p.net = Some(bytes.map(|b| b as f64 / seconds));
    }
}

/// Закрывает сеанс: сам он пережил бы программу. Можно вызывать, даже если его нет.
pub fn stop() {
    let session = CURRENT.swap(0, Ordering::Relaxed);
    if session != 0 {
        control(session, EVENT_TRACE_CONTROL_STOP);
    }
}

fn control(session: u64, code: u32) {
    let name = wide(SESSION);
    let session = CONTROLTRACE_HANDLE { Value: session };
    // Если номер сеанса неизвестен, Windows ищет его по имени.
    let name = if session.Value == 0 { name.as_ptr() } else { null() };
    // SAFETY: имя живо до конца вызова, после свойств есть место для имён.
    unsafe { ControlTraceW(session, name, Properties::new().as_mut_ptr(), code) };
}

/// Свойства сеанса, сразу за которыми Windows пишет его имя и имя файла.
struct Properties(Vec<u64>);

impl Properties {
    const NAMES: usize = 2 * 1024 * size_of::<u16>();

    fn new() -> Self {
        let head = size_of::<EVENT_TRACE_PROPERTIES>();
        let size = head + Self::NAMES;
        // u64, чтобы буфер был выровнен.
        let mut buffer = Self(vec![0; size.div_ceil(8)]);
        // SAFETY: буфер выровнен, больше структуры и заполнен нулями, а они для неё допустимы.
        let properties = unsafe { &mut *buffer.as_mut_ptr() };
        properties.Wnode.BufferSize = size as u32;
        properties.Wnode.Flags = WNODE_FLAG_TRACED_GUID;
        properties.Wnode.ClientContext = 1;
        // В килобайтах.
        properties.BufferSize = 64;
        properties.LogFileMode = EVENT_TRACE_REAL_TIME_MODE;
        properties.FlushTimer = 1;
        properties.LoggerNameOffset = head as u32;
        properties.LogFileNameOffset = (head + Self::NAMES / 2) as u32;
        buffer
    }

    fn as_mut_ptr(&mut self) -> *mut EVENT_TRACE_PROPERTIES {
        self.0.as_mut_ptr().cast()
    }
}

/// Принимает события, пока сеанс не закроют.
fn listen() {
    let mut name = wide(SESSION);
    let mut source = EVENT_TRACE_LOGFILEW { LoggerName: name.as_mut_ptr(), ..Default::default() };
    source.Anonymous1.ProcessTraceMode =
        PROCESS_TRACE_MODE_REAL_TIME | PROCESS_TRACE_MODE_EVENT_RECORD;
    source.Anonymous2.EventRecordCallback = Some(on_event);
    // SAFETY: имя живо до конца функции, on_event ничего не хранит между вызовами.
    unsafe {
        let trace = OpenTraceW(&mut source);
        // У 32-битных программ признак ошибки короче.
        if trace.Value != u64::MAX && trace.Value != u64::from(u32::MAX) {
            ProcessTrace(&trace, 1, null(), null());
            CloseTrace(trace);
        }
    }
    RUNNING.store(false, Ordering::Relaxed);
}

unsafe extern "system" fn on_event(record: *mut EVENT_RECORD) {
    // SAFETY: Windows передаёт настоящее событие, данные в нём указанной длины.
    let (event, data) = unsafe {
        let record = &*record;
        if record.UserData.is_null() {
            return;
        }
        let data: *const c_void = record.UserData;
        let length = usize::from(record.UserDataLength);
        let data = std::slice::from_raw_parts(data.cast::<u8>(), length);
        let header = &record.EventHeader;
        let event = header.EventDescriptor.Id;
        if !same(&header.ProviderId, &PROVIDER) {
            let short = u32::from(header.Flags) & EVENT_HEADER_FLAG_32_BIT_HEADER != 0;
            let (pid, time) = (header.ProcessId, header.TimeStamp);
            return frames::record(&header.ProviderId, event, pid, time, data, short);
        }
        (event, data)
    };
    if let Some((pid, sent, size)) = parse(event, data) {
        let mut bytes = BYTES.lock().unwrap_or_else(PoisonError::into_inner);
        bytes.entry(pid).or_default()[usize::from(sent)] += u64::from(size);
    }
}

fn same(a: &GUID, b: &GUID) -> bool {
    (a.data1, a.data2, a.data3, a.data4) == (b.data1, b.data2, b.data3, b.data4)
}

/// Процесс, отправил ли он (иначе принял) и сколько байт.
fn parse(event: u16, data: &[u8]) -> Option<(u32, bool, u32)> {
    let (sent, address) = match event {
        // TCP и UDP по IPv4, затем по IPv6.
        10 | 42 => (true, 4),
        11 | 43 => (false, 4),
        26 | 58 => (true, 16),
        27 | 59 => (false, 16),
        _ => return None,
    };
    let number = |at: usize| Some(u32::from_le_bytes(data.get(at..at + 4)?.try_into().ok()?));
    let (pid, size) = (number(0)?, number(4)?);
    let to = data.get(8..8 + address)?;
    let from = data.get(8 + address..8 + 2 * address)?;
    // Обмен внутри компьютера через сеть не проходит.
    let inside = to == from || (address == 4 && (to[0] == 127 || from[0] == 127));
    (!inside).then_some((pid, sent, size))
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain([0]).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sys::ProcKey;
    use windows_sys::Win32::Foundation::ERROR_ACCESS_DENIED;

    fn event(pid: u32, size: u32, to: &[u8], from: &[u8]) -> Vec<u8> {
        [&pid.to_le_bytes()[..], &size.to_le_bytes(), to, from, &[1, 187, 200, 1]].concat()
    }

    #[test]
    fn understands_events() {
        let v4 = event(77, 1500, &[93, 184, 216, 34], &[192, 168, 0, 2]);
        assert_eq!(parse(10, &v4), Some((77, true, 1500)));
        assert_eq!(parse(43, &v4), Some((77, false, 1500)));
        let v6 = event(78, 9, &[1; 16], &[2; 16]);
        assert_eq!(parse(27, &v6), Some((78, false, 9)));
        // Обмен программы с самим компьютером, другие события и обрывки не считаются.
        assert_eq!(parse(10, &event(1, 5, &[127, 0, 0, 1], &[127, 0, 0, 1])), None);
        assert_eq!(parse(26, &event(1, 5, &[3; 16], &[3; 16])), None);
        assert_eq!(parse(12, &v4), None);
        assert_eq!(parse(27, &v4), None);
        assert_eq!(parse(10, &[]), None);
    }

    /// То же, что приходит от Windows, но с номером процесса, которого не бывает.
    #[test]
    fn counts_events_of_its_provider_only() {
        const PID: u32 = 0xFFFF_FFF1;
        let mut data = event(PID, 700, &[93, 184, 216, 34], &[192, 168, 0, 2]);
        let mut record = EVENT_RECORD {
            UserDataLength: data.len() as u16,
            UserData: data.as_mut_ptr().cast(),
            ..Default::default()
        };
        record.EventHeader.EventDescriptor.Id = 11;
        // SAFETY: событие настоящего вида, данные живы до конца теста.
        unsafe {
            on_event(&mut record);
            record.EventHeader.ProviderId = PROVIDER;
            on_event(&mut record);
            on_event(&mut record);
            record.UserDataLength = 6;
            on_event(&mut record);
        }
        assert_eq!(BYTES.lock().unwrap().remove(&PID), Some([1400, 0]));
    }

    #[test]
    fn filter_has_the_layout_windows_expects() {
        let list = only(&[42, 55]);
        // Байт «включить», запасной байт, число номеров и сами номера.
        let bytes: Vec<u8> = list.iter().flat_map(|v| v.to_ne_bytes()).collect();
        assert_eq!(bytes, [1, 0, 2, 0, 42, 0, 55, 0]);
    }

    #[test]
    fn shares_speed_between_processes() {
        let process = |pid| Process { key: ProcKey { pid, created: 1 }, ..Default::default() };
        let mut list = [process(1), process(2)];
        share(&BTreeMap::from([(2, [4000, 1000]), (9, [1, 1])]), 2.0, &mut list);
        assert_eq!(list[0].net, Some([0.0, 0.0]));
        assert_eq!(list[1].net, Some([2000.0, 500.0]));
    }

    #[test]
    fn needs_administrator() {
        if !crate::admin::is_admin() {
            // Второй ответ бывает, если сейчас открыта сама программа с правами администратора.
            let error = Traffic::start().err().unwrap();
            assert!([ERROR_ACCESS_DENIED, ERROR_ALREADY_EXISTS].contains(&error), "{error}");
        }
    }

    /// Только от имени администратора и с работающей сетью:
    /// cargo test -- --ignored --nocapture prints_traffic
    #[test]
    #[ignore = "нужны права администратора"]
    fn prints_traffic() {
        let mut traffic = Traffic::start().unwrap();
        for _ in 0..5 {
            std::thread::sleep(std::time::Duration::from_secs(1));
            let mut list = crate::sys::Collector::new().sample().unwrap().processes;
            traffic.split(&mut list);
            list.retain(|p| p.net.is_some_and(|n| n[0] + n[1] > 0.0));
            println!("{:?}", list.iter().map(|p| (&p.name, p.net)).collect::<Vec<_>>());
        }
        stop();
    }
}
