//! Persistent snapshot threads.
//!
//! A snapshot pass ran on threads started for the pass and ended with it:
//! 15 threads, 20 passes a second, per server. A gateway with eight UDP fronts
//! started and tore down 2,400 threads a second, each with its own stack
//! mapping, while the machine was full. `Pool` keeps its threads: a pass hands
//! them one job, runs it on the calling thread as well, and returns when every
//! thread is done with it.

use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};

/// The job of one round. The pointer is only used between `run` handing it
/// out and every thread reporting back, while `run` keeps the closure alive.
#[derive(Clone, Copy)]
struct Job(*const (dyn Fn() + Sync));

// SAFETY: the closure is `Sync`, and `run` does not return (or unwind) before
// every thread has stopped using the pointer.
unsafe impl Send for Job {}

#[derive(Default)]
struct State {
    round: u64,
    job: Option<Job>,
    /// Threads that have not finished the current round.
    running: usize,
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

    /// Run `work` on every helper and on the calling thread at once, and
    /// return when all of them have finished it. Panics if a helper panicked.
    pub fn run(&self, work: &(dyn Fn() + Sync)) {
        if self.threads.is_empty() {
            work();
            return;
        }
        // SAFETY: only the lifetime is erased. `Wait` below blocks until every
        // helper has finished this round, also when `work` panics here, so no
        // helper uses the pointer after this function returns.
        let job = Job(unsafe {
            std::mem::transmute::<&(dyn Fn() + Sync), &'static (dyn Fn() + Sync)>(work)
        });
        {
            let mut state = self.shared.lock();
            state.job = Some(job);
            state.round = state.round.wrapping_add(1);
            state.running = self.threads.len();
            state.panicked = false;
        }
        self.shared.wake.notify_all();

        struct Wait<'a>(&'a Shared);
        impl Drop for Wait<'_> {
            fn drop(&mut self) {
                let mut state = self.0.lock();
                while state.running > 0 {
                    state = self
                        .0
                        .idle
                        .wait(state)
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                }
                state.job = None;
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
            state.job
        };
        let ok = match job {
            // SAFETY: see `Job`: `run` waits for this round to finish.
            Some(job) => catch_unwind(AssertUnwindSafe(|| unsafe { (*job.0)() })).is_ok(),
            None => true,
        };
        let mut state = shared.lock();
        if !ok {
            state.panicked = true;
        }
        state.running -= 1;
        if state.running == 0 {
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

    #[test]
    fn every_thread_runs_every_round() {
        let pool = Pool::new(3, "test-pool");
        let count = AtomicUsize::new(0);
        for round in 1..=50 {
            pool.run(&|| {
                count.fetch_add(1, Ordering::Relaxed);
            });
            // The caller and three helpers, all finished when run returns.
            assert_eq!(count.load(Ordering::Relaxed), round * 4);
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
        let caller = thread::current().id();
        let result = catch_unwind(AssertUnwindSafe(|| {
            pool.run(&|| {
                if thread::current().id() != caller {
                    panic!("helper fails");
                }
            })
        }));
        assert!(result.is_err());
        let count = AtomicUsize::new(0);
        pool.run(&|| {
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
