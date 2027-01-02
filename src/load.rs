//! Нагрузка на диск, сеть и видеокарту, температура и частоты.
//! Всё читается без прав администратора.

use std::collections::{BTreeMap, HashMap};
use std::mem::size_of;
use std::ptr::{null, null_mut};
use std::sync::mpsc::{Receiver, channel};
use std::time::Instant;

use windows_sys::Wdk::Graphics::Direct3D::{
    D3DKMT_ADAPTER_PERFDATA, D3DKMT_ADAPTERINFO, D3DKMT_CLOSEADAPTER, D3DKMT_ENUMADAPTERS2,
    D3DKMT_NODE_PERFDATA, D3DKMT_OPENADAPTERFROMLUID, D3DKMT_QUERYADAPTERINFO, D3DKMT_QUERYSTATISTICS,
    D3DKMT_QUERYSTATISTICS_ADAPTER, D3DKMT_QUERYSTATISTICS_NODE,
    D3DKMT_QUERYSTATISTICS_PROCESS_ADAPTER, D3DKMT_QUERYSTATISTICS_PROCESS_NODE,
    D3DKMT_QUERYSTATISTICS_SEGMENT,
    D3DKMTCloseAdapter, D3DKMTEnumAdapters2, D3DKMTOpenAdapterFromLuid, D3DKMTQueryAdapterInfo,
    D3DKMTQueryStatistics, KMTQAITYPE_ADAPTERPERFDATA, KMTQAITYPE_NODEPERFDATA,
};
use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE, LUID};
use windows_sys::Win32::NetworkManagement::IpHelper::{
    FreeMibTable, GetIfTable2Ex, MIB_IF_ROW2, MibIfTableNormal,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
};
use windows_sys::Win32::System::IO::DeviceIoControl;
use windows_sys::Win32::System::Ioctl::{DISK_PERFORMANCE, IOCTL_DISK_PERFORMANCE};
use windows_sys::Win32::System::Performance::{
    PDH_FMT_COUNTERVALUE, PDH_FMT_COUNTERVALUE_ITEM_W, PDH_FMT_DOUBLE, PDH_HCOUNTER,
    PDH_HQUERY, PDH_MORE_DATA, PdhAddEnglishCounterW, PdhCloseQuery, PdhCollectQueryData,
    PdhGetFormattedCounterArrayW, PdhGetFormattedCounterValue, PdhOpenQueryW,
};
use windows_sys::Win32::System::Power::{
    CallNtPowerInformation, PROCESSOR_POWER_INFORMATION, ProcessorInformation,
};
use windows_sys::Win32::System::Threading::PROCESS_QUERY_INFORMATION;

use crate::sys::{Handle, ProcKey, Process};

/// Скорости в байтах в секунду, загрузка в процентах.
#[derive(Clone, Copy, Default, Debug)]
pub struct Disk {
    /// Загрузка самого занятого диска.
    pub busy: f32,
    pub read: f64,
    pub write: f64,
}

#[derive(Clone, Copy, Default, Debug)]
pub struct Net {
    pub down: f64,
    pub up: f64,
}

#[derive(Clone, Copy, Default, Debug)]
pub struct Gpu {
    /// Загрузка самого занятого блока видеокарты, как в диспетчере Windows.
    pub busy: f32,
    pub memory_used: u64,
    pub memory_total: u64,
    /// Градусы Цельсия.
    pub temperature: Option<f32>,
    /// Частота ядра, Гц.
    pub clock: Option<f64>,
}

/// `None` — Windows не отдала данные.
#[derive(Clone, Copy, Default, Debug)]
pub struct Load {
    pub disk: Option<Disk>,
    pub net: Option<Net>,
    pub gpu: Option<Gpu>,
    /// Средняя частота процессора с учётом ускорения, Гц.
    pub cpu_clock: Option<f64>,
}

#[derive(Clone, Copy)]
struct DiskCounters {
    read: i64,
    write: i64,
    idle: i64,
    time: i64,
}

