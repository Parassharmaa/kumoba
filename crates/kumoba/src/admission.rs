pub(crate) mod limits;

use crate::{Error, Result};
use limits::{GrantPass, Limits, Short};
pub(crate) use limits::{Need, Usage};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use tokio::{sync::oneshot, time::Instant};

struct Waiter {
    id: u64,
    need: Need,
    grant: oneshot::Sender<Slot>,
}

struct Entry {
    waiter: Option<Waiter>,
    prev: Option<usize>,
    next: Option<usize>,
}

#[derive(Default)]
struct WaitQueue {
    entries: Vec<Entry>,
    free: Vec<usize>,
    head: Option<usize>,
    tail: Option<usize>,
    len: usize,
}

impl WaitQueue {
    fn is_empty(&self) -> bool {
        self.len == 0
    }

    fn push_back(&mut self, waiter: Waiter) -> usize {
        let prev = self.tail;
        let entry = Entry {
            waiter: Some(waiter),
            prev,
            next: None,
        };
        let index = if let Some(slot) = self.free.pop() {
            self.entries[slot] = entry;
            slot
        } else {
            let slot = self.entries.len();
            self.entries.push(entry);
            slot
        };
        if let Some(tail) = prev {
            self.entries[tail].next = Some(index);
        } else {
            self.head = Some(index);
        }
        self.tail = Some(index);
        self.len += 1;
        index
    }

    fn unlink(&mut self, index: usize) -> Waiter {
        let prev = self.entries[index].prev;
        let next = self.entries[index].next;
        let waiter = self.entries[index]
            .waiter
            .take()
            .expect("linked queue entry must hold a waiter");
        self.entries[index].prev = None;
        self.entries[index].next = None;
        if let Some(prev) = prev {
            self.entries[prev].next = next;
        } else {
            self.head = next;
        }
        if let Some(next) = next {
            self.entries[next].prev = prev;
        } else {
            self.tail = prev;
        }
        self.len -= 1;
        if self.len == 0 {
            self.entries.clear();
            self.free.clear();
            if self.entries.capacity() > 1024 {
                self.entries.shrink_to(64);
                self.free.shrink_to(64);
            }
        } else {
            self.free.push(index);
        }
        waiter
    }

    fn remove(&mut self, index: usize, id: u64) -> Option<Waiter> {
        let matches = self
            .entries
            .get(index)
            .and_then(|entry| entry.waiter.as_ref())
            .is_some_and(|waiter| waiter.id == id);
        matches.then(|| self.unlink(index))
    }
}

#[derive(Default)]
struct Ledger {
    usage: Usage,
    next_id: u64,
    queue: WaitQueue,
}

pub(crate) struct Admission {
    limits: Limits,
    ledger: Mutex<Ledger>,
}

pub(crate) struct Slot {
    admission: Arc<Admission>,
    need: Need,
}

impl Slot {
    pub fn need(&self) -> Need {
        self.need
    }

    pub fn belongs_to(&self, admission: &Arc<Admission>) -> bool {
        Arc::ptr_eq(&self.admission, admission)
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        self.admission.release(self.need);
    }
}

struct Queued {
    admission: Arc<Admission>,
    id: u64,
    index: usize,
    granted: bool,
    receiver: oneshot::Receiver<Slot>,
}

impl Drop for Queued {
    fn drop(&mut self) {
        if self.granted {
            return;
        }
        let undelivered = {
            let mut ledger = self.admission.ledger();
            let Some(removed) = ledger.queue.remove(self.index, self.id) else {
                return;
            };
            if self.admission.limits.budget_mib.is_some()
                && ledger.usage.running < self.admission.limits.max_running
                && limits::short(self.admission.limits, ledger.usage, removed.need).memory
            {
                self.admission.grant(&mut ledger)
            } else {
                Vec::new()
            }
        };
        drop(undelivered);
    }
}

impl Admission {
    pub fn new(max_running: usize, macos_max: usize, budget_mib: Option<u64>) -> Arc<Self> {
        Arc::new(Self {
            limits: Limits {
                max_running,
                macos_max,
                budget_mib,
            },
            ledger: Mutex::default(),
        })
    }

    pub fn budget_mib(&self) -> Option<u64> {
        self.limits.budget_mib
    }

    pub fn usage(&self) -> Usage {
        self.ledger().usage
    }

    pub fn check(&self, memory_mib: u64) -> Result<()> {
        match self.limits.budget_mib {
            Some(budget_mib) if memory_mib > budget_mib => Err(Error::ExceedsHostMemory {
                memory_mib,
                budget_mib,
            }),
            _ => Ok(()),
        }
    }

