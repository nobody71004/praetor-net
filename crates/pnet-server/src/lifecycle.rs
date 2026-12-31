//! Shard lifecycle: running, restarting, stopped and started again.
//!
//! The loopback admin listener lives for the whole life of the process, so a
//! server owner can stop the shard (everyone is disconnected and the world is
//! saved) and start it again later without shell access. `pnet-server serve`
//! runs one supervisor loop: it builds the shard, runs it and waits for the
//! next command. A restart rebuilds the shard inside the same process.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use parking_lot::{Condvar, Mutex};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Command {
    None,
    Start,
    Restart,
    Stop,
    Exit,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    Starting,
    Running,
    Stopped,
}

impl State {
    pub fn as_str(self) -> &'static str {
        match self {
            State::Starting => "starting",
            State::Running => "running",
            State::Stopped => "stopped",
        }
    }
}

struct Inner {
    state: State,
    command: Command,
    /// The shutdown flag of the shard that is running now, if any.
    shutdown: Option<Arc<AtomicBool>>,
    /// How many shard runs have begun. Lets a restart wait for the next one.
    runs: u64,
    /// When the run of now began.
    since: Option<Instant>,
}

struct Lifecycle {
    inner: Mutex<Inner>,
    changed: Condvar,
}

impl Lifecycle {
    fn new() -> Self {
        Self {
            inner: Mutex::new(Inner {
                state: State::Stopped,
                command: Command::None,
                shutdown: None,
                runs: 0,
                since: None,
            }),
            changed: Condvar::new(),
        }
    }

    /// Called right before the shard's run loop starts. The flag is the one
    /// `Server` polls; setting it makes the run loop return.
    fn begin_run(&self, shutdown: Arc<AtomicBool>) {
        let mut inner = self.inner.lock();
        inner.state = State::Running;
        // An exit that arrives while the shard is being built is not lost:
        // the new run loop is told to stop at once and the supervisor exits
        // after this run.
        if inner.command == Command::Exit {
            shutdown.store(true, Ordering::SeqCst);
        } else {
            inner.command = Command::None;
        }
        inner.shutdown = Some(shutdown);
        inner.runs = inner.runs.wrapping_add(1);
        inner.since = Some(Instant::now());
        self.changed.notify_all();
    }

    /// The supervisor's shard run has ended and the world is saved. Returns
    /// true when it must build and run the shard again at once (a restart, or
    /// a start that arrived while the shard was stopped). On a stop this
    /// waits here, with the process and the admin listener still alive, for a
    /// start or an exit.
    fn finish_run(&self) -> bool {
        let mut inner = self.inner.lock();
        inner.shutdown = None;
        if inner.command == Command::Stop {
            inner.state = State::Stopped;
            inner.command = Command::None;
            self.changed.notify_all();
            while inner.command != Command::Start && inner.command != Command::Exit {
                self.changed.wait(&mut inner);
            }
        }
        match inner.command {
            Command::Restart | Command::Start => {
                inner.state = State::Starting;
                inner.command = Command::None;
                self.changed.notify_all();
                true
            }
            _ => {
                inner.state = State::Stopped;
                self.changed.notify_all();
                false
            }
        }
    }

    fn request_exit(&self) {
        let mut inner = self.inner.lock();
        inner.command = Command::Exit;
        if let Some(flag) = &inner.shutdown {
            flag.store(true, Ordering::SeqCst);
        }
        self.changed.notify_all();
    }

    fn ending(&self) -> bool {
        matches!(self.inner.lock().command, Command::Exit | Command::Restart | Command::Stop)
    }

    fn request_restart(&self) -> bool {
        let mut inner = self.inner.lock();
        if inner.state != State::Running || inner.command != Command::None {
            return false;
        }
        inner.command = Command::Restart;
        if let Some(flag) = &inner.shutdown {
            flag.store(true, Ordering::SeqCst);
        }
        self.changed.notify_all();
        true
    }

    fn request_stop(&self) -> bool {
        let mut inner = self.inner.lock();
        if inner.state != State::Running || inner.command != Command::None {
            return false;
        }
        inner.command = Command::Stop;
        if let Some(flag) = &inner.shutdown {
            flag.store(true, Ordering::SeqCst);
        }
        self.changed.notify_all();
        true
    }

    /// Start a stopped shard and wait until its run loop is up. Returns
    /// Ok(true) when this call started it, Ok(false) when it was already
    /// running, and Err when it did not come up within `timeout`.
    fn start(&self, timeout: Duration) -> Result<bool, &'static str> {
        let deadline = Instant::now() + timeout;
        let mut inner = self.inner.lock();
        if inner.state == State::Running && inner.command == Command::None {
            return Ok(false);
        }
        loop {
            match inner.state {
                State::Running if inner.command == Command::None => return Ok(true),
                // Stopped and waiting, or a stop/restart still finishing: the
                // supervisor picks the start up as soon as the state settles.
                State::Stopped | State::Starting | State::Running
                    if inner.command == Command::None =>
                {
                    inner.command = Command::Start;
                    self.changed.notify_all();
                }
                _ => {}
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err("the server is still starting");
            }
            if self.changed.wait_for(&mut inner, left).timed_out()
                && !(inner.state == State::Running && inner.command == Command::None)
            {
                return Err("the server is still starting");
            }
        }
    }

    /// Wait until a stop command has been carried out: the run loop returned,
    /// the world was saved and the state is Stopped.
    fn wait_stopped(&self, timeout: Duration) -> State {
        let deadline = Instant::now() + timeout;
        let mut inner = self.inner.lock();
        loop {
            if inner.state == State::Stopped {
                return State::Stopped;
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return inner.state;
            }
            if self.changed.wait_for(&mut inner, left).timed_out()
                && inner.state != State::Stopped
            {
                return inner.state;
            }
        }
    }

    fn runs(&self) -> u64 {
        self.inner.lock().runs
    }

    fn state(&self) -> State {
        self.inner.lock().state
    }

    /// Wait until a new shard run has begun after `before` (a restart) and its
    /// run loop is up.
    fn wait_new_run(&self, before: u64, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        let mut inner = self.inner.lock();
        loop {
            if inner.state == State::Running && inner.command == Command::None {
                return inner.runs != before;
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return false;
            }
            if self.changed.wait_for(&mut inner, left).timed_out() {
                return inner.runs != before
                    && inner.state == State::Running
                    && inner.command == Command::None;
            }
        }
    }
}