/// Процесс, номер видеокарты и номер её блока.
type NodeOf = (ProcKey, usize, u32);

/// Помнит прошлые показания счётчиков: нагрузка — это разница между двумя замерами.
pub struct Meter {
    last: Instant,
    disks: HashMap<u32, DiskCounters>,
    net: HashMap<u64, (u64, u64)>,
    adapters: Vec<LUID>,
    nodes: HashMap<(usize, u32), i64>,
    /// Когда и сколько работали блоки видеокарты для каждого процесса.
    users: (Option<Instant>, HashMap<NodeOf, i64>),
    clock: Clock,
}

impl Meter {
    pub fn new() -> Self {
        let mut meter = Self {
            last: Instant::now(),
            disks: HashMap::new(),
            net: HashMap::new(),
            adapters: adapters(),
            nodes: HashMap::new(),
            users: (None, HashMap::new()),
            clock: Clock::Opening(Frequency::start()),
        };
        meter.read();
        meter
    }

    pub fn read(&mut self) -> Load {
        let now = Instant::now();
        let seconds = (now - self.last).as_secs_f64().max(0.001);
        self.last = now;
        Load {
            disk: self.disk(seconds),
            net: self.net(seconds),
            gpu: self.gpu(seconds),
            cpu_clock: self.clock.read(),
        }
    }

    /// Настоящая загрузка ядер за время до последнего `read`. `None`, если Windows её не считает.
    pub fn cores(&self) -> Option<Vec<f32>> {
        match &self.clock {
            Clock::Ready(frequency) => frequency.cores(),
            Clock::Opening(_) => None,
        }
    }

    fn disk(&mut self, seconds: f64) -> Option<Disk> {
        // Диски открываются заново каждый раз, чтобы не мешать извлечь флешку.
        let current: HashMap<u32, DiskCounters> =
            (0..16).filter_map(|number| Some((number, disk_counters(number)?))).collect();
        let mut sum = Disk::default();
        for (number, now) in &current {
            let Some(before) = self.disks.get(number) else { continue };
            sum.read += (now.read - before.read).max(0) as f64 / seconds;
            sum.write += (now.write - before.write).max(0) as f64 / seconds;
            let time = now.time - before.time;
            if time > 0 {
                let idle = (now.idle - before.idle) as f64 / time as f64;
                sum.busy = sum.busy.max((100.0 * (1.0 - idle)).clamp(0.0, 100.0) as f32);
            }
        }
        self.disks = current;
        (!self.disks.is_empty()).then_some(sum)
    }

    fn net(&mut self, seconds: f64) -> Option<Net> {
        let current = net_counters()?;
        let mut sum = Net::default();
        for (id, (down, up)) in &current {
            if let Some(before) = self.net.get(id) {
                // После переподключения счётчики начинаются с нуля.
                sum.down += down.saturating_sub(before.0) as f64 / seconds;
                sum.up += up.saturating_sub(before.1) as f64 / seconds;
            }
        }
        self.net = current;
        Some(sum)
    }

