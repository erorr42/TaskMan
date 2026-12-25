//! Нагрузка на диск, сеть и видеокарту. Всё читается без прав администратора.

use std::collections::HashMap;
use std::mem::size_of;
use std::ptr::{null, null_mut};
use std::time::Instant;

use windows_sys::Wdk::Graphics::Direct3D::{
    D3DKMT_ADAPTERINFO, D3DKMT_CLOSEADAPTER, D3DKMT_ENUMADAPTERS2, D3DKMT_QUERYSTATISTICS,
    D3DKMT_QUERYSTATISTICS_ADAPTER, D3DKMT_QUERYSTATISTICS_NODE,
    D3DKMT_QUERYSTATISTICS_PROCESS_ADAPTER, D3DKMT_QUERYSTATISTICS_PROCESS_NODE,
    D3DKMT_QUERYSTATISTICS_SEGMENT,
    D3DKMTCloseAdapter, D3DKMTEnumAdapters2, D3DKMTQueryStatistics,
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
}

/// `None` — Windows не отдала данные.
#[derive(Clone, Copy, Default, Debug)]
pub struct Load {
    pub disk: Option<Disk>,
    pub net: Option<Net>,
    pub gpu: Option<Gpu>,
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
        };
        meter.read();
        meter
    }

    pub fn read(&mut self) -> Load {
        let now = Instant::now();
        let seconds = (now - self.last).as_secs_f64().max(0.001);
        self.last = now;
        Load { disk: self.disk(seconds), net: self.net(seconds), gpu: self.gpu(seconds) }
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

    /// Столбец скрыт: старые показания больше не нужны.
    pub fn forget_processes(&mut self) {
        self.users = (None, HashMap::new());
    }

    fn gpu(&mut self, seconds: f64) -> Option<Gpu> {
        let mut result = Gpu::default();
        let mut nodes = HashMap::new();
        let mut answered = false;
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
            }
        }
        self.nodes = nodes;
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
        meter.forget_processes();
        assert!(meter.users.1.is_empty());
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
