//! Поиск, сортировка и дерево процессов. Без окна и без вызовов Windows.

use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use crate::sign;
use crate::sys::{ProcKey, Process, Status};

/// Столбец списка; по любому можно сортировать.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum SortBy {
    Name,
    Status,
    Publisher,
    File,
    Pid,
    User,
    Cpu,
    Memory,
    Io,
    NetDown,
    NetUp,
    Gpu,
    Threads,
    Handles,
    Signature,
    Command,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Mode {
    List,
    /// Процессы с одинаковым именем собраны в одну строку.
    Groups,
    Tree,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Row {
    /// Номер в списке процессов; у строки группы — номер в `Rows::groups`.
    pub index: usize,
    pub depth: usize,
    pub has_children: bool,
    pub is_group: bool,
}

/// Несколько процессов одной программы.
pub struct Group {
    /// Сумма по группе в виде процесса, чтобы сортировать и показывать её так же.
    pub total: Process,
    pub members: Vec<usize>,
}

#[derive(Default)]
pub struct Rows {
    pub rows: Vec<Row>,
    pub groups: Vec<Group>,
    /// Сколько процессов прошло поиск, включая скрытые в свёрнутых группах.
    pub matched: usize,
}

pub struct View<'a> {
    pub search: &'a str,
    pub sort: SortBy,
    pub descending: bool,
    pub mode: Mode,
    /// Свёрнутые ветки дерева.
    pub collapsed: &'a HashSet<ProcKey>,
    /// Раскрытые группы: по умолчанию группа свёрнута.
    pub expanded: &'a HashSet<Arc<str>>,
}

pub fn build_rows(processes: &[Process], view: &View<'_>) -> Rows {
    let query = view.search.trim().to_lowercase();
    if view.mode == Mode::Groups {
        return grouped(processes, view, &query);
    }
    if view.mode == Mode::List || !query.is_empty() {
        // При поиске показываем плоский список, чтобы совпадения не прятались в ветках.
        let mut indices: Vec<usize> = (0..processes.len())
            .filter(|&i| matches(&processes[i], &query))
            .collect();
        sort(&mut indices, processes, view);
        let rows: Vec<Row> = indices.into_iter().map(|i| plain(i, 0)).collect();
        return Rows { matched: rows.len(), rows, groups: Vec::new() };
    }

    let (mut roots, mut children) = tree(processes);
    sort(&mut roots, processes, view);
    for list in children.values_mut() {
        sort(list, processes, view);
    }
    let mut rows = Vec::with_capacity(processes.len());
    let mut stack: Vec<(usize, usize)> = roots.into_iter().rev().map(|i| (i, 0)).collect();
    while let Some((index, depth)) = stack.pop() {
        let kids = children.get(&index);
        rows.push(Row { has_children: kids.is_some(), ..plain(index, depth) });
        if let Some(kids) = kids
            && !view.collapsed.contains(&processes[index].key)
        {
            stack.extend(kids.iter().rev().map(|&i| (i, depth + 1)));
        }
    }
    Rows { rows, groups: Vec::new(), matched: processes.len() }
}

fn plain(index: usize, depth: usize) -> Row {
    Row { index, depth, has_children: false, is_group: false }
}

fn grouped(processes: &[Process], view: &View<'_>, query: &str) -> Rows {
    let mut by_name: HashMap<Arc<str>, Vec<usize>> = HashMap::new();
    let mut matched = 0;
    for (i, p) in processes.iter().enumerate().filter(|(_, p)| matches(p, query)) {
        by_name.entry(group_key(&p.name)).or_default().push(i);
        matched += 1;
    }
    let mut groups: Vec<Group> = by_name
        .into_values()
        .map(|members| Group { total: total(processes, &members), members })
        .collect();
    let totals: Vec<Process> = groups.iter().map(|g| g.total.clone()).collect();
    let mut order: Vec<usize> = (0..groups.len()).collect();
    sort(&mut order, &totals, view);

    let mut rows = Vec::with_capacity(groups.len());
    for index in order {
        let group = &mut groups[index];
        // Программа из одного процесса остаётся обычной строкой.
        if let [only] = group.members[..] {
            rows.push(plain(only, 0));
            continue;
        }
        rows.push(Row { index, depth: 0, has_children: true, is_group: true });
        if view.expanded.contains(&group_key(&group.total.name)) {
            sort(&mut group.members, processes, view);
            rows.extend(group.members.iter().map(|&i| plain(i, 1)));
        }
    }
    Rows { rows, groups, matched }
}