    /// Загрузка видеокарты по процессам. Первый замер только запоминает показания.
    pub fn gpu_by_process(&mut self, processes: &mut [Process]) {
        let now = Instant::now();
        let seconds = self.users.0.replace(now).map(|t| (now - t).as_secs_f64());
        let before = std::mem::take(&mut self.users.1);
        let nodes: Vec<(LUID, u32)> = self
            .adapters
            .iter()
            .map(|&adapter| {
                let about = statistics(adapter, D3DKMT_QUERYSTATISTICS_ADAPTER, 0);
                // SAFETY: на запрос ADAPTER функция заполняет именно это поле.
                (adapter, about.map_or(0, |a| unsafe { a.QueryResult.AdapterInformation.NodeCount }))
            })
            .collect();
        for p in processes {
            let Ok(handle) = Handle::open(p.key, PROCESS_QUERY_INFORMATION) else { continue };
            let mut busy = 0.0f64;
            for (index, &(adapter, count)) in nodes.iter().enumerate() {
                let ask = |kind, node| process_statistics(adapter, kind, node, handle.0);
                // Большинство процессов видеокартой не пользуется.
                if ask(D3DKMT_QUERYSTATISTICS_PROCESS_ADAPTER, 0).is_none() {
                    continue;
                }
                for node in 0..count {
                    let Some(data) = ask(D3DKMT_QUERYSTATISTICS_PROCESS_NODE, node) else {
                        continue;
                    };
                    // SAFETY: на запрос PROCESS_NODE функция заполняет именно это поле.
                    let time = unsafe { data.QueryResult.ProcessNodeInformation.RunningTime };
                    let key = (p.key, index, node);
                    if let (Some(old), Some(seconds)) = (before.get(&key), seconds) {
                        // Время в единицах по 100 нс.
                        busy = busy.max((time - old).max(0) as f64 / 1e5 / seconds.max(0.001));
                    }
                    self.users.1.insert(key, time);
                }
            }
            p.gpu = seconds.map(|_| busy.min(100.0) as f32);
        }
    }

    fn gpu(&mut self, seconds: f64) -> Option<Gpu> {
        let mut result = Gpu::default();
        let mut nodes = HashMap::new();
        let mut answered = false;
        // Датчики нужны той видеокарты, память которой показана.
        let mut main = self.adapters.first().copied().unwrap_or_default();
        for (index, &adapter) in self.adapters.iter().enumerate() {
            let Some(about) = statistics(adapter, D3DKMT_QUERYSTATISTICS_ADAPTER, 0) else {
                continue;
            };
            answered = true;
            // SAFETY: на запрос ADAPTER функция заполняет именно это поле.
            let about = unsafe { about.QueryResult.AdapterInformation };
            for node in 0..about.NodeCount {
                let Some(data) = statistics(adapter, D3DKMT_QUERYSTATISTICS_NODE, node) else {
                    continue;
                };
                // SAFETY: на запрос NODE функция заполняет именно это поле.
                let running =
                    unsafe { data.QueryResult.NodeInformation.GlobalInformation.RunningTime };
                if let Some(before) = self.nodes.get(&(index, node)) {
                    // Время в единицах по 100 нс.
                    let share = (running - before).max(0) as f64 / 1e7 / seconds;
                    result.busy = result.busy.max((share * 100.0).min(100.0) as f32);
                }
                nodes.insert((index, node), running);
            }
            let (mut used, mut total) = (0, 0);
            for segment in 0..about.NbSegments {
                let Some(data) = statistics(adapter, D3DKMT_QUERYSTATISTICS_SEGMENT, segment)
                else {
                    continue;
                };
                // SAFETY: на запрос SEGMENT функция заполняет именно это поле.
                let data = unsafe { data.QueryResult.SegmentInformation };
                // Aperture — обычная память компьютера, а не собственная память видеокарты.
                if data.Aperture == 0 {
                    used += data.BytesResident;
                    total += data.CommitLimit;
                }
            }
            if total > result.memory_total {
                (result.memory_used, result.memory_total) = (used, total);
                main = adapter;
            }
        }
        self.nodes = nodes;
        (result.temperature, result.clock) = gpu_sensors(main);
        if !answered {
            // Драйвер мог перезапуститься: тогда у видеокарты новый номер.
            self.adapters = adapters();
            return None;
        }
        Some(result)
    }
}

