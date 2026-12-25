//! Передача замеров окну. Пока окно свёрнуто, их никто не забирает, поэтому очередь ограничена:
//! полный список процессов хранится только у последнего замера, у прежних — лишь точки графиков.

use std::collections::VecDeque;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use crate::graphs::SPAN;
use crate::sys::Snapshot;

pub type Sample = Result<Snapshot, String>;

#[derive(Default)]
struct Shared {
    queue: Mutex<VecDeque<Sample>>,
    arrived: Condvar,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, VecDeque<Sample>> {
        self.queue.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

pub struct Output(Arc<Shared>);
pub struct Input(Arc<Shared>);

pub fn feed() -> (Output, Input) {
    let shared = Arc::new(Shared::default());
    (Output(Arc::clone(&shared)), Input(shared))
}

impl Output {
    /// `false`, если получателя больше нет.
    pub fn send(&self, sample: Sample) -> bool {
        let mut queue = self.0.lock();
        if sample.is_ok() {
            for old in queue.iter_mut().flatten() {
                old.processes = Vec::new();
            }
        }
        if queue.len() == SPAN + 2 {
            queue.pop_front();
        }
        queue.push_back(sample);
        self.0.arrived.notify_one();
        Arc::strong_count(&self.0) > 1
    }
}

impl Input {
    /// Ждёт первый замер, но не дольше указанного.
    pub fn wait(&self, limit: Duration) {
        let queue = self.0.lock();
        drop(self.0.arrived.wait_timeout_while(queue, limit, |queue| queue.is_empty()));
    }

    /// Забирает всё, что пришло. Полный список процессов есть только у последнего удачного замера.
    pub fn take(&self) -> VecDeque<Sample> {
        std::mem::take(&mut *self.0.lock())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sys::Collector;

    #[test]
    fn minimized_window_does_not_pile_up_memory() {
        let (output, input) = feed();
        let full = Collector::new().sample().unwrap();
        for _ in 0..500 {
            assert!(output.send(Ok(full.clone())));
        }
        assert!(output.send(Err("сбой".into())));
        let queue = input.take();
        assert_eq!(queue.len(), SPAN + 2);
        let lists: Vec<usize> = queue.iter().flatten().map(|s| s.processes.len()).collect();
        let (last, older) = lists.split_last().unwrap();
        assert_eq!(*last, full.processes.len());
        assert!(older.iter().all(|&n| n == 0));
        assert!(input.take().is_empty());
        drop(input);
        assert!(!output.send(Ok(full)));
    }
}