/// Windows не различает регистр в именах файлов.
pub fn group_key(name: &str) -> Arc<str> {
    name.to_lowercase().into()
}

fn total(processes: &[Process], members: &[usize]) -> Process {
    let mut sum = processes[members[0]].clone();
    for p in members[1..].iter().map(|&i| &processes[i]) {
        // Самый старый процесс обычно главный: по нему сортируется столбец PID.
        if p.key.created < sum.key.created {
            sum.key = p.key;
            sum.name = Arc::clone(&p.name);
        }
        sum.cpu += p.cpu;
        sum.memory += p.memory;
        sum.io += p.io;
        sum.threads += p.threads;
        sum.handles += p.handles;
        sum.gpu = match (sum.gpu, p.gpu) {
            (Some(a), Some(b)) => Some(a + b),
            (a, b) => a.or(b),
        };
        sum.net = match (sum.net, p.net) {
            (Some(a), Some(b)) => Some([a[0] + b[0], a[1] + b[1]]),
            (a, b) => a.or(b),
        };
        // Видно должно быть самое сомнительное.
        if sign::order(sum.origin.as_ref(), p.origin.as_ref()).is_lt() {
            sum.origin.clone_from(&p.origin);
        }
        sum.status = match (sum.status, p.status) {
            (Status::Hung, _) | (_, Status::Hung) => Status::Hung,
            (a, b) if a == b => a,
            _ => Status::Running,
        };
        if sum.user != p.user {
            sum.user = Arc::default();
        }
        if sum.publisher != p.publisher {
            sum.publisher = Arc::default();
        }
    }
    // Под одним именем файла бывают разные программы: тогда общее у них только оно.
    let mut titles = members.iter().map(|&i| &processes[i]).filter(|p| p.title != p.name);
    sum.title = match titles.next() {
        Some(first) if titles.all(|p| p.title == first.title) => Arc::clone(&first.title),
        _ => Arc::clone(&sum.name),
    };
    sum.cpu = sum.cpu.min(100.0);
    sum.gpu = sum.gpu.map(|v| v.min(100.0));
    // Параметры у каждого процесса свои.
    sum.command = Arc::default();
    sum
}

/// Процесс и все его потомки, сначала сам процесс.
pub fn descendants(processes: &[Process], root: ProcKey) -> Vec<usize> {
    let Some(start) = processes.iter().position(|p| p.key == root) else {
        return Vec::new();
    };
    let (_, children) = tree(processes);
    let mut result = vec![start];
    let mut next = 0;
    while next < result.len() {
        if let Some(kids) = children.get(&result[next]) {
            result.extend(kids);
        }
        next += 1;
    }
    result
}

fn tree(processes: &[Process]) -> (Vec<usize>, HashMap<usize, Vec<usize>>) {
    let by_pid: HashMap<u32, usize> =
        processes.iter().enumerate().map(|(i, p)| (p.key.pid, i)).collect();
    let mut roots = Vec::new();
    let mut children: HashMap<usize, Vec<usize>> = HashMap::new();
    for (i, p) in processes.iter().enumerate() {
        let parent = by_pid.get(&p.parent).copied();
        match parent.filter(|&j| is_older(processes, j, i)) {
            Some(j) => children.entry(j).or_default().push(i),
            None => roots.push(i),
        }
    }
    (roots, children)
}

/// PID родителя мог достаться более новому процессу: такой родителем не считается.
/// Строгое «или меньший номер» при равном времени исключает циклы.
fn is_older(processes: &[Process], parent: usize, child: usize) -> bool {
    (processes[parent].key.created, parent) < (processes[child].key.created, child)
}

/// Кто запустил процесс, если он ещё работает.
pub fn parent(processes: &[Process], child: usize) -> Option<usize> {
    let pid = processes[child].parent;
    let parent = processes.iter().position(|p| p.key.pid == pid)?;
    is_older(processes, parent, child).then_some(parent)
}

fn matches(p: &Process, query: &str) -> bool {
    query.is_empty()
        || p.name.to_lowercase().contains(query)
        || p.title.to_lowercase().contains(query)
        || p.key.pid.to_string().contains(query)
}