fn disk_counters(number: u32) -> Option<DiskCounters> {
    let path: Vec<u16> =
        format!("\\\\.\\PhysicalDrive{number}").encode_utf16().chain([0]).collect();
    let mut data = DISK_PERFORMANCE::default();
    let mut size = 0;
    // SAFETY: путь завершён нулём, размер совпадает со структурой, дескриптор закрывается здесь же.
    // Нулевой доступ не требует прав администратора и не даёт ничего изменить на диске.
    let ok = unsafe {
        let share = FILE_SHARE_READ | FILE_SHARE_WRITE;
        let disk =
            CreateFileW(path.as_ptr(), 0, share, null(), OPEN_EXISTING, 0, null_mut());
        if disk == INVALID_HANDLE_VALUE {
            return None;
        }
        let ok = DeviceIoControl(
            disk,
            IOCTL_DISK_PERFORMANCE,
            null(),
            0,
            (&raw mut data).cast(),
            size_of::<DISK_PERFORMANCE>() as u32,
            &mut size,
            null_mut(),
        );
        CloseHandle(disk);
        ok
    };
    (ok != 0).then_some(DiskCounters {
        read: data.BytesRead,
        write: data.BytesWritten,
        idle: data.IdleTime,
        time: data.QueryTime,
    })
}

/// Принято и отправлено по каждому настоящему сетевому адаптеру.
fn net_counters() -> Option<HashMap<u64, (u64, u64)>> {
    let mut table = null_mut();
    // SAFETY: таблицу выделяет Windows, строк в ней NumEntries, освобождаем её мы.
    unsafe {
        if GetIfTable2Ex(MibIfTableNormal, &mut table) != 0 || table.is_null() {
            return None;
        }
        let first: *const MIB_IF_ROW2 = (&raw const (*table).Table).cast();
        let rows = std::slice::from_raw_parts(first, (*table).NumEntries as usize);
        let counters = rows
            .iter()
            .filter(|row| {
                // Биты: 0 — устройство, 1 — фильтр поверх него, 2 — есть разъём или антенна.
                // Так трафик VPN и виртуальных сетей не считается дважды.
                let flags = row.InterfaceAndOperStatusFlags._bitfield;
                flags & 0b111 == 0b101
            })
            .map(|row| (row.InterfaceLuid.Value, (row.InOctets, row.OutOctets)))
            .collect();
        FreeMibTable(table.cast());
        Some(counters)
    }
}

fn adapters() -> Vec<LUID> {
    let mut list = vec![D3DKMT_ADAPTERINFO::default(); 32];
    let mut query =
        D3DKMT_ENUMADAPTERS2 { NumAdapters: list.len() as u32, pAdapters: list.as_mut_ptr() };
    // SAFETY: в списке ровно столько мест, сколько указано.
    if unsafe { D3DKMTEnumAdapters2(&mut query) } < 0 {
        return Vec::new();
    }
    list.truncate(query.NumAdapters as usize);
    for adapter in &list {
        // SAFETY: номер выдан вызовом выше, дальше нужен только LUID.
        unsafe { D3DKMTCloseAdapter(&D3DKMT_CLOSEADAPTER { hAdapter: adapter.hAdapter }) };
    }
    list.into_iter().map(|a| a.AdapterLuid).collect()
}

/// Температура и частота ядра. Умеют это не все драйверы: тогда там отказ или нули.
fn gpu_sensors(adapter: LUID) -> (Option<f32>, Option<f64>) {
    let mut open = D3DKMT_OPENADAPTERFROMLUID { AdapterLuid: adapter, hAdapter: 0 };
    // SAFETY: структуры настоящего размера, открытая видеокарта закрывается здесь же.
    unsafe {
        if D3DKMTOpenAdapterFromLuid(&mut open) < 0 {
            return (None, None);
        }
        let mut whole = D3DKMT_ADAPTER_PERFDATA::default();
        // Нулевой блок — это 3D.
        let mut node = D3DKMT_NODE_PERFDATA::default();
        let ask = |kind, data: *mut std::ffi::c_void, size: usize| {
            let mut query = D3DKMT_QUERYADAPTERINFO {
                hAdapter: open.hAdapter,
                Type: kind,
                pPrivateDriverData: data,
                PrivateDriverDataSize: size as u32,
            };
            D3DKMTQueryAdapterInfo(&mut query) >= 0
        };
        let first = ask(KMTQAITYPE_ADAPTERPERFDATA, (&raw mut whole).cast(), size_of_val(&whole));
        let second = ask(KMTQAITYPE_NODEPERFDATA, (&raw mut node).cast(), size_of_val(&node));
        D3DKMTCloseAdapter(&D3DKMT_CLOSEADAPTER { hAdapter: open.hAdapter });
        // Температура в десятых долях градуса. Больше 150° видеокарта не выдержит: это ошибка.
        let temperature = whole.Temperature as f32 / 10.0;
        let clock = node.Frequency as f64;
        (
            (first && (1.0..150.0).contains(&temperature)).then_some(temperature),
            (second && (1e6..1e10).contains(&clock)).then_some(clock),
        )
    }
}

