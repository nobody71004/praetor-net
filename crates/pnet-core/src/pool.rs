//! Persistent snapshot threads.
//!
//! A snapshot pass ran on threads started for the pass and ended with it:
//! 15 threads, 20 passes a second, per server. A gateway with eight UDP fronts
//! started and tore down 2,400 threads a second, each with its own stack
//! mapping, while the machine was full. `Pool` keeps its threads: a pass hands
//! them one job and runs it on the calling thread as well.
//!
//! A pass is over when the caller has nothing left to do and those who helped
//! are done. It does not wait for a thread that the system has not let run
//! yet. Until 0.3 it did: on a machine with more to do than processors every
//! pass took as long as the last of its threads needed to wake up, some 100 ms,
//! however little there was to send, and 60,000 players got one snapshot in
//! two seconds instead of five a second (24 December 2026).

use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};

/// The job of one round. A thread takes the pointer under the lock while the
/// round is open and counts as inside until it is done; `run` closes the round
/// and keeps the closure alive until nobody is inside.
#[derive(Clone, Copy)]
struct Job(*const (dyn Fn() + Sync));

// SAFETY: the closure is `Sync`, and `run` does not return (or unwind) before
// every thread that took the pointer has stopped using it.
unsafe impl Send for Job {}

#[derive(Default)]
struct State {
    round: u64,
    /// While the round is open.
    job: Option<Job>,
    /// Threads that took this round's job and have not finished it.
    inside: usize,
    panicked: bool,
    stop: bool,
}

struct Shared {
    state: Mutex<State>,
    wake: Condvar,
    idle: Condvar,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

pub struct Pool {
    shared: Arc<Shared>,
    threads: Vec<JoinHandle<()>>,
}

impl Pool {
    /// `helpers` threads besides the caller, named `name`.
    pub fn new(helpers: usize, name: &str) -> Self {
        let shared = Arc::new(Shared {
            state: Mutex::new(State::default()),
            wake: Condvar::new(),
            idle: Condvar::new(),
        });
        let threads = (0..helpers)
            .filter_map(|_| {
                let shared = shared.clone();
                thread::Builder::new()
                    .name(name.to_string())
                    .spawn(move || helper(&shared))
                    .ok()
            })
            .collect();
        Self { shared, threads }
    }

    /// Run `work` on the calling thread, and at the same time on every helper
    /// that comes before the caller is done with it. `work` takes its tasks
    /// from a common list, so whoever comes too late has missed nothing.
    /// Returns when all who began have finished. Panics if a helper panicked.
    pub fn run(&self, work: &(dyn Fn() + Sync)) {
        if self.threads.is_empty() {
            work();
            return;
        }
        // SAFETY: only the lifetime is erased. `Wait` below closes the round and
        // blocks until every helper inside has finished, also when `work` panics
        // here, so no helper uses the pointer after this function returns.
        let job = Job(unsafe {
            std::mem::transmute::<&(dyn Fn() + Sync), &'static (dyn Fn() + Sync)>(work)
        });
        {
            let mut state = self.shared.lock();
            state.job = Some(job);
            state.round = state.round.wrapping_add(1);
            state.panicked = false;
        }
        self.shared.wake.notify_all();

        struct Wait<'a>(&'a Shared);
        impl Drop for Wait<'_> {
            fn drop(&mut self) {
                let mut state = self.0.lock();
                state.job = None;
                while state.inside > 0 {
                    state = self
                        .0
                        .idle
                        .wait(state)
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                }
            }
        }
        let wait = Wait(&self.shared);
        work();
        drop(wait);
        if self.shared.lock().panicked {
            panic!("a snapshot thread panicked");
        }
    }
}

