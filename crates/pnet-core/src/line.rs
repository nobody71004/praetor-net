//! Where the server's status lines go.
//!
//! `println!` blocks when nobody reads the pipe fast enough. On a busy machine
//! journald did not, and a gateway with 30,000 players stood still until its
//! own log lines were gone (load test of 22 December 2026). The program can
//! put a writer here that never makes the packet loop wait.

use std::sync::OnceLock;

type Sink = Box<dyn Fn(String) + Send + Sync>;

static SINK: OnceLock<Sink> = OnceLock::new();

/// Send every status line to `sink` from now on. The first call wins.
pub fn set_sink(sink: impl Fn(String) + Send + Sync + 'static) {
    let _ = SINK.set(Box::new(sink));
}

/// One line for whoever watches the server.
pub fn status(line: String) {
    match SINK.get() {
        Some(sink) => sink(line),
        None => println!("{line}"),
    }
}