/// Счётчик Windows, который показывает частоту в процентах от обычной: при ускорении больше 100.
struct Frequency {
    query: PDH_HQUERY,
    counter: PDH_HCOUNTER,
    /// Частота каждого ядра и его работа с учётом частоты. Одно на другое — доля времени, когда
    /// ядро не спало. Обычная загрузка ядра у Windows бывает занижена.
    cores: Option<[PDH_HCOUNTER; 2]>,
    /// Обычная частота, Гц.
    base: f64,
}

// SAFETY: запрос PDH не привязан к потоку, пользуется им всегда кто-то один.
unsafe impl Send for Frequency {}

impl Drop for Frequency {
    fn drop(&mut self) {
        // SAFETY: запрос открыт в `open` и больше никем не закрывается.
        unsafe { PdhCloseQuery(self.query) };
    }
}

impl Frequency {
    /// Windows открывает первый счётчик почти полсекунды, замеры ждать этого не должны.
    fn start() -> Receiver<Self> {
        let (done, result) = channel();
        std::thread::spawn(move || Self::open().map(|f| done.send(f)));
        result
    }

    fn open() -> Option<Self> {
        let base = base_clock()?;
        let path = "\\Processor Information(_Total)\\% Processor Performance";
        let path: Vec<u16> = path.encode_utf16().chain([0]).collect();
        let (mut query, mut counter) = (null_mut(), null_mut());
        // SAFETY: указатели ведут на локальные переменные, путь завершён нулём.
        unsafe {
            if PdhOpenQueryW(null(), 0, &mut query) != 0 {
                return None;
            }
            let mut opened = Self { query, counter, cores: None, base };
            if PdhAddEnglishCounterW(query, path.as_ptr(), 0, &mut counter) != 0 {
                return None;
            }
            opened.counter = counter;
            let add = |name: &str| {
                let path: Vec<u16> = format!("\\Processor Information(*)\\{name}").encode_utf16().chain([0]).collect();
                let mut counter = null_mut();
                (PdhAddEnglishCounterW(query, path.as_ptr(), 0, &mut counter) == 0).then_some(counter)
            };
            opened.cores = add("% Processor Performance").zip(add("% Processor Utility")).map(Into::into);
            PdhCollectQueryData(query);
            Some(opened)
        }
    }

    fn read(&self) -> Option<f64> {
        let mut value = PDH_FMT_COUNTERVALUE::default();
        // SAFETY: запрос и счётчик открыты, на этот формат заполняется поле doubleValue.
        let percent = unsafe {
            if PdhCollectQueryData(self.query) != 0
                || PdhGetFormattedCounterValue(self.counter, PDH_FMT_DOUBLE, null_mut(), &mut value) != 0
            {
                return None;
            }
            value.Anonymous.doubleValue
        };
        (percent > 0.0).then_some(self.base * percent / 100.0)
    }