fn helper(shared: &Shared) {
    let mut seen = 0u64;
    loop {
        let job = {
            let mut state = shared.lock();
            while state.round == seen && !state.stop {
                state = shared
                    .wake
                    .wait(state)
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
            }
            if state.stop {
                return;
            }
            seen = state.round;
            // Too late for this one.
            let Some(job) = state.job else {
                continue;
            };
            state.inside += 1;
            job
        };
        // SAFETY: see `Job`: `run` waits for everybody inside.
        let ok = catch_unwind(AssertUnwindSafe(|| unsafe { (*job.0)() })).is_ok();
        let mut state = shared.lock();
        if !ok {
            state.panicked = true;
        }
        state.inside -= 1;
        if state.inside == 0 {
            shared.idle.notify_all();
        }
    }
}

impl Drop for Pool {
    fn drop(&mut self) {
        self.shared.lock().stop = true;
        self.shared.wake.notify_all();
        for thread in self.threads.drain(..) {
            let _ = thread.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// Runs `work` where the caller waits until all four threads are in.
    fn all_in(pool: &Pool, work: &(dyn Fn(bool) + Sync)) {
        let caller = thread::current().id();
        let inside = AtomicUsize::new(0);
        pool.run(&|| {
            inside.fetch_add(1, Ordering::SeqCst);
            while inside.load(Ordering::SeqCst) < pool.threads.len() + 1 {
                thread::yield_now();
            }
            work(thread::current().id() == caller);
        });
    }

    #[test]
    fn every_thread_helps_when_there_is_enough_to_do() {
        let pool = Pool::new(3, "test-pool");
        let count = AtomicUsize::new(0);
        for round in 1..=50 {
            all_in(&pool, &|_| {
                count.fetch_add(1, Ordering::Relaxed);
            });
            // The caller and three helpers, all finished when run returns.
            assert_eq!(count.load(Ordering::Relaxed), round * 4);
        }
    }

    /// The machine has no time for the helpers: the pass is as long as its work.
    #[test]
    fn nobody_waits_for_a_helper_that_has_not_come() {
        let pool = Pool::new(2, "test-pool");
        let shared = pool.shared.clone();
        let caller = thread::current().id();
        for _ in 0..2_000 {
            let late = AtomicUsize::new(0);
            pool.run(&|| {
                if thread::current().id() != caller {
                    late.fetch_add(1, Ordering::SeqCst);
                    thread::sleep(std::time::Duration::from_micros(50));
                    late.fetch_sub(1, Ordering::SeqCst);
                }
            });
            // Whoever came is done; whoever did not come does not come any more.
            assert_eq!(late.load(Ordering::SeqCst), 0);
            let state = shared.lock();
            assert!(state.inside == 0 && state.job.is_none());
        }
    }

    #[test]
    fn work_is_shared_out() {
        let pool = Pool::new(2, "test-pool");
        let items = Mutex::new((0..1000).collect::<Vec<u32>>());
        let sum = AtomicUsize::new(0);
        pool.run(&|| loop {
            let Some(item) = items.lock().unwrap().pop() else {
                return;
            };
            sum.fetch_add(item as usize, Ordering::Relaxed);
        });
        assert_eq!(sum.load(Ordering::Relaxed), 999 * 1000 / 2);
    }

    #[test]
    fn a_helper_panic_reaches_the_caller_and_the_pool_survives() {
        let pool = Pool::new(2, "test-pool");
        let result = catch_unwind(AssertUnwindSafe(|| {
            all_in(&pool, &|caller| assert!(caller, "helper fails"));
        }));
        assert!(result.is_err());
        let count = AtomicUsize::new(0);
        all_in(&pool, &|_| {
            count.fetch_add(1, Ordering::Relaxed);
        });
        assert_eq!(count.load(Ordering::Relaxed), 3);
    }

    #[test]
    fn no_helpers_runs_on_the_caller() {
        let pool = Pool::new(0, "test-pool");
        let count = AtomicUsize::new(0);
        pool.run(&|| {
            count.fetch_add(1, Ordering::Relaxed);
        });
        assert_eq!(count.load(Ordering::Relaxed), 1);
    }
}
