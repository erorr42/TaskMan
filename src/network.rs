//! Вкладка «Сеть»: к чему подключены программы и какие порты они занимают.

use std::cmp::Ordering;
use std::collections::HashMap;
use std::ffi::c_void;
use std::mem::{align_of, size_of};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::ptr::null_mut;

use egui::{Align, Label, Layout, RichText, Sense, Ui};
use egui_extras::{Column, TableBuilder};
use windows_sys::Win32::Foundation::ERROR_INSUFFICIENT_BUFFER;
use windows_sys::Win32::NetworkManagement::IpHelper::{
    GetExtendedTcpTable, GetExtendedUdpTable, MIB_TCP_STATE_ESTAB, MIB_TCP_STATE_LISTEN,
    MIB_TCP_STATE_SYN_RCVD, MIB_TCP_STATE_SYN_SENT, MIB_TCP6ROW_OWNER_PID, MIB_TCPROW_OWNER_PID,
    MIB_UDP6ROW_OWNER_PID, MIB_UDPROW_OWNER_PID, TCP_TABLE_OWNER_PID_ALL, UDP_TABLE_OWNER_PID,
};
use windows_sys::Win32::Networking::WinSock::{AF_INET, AF_INET6};

use crate::icons::IconId;
use crate::lang::{Text, say, tr};
use crate::sys::{self, ProcKey, Process};
use crate::tabs::Tab;
use crate::{Action, App, OPEN_LOCATION, icon, number};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum State {
    /// Порт занят, программа ждёт, что к ней подключатся.
    Waiting,
    Connected,
    Opening,
    Closing,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Connection {
    pid: u32,
    udp: bool,
    local: SocketAddr,
    /// `None`, если порт просто занят.
    remote: Option<SocketAddr>,
    state: State,
}

impl Connection {
    /// Порт доступен только программам этого же компьютера.
    fn is_private(&self) -> bool {
        is_loopback(self.local.ip())
    }

    fn describe(&self) -> String {
        let to = self.remote.map(|r| r.to_string()).unwrap_or_default();
        match self.state {
            State::Connected => to,
            State::Opening => say!("{to} (подключается)", "{to} (connecting)"),
            State::Closing => say!("{to} (закрывается)", "{to} (closing)"),
            State::Waiting if self.is_private() => {
                tr("ждёт, только с этого компьютера", "waiting, this computer only").into()
            }
            State::Waiting => tr("ждёт подключений", "waiting for connections").into(),
        }
    }

    fn matches(&self, query: &str, p: Option<&Process>) -> bool {
        if query.is_empty() {
            return true;
        }
        // Число — это скорее всего порт, но может быть и начало адреса или PID.
        let same = |n: u32| n.to_string() == query;
        same(self.local.port().into())
            || self.remote.is_some_and(|r| same(r.port().into()) || r.to_string().starts_with(query))
            || same(self.pid)
            || p.is_some_and(|p| {
                p.name.to_lowercase().contains(query) || p.title.to_lowercase().contains(query)
            })
    }
}

fn is_loopback(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => ip.is_loopback(),
        IpAddr::V6(ip) => ip.is_loopback() || ip.to_ipv4_mapped().is_some_and(|ip| ip.is_loopback()),
    }
}