fn sort(indices: &mut [usize], processes: &[Process], view: &View<'_>) {
    indices.sort_by(|&a, &b| {
        let (a, b) = (&processes[a], &processes[b]);
        let order = match view.sort {
            SortBy::Name => text_order(&a.title, &b.title),
            SortBy::Pid => a.key.pid.cmp(&b.key.pid),
            SortBy::Cpu => a.cpu.total_cmp(&b.cpu),
            SortBy::Memory => a.memory.cmp(&b.memory),
            SortBy::Io => a.io.total_cmp(&b.io),
            SortBy::Threads => a.threads.cmp(&b.threads),
            SortBy::Handles => a.handles.cmp(&b.handles),
            SortBy::Gpu => a.gpu.unwrap_or(-1.0).total_cmp(&b.gpu.unwrap_or(-1.0)),
            SortBy::NetDown => net(a, 0).total_cmp(&net(b, 0)),
            SortBy::NetUp => net(a, 1).total_cmp(&net(b, 1)),
            SortBy::Signature => sign::order(a.origin.as_ref(), b.origin.as_ref()),
            SortBy::Status => a.status.cmp(&b.status),
            SortBy::File => text_order(&a.name, &b.name),
            SortBy::Publisher => known_first(&a.publisher, &b.publisher, view.descending),
            SortBy::User => known_first(&a.user, &b.user, view.descending),
            SortBy::Command => known_first(&a.command, &b.command, view.descending),
        };
        let order = if view.descending { order.reverse() } else { order };
        // Равные строки держим в постоянном порядке, чтобы список не прыгал.
        order
            .then_with(|| text_order(&a.name, &b.name))
            .then_with(|| a.key.pid.cmp(&b.key.pid))
    });
}

fn net(p: &Process, side: usize) -> f64 {
    p.net.map_or(-1.0, |n| n[side])
}

/// Пустые строки всегда внизу, в какую бы сторону ни сортировали.
fn known_first(a: &str, b: &str, descending: bool) -> Ordering {
    let empty = a.is_empty().cmp(&b.is_empty());
    let empty = if descending { empty.reverse() } else { empty };
    empty.then_with(|| text_order(a, b))
}

