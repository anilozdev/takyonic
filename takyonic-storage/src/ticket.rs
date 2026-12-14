//! First-come, first-served lock used to serialize commit batches.
//!
//! `std::sync::Mutex` makes no fairness guarantee: a thread that just released
//! it can immediately re-acquire it while longer-waiting threads stay parked.
//! With many committers queued behind the commit pipeline that starves some of
//! them for tens of milliseconds even though each batch takes well under a
//! millisecond. A ticket lock hands the critical section over in strict
//! arrival order, so waiting time is bounded by the number of batches ahead.
//!
//! Each waiter parks on the condvar for its own ticket. Releasing the lock
//! wakes that slot instead of every thread queued behind it, which keeps the
//! handoff FIFO without a thundering herd on every commit.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Condvar, Mutex, PoisonError};

/// Distinct condvars. Waiters more than this many tickets apart share a slot
/// and are both woken; the one whose ticket is not being served waits again.
const SLOTS: usize = 64;

/// A fair (FIFO) mutual-exclusion lock without protected data.
pub(crate) struct TicketLock {
    /// Next ticket to hand out.
    next: AtomicU64,
    /// Ticket currently allowed to run.
    serving: AtomicU64,
    /// Serializes the slow path with the unlocker's notification so a waiter
    /// that observed a stale `serving` cannot sleep through its turn.
    mutex: Mutex<()>,
    slots: [Condvar; SLOTS],
}

/// Releases the lock to the next ticket holder on drop.
pub(crate) struct TicketGuard<'a> {
    lock: &'a TicketLock,
}

impl Default for TicketLock {
    fn default() -> Self {
        Self {
            next: AtomicU64::new(0),
            serving: AtomicU64::new(0),
            mutex: Mutex::new(()),
            slots: std::array::from_fn(|_| Condvar::new()),
        }
    }
}

impl TicketLock {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// Blocks until every earlier caller has released the lock.
    pub(crate) fn lock(&self) -> TicketGuard<'_> {
        let ticket = self.next.fetch_add(1, Ordering::Relaxed);
        if self.serving.load(Ordering::Acquire) != ticket {
            let mut guard = self.mutex.lock().unwrap_or_else(PoisonError::into_inner);
            while self.serving.load(Ordering::Acquire) != ticket {
                guard = self.slots[slot(ticket)]
                    .wait(guard)
                    .unwrap_or_else(PoisonError::into_inner);
            }
        }
        TicketGuard { lock: self }
    }
}

fn slot(ticket: u64) -> usize {
    (ticket % SLOTS as u64) as usize
}

impl Drop for TicketGuard<'_> {
    fn drop(&mut self) {
        let next = self.lock.serving.fetch_add(1, Ordering::Release) + 1;
        // The mutex publish pairs with the slow path: a waiter that already
        // decided to sleep either has not entered `wait` yet (and will
        // re-check `serving` after we release this mutex) or is inside `wait`
        // and gets this notification.
        let _guard = self
            .lock
            .mutex
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        self.lock.slots[slot(next)].notify_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc::{self, RecvTimeoutError};
    use std::sync::{Arc, Mutex};
    use std::thread;
    use std::time::Duration;

    #[test]
    fn grants_the_lock_in_arrival_order() {
        let lock = Arc::new(TicketLock::new());
        let order = Arc::new(Mutex::new(Vec::new()));
        let first = lock.lock();
        let mut handles = Vec::new();
        for index in 0..6_u64 {
            let thread_lock = Arc::clone(&lock);
            let thread_order = Arc::clone(&order);
            handles.push(thread::spawn(move || {
                let _guard = thread_lock.lock();
                thread_order
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .push(index);
            }));
            // Ticket 0 belongs to `first`; wait until this thread has taken its
            // ticket so the arrival order is known.
            while lock.next.load(Ordering::Acquire) < index + 2 {
                thread::sleep(Duration::from_millis(1));
            }
        }
        drop(first);
        for handle in handles {
            assert!(handle.join().is_ok());
        }
        let order = order.lock().unwrap_or_else(PoisonError::into_inner);
        assert_eq!(*order, vec![0, 1, 2, 3, 4, 5]);
    }

    #[test]
    fn handoff_preserves_fifo_when_waiters_share_slots() {
        // More waiters than condvar slots forces two tickets onto one slot.
        // A handoff that signals only one arbitrary waiter deadlocks here.
        let (done_tx, done_rx) = mpsc::channel();
        thread::spawn(move || {
            let lock = Arc::new(TicketLock::new());
            let order = Arc::new(Mutex::new(Vec::new()));
            let held = lock.lock();
            let mut handles = Vec::new();
            for index in 0..80_u64 {
                let thread_lock = Arc::clone(&lock);
                let thread_order = Arc::clone(&order);
                handles.push(thread::spawn(move || {
                    let _guard = thread_lock.lock();
                    thread_order
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .push(index);
                }));
                while lock.next.load(Ordering::Acquire) < index + 2 {
                    thread::yield_now();
                }
            }
            drop(held);
            for handle in handles {
                assert!(handle.join().is_ok());
            }
            let order = order.lock().unwrap_or_else(PoisonError::into_inner).clone();
            let _ = done_tx.send(order);
        });
        let order = match done_rx.recv_timeout(Duration::from_secs(20)) {
            Ok(order) => order,
            Err(RecvTimeoutError::Timeout) => panic!("ticket handoff deadlocked"),
            Err(RecvTimeoutError::Disconnected) => panic!("fifo handoff test panicked"),
        };
        assert_eq!(order, (0..80).collect::<Vec<_>>());
    }

    #[test]
    fn direct_handoff_keeps_the_critical_section_exclusive() {
        let lock = Arc::new(TicketLock::new());
        let inside = Arc::new(AtomicU64::new(0));
        let mut handles = Vec::new();
        for _ in 0..16 {
            let thread_lock = Arc::clone(&lock);
            let thread_inside = Arc::clone(&inside);
            handles.push(thread::spawn(move || {
                for _ in 0..80 {
                    let _guard = thread_lock.lock();
                    let holders = thread_inside.fetch_add(1, Ordering::AcqRel);
                    assert_eq!(holders, 0, "two holders overlapped");
                    thread::yield_now();
                    let holders = thread_inside.fetch_sub(1, Ordering::AcqRel);
                    assert_eq!(holders, 1, "holder count drifted");
                }
            }));
        }
        for handle in handles {
            assert!(handle.join().is_ok());
        }
    }
}