    pub fn try_admit(self: &Arc<Self>, need: Need) -> Result<Slot> {
        self.check(need.memory_mib)?;
        let mut ledger = self.ledger();
        self.take(&mut ledger, need).ok_or(Error::Capacity)
    }

    pub async fn admit(self: &Arc<Self>, need: Need, deadline: Instant) -> Result<Slot> {
        self.check(need.memory_mib)?;
        let mut queued = {
            let mut ledger = self.ledger();
            if let Some(slot) = self.take(&mut ledger, need) {
                return Ok(slot);
            }
            if deadline <= Instant::now() {
                return Err(Error::Capacity);
            }
            let id = ledger.next_id;
            ledger.next_id += 1;
            let (grant, receiver) = oneshot::channel();
            let index = ledger.queue.push_back(Waiter { id, need, grant });
            Queued {
                admission: self.clone(),
                id,
                index,
                granted: false,
                receiver,
            }
        };
        match tokio::time::timeout_at(deadline, &mut queued.receiver).await {
            Ok(Ok(slot)) => {
                queued.granted = true;
                Ok(slot)
            }
            _ => Err(Error::Capacity),
        }
    }

    fn ledger(&self) -> MutexGuard<'_, Ledger> {
        self.ledger.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn take(self: &Arc<Self>, ledger: &mut Ledger, need: Need) -> Option<Slot> {
        if limits::short(self.limits, ledger.usage, need).any() {
            return None;
        }
        let mut blocked = Short::default();
        let mut cursor = ledger.queue.head;
        while let Some(index) = cursor {
            let entry = &ledger.queue.entries[index];
            let waiter = entry
                .waiter
                .as_ref()
                .expect("linked queue entry must hold a waiter");
            blocked.add(limits::short(self.limits, ledger.usage, waiter.need));
            if blocked.hits(need) {
                return None;
            }
            cursor = entry.next;
        }
        ledger.usage = limits::admit(self.limits, ledger.usage, blocked, need)?;
        Some(Slot {
            admission: self.clone(),
            need,
        })
    }

    fn grant(self: &Arc<Self>, ledger: &mut Ledger) -> Vec<Slot> {
        if ledger.queue.is_empty() || ledger.usage.running >= self.limits.max_running {
            return Vec::new();
        }
        let mut pass = GrantPass::new(ledger.usage);
        let mut undelivered = Vec::new();
        let mut cursor = ledger.queue.head;
        while let Some(index) = cursor {
            let next = ledger.queue.entries[index].next;
            let need = ledger.queue.entries[index]
                .waiter
                .as_ref()
                .expect("linked queue entry must hold a waiter")
                .need;
            if pass.step(self.limits, need) {
                let waiter = ledger.queue.unlink(index);
                let slot = Slot {
                    admission: self.clone(),
                    need: waiter.need,
                };
                if let Err(slot) = waiter.grant.send(slot) {
                    undelivered.push(slot);
                }
                if pass.usage.running >= self.limits.max_running {
                    break;
                }
            } else if pass.done() {
                break;
            }
            cursor = next;
        }
        ledger.usage = pass.usage;
        undelivered
    }

