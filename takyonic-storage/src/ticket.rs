//! First-come, first-served lock used to serialize commit batches.
//!
//! `std::sync::Mutex` makes no fairness guarantee: a thread that just released
//! it can immediately re-acquire it while longer-waiting threads stay parked.
//! With many committers queued behind the commit pipeline that starves some of
//! them for tens of milliseconds even though each batch takes well under a
//! millisecond. A ticket lock hands the critical section over in strict
//! arrival order, so waiting time is bounded by the number of batches ahead.

use std::sync::{Condvar, Mutex, MutexGuard, PoisonError};

#[derive(Default)]
struct Tickets {
    /// Next ticket to hand out.
    next: u64,
    /// Ticket currently allowed to run.
    serving: u64,
}

/// A fair (FIFO) mutual-exclusion lock without protected data.
#[derive(Default)]
pub(crate) struct TicketLock {
    tickets: Mutex<Tickets>,
    turn: Condvar,
}

/// Releases the lock to the next ticket holder on drop.
pub(crate) struct TicketGuard<'a> {
    lock: &'a TicketLock,
}

impl TicketLock {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// Blocks until every earlier caller has released the lock.
    pub(crate) fn lock(&self) -> TicketGuard<'_> {
        let mut tickets = self.state();
        let ticket = tickets.next;
        tickets.next += 1;
        while tickets.serving != ticket {
            tickets = self
                .turn
                .wait(tickets)
                .unwrap_or_else(PoisonError::into_inner);
        }
        drop(tickets);
        TicketGuard { lock: self }
    }

    /// The counters are always consistent, so a poisoned guard is still valid.
    fn state(&self) -> MutexGuard<'_, Tickets> {
        self.tickets.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl Drop for TicketGuard<'_> {
    fn drop(&mut self) {
        self.lock.state().serving += 1;
        self.lock.turn.notify_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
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
            while lock.state().next < index + 2 {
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
}