fn text_order(a: &str, b: &str) -> Ordering {
    a.chars().flat_map(char::to_lowercase).cmp(b.chars().flat_map(char::to_lowercase))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn process(pid: u32, parent: u32, created: i64, name: &str, cpu: f32) -> Process {
        Process {
            key: ProcKey { pid, created },
            parent,
            name: name.into(),
            title: name.into(),
            cpu,
            threads: 1,
            ..Default::default()
        }
    }

    fn sample() -> Vec<Process> {
        vec![
            process(10, 1, 100, "Explorer.exe", 1.0),
            process(20, 10, 200, "chrome.exe", 5.0),
            process(30, 20, 300, "chrome.exe", 9.0),
            // Родительский PID 30 занят процессом, который новее: это корень.
            process(40, 30, 50, "old.exe", 2.0),
        ]
    }

    fn pids(search: &str, tree: bool, collapsed: &HashSet<ProcKey>) -> Vec<(u32, usize)> {
        let list = sample();
        let mode = if tree { Mode::Tree } else { Mode::List };
        let expanded = &HashSet::new();
        let view = View { search, sort: SortBy::Cpu, descending: true, mode, collapsed, expanded };
        build_rows(&list, &view)
            .rows
            .iter()
            .map(|r| (list[r.index].key.pid, r.depth))
            .collect()
    }

    #[test]
    fn sorts_and_searches() {
        let none = HashSet::new();
        assert_eq!(pids("", false, &none), [(30, 0), (20, 0), (40, 0), (10, 0)]);
        assert_eq!(pids(" EXPLORER ", true, &none), [(10, 0)]);
        assert_eq!(pids("40", false, &none), [(40, 0)]);
    }

    #[test]
    fn builds_tree_and_collapses() {
        let mut collapsed = HashSet::new();
        assert_eq!(pids("", true, &collapsed), [(40, 0), (10, 0), (20, 1), (30, 2)]);
        collapsed.insert(ProcKey { pid: 20, created: 200 });
        assert_eq!(pids("", true, &collapsed), [(40, 0), (10, 0), (20, 1)]);
    }

    #[test]
    fn descendants_skip_reused_pid() {
        let list = sample();
        assert_eq!(descendants(&list, list[0].key), [0, 1, 2]);
    }

    #[test]
    fn groups_sum_and_expand() {
        let mut list = sample();
        list[1].memory = 100;
        list[2].memory = 50;
        list[2].name = "CHROME.EXE".into();
        list[2].threads = 4;
        let build = |search, sort, expanded: &HashSet<Arc<str>>| {
            let collapsed = &HashSet::new();
            let mode = Mode::Groups;
            build_rows(&list, &View { search, sort, descending: true, mode, collapsed, expanded })
        };
        let mut expanded = HashSet::new();

        // Группа (5 + 9 = 14 %) выше одиночных процессов.
        let r = build("", SortBy::Cpu, &expanded);
        assert_eq!(r.rows.iter().map(|r| r.is_group).collect::<Vec<_>>(), [true, false, false]);
        let group = &r.groups[r.rows[0].index];
        let t = &group.total;
        assert_eq!((t.cpu, t.memory, t.threads, group.members.len()), (14.0, 150, 5, 2));
        assert_eq!((&*t.name, t.key.pid, r.matched), ("chrome.exe", 20, 4));

        expanded.insert(group_key("Chrome.exe"));
        let r = build("", SortBy::Cpu, &expanded);
        let shown: Vec<_> = r.rows[1..3].iter().map(|r| (list[r.index].key.pid, r.depth)).collect();
        assert_eq!(shown, [(30, 1), (20, 1)]);

        // Поиск по PID находит один процесс, и он показан без группы.
        let r = build("30", SortBy::Cpu, &expanded);
        assert_eq!((r.rows.len(), r.rows[0].is_group, r.matched), (1, false, 1));
    }

    #[test]
    fn unknown_text_stays_below_and_groups_join_new_columns() {
        let mut list = sample();
        for (p, publisher) in list.iter_mut().zip(["", "Google", "Google", "Acme"]) {
            p.publisher = publisher.into();
            p.handles = 10;
        }
        list[1].gpu = Some(70.0);
        list[2].gpu = Some(60.0);
        list[2].status = Status::Hung;
        let none = (HashSet::new(), HashSet::new());
        let build = |descending, mode| {
            let (collapsed, expanded) = (&none.0, &none.1);
            let sort = SortBy::Publisher;
            build_rows(&list, &View { search: "", sort, descending, mode, collapsed, expanded })
        };
        for (descending, first) in [(false, 3), (true, 1)] {
            let rows = build(descending, Mode::List).rows;
            assert_eq!((rows[0].index, rows[3].index), (first, 0));
        }
        let rows = build(false, Mode::Groups);
        let t = &rows.groups.iter().find(|g| g.members.len() == 2).unwrap().total;
        assert_eq!((t.gpu, t.handles, t.status, &*t.publisher), (Some(100.0), 20, Status::Hung, "Google"));
    }

    #[test]
    fn titles_are_searched_sorted_and_shared_by_group() {
        let titled = |pid, name: &str, title: &str| {
            let mut p = process(pid, 0, pid as i64, name, 0.0);
            p.title = title.into();
            p
        };
        let list = [
            titled(1, "zz.exe", "Alpha"),
            titled(2, "aa.exe", "Omega"),
            titled(3, "same.exe", "same.exe"),
            titled(4, "same.exe", "Middle"),
            titled(5, "setup.exe", "One"),
            titled(6, "setup.exe", "Two"),
        ];
        let none = (HashSet::new(), HashSet::new());
        let build = |search, mode| {
            let view = View {
                search,
                sort: SortBy::Name,
                descending: false,
                mode,
                collapsed: &none.0,
                expanded: &none.1,
            };
            build_rows(&list, &view)
        };
        let found: Vec<usize> = build("ome", Mode::List).rows.iter().map(|r| r.index).collect();
        assert_eq!(found, [1]);
        let rows = build("", Mode::Groups);
        let titles: Vec<&str> = rows
            .rows
            .iter()
            .map(|r| match r.is_group {
                true => &*rows.groups[r.index].total.title,
                false => &*list[r.index].title,
            })
            .collect();
        assert_eq!(titles, ["Alpha", "Middle", "Omega", "setup.exe"]);
    }
}