    fn release(self: &Arc<Self>, need: Need) {
        let undelivered = {
            let mut ledger = self.ledger();
            ledger.usage = limits::release(ledger.usage, need);
            self.grant(&mut ledger)
        };
        drop(undelivered);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn linux(memory_mib: u64) -> Need {
        Need {
            memory_mib,
            macos: false,
        }
    }

    fn macos(memory_mib: u64) -> Need {
        Need {
            memory_mib,
            macos: true,
        }
    }

    fn later(ms: u64) -> Instant {
        Instant::now() + Duration::from_millis(ms)
    }

    #[test]
    fn without_a_budget_only_the_count_binds() {
        let admission = Admission::new(2, 2, None);
        let first = admission.try_admit(linux(16384)).unwrap();
        let _second = admission.try_admit(linux(16384)).unwrap();
        assert!(matches!(
            admission.try_admit(linux(256)),
            Err(Error::Capacity)
        ));
        assert_eq!(admission.usage().memory_mib, 32768);
        drop(first);
        assert_eq!(
            admission.usage(),
            Usage {
                running: 1,
                macos: 0,
                memory_mib: 16384
            }
        );
    }

    #[test]
    fn the_budget_admits_sandboxes_of_any_size_until_it_is_spent() {
        let admission = Admission::new(8, 2, Some(14336));
        let held: Vec<_> = [4096, 4096, 6144]
            .into_iter()
            .map(|mib| admission.try_admit(linux(mib)).unwrap())
            .collect();
        assert_eq!(admission.usage().memory_mib, 14336);
        assert!(matches!(
            admission.try_admit(linux(4096)),
            Err(Error::Capacity)
        ));
        assert!(matches!(
            admission.try_admit(linux(256)),
            Err(Error::Capacity)
        ));
        drop(held);
        assert_eq!(admission.usage().memory_mib, 0);
        let small: Vec<_> = (0..8)
            .map(|_| admission.try_admit(linux(256)).unwrap())
            .collect();
        assert!(matches!(
            admission.try_admit(linux(256)),
            Err(Error::Capacity)
        ));
        drop(small);
    }

    #[test]
    fn a_sandbox_larger_than_the_whole_budget_is_refused_for_good() {
        let admission = Admission::new(8, 2, Some(14336));
        assert!(matches!(
            admission.try_admit(linux(16384)),
            Err(Error::ExceedsHostMemory {
                memory_mib: 16384,
                budget_mib: 14336
            })
        ));
        assert!(admission.try_admit(linux(14336)).is_ok());
        assert_eq!(admission.usage().running, 0);
    }

    #[tokio::test]
    async fn a_large_waiter_is_not_overtaken_by_smaller_requests() {
        let admission = Admission::new(8, 2, Some(8192));
        let first = admission.try_admit(linux(4096)).unwrap();
        let _second = admission.try_admit(linux(2048)).unwrap();
        let large = {
            let admission = admission.clone();
            tokio::spawn(async move { admission.admit(linux(6144), later(10_000)).await })
        };
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(matches!(
            admission.try_admit(linux(1024)),
            Err(Error::Capacity)
        ));
        let small = {
            let admission = admission.clone();
            tokio::spawn(async move { admission.admit(linux(1024), later(10_000)).await })
        };
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!small.is_finished());
        drop(first);
        let large = large.await.unwrap().unwrap();
        assert_eq!(admission.usage().memory_mib, 8192);
        assert!(!small.is_finished());
        drop(large);
        let small = small.await.unwrap().unwrap();
        assert_eq!(admission.usage().memory_mib, 3072);
        drop(small);
    }

