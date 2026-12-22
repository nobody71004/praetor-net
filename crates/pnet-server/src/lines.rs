//! The log and the status lines, written by a thread of their own.
//!
//! No game or packet loop may wait for the terminal, a file or journald: a
//! gateway that did stood still for seconds when 30,000 players joined at once
//! on a busy machine. Lines wait in a bounded queue. When it is full the new
//! ones are dropped, and a line says how many.

use std::collections::VecDeque;
use std::io::Write;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use crossbeam_channel::{bounded, Receiver, Sender};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use tracing_subscriber::fmt::MakeWriter;

/// About ten seconds of a very talkative server.
const QUEUE: usize = 16 * 1024;

/// Lines kept for the Owners page.
const KEEP: usize = 4_000;
/// A longer line is cut there; the whole one is in the log itself.
const KEEP_CHARS: usize = 1_200;

/// One line of the log, as the Owners page shows it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LogLine {
    /// Counts up from 1 since the process started.
    pub id: u64,
    pub at: String,
    pub level: String,
    /// The part of the server that wrote it.
    pub from: String,
    pub text: String,
}

struct Recent {
    next: u64,
    lines: VecDeque<LogLine>,
}

static RECENT: Mutex<Recent> = Mutex::new(Recent { next: 1, lines: VecDeque::new() });

/// The newest lines after `after`, oldest first, at most `limit`.
pub fn since(after: u64, limit: usize) -> Vec<LogLine> {
    let recent = RECENT.lock();
    let mut lines: Vec<LogLine> = recent.lines.iter().rev().take_while(|line| line.id > after).take(limit).cloned().collect();
    lines.reverse();
    lines
}

fn keep(text: &str) {
    // `2026-12-22T19:38:13.723137Z  WARN pnet_core::server: message`
    let text = text.trim_end();
    if text.is_empty() {
        return;
    }
    let (at, rest) = text.split_once(' ').unwrap_or(("", text));
    let (at, level, rest) = match rest.trim_start().split_once(' ') {
        Some((level @ ("ERROR" | "WARN" | "INFO" | "DEBUG" | "TRACE"), rest)) if at.contains('T') => (at, level, rest),
        _ => ("", "INFO", text),
    };
    let (from, message) = rest.split_once(": ").filter(|(from, _)| !from.contains(' ')).unwrap_or(("", rest));
    let mut recent = RECENT.lock();
    let id = recent.next;
    recent.next += 1;
    recent.lines.push_back(LogLine {
        id,
        at: at.into(),
        level: level.into(),
        from: from.into(),
        text: message.chars().take(KEEP_CHARS).collect(),
    });
    if recent.lines.len() > KEEP {
        recent.lines.pop_front();
    }
}

enum Item {
    Text(Vec<u8>),
    /// A line of the log: also for the Owners page.
    Log(Vec<u8>),
    Flush(Sender<()>),
}

#[derive(Clone)]
pub struct Lines {
    queue: Sender<Item>,
    dropped: Arc<AtomicU64>,
}

static LINES: OnceLock<Lines> = OnceLock::new();

impl Lines {
    fn start(out: impl Write + Send + 'static, capacity: usize) -> Self {
        let (queue, waiting) = bounded(capacity);
        let dropped = Arc::new(AtomicU64::new(0));
        let lost = dropped.clone();
        let _ = std::thread::Builder::new()
            .name("log-writer".into())
            .spawn(move || write_lines(out, &waiting, &lost));
        Self { queue, dropped }
    }

    fn send(&self, text: Vec<u8>) {
        self.queue_item(Item::Text(text));
    }