/// Все подключения и занятые порты. Права администратора не нужны.
pub fn read() -> Result<Vec<Connection>, String> {
    let (v4, v6) = (u32::from(AF_INET), u32::from(AF_INET6));
    let port = |raw: u32| u16::from_be(raw as u16);
    let old = |ip: u32, p: u32| SocketAddr::new(Ipv4Addr::from(ip.to_ne_bytes()).into(), port(p));
    let new = |ip: [u8; 16], p: u32| SocketAddr::new(Ipv6Addr::from(ip).into(), port(p));
    let tcp = |pid, state: u32, local, remote| {
        let state = match state as i32 {
            MIB_TCP_STATE_LISTEN => State::Waiting,
            MIB_TCP_STATE_ESTAB => State::Connected,
            MIB_TCP_STATE_SYN_SENT | MIB_TCP_STATE_SYN_RCVD => State::Opening,
            _ => State::Closing,
        };
        let remote = (state != State::Waiting).then_some(remote);
        Connection { pid, udp: false, local, remote, state }
    };
    let udp = |pid, local| Connection { pid, udp: true, local, remote: None, state: State::Waiting };

    let mut list = Vec::new();
    // SAFETY: буфер и его размер передаёт `table`, они настоящие.
    let table_of = |family| table(|at, size| unsafe {
        GetExtendedTcpTable(at, size, 0, family, TCP_TABLE_OWNER_PID_ALL, 0)
    });
    // SAFETY: то же самое.
    let udp_table_of = |family| table(|at, size| unsafe {
        GetExtendedUdpTable(at, size, 0, family, UDP_TABLE_OWNER_PID, 0)
    });
    for r in rows::<MIB_TCPROW_OWNER_PID>(&table_of(v4)?) {
        let (local, remote) = (old(r.dwLocalAddr, r.dwLocalPort), old(r.dwRemoteAddr, r.dwRemotePort));
        list.push(tcp(r.dwOwningPid, r.dwState, local, remote));
    }
    // IPv6 в Windows можно отключить, тогда этих таблиц нет.
    for r in rows::<MIB_TCP6ROW_OWNER_PID>(&table_of(v6).unwrap_or_default()) {
        let (local, remote) = (new(r.ucLocalAddr, r.dwLocalPort), new(r.ucRemoteAddr, r.dwRemotePort));
        list.push(tcp(r.dwOwningPid, r.dwState, local, remote));
    }
    for r in rows::<MIB_UDPROW_OWNER_PID>(&udp_table_of(v4)?) {
        list.push(udp(r.dwOwningPid, old(r.dwLocalAddr, r.dwLocalPort)));
    }
    for r in rows::<MIB_UDP6ROW_OWNER_PID>(&udp_table_of(v6).unwrap_or_default()) {
        list.push(udp(r.dwOwningPid, new(r.ucLocalAddr, r.dwLocalPort)));
    }
    // У процесса 0 остаются уже закрытые подключения, их хозяина Windows не помнит.
    list.retain(|c| c.pid != 0);
    Ok(without_repeats(list))
}

/// Один и тот же порт обычно занят сразу для IPv4, IPv6 и каждой сети. Нужна одна строка.
fn without_repeats(list: Vec<Connection>) -> Vec<Connection> {
    let mut seen: HashMap<(u32, bool, u16), usize> = HashMap::new();
    let mut result: Vec<Connection> = Vec::with_capacity(list.len());
    for c in list {
        if c.state == State::Waiting {
            let key = (c.pid, c.udp, c.local.port());
            if let Some(&index) = seen.get(&key) {
                // Важнее то, что порт виден снаружи.
                if result[index].is_private() {
                    result[index] = c;
                }
                continue;
            }
            seen.insert(key, result.len());
        }
        result.push(c);
    }
    result
}

/// Таблица растёт, пока её читают, поэтому попыток несколько и место берётся с запасом.
fn table(get: impl Fn(*mut c_void, *mut u32) -> u32) -> Result<Vec<u32>, String> {
    let mut size = 0;
    let mut error = get(null_mut(), &mut size);
    for _ in 0..5 {
        if error != ERROR_INSUFFICIENT_BUFFER {
            break;
        }
        size += 4096;
        let mut buffer = vec![0u32; (size as usize).div_ceil(4)];
        error = get(buffer.as_mut_ptr().cast(), &mut size);
        if error == 0 {
            return Ok(buffer);
        }
    }
    if error == 0 { Ok(Vec::new()) } else { Err(sys::describe(error)) }
}