fn global() -> &'static Lifecycle {
    static GLOBAL: OnceLock<Lifecycle> = OnceLock::new();
    GLOBAL.get_or_init(Lifecycle::new)
}

pub fn begin_run(shutdown: Arc<AtomicBool>) {
    global().begin_run(shutdown);
}

pub fn finish_run() -> bool {
    global().finish_run()
}

pub fn request_exit() {
    global().request_exit();
}

/// Ends this process properly, with everything saved, as soon as its input ends: the program that started it closed the
/// pipe, or is gone. Windows has no other way to ask a process without a window to end.
pub fn exit_with_input() {
    let watching = std::thread::Builder::new().name("input".into()).spawn(|| {
        let _ = std::io::copy(&mut std::io::stdin().lock(), &mut std::io::sink());
        tracing::info!("the input ended: saving everything and ending");
        request_exit();
    });
    if let Err(error) = watching {
        tracing::warn!("--stop-with-input does not work: {error}");
    }
}

pub fn request_restart() -> bool {
    global().request_restart()
}

pub fn request_stop() -> bool {
    global().request_stop()
}

pub fn start(timeout: Duration) -> Result<bool, &'static str> {
    global().start(timeout)
}

pub fn wait_stopped(timeout: Duration) -> State {
    global().wait_stopped(timeout)
}

pub fn runs() -> u64 {
    global().runs()
}

/// How long the run of now has been going. Every restart begins at 0.
pub fn uptime() -> Duration {
    global().inner.lock().since.map(|since| since.elapsed()).unwrap_or_default()
}

pub fn state() -> State {
    global().state()
}

/// This run has been told to end. What breaks off now breaks off because of that, and is no reason for a warning.
pub fn ending() -> bool {
    global().ending()
}

pub fn wait_new_run(before: u64, timeout: Duration) -> bool {
    global().wait_new_run(before, timeout)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn running() -> (Lifecycle, Arc<AtomicBool>) {
        let life = Lifecycle::new();
        let flag = Arc::new(AtomicBool::new(false));
        life.begin_run(flag.clone());
        (life, flag)
    }

    #[test]
    fn restart_sets_the_shutdown_flag_and_the_next_run_ends_the_wait() {
        let (life, flag) = running();
        let before = life.runs();
        assert!(!life.ending());
        assert!(life.request_restart());
        assert!(life.ending());
        assert!(flag.load(Ordering::SeqCst));
        assert!(!life.request_restart(), "a second command waits for the first");
        assert!(life.finish_run(), "a restart runs the shard again at once");
        assert_eq!(life.state(), State::Starting);
        assert!(!life.wait_new_run(before, Duration::from_millis(10)));
        let flag = Arc::new(AtomicBool::new(false));
        life.begin_run(flag.clone());
        assert_eq!(life.state(), State::Running);
        assert!(!life.ending(), "a new run");
        assert!(life.wait_new_run(before, Duration::from_millis(50)));
    }

    #[test]
    fn stop_waits_for_a_start_and_run() {
        let life = Arc::new(Lifecycle::new());
        let flag = Arc::new(AtomicBool::new(false));
        life.begin_run(flag.clone());
        assert!(life.request_stop());
        assert!(flag.load(Ordering::SeqCst));
        let stopper = {
            let life = life.clone();
            std::thread::spawn(move || life.finish_run())
        };
        assert_eq!(life.wait_stopped(Duration::from_secs(2)), State::Stopped);
        assert!(!stopper.is_finished(), "a stopped shard stays down");
        let starter = {
            let life = life.clone();
            std::thread::spawn(move || life.start(Duration::from_secs(2)))
        };
        for _ in 0..200 {
            if life.inner.lock().command == Command::Start {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(stopper.join().expect("stop thread"), "a start runs the shard again");
        assert_eq!(life.state(), State::Starting);
        let flag = Arc::new(AtomicBool::new(false));
        life.begin_run(flag);
        assert_eq!(life.state(), State::Running);
        assert_eq!(starter.join().expect("start thread"), Ok(true));
    }

    #[test]
    fn exit_ends_the_supervisor_loop() {
        let (life, flag) = running();
        life.request_exit();
        assert!(flag.load(Ordering::SeqCst));
        assert!(!life.finish_run());
        assert_eq!(life.state(), State::Stopped);
        assert!(life.start(Duration::from_millis(20)).is_err());
    }

    #[test]
    fn start_on_a_running_shard_is_a_no_op() {
        let (life, _flag) = running();
        assert_eq!(life.start(Duration::from_millis(20)), Ok(false));
    }

    #[test]
    fn exit_while_the_shard_is_building_is_not_lost() {
        let (life, _flag) = running();
        assert!(life.request_restart());
        assert!(life.finish_run(), "a restart runs the shard again at once");
        life.request_exit();
        let flag = Arc::new(AtomicBool::new(false));
        life.begin_run(flag.clone());
        assert!(flag.load(Ordering::SeqCst), "the new run loop is told to stop");
        assert!(!life.finish_run(), "the supervisor exits after this run");
        assert_eq!(life.state(), State::Stopped);
    }
}
