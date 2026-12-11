//! Kernel-verified AF_UNIX peer identity (`SO_PEERCRED`) — zero spoofing, zero root.

use serde::{Deserialize, Serialize};
use std::io;
use std::mem;
use std::os::fd::RawFd;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnixPeerCred {
    pub pid: i32,
    pub uid: u32,
    pub gid: u32,
}

/// Reads exact kernel-authenticated `(pid, uid, gid)` of a connected `AF_UNIX` socket.
pub fn get_unix_peer_cred(fd: RawFd) -> io::Result<UnixPeerCred> {
    let mut cred = libc::ucred {
        pid: 0,
        uid: 0,
        gid: 0,
    };
    let mut len = mem::size_of::<libc::ucred>() as libc::socklen_t;
    let rc = unsafe {
        libc::getsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            &mut cred as *mut libc::ucred as *mut libc::c_void,
            &mut len,
        )
    };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(UnixPeerCred {
        pid: cred.pid,
        uid: cred.uid,
        gid: cred.gid,
    })
}
