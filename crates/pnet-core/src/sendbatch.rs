//! Datagrams sent many per system call.
//!
//! A snapshot pass sends one datagram to every session, 20 times a second. At
//! 30,000 players that is 600,000 `sendto` calls a second, and on a virtual
//! machine each call's entry and exit costs about as much as sealing the
//! packet. On Linux, `SendBatch` collects up to `SendBatch::SIZE` sealed
//! datagrams and hands them to the kernel in one `sendmmsg`. Elsewhere it
//! sends them one by one, as before.

#[cfg(target_os = "linux")]
use std::io;
use std::net::{SocketAddr, UdpSocket};

/// What one flush did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Flushed {
    /// Datagrams the kernel took.
    pub sent: u64,
    /// Datagrams it refused (full socket buffer, unreachable address).
    pub failed: u64,
    /// System calls made.
    pub calls: u64,
}

impl Flushed {
    pub fn add(&mut self, other: Flushed) {
        self.sent += other.sent;
        self.failed += other.failed;
        self.calls += other.calls;
    }
}

/// Sealed datagrams waiting for one system call.
#[derive(Default)]
pub struct SendBatch {
    data: Vec<u8>,
    /// (offset in `data`, length, destination) of each datagram.
    packets: Vec<(usize, usize, SocketAddr)>,
    /// Everything flushed since `take_totals`.
    totals: Flushed,
}

impl SendBatch {
    /// Datagrams per system call. 64 packets of a typical 600-byte snapshot
    /// are 38 KB, well inside a socket's send buffer.
    pub const SIZE: usize = 64;

    pub fn new() -> Self {
        Self {
            data: Vec::with_capacity(Self::SIZE * crate::packet::MAX_DATAGRAM),
            packets: Vec::with_capacity(Self::SIZE),
            totals: Flushed::default(),
        }
    }

    pub fn len(&self) -> usize {
        self.packets.len()
    }

    pub fn is_empty(&self) -> bool {
        self.packets.is_empty()
    }

    /// Queue a copy of `packet` for `addr`, flushing first when full.
    pub fn push(&mut self, socket: &UdpSocket, addr: SocketAddr, packet: &[u8]) {
        if self.packets.len() >= Self::SIZE {
            self.flush(socket);
        }
        let at = self.data.len();
        self.data.extend_from_slice(packet);
        self.packets.push((at, packet.len(), addr));
    }

    /// Send everything queued. Datagrams the kernel refuses are counted in
    /// `failed` and dropped, as a failed `send_to` was before.
    pub fn flush(&mut self, socket: &UdpSocket) -> Flushed {
        if self.packets.is_empty() {
            return Flushed::default();
        }
        let done = send_all(socket, &self.data, &self.packets);
        self.data.clear();
        self.packets.clear();
        self.totals.add(done);
        done
    }

    /// What every flush did since the last call.
    pub fn take_totals(&mut self) -> Flushed {
        std::mem::take(&mut self.totals)
    }
}

#[cfg(target_os = "linux")]
fn send_all(socket: &UdpSocket, data: &[u8], packets: &[(usize, usize, SocketAddr)]) -> Flushed {
    use std::os::fd::AsRawFd;

    let mut done = Flushed::default();
    let mut addrs: Vec<(libc::sockaddr_storage, libc::socklen_t)> = Vec::with_capacity(packets.len());
    let mut iovecs: Vec<libc::iovec> = Vec::with_capacity(packets.len());
    for (at, len, addr) in packets {
        addrs.push(to_sockaddr(addr));
        iovecs.push(libc::iovec {
            iov_base: data[*at..*at + *len].as_ptr() as *mut libc::c_void,
            iov_len: *len,
        });
    }
    // Both vectors are complete before any pointer into them is taken.
    let mut messages: Vec<libc::mmsghdr> = Vec::with_capacity(packets.len());
    for (index, (storage, len)) in addrs.iter_mut().enumerate() {
        // SAFETY: an all-zero msghdr is a valid empty header; the fields set
        // below point into `addrs` and `iovecs`, which outlive the calls.
        let mut header: libc::msghdr = unsafe { std::mem::zeroed() };
        header.msg_name = storage as *mut libc::sockaddr_storage as *mut libc::c_void;
        header.msg_namelen = *len;
        header.msg_iov = &mut iovecs[index] as *mut libc::iovec;
        header.msg_iovlen = 1;
        messages.push(libc::mmsghdr {
            msg_hdr: header,
            msg_len: 0,
        });
    }
    let fd = socket.as_raw_fd();
    let mut next = 0usize;
    while next < messages.len() {
        let left = (messages.len() - next) as libc::c_uint;
        // SAFETY: `messages[next..]` are initialised headers whose buffers
        // stay alive and unmoved for the duration of the call.
        let sent = unsafe { libc::sendmmsg(fd, messages.as_mut_ptr().add(next), left, 0) };
        done.calls += 1;
        if sent > 0 {
            next += sent as usize;
            done.sent += sent as u64;
            continue;
        }
        let error = io::Error::last_os_error();
        match error.kind() {
            io::ErrorKind::Interrupted => continue,
            // The send buffer is full: the rest of this batch is lost, as a
            // `send_to` that would block was.
            io::ErrorKind::WouldBlock => {
                done.failed += (messages.len() - next) as u64;
                break;
            }
            // The first datagram left is refused on its own (an address the
            // route table cannot reach): drop it and go on with the others.
            _ => {
                done.failed += 1;
                next += 1;
            }
        }
    }
    done
}