    /// Загрузка каждого ядра с прошлого замера, 0..100. Сам замер делает `read`.
    fn cores(&self) -> Option<Vec<f32>> {
        let [speed, work] = self.cores?.map(by_core);
        let (speed, work) = (speed?, work?);
        let busy = |(core, speed): (&(u32, u32), &f64)| {
            let work = work.get(core)?;
            (*speed > 1.0).then(|| (work / speed * 100.0).clamp(0.0, 100.0) as f32)
        };
        // Хоть об одном ядре неизвестно — тогда нельзя верить и остальным.
        speed.iter().map(busy).collect::<Option<Vec<f32>>>().filter(|cores| !cores.is_empty())
    }
}

/// Значения счётчика по ядрам: номер узла и номер ядра в нём, как их называет Windows.
fn by_core(counter: PDH_HCOUNTER) -> Option<BTreeMap<(u32, u32), f64>> {
    /// PDH_FMT_NOCAP100: при ускорении значения больше ста.
    const NO_CAP: u32 = 0x8000;
    const FORMAT: u32 = PDH_FMT_DOUBLE | NO_CAP;
    let (mut size, mut count) = (0, 0);
    // SAFETY: без буфера функция только сообщает нужный размер.
    let code = unsafe { PdhGetFormattedCounterArrayW(counter, FORMAT, &mut size, &mut count, null_mut()) };
    if code != PDH_MORE_DATA {
        return None;
    }
    // u64, чтобы буфер был выровнен как требует структура.
    let mut buffer = vec![0u64; (size as usize).div_ceil(8)];
    let items = buffer.as_mut_ptr().cast::<PDH_FMT_COUNTERVALUE_ITEM_W>();
    // SAFETY: размер настоящий; имена лежат в этом же буфере и завершены нулём.
    unsafe {
        if PdhGetFormattedCounterArrayW(counter, FORMAT, &mut size, &mut count, items) != 0 {
            return None;
        }
        let mut result = BTreeMap::new();
        for item in std::slice::from_raw_parts(items, count as usize) {
            let length = (0..).take_while(|&i| *item.szName.add(i) != 0).count();
            let name = String::from_utf16_lossy(std::slice::from_raw_parts(item.szName, length));
            // Кроме ядер там есть «_Total» и «0,_Total».
            let parts = name.split_once(',').and_then(|(node, core)| Some((node.parse().ok()?, core.parse().ok()?)));
            if let Some(core) = parts {
                result.insert(core, item.FmtValue.Anonymous.doubleValue);
            }
        }
        Some(result)
    }
}

enum Clock {
    Opening(Receiver<Frequency>),
    Ready(Frequency),
}

impl Clock {
    fn read(&mut self) -> Option<f64> {
        if let Self::Opening(result) = self {
            let opened = result.try_recv().ok()?;
            *self = Self::Ready(opened);
            // Скорость считается между двумя замерами, поэтому первое число будет через секунду.
            return None;
        }
        let Self::Ready(frequency) = self else { return None };
        frequency.read()
    }
}

pub fn base_clock() -> Option<f64> {
    // Место для самого большого числа потоков в одной группе процессоров.
    let mut list = [PROCESSOR_POWER_INFORMATION::default(); 64];
    let size = size_of_val(&list) as u32;
    // SAFETY: размер буфера настоящий.
    let status = unsafe {
        CallNtPowerInformation(ProcessorInformation, null(), 0, list.as_mut_ptr().cast(), size)
    };
    let fastest = list.iter().map(|p| p.MaxMhz).max()?;
    (status == 0 && fastest > 0).then_some(f64::from(fastest) * 1e6)
}

fn statistics(adapter: LUID, kind: i32, index: u32) -> Option<D3DKMT_QUERYSTATISTICS> {
    process_statistics(adapter, kind, index, null_mut())
}

