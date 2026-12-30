//! The server's receive thread.
//!
//! The packet loop also builds snapshots, ticks the world and answers joins.
//! While it did the receiving as well, everything that arrived during a
//! snapshot pass waited in the kernel's socket buffer, and what did not fit
//! was lost without a trace: joins, inputs and confirmations alike. Linux
//! gives a process 208 KB of buffer by default (`net.core.rmem_max`), a few
//! hundred packets. This thread empties the socket all the time into a queue
//! of our own, which is larger and counts what it has to refuse.

use std::io::ErrorKind;
use std::net::{SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use crossbeam_channel::{Receiver, TrySendError};

/// Packets waiting for the packet loop: 200 ms at 8,000 players and 20 inputs
/// a second each.
const QUEUE: usize = 32_768;
/// Between two looks at an empty socket: while packets come, when it is quiet,
/// and when nobody has been there for a while.
const BUSY_WAIT: Duration = Duration::from_micros(200);
const QUIET_WAIT: Duration = Duration::from_millis(1);
const EMPTY_WAIT: Duration = Duration::from_millis(5);

fn wait_after(quiet: Duration) -> Duration {
    match quiet.as_secs() {
        0 => BUSY_WAIT,
        1..=9 => QUIET_WAIT,
        _ => EMPTY_WAIT,
    }
}

pub struct Packet {
    pub data: Vec<u8>,
    pub from: SocketAddr,
}

#[derive(Default)]
struct Shared {
    stop: AtomicBool,
    dropped: AtomicU64,
    errors: AtomicU64,
    peak: AtomicUsize,
    calls: AtomicU64,
    datagrams: AtomicU64,
}

pub struct Inbox {
    queue: Receiver<Packet>,
    shared: Arc<Shared>,
    thread: Option<JoinHandle<()>>,
}

/// Datagrams per `recvmmsg`: one call empties a burst instead of one call
/// each (at 30,000 players a front takes over 100,000 datagrams a second).
#[cfg(target_os = "linux")]
const RECV_BATCH: usize = 64;

/// The Linux receive loop: `recvmmsg` up to `RECV_BATCH` at a time.
#[cfg(target_os = "linux")]
fn receive_many(
    socket: &UdpSocket,
    max_len: usize,
    tx: &crossbeam_channel::Sender<Packet>,
    state: &Shared,
) {
    let mut bufs = vec![vec![0u8; max_len + 64]; RECV_BATCH];
    let mut got = Vec::with_capacity(RECV_BATCH);
    let mut last_packet = Instant::now();
    while !state.stop.load(Ordering::Relaxed) {
        match crate::sendbatch::recv_many(socket, &mut bufs, &mut got) {
            Ok(0) => {
                thread::sleep(wait_after(last_packet.elapsed()));
            }
            Ok(count) => {
                last_packet = Instant::now();
                state.calls.fetch_add(1, Ordering::Relaxed);
                state.datagrams.fetch_add(count as u64, Ordering::Relaxed);
                for (index, (len, from)) in got.iter().enumerate() {
                    let packet = Packet {
                        data: bufs[index][..*len].to_vec(),
                        from: *from,
                    };
                    match tx.try_send(packet) {
                        Ok(()) => {
                            state.peak.fetch_max(tx.len(), Ordering::Relaxed);
                        }
                        Err(TrySendError::Full(_)) => {
                            state.dropped.fetch_add(1, Ordering::Relaxed);
                        }
                        Err(TrySendError::Disconnected(_)) => return,
                    }
                }
                // Read again at once: a burst is usually longer than one call.
            }
            Err(error)
                if error.kind() == ErrorKind::ConnectionReset
                    || error.kind() == ErrorKind::ConnectionAborted => {}
            Err(_) => {
                state.errors.fetch_add(1, Ordering::Relaxed);
                thread::sleep(QUIET_WAIT);
            }
        }
    }
}

/// The receive loop elsewhere: one `recv_from` per datagram.
#[cfg(not(target_os = "linux"))]
fn receive_each(
    socket: &UdpSocket,
    max_len: usize,
    tx: &crossbeam_channel::Sender<Packet>,
    state: &Shared,
) {
    let mut buf = vec![0u8; max_len + 64];
    let mut last_packet = Instant::now();
    while !state.stop.load(Ordering::Relaxed) {
        match socket.recv_from(&mut buf) {
            Ok((len, from)) => {
                last_packet = Instant::now();
                let packet = Packet {
                    data: buf[..len].to_vec(),
                    from,
                };
                match tx.try_send(packet) {
                    Ok(()) => {
                        state.peak.fetch_max(tx.len(), Ordering::Relaxed);
                    }
                    Err(TrySendError::Full(_)) => {
                        state.dropped.fetch_add(1, Ordering::Relaxed);
                    }
                    Err(TrySendError::Disconnected(_)) => return,
                }
            }
            Err(error) if error.kind() == ErrorKind::WouldBlock => {
                thread::sleep(wait_after(last_packet.elapsed()));
            }
            // Windows reports an earlier send to a closed port here.
            Err(error)
                if error.kind() == ErrorKind::ConnectionReset
                    || error.kind() == ErrorKind::ConnectionAborted => {}
            Err(_) => {
                state.errors.fetch_add(1, Ordering::Relaxed);
                thread::sleep(QUIET_WAIT);
            }
        }
    }
}

impl Inbox {
    /// `max_len` is the longest datagram the server accepts; a longer one is
    /// passed on cut short and fails its checks.
    pub fn start(socket: &UdpSocket, max_len: usize) -> Result<Self> {
        let socket = socket.try_clone().context("share the socket")?;
        Self::with_capacity(socket, max_len, QUEUE)
    }

    fn with_capacity(socket: UdpSocket, max_len: usize, capacity: usize) -> Result<Self> {
        let (tx, queue) = crossbeam_channel::bounded::<Packet>(capacity);
        let shared = Arc::new(Shared::default());
        let state = shared.clone();
        let thread = thread::Builder::new()
            .name("pnet-receive".into())
            .spawn(move || {
                #[cfg(target_os = "linux")]
                receive_many(&socket, max_len, &tx, &state);
                #[cfg(not(target_os = "linux"))]
                receive_each(&socket, max_len, &tx, &state);
            })
            .context("start the receive thread")?;
        Ok(Self {
            queue,
            shared,
            thread: Some(thread),
        })
    }

    /// `recvmmsg` calls that returned datagrams, and how many they returned.
    pub fn batches(&self) -> (u64, u64) {
        (
            self.shared.calls.load(Ordering::Relaxed),
            self.shared.datagrams.load(Ordering::Relaxed),
        )
    }

    pub fn waiting(&self) -> usize {
        self.queue.len()
    }

    pub fn next(&self) -> Option<Packet> {
        self.queue.try_recv().ok()
    }

    /// Packets refused because the packet loop was too far behind.
    pub fn dropped(&self) -> u64 {
        self.shared.dropped.load(Ordering::Relaxed)
    }

    pub fn errors(&self) -> u64 {
        self.shared.errors.load(Ordering::Relaxed)
    }

    /// Most packets that ever waited at once.
    pub fn peak(&self) -> usize {
        self.shared.peak.load(Ordering::Relaxed)
    }
}

impl Drop for Inbox {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_empty_socket_is_looked_at_less_and_less() {
        let ms = Duration::from_millis;
        assert_eq!(wait_after(ms(0)), BUSY_WAIT);
        assert_eq!(wait_after(ms(999)), BUSY_WAIT);
        assert_eq!(wait_after(ms(1_000)), QUIET_WAIT);
        assert_eq!(wait_after(ms(9_999)), QUIET_WAIT);
        assert_eq!(wait_after(ms(10_000)), EMPTY_WAIT);
        // Whoever comes then waits no longer than a frame.
        assert!(EMPTY_WAIT < ms(16));
    }

    fn wait_for(done: impl Fn() -> bool) -> bool {
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(5) {
            if done() {
                return true;
            }
            thread::sleep(Duration::from_millis(1));
        }
        false
    }

    #[test]
    fn packets_arrive_in_order_and_the_overflow_is_counted() {
        let server = UdpSocket::bind("127.0.0.1:0").unwrap();
        server.set_nonblocking(true).unwrap();
        let address = server.local_addr().unwrap();
        let inbox = Inbox::with_capacity(server, 64, 4).unwrap();
        let client = UdpSocket::bind("127.0.0.1:0").unwrap();
        for number in 0..10u8 {
            client.send_to(&[number; 3], address).unwrap();
        }
        assert!(wait_for(|| inbox.dropped() == 6), "{}", inbox.dropped());
        assert_eq!(inbox.peak(), 4);
        for number in 0..4u8 {
            let packet = inbox.next().unwrap();
            assert_eq!(packet.data, [number; 3]);
            assert_eq!(packet.from, client.local_addr().unwrap());
        }
        assert!(inbox.next().is_none());
        // Room again: the next one gets through.
        client.send_to(b"later", address).unwrap();
        assert!(wait_for(|| !inbox.queue.is_empty()));
        assert_eq!(inbox.next().unwrap().data, b"later");
        assert_eq!(inbox.errors(), 0);
    }
}