/// Сначала число строк, а сразу за ним они сами.
fn rows<T: Copy>(table: &[u32]) -> Vec<T> {
    let Some((&count, data)) = table.split_first() else { return Vec::new() };
    assert!(align_of::<T>() <= align_of::<u32>());
    let count = (count as usize).min(size_of_val(data) / size_of::<T>());
    // SAFETY: строки состоят из чисел, выравнивание проверено, за край данных не выходим.
    unsafe { std::slice::from_raw_parts(data.as_ptr().cast::<T>(), count) }.to_vec()
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Show {
    All,
    Connected,
    Ports,
}

const SHOW: [(Show, Text); 3] = [
    (Show::All, Text("Всё", "All")),
    (Show::Connected, Text("Подключения", "Connections")),
    (Show::Ports, Text("Занятые порты", "Ports in use")),
];

/// Что показано на вкладке.
pub struct Network {
    list: Result<Vec<Connection>, String>,
    show: Show,
    search: String,
    /// Показаны только процессы этой программы.
    pub only: Option<(String, Vec<u32>)>,
    selected: Option<Connection>,
}

impl Default for Network {
    fn default() -> Self {
        Self { list: Ok(Vec::new()), show: Show::All, search: String::new(), only: None, selected: None }
    }
}

impl Network {
    pub fn refresh(&mut self) {
        self.list = read();
    }
}

impl App {
    /// Открывает вкладку и оставляет на ней только эти процессы.
    pub fn show_connections(&mut self, name: String, keys: &[ProcKey]) {
        self.tab = Tab::Network;
        self.tab_since = self.now;
        self.message = None;
        self.network.only = Some((name, keys.iter().map(|k| k.pid).collect()));
        self.network.search.clear();
        self.network.show = Show::All;
        self.network.refresh();
    }

    pub fn network_tab(&mut self, ui: &mut Ui) {
        let mut only = self.network.only.take();
        ui.horizontal(|ui| {
            ui.add(
                egui::TextEdit::singleline(&mut self.network.search)
                    .hint_text(tr("Порт, адрес или программа", "Port, address or program"))
                    .desired_width(240.0),
            );
            for (show, title) in SHOW {
                ui.selectable_value(&mut self.network.show, show, title.get());
            }
            if let Some((name, _)) = &only
                && ui.button(say!("Только {name}  ×", "Only {name}  ×"))
                    .on_hover_text(tr("Показать все программы", "Show all programs"))
                    .clicked()
            {
                only = None;
            }
        });
        self.network.only = only;
        let note = match self.is_admin {
            true => tr(
                "Сколько передаёт каждая программа, видно в столбцах «Приём» и «Отдача» и в истории.",
                "See the Download and Upload columns and History for how much each program transfers.",
            ),
            false => tr(
                "Чтобы видеть, сколько передаёт каждая программа, нужны права администратора (щит вверху).",
                "To see how much each program transfers, administrator rights are needed (the shield above).",
            ),
        };
        ui.add(Label::new(RichText::new(note).weak()).truncate());
        ui.add_space(4.0);
        let list = match &self.network.list {
            Ok(list) => list,
            Err(error) => {
                ui.colored_label(ui.visuals().error_fg_color, say!("Не удалось прочитать подключения: {error}", "Could not read connections: {error}"));
                return;
            }
        };
        let owners: HashMap<u32, &Process> =
            self.snapshot.processes.iter().map(|p| (p.key.pid, p)).collect();
        let query = self.network.search.trim().to_lowercase();
        let mut shown: Vec<(&Connection, Option<&Process>)> = list
            .iter()
            .filter(|c| match self.network.show {
                Show::All => true,
                Show::Connected => c.state != State::Waiting,
                Show::Ports => c.state == State::Waiting,
            })
            .filter(|c| self.network.only.as_ref().is_none_or(|(_, pids)| pids.contains(&c.pid)))
            .map(|c| (c, owners.get(&c.pid).copied()))
            .filter(|(c, p)| c.matches(&query, *p))
            .collect();
        shown.sort_by(|a, b| order(*a, *b));
        if shown.is_empty() {
            let everywhere = self.network.only.is_none() && self.network.show != Show::Connected;
            ui.label(match query.parse::<u16>() {
                Ok(port) if everywhere => say!("Порт {port} свободен: его никто не занимает.", "Port {port} is free: nothing is using it."),
                _ => tr("Ничего не найдено.", "Nothing found.").into(),
            });
            return;
        }

        self.icons.set_scale(ui.ctx().pixels_per_point());
        let (mut missing, mut action, mut selected) = (Vec::new(), None, None);
        TableBuilder::new(ui)
            .id_salt("network")
            .striped(true)
            .sense(Sense::click())
            .cell_layout(Layout::left_to_right(Align::Center))
            .auto_shrink(false)
            .column(Column::remainder().at_least(160.0).clip(true))
            .column(Column::exact(60.0))
            .column(Column::exact(65.0))
            .column(Column::exact(80.0))
            .column(Column::exact(300.0).clip(true))
            .header(24.0, |mut header| {
                let titles = [tr("Программа", "Program"), "PID", tr("Порт", "Port"), tr("Протокол", "Protocol"), tr("Куда подключена", "Connected to")];
                for (i, title) in titles.into_iter().enumerate() {
                    header.col(|ui| {
                        let layout = match i {
                            1 | 2 => Layout::right_to_left(Align::Center),
                            _ => Layout::left_to_right(Align::Center),
                        };
                        ui.with_layout(layout, |ui| {
                            if i > 2 {
                                ui.add_space(crate::TEXT_INDENT);
                            }
                            ui.add(Label::new(RichText::new(title).strong()).selectable(false));
                        });
                    });
                }
            })
            .body(|body| {
                body.rows(26.0, shown.len(), |mut line| {
                    let (c, process) = shown[line.index()];
                    let waiting = c.state == State::Waiting;
                    line.set_selected(self.network.selected == Some(*c));
                    line.col(|ui| {
                        let id = process.map(|p| IconId::Process(p.key));
                        icon(ui, id.as_ref().and_then(|id| self.icons.get(id)));
                        if let Some(id) = id.filter(|id| !self.icons.is_requested(id)) {
                            missing.push(id);
                        }
                        let title = process.map_or("–", |p| &p.title);
                        let label = ui.add(Label::new(title).selectable(false).truncate());
                        if let Some(p) = process.filter(|p| p.title != p.name) {
                            label.on_hover_text(&*p.name);
                        }
                    });
                    line.col(|ui| number(ui, c.pid.to_string(), true));
                    // У подключения свой порт случайный, важен он только у того, кто ждёт.
                    line.col(|ui| number(ui, c.local.port().to_string(), waiting));
                    line.col(|ui| crate::text(ui, if c.udp { "UDP" } else { "TCP" }));
                    line.col(|ui| {
                        ui.add_space(crate::TEXT_INDENT);
                        let text = RichText::new(c.describe());
                        let text = if c.state == State::Connected { text } else { text.weak() };
                        ui.add(Label::new(text).selectable(false).truncate());
                    });
                    let response = line.response();
                    if response.clicked() || response.secondary_clicked() {
                        selected = Some(*c);
                    }
                    if let Some(p) = process {
                        if response.double_clicked() {
                            action = Some(Action::Details(p.key));
                        }
                        response.context_menu(|ui| {
                            let mut item = |ui: &mut Ui, title: &str, what: Action| {
                                if ui.button(title).clicked() {
                                    action = Some(what);
                                    ui.close();
                                }
                            };
                            item(ui, tr("Подробности", "Details"), Action::Details(p.key));
                            item(ui, tr("Завершить процесс", "End process"), Action::Kill(p.key));
                            item(ui, OPEN_LOCATION.get(), Action::OpenLocation(p.key));
                            if let Some(remote) = c.remote
                                && ui.button(tr("Скопировать адрес", "Copy address")).clicked()
                            {
                                ui.ctx().copy_text(remote.ip().to_string());
                                ui.close();
                            }
                        });
                    }
                });
            });
        self.icons.request(missing);
        if selected.is_some() {
            self.network.selected = selected;
            self.message = None;
            ui.request_repaint();
        }
        if let Some(action) = action {
            self.apply(action);
            ui.request_repaint();
        }
    }
}

/// По названию программы; у одной программы сначала занятые порты.
fn order(a: (&Connection, Option<&Process>), b: (&Connection, Option<&Process>)) -> Ordering {
    let title = |p: Option<&Process>| p.map(|p| p.title.to_lowercase()).unwrap_or_default();
    let key = |c: &Connection| (c.state != State::Waiting, c.local.port(), c.udp, c.pid);
    title(a.1).cmp(&title(b.1)).then_with(|| key(a.0).cmp(&key(b.0))).then_with(|| a.0.remote.cmp(&b.0.remote))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{TcpListener, TcpStream, UdpSocket};

    #[test]
    fn sees_own_ports_and_connections() {
        let me = std::process::id();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let client = TcpStream::connect(("127.0.0.1", port)).unwrap();
        let from = client.local_addr().unwrap();
        let v6 = TcpListener::bind("[::1]:0").ok();
        let udp = UdpSocket::bind("0.0.0.0:0").unwrap();

        let start = std::time::Instant::now();
        let list = read().unwrap();
        println!("{} за {:?}", list.len(), start.elapsed());
        let mine: Vec<&Connection> = list.iter().filter(|c| c.pid == me).collect();
        let waiting = mine.iter().find(|c| c.state == State::Waiting && c.local.port() == port).unwrap();
        assert!(waiting.is_private() && waiting.remote.is_none() && !waiting.udp);
        let open = mine.iter().find(|c| c.local == from).unwrap();
        assert_eq!((open.state, open.remote), (State::Connected, listener.local_addr().ok()));
        let port = udp.local_addr().unwrap().port();
        assert!(mine.iter().any(|c| c.udp && c.local.port() == port && !c.is_private()));
        if let Some(v6) = v6 {
            assert!(mine.iter().any(|c| c.local == v6.local_addr().unwrap() && c.is_private()));
        }
    }

    #[test]
    fn repeats_are_shown_once() {
        let c = |pid, address: &str| Connection {
            pid,
            udp: false,
            local: address.parse().unwrap(),
            remote: None,
            state: State::Waiting,
        };
        let list = vec![c(1, "127.0.0.1:80"), c(1, "0.0.0.0:80"), c(1, "[::]:80"), c(2, "0.0.0.0:80")];
        assert_eq!(without_repeats(list), [c(1, "0.0.0.0:80"), c(2, "0.0.0.0:80")]);
    }

    #[test]
    fn number_finds_whole_port_only() {
        let c = Connection {
            pid: 5,
            udp: false,
            local: "10.0.0.2:50123".parse().unwrap(),
            remote: Some("93.184.216.34:443".parse().unwrap()),
            state: State::Connected,
        };
        let found = |q| c.matches(q, None);
        assert!(found("443") && found("50123") && found("5") && found("93.184") && found(""));
        assert!(!found("44") && !found("5012") && !found("chrome"));
    }
}