fn process_statistics(
    adapter: LUID,
    kind: i32,
    index: u32,
    process: HANDLE,
) -> Option<D3DKMT_QUERYSTATISTICS> {
    let mut query = D3DKMT_QUERYSTATISTICS {
        Type: kind,
        AdapterLuid: adapter,
        hProcess: process,
        ..Default::default()
    };
    // Номер блока и номер участка памяти лежат в одном и том же месте.
    query.Anonymous.QueryNode.NodeId = index;
    // SAFETY: структура нужного размера и доступна для записи.
    (unsafe { D3DKMTQueryStatistics(&raw mut query) } >= 0).then_some(query)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::time::Duration;

    #[test]
    fn sees_disk_writes_and_stays_in_range() {
        let folder = crate::locks::tests::Folder::new("load");
        let mut meter = Meter::new();
        let mut file = std::fs::File::create(folder.0.join("данные")).unwrap();
        file.write_all(&vec![7u8; 32 << 20]).unwrap();
        file.sync_all().unwrap();
        std::thread::sleep(Duration::from_millis(100));
        let start = Instant::now();
        let load = meter.read();
        println!("{load:?} за {:?}", start.elapsed());
        let disk = load.disk.unwrap();
        assert!(disk.write > 32e6 && disk.busy > 0.0 && disk.busy <= 100.0, "{disk:?}");
        let net = load.net.unwrap();
        assert!(net.down >= 0.0 && net.up >= 0.0);
        if let Some(gpu) = load.gpu {
            assert!((0.0..=100.0).contains(&gpu.busy) && gpu.memory_used <= gpu.memory_total);
        }
    }

    #[test]
    fn reads_processor_clock() {
        // На виртуальной машине счётчика может не быть, но программа обязана это пережить.
        let Some(frequency) = Frequency::open() else { return };
        std::thread::sleep(Duration::from_millis(200));
        let clock = frequency.read().unwrap();
        println!("{:.2} ГГц", clock / 1e9);
        assert!((1e8..1e10).contains(&clock), "{clock}");
    }

    /// Три программы, каждая занимает своё ядро целиком.
    #[test]
    fn sees_which_cores_are_busy() {
        use crate::limits::tests::busy;
        let Some(frequency) = Frequency::open() else { return };
        let all = std::thread::available_parallelism().unwrap().get().min(64);
        let chosen = [0, all / 2, all - 1];
        let programs = chosen.map(|core| {
            let (program, key) = busy();
            crate::sys::set_affinity(key, 1 << core).unwrap();
            program
        });
        std::thread::sleep(Duration::from_millis(200));
        frequency.read();
        std::thread::sleep(Duration::from_millis(700));
        frequency.read();
        // На виртуальной машине этих счётчиков может не быть.
        let Some(cores) = frequency.cores() else { return };
        drop(programs);
        println!("{cores:.0?}");
        assert_eq!(cores.len(), all);
        for core in chosen {
            assert!(cores[core] > 80.0, "{core}: {cores:?}");
        }
    }

    #[test]
    fn splits_gpu_by_process() {
        let mut meter = Meter::new();
        let mut processes = crate::sys::Collector::new().sample().unwrap().processes;
        meter.gpu_by_process(&mut processes);
        assert!(processes.iter().all(|p| p.gpu.is_none()));
        std::thread::sleep(Duration::from_millis(300));
        let start = Instant::now();
        meter.gpu_by_process(&mut processes);
        let elapsed = start.elapsed();
        let known: Vec<f32> = processes.iter().filter_map(|p| p.gpu).collect();
        println!("{elapsed:?}: известно {} из {}", known.len(), processes.len());
        assert!(!known.is_empty() && known.iter().all(|v| (0.0..=100.0).contains(v)));
    }

    /// Сравнение с nvidia-smi и счётчиками Windows глазами:
    /// cargo test -- --ignored --nocapture prints_load
    #[test]
    #[ignore = "печать, а не проверка"]
    fn prints_load() {
        let mut meter = Meter::new();
        for _ in 0..4 {
            std::thread::sleep(Duration::from_secs(1));
            let start = Instant::now();
            let load = meter.read();
            println!("{load:?} за {:?}", start.elapsed());
        }
        println!("видеокарт: {}, сетей: {:?}", meter.adapters.len(), meter.net);
    }
}