#[cfg(target_os = "linux")]
fn to_sockaddr(addr: &SocketAddr) -> (libc::sockaddr_storage, libc::socklen_t) {
    // SAFETY: sockaddr_storage is plain data; zero is a valid value.
    let mut storage: libc::sockaddr_storage = unsafe { std::mem::zeroed() };
    let len = match addr {
        SocketAddr::V4(v4) => {
            let sin = libc::sockaddr_in {
                sin_family: libc::AF_INET as libc::sa_family_t,
                sin_port: v4.port().to_be(),
                sin_addr: libc::in_addr {
                    s_addr: u32::from_ne_bytes(v4.ip().octets()),
                },
                sin_zero: [0; 8],
            };
            // SAFETY: sockaddr_storage is larger than and aligned for
            // sockaddr_in.
            unsafe {
                std::ptr::write(&mut storage as *mut _ as *mut libc::sockaddr_in, sin);
            }
            std::mem::size_of::<libc::sockaddr_in>()
        }
        SocketAddr::V6(v6) => {
            let sin6 = libc::sockaddr_in6 {
                sin6_family: libc::AF_INET6 as libc::sa_family_t,
                sin6_port: v6.port().to_be(),
                sin6_flowinfo: v6.flowinfo(),
                sin6_addr: libc::in6_addr {
                    s6_addr: v6.ip().octets(),
                },
                sin6_scope_id: v6.scope_id(),
            };
            // SAFETY: as above, for sockaddr_in6.
            unsafe {
                std::ptr::write(&mut storage as *mut _ as *mut libc::sockaddr_in6, sin6);
            }
            std::mem::size_of::<libc::sockaddr_in6>()
        }
    };
    (storage, len as libc::socklen_t)
}

#[cfg(not(target_os = "linux"))]
fn send_all(socket: &UdpSocket, data: &[u8], packets: &[(usize, usize, SocketAddr)]) -> Flushed {
    let mut done = Flushed::default();
    for (at, len, addr) in packets {
        done.calls += 1;
        match socket.send_to(&data[*at..*at + *len], addr) {
            Ok(_) => done.sent += 1,
            Err(_) => done.failed += 1,
        }
    }
    done
}

/// Read many datagrams in one system call. Returns how many arrived; each
/// `(len, from)` is written to `out` in order. `Ok(0)` means nothing waited.
#[cfg(target_os = "linux")]
pub fn recv_many(
    socket: &UdpSocket,
    bufs: &mut [Vec<u8>],
    out: &mut Vec<(usize, SocketAddr)>,
) -> io::Result<usize> {
    use std::os::fd::AsRawFd;

    out.clear();
    let count = bufs.len();
    // SAFETY: zeroed storage/msghdr values are valid; every pointer set below
    // points into `addrs`, `iovecs` or `bufs`, all alive during the call.
    let mut addrs: Vec<libc::sockaddr_storage> = vec![unsafe { std::mem::zeroed() }; count];
    let mut iovecs: Vec<libc::iovec> = bufs
        .iter_mut()
        .map(|buf| libc::iovec {
            iov_base: buf.as_mut_ptr() as *mut libc::c_void,
            iov_len: buf.len(),
        })
        .collect();
    let mut messages: Vec<libc::mmsghdr> = Vec::with_capacity(count);
    for index in 0..count {
        let mut header: libc::msghdr = unsafe { std::mem::zeroed() };
        header.msg_name = &mut addrs[index] as *mut libc::sockaddr_storage as *mut libc::c_void;
        header.msg_namelen = std::mem::size_of::<libc::sockaddr_storage>() as libc::socklen_t;
        header.msg_iov = &mut iovecs[index] as *mut libc::iovec;
        header.msg_iovlen = 1;
        messages.push(libc::mmsghdr {
            msg_hdr: header,
            msg_len: 0,
        });
    }
    let got = loop {
        // SAFETY: see above; MSG_DONTWAIT keeps a blocking socket from
        // parking the thread.
        let got = unsafe {
            libc::recvmmsg(
                socket.as_raw_fd(),
                messages.as_mut_ptr(),
                count as libc::c_uint,
                libc::MSG_DONTWAIT,
                std::ptr::null_mut(),
            )
        };
        if got >= 0 {
            break got as usize;
        }
        let error = io::Error::last_os_error();
        if error.kind() == io::ErrorKind::Interrupted {
            continue;
        }
        if error.kind() == io::ErrorKind::WouldBlock {
            return Ok(0);
        }
        return Err(error);
    };
    for index in 0..got {
        let len = messages[index].msg_len as usize;
        if let Some(from) = from_sockaddr(&addrs[index]) {
            out.push((len, from));
        } else {
            out.push((0, SocketAddr::from(([0, 0, 0, 0], 0))));
        }
    }
    Ok(got)
}