    #[tokio::test]
    async fn a_waiter_that_gives_up_lets_the_ones_behind_it_in() {
        let admission = Admission::new(8, 2, Some(8192));
        let _held = admission.try_admit(linux(4096)).unwrap();
        let timed_out = admission.admit(linux(6144), later(50));
        let small = {
            let admission = admission.clone();
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(10)).await;
                admission.admit(linux(2048), later(10_000)).await
            })
        };
        assert!(matches!(timed_out.await, Err(Error::Capacity)));
        let small = tokio::time::timeout(Duration::from_secs(5), small)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(admission.usage().memory_mib, 6144);
        drop(small);

        let cancelled = {
            let admission = admission.clone();
            tokio::spawn(async move { admission.admit(linux(6144), later(10_000)).await })
        };
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(matches!(
            admission.try_admit(linux(2048)),
            Err(Error::Capacity)
        ));
        cancelled.abort();
        let _ = cancelled.await;
        assert!(admission.try_admit(linux(2048)).is_ok());
        assert_eq!(admission.usage().memory_mib, 4096);
    }

    #[tokio::test]
    async fn the_count_still_binds_with_memory_to_spare() {
        let admission = Admission::new(2, 2, Some(65536));
        let _held: Vec<_> = (0..2)
            .map(|_| admission.try_admit(linux(256)).unwrap())
            .collect();
        assert!(matches!(
            admission.admit(linux(256), later(20)).await,
            Err(Error::Capacity)
        ));
        assert_eq!(admission.usage().running, 2);
    }

    #[tokio::test]
    async fn a_macos_waiter_short_only_of_its_own_slot_does_not_hold_up_linux() {
        let admission = Admission::new(8, 2, Some(32768));
        let held: Vec<_> = (0..2)
            .map(|_| admission.try_admit(macos(4096)).unwrap())
            .collect();
        let waiter = {
            let admission = admission.clone();
            tokio::spawn(async move { admission.admit(macos(4096), later(10_000)).await })
        };
        tokio::time::sleep(Duration::from_millis(50)).await;
        let other = admission.try_admit(linux(4096)).unwrap();
        assert!(matches!(
            admission.try_admit(macos(4096)),
            Err(Error::Capacity)
        ));
        drop(held);
        let granted = waiter.await.unwrap().unwrap();
        assert_eq!(
            admission.usage(),
            Usage {
                running: 2,
                macos: 1,
                memory_mib: 8192
            }
        );
        drop((other, granted));
        assert_eq!(admission.usage().memory_mib, 0);
    }

    #[tokio::test]
    async fn a_request_with_no_wait_never_joins_the_queue() {
        let admission = Admission::new(8, 2, Some(8192));
        let _held = admission.try_admit(linux(6144)).unwrap();
        assert!(matches!(
            admission.admit(linux(4096), Instant::now()).await,
            Err(Error::Capacity)
        ));
        let ledger = admission.ledger();
        assert!(ledger.queue.is_empty());
        assert_eq!(ledger.next_id, 0);
    }

    #[tokio::test]
    async fn a_grant_to_a_waiter_that_left_comes_back() {
        let admission = Admission::new(1, 2, None);
        let held = admission.try_admit(linux(512)).unwrap();
        let mut waiting = Box::pin(admission.admit(linux(512), later(10_000)));
        assert!(
            tokio::time::timeout(Duration::from_millis(20), &mut waiting)
                .await
                .is_err()
        );
        drop(held);
        drop(waiting);
        assert_eq!(admission.usage().running, 0);
        assert!(admission.try_admit(linux(512)).is_ok());
    }

    #[tokio::test]
    async fn cancelling_a_memory_blocker_behind_a_macos_waiter_unblocks_linux() {
        let admission = Admission::new(8, 1, Some(8192));
        let held_macos = admission.try_admit(macos(2048)).unwrap();
        let _held_linux = admission.try_admit(linux(2048)).unwrap();
        let mac_waiter = {
            let admission = admission.clone();
            tokio::spawn(async move { admission.admit(macos(1024), later(10_000)).await })
        };
        tokio::time::sleep(Duration::from_millis(20)).await;
        let big_linux = {
            let admission = admission.clone();
            tokio::spawn(async move { admission.admit(linux(6144), later(10_000)).await })
        };
        tokio::time::sleep(Duration::from_millis(20)).await;
        let small_linux = {
            let admission = admission.clone();
            tokio::spawn(async move { admission.admit(linux(1024), later(10_000)).await })
        };
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(!small_linux.is_finished());

        big_linux.abort();
        let _ = big_linux.await;

        let small = tokio::time::timeout(Duration::from_secs(2), small_linux)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(admission.usage().memory_mib, 5120);
        assert!(!mac_waiter.is_finished());

        drop(held_macos);
        let granted_mac = tokio::time::timeout(Duration::from_secs(2), mac_waiter)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        drop((small, granted_mac));
    }

    #[test]
    fn limits_arrive_and_grant_match_early_exit_fairness() {
        let lim = Limits {
            max_running: 4,
            macos_max: 1,
            budget_mib: Some(8192),
        };
        let usage = Usage {
            running: 1,
            macos: 1,
            memory_mib: 4096,
        };
        let queue = [macos(1024), linux(1024), linux(6144), linux(512)];
        assert!(limits::arrive(lim, usage, &[macos(1024)], linux(1024)).is_some());
        assert!(limits::arrive(lim, usage, &[macos(1024)], macos(1024)).is_none());
        assert!(limits::arrive(lim, usage, &queue, linux(512)).is_none());

        let (after, granted) = limits::grant(lim, usage, &queue);
        assert_eq!(granted, vec![false, true, false, false]);
        assert_eq!(
            after,
            Usage {
                running: 2,
                macos: 1,
                memory_mib: 5120,
            }
        );
    }

    #[tokio::test]
    async fn cancelling_many_waiters_clears_and_reuses_the_queue_cleanly() {
        let admission = Admission::new(1, 1, None);
        let held = admission.try_admit(linux(512)).unwrap();
        let mut waiting = Vec::new();
        for _ in 0..200 {
            let admission = admission.clone();
            let mut fut = Box::pin(async move { admission.admit(linux(512), later(10_000)).await });
            let _ = tokio::time::timeout(Duration::ZERO, &mut fut).await;
            waiting.push(fut);
        }
        // Cancel odd-indexed waiters out of order, then the rest
        for idx in (0..waiting.len()).rev().step_by(2) {
            drop(waiting.swap_remove(idx));
        }
        drop(waiting);
        {
            let ledger = admission.ledger();
            assert!(ledger.queue.is_empty());
        }
        drop(held);
        assert_eq!(admission.usage().running, 0);
        assert!(admission.try_admit(linux(512)).is_ok());
    }
}
