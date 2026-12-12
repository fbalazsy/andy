//! Android host credential mapping (`netd`-routable UID + Android paranoid network GIDs)
//! and atomic `/etc/resolv.conf` management.

use serde::{Deserialize, Serialize};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::net::IpAddr;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// Default `netd`-routable UID assigned to Arch Linux ARM processes.
///
/// Lies within Android's app UID range (`10000..=19999`) so `netd`'s UID-based
/// policy routing tables route Wi-Fi, 5G, and VPN traffic transparently.
pub const DEFAULT_ARCH_UID: u32 = 10500;

/// Default primary GID assigned to Arch Linux ARM processes.
pub const DEFAULT_ARCH_GID: u32 = 10500;

/// Android `AID_GRAPHICS` (GPU / graphics subsystem access).
pub const AID_GRAPHICS: u32 = 1003;

/// Android `AID_MEDIA_RW` (direct read/write access to `/data/media/0` -> `~/Phone`).
pub const AID_MEDIA_RW: u32 = 1023;

/// Android `AID_INET` (required by `CONFIG_ANDROID_PARANOID_NETWORK` for IPv4/IPv6 sockets).
pub const AID_INET: u32 = 3003;

/// Android `AID_NET_RAW` (required for ICMP ping / raw network diagnostics).
pub const AID_NET_RAW: u32 = 3004;

/// Mandatory supplementary GIDs inherited by every spawned Arch Linux process.
pub const REQUIRED_SUPPLEMENTARY_GIDS: &[u32] = &[
    AID_INET,
    AID_NET_RAW,
    AID_GRAPHICS,
    AID_MEDIA_RW,
];

/// Credential set applied to Arch Linux ARM child processes after namespace setup.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NetCredentials {
    pub uid: u32,
    pub gid: u32,
    pub supplementary_gids: Vec<u32>,
}

impl Default for NetCredentials {
    fn default() -> Self {
        Self {
            uid: DEFAULT_ARCH_UID,
            gid: DEFAULT_ARCH_GID,
            supplementary_gids: REQUIRED_SUPPLEMENTARY_GIDS.to_vec(),
        }
    }
}

impl NetCredentials {
    /// Create credentials with a custom UID/GID while guaranteeing the four
    /// required Android supplementary GIDs are present.
    pub fn with_uid_gid(uid: u32, gid: u32) -> Self {
        Self {
            uid,
            gid,
            supplementary_gids: REQUIRED_SUPPLEMENTARY_GIDS.to_vec(),
        }
    }

    /// Returns true if `uid` lies inside Android's `netd`-routable application UID range.
    pub fn is_netd_routable_uid(uid: u32) -> bool {
        (10_000..=19_999).contains(&uid)
    }

    /// Validate that all four required Android supplementary GIDs are configured.
    pub fn validate(&self) -> io::Result<()> {
        for required in REQUIRED_SUPPLEMENTARY_GIDS {
            if !self.supplementary_gids.contains(required) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("missing required Android supplementary GID {required}"),
                ));
            }
        }
        Ok(())
    }

    /// Reset inherited daemon signal/timer defaults in a forked child (`pre_exec` safe, zero alloc).
    ///
    /// Restores `SIGPIPE` to `SIG_DFL` (the supervisor ignores `SIGPIPE`) and resets
    /// `PR_SET_TIMERSLACK` to the Linux default 50 us (the supervisor raises it to 50 ms).
    pub fn reset_child_process_defaults_noalloc() {
        unsafe {
            libc::signal(libc::SIGPIPE, libc::SIG_DFL);
            // PR_SET_TIMERSLACK = 29 (<linux/prctl.h>; omitted by Android Bionic libc crate bindings).
            const PR_SET_TIMERSLACK: libc::c_int = 29;
            let _ = libc::prctl(PR_SET_TIMERSLACK, 50_000 as libc::c_ulong, 0, 0, 0);
        }
    }

    /// Drop privileges inside a forked child (`pre_exec` safe: performs no heap allocation).
    ///
    /// Order is strictly `setgroups` -> `setresgid` -> `setresuid` -> `PR_SET_NO_NEW_PRIVS`
    /// so `CAP_SETGID` is still held while installing supplementary groups and the child
    /// cannot re-acquire privileges across `execve`.
    pub fn apply_in_child_noalloc(
        uid: libc::uid_t,
        gid: libc::gid_t,
        gids: &[libc::gid_t],
    ) -> io::Result<()> {
        if unsafe { libc::setgroups(gids.len() as _, gids.as_ptr()) } != 0 {
            return Err(io::Error::last_os_error());
        }
        if unsafe { libc::setresgid(gid, gid, gid) } != 0 {
            return Err(io::Error::last_os_error());
        }
        if unsafe { libc::setresuid(uid, uid, uid) } != 0 {
            return Err(io::Error::last_os_error());
        }
        // PR_SET_NO_NEW_PRIVS = 38 (<linux/prctl.h>).
        const PR_SET_NO_NEW_PRIVS: libc::c_int = 38;
        if unsafe { libc::prctl(PR_SET_NO_NEW_PRIVS, 1 as libc::c_ulong, 0, 0, 0) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}

/// Resolver configuration of the session namespace (`org.andy.Supervisor.SetDns`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DnsConfig {
    pub servers: Vec<String>,
    #[serde(default)]
    pub search: Vec<String>,
}