#[cfg(target_os = "linux")]
fn from_sockaddr(storage: &libc::sockaddr_storage) -> Option<SocketAddr> {
    use std::net::{Ipv4Addr, Ipv6Addr, SocketAddrV4, SocketAddrV6};
    match storage.ss_family as libc::c_int {
        libc::AF_INET => {
            // SAFETY: the family says the storage holds a sockaddr_in.
            let sin = unsafe { &*(storage as *const _ as *const libc::sockaddr_in) };
            Some(SocketAddr::V4(SocketAddrV4::new(
                Ipv4Addr::from(sin.sin_addr.s_addr.to_ne_bytes()),
                u16::from_be(sin.sin_port),
            )))
        }
        libc::AF_INET6 => {
            // SAFETY: the family says the storage holds a sockaddr_in6.
            let sin6 = unsafe { &*(storage as *const _ as *const libc::sockaddr_in6) };
            Some(SocketAddr::V6(SocketAddrV6::new(
                Ipv6Addr::from(sin6.sin6_addr.s6_addr),
                u16::from_be(sin6.sin6_port),
                sin6.sin6_flowinfo,
                sin6.sin6_scope_id,
            )))
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    fn pair() -> (UdpSocket, UdpSocket) {
        let a = UdpSocket::bind("127.0.0.1:0").unwrap();
        let b = UdpSocket::bind("127.0.0.1:0").unwrap();
        b.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        (a, b)
    }

    #[test]
    fn a_batch_arrives_whole_and_in_order() {
        let (a, b) = pair();
        let to = b.local_addr().unwrap();
        let mut batch = SendBatch::new();
        // More than one call's worth, with different sizes.
        for index in 0..(SendBatch::SIZE + 9) {
            let packet = vec![index as u8; 20 + index];
            batch.push(&a, to, &packet);
        }
        let last = batch.flush(&a);
        let totals = batch.take_totals();
        assert_eq!(totals.sent, (SendBatch::SIZE + 9) as u64);
        assert_eq!(totals.failed, 0);
        assert!(last.sent == 9);
        let mut buf = [0u8; 2048];
        for index in 0..(SendBatch::SIZE + 9) {
            let (len, from) = b.recv_from(&mut buf).unwrap();
            assert_eq!(from, a.local_addr().unwrap());
            assert_eq!(len, 20 + index);
            assert!(buf[..len].iter().all(|byte| *byte == index as u8));
        }
    }

    #[test]
    fn one_batch_reaches_several_addresses() {
        let a = UdpSocket::bind("127.0.0.1:0").unwrap();
        let receivers: Vec<UdpSocket> = (0..5)
            .map(|_| {
                let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
                socket.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
                socket
            })
            .collect();
        let mut batch = SendBatch::new();
        for (index, receiver) in receivers.iter().enumerate() {
            batch.push(&a, receiver.local_addr().unwrap(), &[index as u8; 3]);
        }
        assert_eq!(batch.flush(&a).sent, 5);
        let mut buf = [0u8; 16];
        for (index, receiver) in receivers.iter().enumerate() {
            let (len, _) = receiver.recv_from(&mut buf).unwrap();
            assert_eq!(&buf[..len], &[index as u8; 3]);
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn recv_many_reads_what_waits() {
        let (a, b) = pair();
        b.set_nonblocking(true).unwrap();
        let mut bufs = vec![vec![0u8; 64]; 8];
        let mut out = Vec::new();
        assert_eq!(recv_many(&b, &mut bufs, &mut out).unwrap(), 0);
        let to = b.local_addr().unwrap();
        for index in 0..11u8 {
            a.send_to(&[index; 5], to).unwrap();
        }
        let mut seen = Vec::new();
        let started = Instant::now();
        while seen.len() < 11 && started.elapsed() < Duration::from_secs(2) {
            let got = recv_many(&b, &mut bufs, &mut out).unwrap();
            for (index, (len, from)) in out.iter().enumerate().take(got) {
                assert_eq!(*from, a.local_addr().unwrap());
                seen.push(bufs[index][..*len].to_vec());
            }
        }
        assert_eq!(seen.len(), 11);
        for (index, packet) in seen.iter().enumerate() {
            assert_eq!(packet, &vec![index as u8; 5]);
        }
    }
}