    fn queue_item(&self, item: Item) {
        if self.queue.try_send(item).is_err() {
            self.dropped.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Wait until what is queued now has been written, but not for ever.
    fn flush(&self) {
        let (done, wait) = bounded(1);
        if self.queue.send_timeout(Item::Flush(done), Duration::from_secs(1)).is_ok() {
            let _ = wait.recv_timeout(Duration::from_secs(2));
        }
    }
}

fn write_lines(mut out: impl Write, waiting: &Receiver<Item>, lost: &AtomicU64) {
    while let Ok(first) = waiting.recv() {
        let mut next = Some(first);
        while let Some(item) = next {
            match item {
                Item::Text(text) => {
                    let _ = out.write_all(&text);
                }
                Item::Log(text) => {
                    keep(&String::from_utf8_lossy(&text));
                    let _ = out.write_all(&text);
                }
                Item::Flush(done) => {
                    let _ = out.flush();
                    let _ = done.send(());
                }
            }
            next = waiting.try_recv().ok();
        }
        let dropped = lost.swap(0, Ordering::Relaxed);
        if dropped > 0 {
            let _ = writeln!(
                out,
                "log-writer: {dropped} lines were left out; whoever reads this log is slower than the server writes it"
            );
        }
        let _ = out.flush();
    }
}

/// `tracing_subscriber` asks for a writer per event and writes the event at once.
pub struct Event<'a>(&'a Lines);

impl Write for Event<'_> {
    fn write(&mut self, text: &[u8]) -> std::io::Result<usize> {
        self.0.queue_item(Item::Log(text.to_vec()));
        Ok(text.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> MakeWriter<'a> for Lines {
    type Writer = Event<'a>;

    fn make_writer(&'a self) -> Event<'a> {
        Event(self)
    }
}

/// Start the writer: the log and the status lines go to standard output through it.
pub fn start() -> Lines {
    let lines = LINES.get_or_init(|| Lines::start(std::io::stdout(), QUEUE)).clone();
    let status = lines.clone();
    pnet_core::line::set_sink(move |mut line| {
        line.push('\n');
        status.send(line.into_bytes());
    });
    lines
}

/// Before the process ends: write what still waits.
pub fn finish() {
    if let Some(lines) = LINES.get() {
        lines.flush();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    use std::time::Instant;

    #[derive(Clone, Default)]
    struct Slow {
        text: Arc<Mutex<Vec<u8>>>,
        wait: Duration,
    }

    impl Write for Slow {
        fn write(&mut self, text: &[u8]) -> std::io::Result<usize> {
            std::thread::sleep(self.wait);
            self.text.lock().unwrap().extend_from_slice(text);
            Ok(text.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn a_slow_reader_never_makes_the_server_wait() {
        let out = Slow { wait: Duration::from_millis(20), ..Slow::default() };
        let lines = Lines::start(out.clone(), 8);
        let started = Instant::now();
        for n in 0..1_000 {
            lines.send(format!("line {n}\n").into_bytes());
        }
        assert!(started.elapsed() < Duration::from_millis(500), "{:?}", started.elapsed());
        std::thread::sleep(Duration::from_millis(400));
        lines.flush();
        let text = String::from_utf8(out.text.lock().unwrap().clone()).unwrap();
        assert!(text.starts_with("line 0\n"), "{text}");
        assert!(text.contains("lines were left out"), "{text}");
    }

    #[test]
    fn the_last_lines_can_be_read_again() {
        let before = since(0, usize::MAX).last().map_or(0, |line| line.id);
        keep("2026-12-22T19:38:13.723137Z  WARN pnet_core::server: more packets: waiting=3\n");
        keep("log-writer: 5 lines were left out");
        keep("\n");
        let lines = since(before, 10);
        let line = lines.iter().find(|line| line.text.starts_with("more packets")).unwrap();
        assert_eq!((line.level.as_str(), line.from.as_str(), line.at.as_str()), ("WARN", "pnet_core::server", "2026-12-22T19:38:13.723137Z"));
        assert_eq!(line.text, "more packets: waiting=3");
        assert!(lines.iter().any(|line| line.from == "log-writer" && line.level == "INFO"));
        assert_eq!(since(line.id - 1, 1).len(), 1);
        for _ in 0..KEEP {
            keep("x");
        }
        assert!(since(0, usize::MAX).len() <= KEEP);
    }

    #[test]
    fn flush_waits_for_every_line() {
        let out = Slow::default();
        let lines = Lines::start(out.clone(), 1_000);
        for n in 0..500 {
            lines.send(format!("{n}\n").into_bytes());
        }
        lines.flush();
        let text = String::from_utf8(out.text.lock().unwrap().clone()).unwrap();
        assert_eq!(text.lines().count(), 500);
    }
}