impl DnsConfig {
    /// First server or search domain that fails validation; an empty server list
    /// reports the empty string.
    pub fn first_invalid(&self) -> Option<String> {
        if self.servers.is_empty() {
            return Some(String::new());
        }
        self.servers
            .iter()
            .find(|s| s.parse::<IpAddr>().is_err())
            .or_else(|| self.search.iter().find(|d| !is_valid_search_domain(d)))
            .cloned()
    }

    /// Validate every DNS server IP and search domain token to reject malformed input.
    pub fn validate(&self) -> io::Result<()> {
        if self.servers.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "dns_update requires at least one DNS server",
            ));
        }
        for server in &self.servers {
            server.parse::<IpAddr>().map_err(|_| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("invalid DNS server IP address: {server:?}"),
                )
            })?;
        }
        for domain in &self.search {
            if !is_valid_search_domain(domain) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("invalid DNS search domain: {domain:?}"),
                ));
            }
        }
        Ok(())
    }

    /// Render a deterministic `/etc/resolv.conf` payload.
    pub fn render_resolv_conf(&self) -> io::Result<String> {
        self.validate()?;
        let mut out = String::from(
            "# Managed by andy-supervisor (org.andy.Supervisor.SetDns)\n",
        );
        if !self.search.is_empty() {
            out.push_str("search ");
            out.push_str(&self.search.join(" "));
            out.push('\n');
        }
        for server in &self.servers {
            out.push_str("nameserver ");
            out.push_str(server);
            out.push('\n');
        }
        out.push_str("options edns0 trust-ad\n");
        Ok(out)
    }
}

fn is_valid_search_domain(domain: &str) -> bool {
    if domain.is_empty() || domain.len() > 253 {
        return false;
    }
    domain.split('.').all(|label| {
        !label.is_empty()
            && label.len() <= 63
            && !label.starts_with('-')
            && !label.ends_with('-')
            && label
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    })
}

static RESOLV_SEQ: AtomicU64 = AtomicU64::new(0);

/// Atomically write `<rootfs>/etc/resolv.conf` via temp file + `fsync` + `rename`.
///
/// Readers inside the Arch mount namespace always see either the previous complete
/// file or the new complete file, never a partially written or truncated state.
pub fn write_resolv_conf_atomic(rootfs: &Path, dns: &DnsConfig) -> io::Result<PathBuf> {
    let contents = dns.render_resolv_conf()?;
    let etc_dir = rootfs.join("etc");
    fs::create_dir_all(&etc_dir)?;

    let seq = RESOLV_SEQ.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let tmp_path = etc_dir.join(format!(".resolv.conf.tmp.{pid}.{seq}"));
    let final_path = etc_dir.join("resolv.conf");

    let write_res = (|| -> io::Result<()> {
        let mut file = OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o644)
            .open(&tmp_path)?;
        file.write_all(contents.as_bytes())?;
        file.sync_all()?;
        Ok(())
    })();

    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }

    if let Err(err) = fs::rename(&tmp_path, &final_path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }

    // Best-effort directory fsync to make rename durable on F2FS.
    if let Ok(dir_fd) = File::open(&etc_dir) {
        let _ = dir_fd.sync_all();
    }

    Ok(final_path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_creds_match_android_netd_and_paranoid_network_spec() {
        let creds = NetCredentials::default();
        assert_eq!(creds.uid, 10500);
        assert!(NetCredentials::is_netd_routable_uid(creds.uid));
        assert_eq!(
            creds.supplementary_gids,
            vec![3003, 3004, 1003, 1023]
        );
        creds.validate().expect("default creds must validate");
    }

    #[test]
    fn dns_validation_rejects_injection_and_invalid_ips() {
        let bad_ip = DnsConfig {
            servers: vec!["not-an-ip".to_string()],
            search: vec![],
        };
        assert!(bad_ip.validate().is_err());

        let bad_search = DnsConfig {
            servers: vec!["1.1.1.1".to_string()],
            search: vec!["evil.local\nnameserver 6.6.6.6".to_string()],
        };
        assert!(bad_search.validate().is_err());

        let empty = DnsConfig::default();
        assert!(empty.validate().is_err());
    }

    #[test]
    fn dns_render_supports_ipv4_and_ipv6() {
        let cfg = DnsConfig {
            servers: vec!["1.1.1.1".to_string(), "2606:4700:4700::1111".to_string()],
            search: vec!["lan".to_string(), "tailnet.ts.net".to_string()],
        };
        let rendered = cfg.render_resolv_conf().expect("valid dns");
        assert!(rendered.contains("search lan tailnet.ts.net\n"));
        assert!(rendered.contains("nameserver 1.1.1.1\n"));
        assert!(rendered.contains("nameserver 2606:4700:4700::1111\n"));
    }
}
