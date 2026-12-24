//! Which bots have something to read.
//!
//! Asking every socket fifty times a second whether something came costs a
//! system call each time: with 60,000 bots that alone was three cores. On
//! Linux `epoll` names the sockets that have data; elsewhere every bot is asked
//! as before.

use std::net::UdpSocket;

pub struct Ready {
    #[cfg(target_os = "linux")]
    epoll: std::os::fd::OwnedFd,
    #[cfg(target_os = "linux")]
    events: Vec<libc::epoll_event>,
    /// Bots that have data, by index. Everyone where there is no epoll.
    flags: Vec<bool>,
}

impl Ready {
    pub fn new(sockets: &[&UdpSocket]) -> Self {
        #[cfg(target_os = "linux")]
        {
            use std::os::fd::{FromRawFd, OwnedFd};
            // SAFETY: plain calls; the descriptor is checked and then owned.
            let fd = unsafe { libc::epoll_create1(libc::EPOLL_CLOEXEC) };
            assert!(fd >= 0, "epoll_create1: {}", std::io::Error::last_os_error());
            let epoll = unsafe { OwnedFd::from_raw_fd(fd) };
            let mut ready = Self {
                epoll,
                events: vec![libc::epoll_event { events: 0, u64: 0 }; sockets.len().max(1)],
                flags: vec![false; sockets.len()],
            };
            for (index, socket) in sockets.iter().enumerate() {
                ready.add(index, socket);
            }
            ready
        }
        #[cfg(not(target_os = "linux"))]
        Self {
            flags: vec![true; sockets.len()],
        }
    }

    /// This bot is new or has a new socket. The system forgets a closed one by
    /// itself.
    pub fn add(&mut self, index: usize, socket: &UdpSocket) {
        if index >= self.flags.len() {
            self.flags.resize(index + 1, cfg!(not(target_os = "linux")));
            #[cfg(target_os = "linux")]
            self.events.resize(index + 1, libc::epoll_event { events: 0, u64: 0 });
        }
        #[cfg(target_os = "linux")]
        {
            use std::os::fd::AsRawFd;
            let mut event = libc::epoll_event {
                events: libc::EPOLLIN as u32,
                u64: index as u64,
            };
            // SAFETY: both descriptors are open and `event` lives through the call.
            let done =
                unsafe { libc::epoll_ctl(self.epoll.as_raw_fd(), libc::EPOLL_CTL_ADD, socket.as_raw_fd(), &mut event) };
            assert!(done == 0, "epoll_ctl: {}", std::io::Error::last_os_error());
        }
        let _ = (index, socket);
    }

    /// Looks once, without waiting.
    pub fn look(&mut self) -> &[bool] {
        #[cfg(target_os = "linux")]
        {
            use std::os::fd::AsRawFd;
            self.flags.fill(false);
            // SAFETY: `events` holds as many entries as the call may write.
            let count = unsafe {
                libc::epoll_wait(self.epoll.as_raw_fd(), self.events.as_mut_ptr(), self.events.len() as i32, 0)
            };
            for event in self.events.iter().take(count.max(0) as usize) {
                let index = event.u64 as usize;
                if let Some(flag) = self.flags.get_mut(index) {
                    *flag = true;
                }
            }
        }
        &self.flags
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_sockets_with_data_are_named() {
        let sockets: Vec<UdpSocket> = (0..4).map(|_| UdpSocket::bind("127.0.0.1:0").unwrap()).collect();
        let refs: Vec<&UdpSocket> = sockets.iter().collect();
        let mut ready = Ready::new(&refs);
        sockets[0].send_to(b"x", sockets[2].local_addr().unwrap()).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        let got = ready.look().to_vec();
        assert!(got[2]);
        if cfg!(target_os = "linux") {
            assert_eq!(got, [false, false, true, false]);
        }
    }
}
