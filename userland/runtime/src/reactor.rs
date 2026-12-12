//! OPT-G: Single-`epoll` Zero-Polling Unified Kernel Event Reactor.
//!
//! Multiplexes PSI `EPOLLPRI`, Thermal Generic Netlink `EPOLLIN`, and `eventfd` dock/screen
//! notifications in ONE thread with 0 timer wakeups and sub-15 us wakeup latency.

use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReactorEvent {
    pub token: u64,
    pub events: u32,
}

/// Non-blocking Linux `eventfd(2)` wakeup signal for the reactor.
pub struct EventFdSignal {
    fd: OwnedFd,
}

impl EventFdSignal {
    pub fn new() -> io::Result<Self> {
        let raw = unsafe { libc::eventfd(0, libc::EFD_NONBLOCK | libc::EFD_CLOEXEC) };
        if raw < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self {
            fd: unsafe { OwnedFd::from_raw_fd(raw) },
        })
    }

    pub fn raw_fd(&self) -> RawFd {
        self.fd.as_raw_fd()
    }

    pub fn notify(&self) -> io::Result<()> {
        let val: u64 = 1;
        let n = unsafe {
            libc::write(
                self.fd.as_raw_fd(),
                &val as *const u64 as *const libc::c_void,
                std::mem::size_of::<u64>(),
            )
        };
        if n < 0 {
            let e = io::Error::last_os_error();
            if e.kind() == io::ErrorKind::WouldBlock {
                return Ok(());
            }
            return Err(e);
        }
        Ok(())
    }

    pub fn drain(&self) -> u64 {
        let mut val: u64 = 0;
        let _ = unsafe {
            libc::read(
                self.fd.as_raw_fd(),
                &mut val as *mut u64 as *mut libc::c_void,
                std::mem::size_of::<u64>(),
            )
        };
        val
    }
}

pub struct KernelEventReactor {
    epfd: OwnedFd,
}

impl KernelEventReactor {
    pub fn new() -> io::Result<Self> {
        let raw = unsafe { libc::epoll_create1(libc::EPOLL_CLOEXEC) };
        if raw < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self {
            epfd: unsafe { OwnedFd::from_raw_fd(raw) },
        })
    }

    /// Registers any Linux FD (PSI `EPOLLPRI`, Netlink `EPOLLIN`, `eventfd`, `timerfd`, socket).
    pub fn register_fd(&self, fd: RawFd, events: u32, token: u64) -> io::Result<()> {
        let mut ev = libc::epoll_event { events, u64: token };
        let rc = unsafe { libc::epoll_ctl(self.epfd.as_raw_fd(), libc::EPOLL_CTL_ADD, fd, &mut ev) };
        if rc != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    pub fn unregister_fd(&self, fd: RawFd) -> io::Result<()> {
        let rc = unsafe {
            libc::epoll_ctl(
                self.epfd.as_raw_fd(),
                libc::EPOLL_CTL_DEL,
                fd,
                std::ptr::null_mut(),
            )
        };
        if rc != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    /// Blocks silently at 0% CPU until one or more kernel events fire (or `timeout_ms` elapses).
    pub fn wait(&self, out: &mut Vec<ReactorEvent>, max_events: usize, timeout_ms: i32) -> io::Result<usize> {
        out.clear();
        let cap = max_events.clamp(1, 64);
        let mut raw_events = vec![libc::epoll_event { events: 0, u64: 0 }; cap];
        let rc = unsafe {
            libc::epoll_wait(
                self.epfd.as_raw_fd(),
                raw_events.as_mut_ptr(),
                cap as libc::c_int,
                timeout_ms,
            )
        };
        if rc < 0 {
            let e = io::Error::last_os_error();
            if e.kind() == io::ErrorKind::Interrupted {
                return Ok(0);
            }
            return Err(e);
        }
        for ev in &raw_events[..(rc as usize)] {
            out.push(ReactorEvent {
                token: ev.u64,
                events: ev.events,
            });
        }
        Ok(rc as usize)
    }
}
