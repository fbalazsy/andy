"""Seed spec/bindings/{syscalls,posix,ioctl} from the inventories.

`derive` is the bootstrap step of the spec-first workflow: it writes a binding
entry for every inventory row that has none yet, using the classification
rules below, and marks it `review: derived`.  Entries already present in a
binding file are never touched, so hand review (`review: curated`) is stable
across re-runs.  The rules encode the execution model of the Linux userland:

  * the policy is stated for the *session* context (spec/naming.yaml): Linux
    programs started by the *supervisor* inside its private mount namespace,
    with uid/gid dropped to the session user and no capabilities; no seccomp
    filter is installed, so the Android zygote seccomp policy does not apply
    and is recorded for reference only;
  * the Android kernel, SELinux and the Android system own the machine:
    anything that changes global kernel or Android state is denied or
    mediated through an andy interface.
"""

from __future__ import annotations

import re
from collections import defaultdict
from pathlib import Path
from typing import Any

from . import BINDINGS
from .inventory import read_tsv
from .model import dump_binding, load_binding

# ----------------------------------------------------------------------------- groups
GROUPS: dict[str, str] = {
    "fs-path": "Path-based file system operations",
    "fs-mount": "Mount, superblock and pivot operations",
    "fs-xattr": "Extended attributes",
    "io": "File descriptor I/O, polling and descriptor management",
    "aio": "Asynchronous I/O (Linux AIO, io_uring)",
    "mm": "Memory management",
    "proc": "Process and thread lifecycle",
    "creds": "Credentials and capabilities",
    "ns": "Namespaces",
    "sched": "Scheduling and resource limits",
    "signal": "Signals",
    "time": "Clocks, timers and sleeping",
    "futex": "Futexes and robust lists",
    "ipc-sysv": "System V IPC",
    "ipc-posix": "POSIX message queues",
    "net": "Sockets",
    "sysinfo": "System information",
    "sys-admin": "Machine administration",
    "security": "Security modules, keys and sandboxing",
    "tracing": "Tracing, profiling and BPF",
    "arch-private": "Architecture-private entry points",
}

_GROUP_RULES: list[tuple[str, str]] = [
    (r"^(io_setup|io_destroy|io_submit|io_cancel|io_getevents.*|io_pgetevents.*|io_uring_.*)$", "aio"),
    (r"^(futex.*|set_robust_list|get_robust_list)$", "futex"),
    (r"^(mq_.*)$", "ipc-posix"),
    (r"^(sem.*|msg.*|shm.*|ipc)$", "ipc-sysv"),
    (r"^(setxattr.*|lsetxattr|fsetxattr|getxattr.*|lgetxattr|fgetxattr|listxattr.*|llistxattr|flistxattr|removexattr.*|lremovexattr|fremovexattr)$", "fs-xattr"),
    (r"^(mount|umount2?|pivot_root|chroot|fsopen|fsconfig|fsmount|fspick|move_mount|open_tree.*|mount_setattr|statmount|listmount|swapon|swapoff|quotactl.*|sync|syncfs|statfs.*|fstatfs.*|ustat|sysfs|nfsservctl|umount)$", "fs-mount"),
    (r"^(unshare|setns|ns_.*)$", "ns"),
    (r"^(socket.*|bind|connect|listen|accept4?|getsockname|getpeername|sendto|send|recv|recvfrom|setsockopt|getsockopt|shutdown|sendmsg|recvmsg|sendmmsg|recvmmsg)$", "net"),
    (r"^(bpf|perf_event_open|ptrace|process_vm_.*|kcmp|lookup_dcookie|uprobe|uretprobe)$", "tracing"),
    (r"^(seccomp|keyctl|add_key|request_key|landlock_.*|lsm_.*|security|memfd_secret)$", "security"),
    (r"^(reboot|kexec_.*|init_module|finit_module|delete_module|syslog|acct|vhangup|sethostname|setdomainname|settimeofday|adjtimex|clock_adjtime.*|clock_settime.*|stime|personality|iopl|ioperm)$", "sys-admin"),
    (r"^(uname|newuname|olduname|sysinfo|getrandom|getcpu|times|getrusage|get_mempolicy|_sysctl|cachestat|uretprobe)$", "sysinfo"),
    (r"^(rt_sig.*|sig.*|kill|tkill|tgkill|pidfd_send_signal|pause|restart_syscall|alarm)$", "signal"),
    (r"^(clock_.*|nanosleep|timer_.*|timerfd_.*|gettimeofday|time|getitimer|setitimer|utime.*|futimesat)$", "time"),
    (r"^(sched_.*|setpriority|getpriority|nice|prlimit64|getrlimit|setrlimit|ugetrlimit|ioprio_.*)$", "sched"),
    (r"^(set.*uid.*|set.*gid.*|get.*uid.*|get.*gid.*|setgroups.*|getgroups.*|capget|capset|setfs.*)$", "creds"),
    (r"^(mmap.*|munmap|mremap|mprotect|madvise|process_madvise|mlock.*|munlock.*|msync|mincore|brk|remap_file_pages|mbind|set_mempolicy.*|migrate_pages|move_pages|membarrier|userfaultfd|memfd_create|pkey_.*|mseal|map_shadow_stack|process_mrelease|cacheflush)$", "mm"),
    (r"^(clone.*|fork|vfork|execve.*|exit|exit_group|wait.*|getpid|getppid|gettid|getpgid|setpgid|getpgrp|setsid|getsid|set_tid_address|prctl|arch_prctl|pidfd_open|pidfd_getfd|rseq|uselib)$", "proc"),
    (r"^(read|write|readv|writev|pread.*|pwrite.*|preadv.*|pwritev.*|lseek|_llseek|llseek|sendfile.*|splice|tee|vmsplice|copy_file_range|close|close_range|dup.*|fcntl.*|ioctl|pipe2?|select|_newselect|pselect.*|poll|ppoll.*|epoll_.*|eventfd2?|signalfd4?|inotify_.*|fanotify_.*|fsync|fdatasync|sync_file_range.*|arm_sync_file_range|fadvise.*|arm_fadvise64_64|readahead|flock|fallocate|ftruncate.*|truncate.*|getdents.*|readdir|name_to_handle_at|open_by_handle_at|file_getattr|file_setattr)$", "io"),
    (r"^(open|openat2?|creat|mknod.*|mkdir.*|rmdir|unlink.*|rename.*|link.*|symlink.*|readlink.*|chmod|fchmod.*|chown.*|lchown.*|fchown.*|access|faccessat2?|stat.*|lstat.*|fstat.*|newfstatat|statx|chdir|fchdir|getcwd|umask)$", "fs-path"),
]

ARM_PRIVATE = {"breakpoint", "cacheflush", "usr26", "usr32", "set_tls", "get_tls"}
# Entry points kept only for ABI compatibility, with the interface that replaces them.
SUPERSEDED_BY: dict[str, str] = {
    "uselib": "mmap", "sysfs": "statfs", "ustat": "statfs", "remap_file_pages": "mmap",
    "olduname": "uname", "stime": "clock_settime", "time": "clock_gettime", "utime": "utimensat",
    "utimes": "utimensat", "futimesat": "utimensat", "alarm": "setitimer", "pause": "rt_sigsuspend",
    "sigaction": "rt_sigaction", "sigsuspend": "rt_sigsuspend", "sigpending": "rt_sigpending",
    "sigprocmask": "rt_sigprocmask", "sigreturn": "rt_sigreturn", "readdir": "getdents64",
    "getdents": "getdents64", "socketcall": "socket", "ipc": "semget", "fork": "clone",
    "vfork": "clone", "open": "openat", "creat": "openat", "mknod": "mknodat", "mkdir": "mkdirat",
    "rmdir": "unlinkat", "unlink": "unlinkat", "rename": "renameat2", "renameat": "renameat2",
    "link": "linkat", "symlink": "symlinkat", "readlink": "readlinkat", "chmod": "fchmodat",
    "chown": "fchownat", "lchown": "fchownat", "access": "faccessat2", "faccessat": "faccessat2",
    "stat": "statx", "lstat": "statx", "dup2": "dup3", "pipe": "pipe2", "select": "pselect6",
    "_newselect": "pselect6", "poll": "ppoll", "epoll_create": "epoll_create1", "epoll_wait": "epoll_pwait",
    "eventfd": "eventfd2", "signalfd": "signalfd4", "inotify_init": "inotify_init1",
    "getrlimit": "prlimit64", "setrlimit": "prlimit64", "ugetrlimit": "prlimit64", "wait4": "waitid",
    "tkill": "tgkill", "nice": "setpriority", "mmap": "mmap2", "_llseek": "lseek",
    "bdflush": None, "nfsservctl": None, "vserver": None, "afs_syscall": None, "lookup_dcookie": None,
    "_sysctl": None,
}


def group_of(name: str) -> str:
    if name in ARM_PRIVATE or name.startswith("ARM_") or name.startswith("arm_") and name not in ("arm_fadvise64_64", "arm_sync_file_range"):
        return "arch-private"
    for rx, grp in _GROUP_RULES:
        if re.match(rx, name):
            return grp
    base = re.sub(r"(_time32|32|64)$", "", name)
    if base != name:
        return group_of(base)
    return "proc"


# ----------------------------------------------------------------------------- policy
def P(mode: str, **kw: Any) -> dict[str, Any]:
    out: dict[str, Any] = {"mode": mode}
    out.update({k: v for k, v in kw.items() if v})
    return out


# Syscalls whose andy behaviour is not plain "native".
POLICY: dict[str, dict[str, Any]] = {}


def _set(names: str, pol: dict[str, Any]) -> None:
    for n in names.split():
        POLICY[n] = pol


_set("init_module finit_module delete_module kexec_load kexec_file_load",
     P("denied", errno="EPERM", reason="kernel-integrity",
       note="Kernel modules and kexec belong to the Android vendor/GKI boot chain; neither the supervisor nor the session holds CAP_SYS_MODULE/CAP_SYS_BOOT."))
_set("reboot",
     P("mediated", errno="EPERM", reason="host-owned", api=["org.andy.Power.Reboot", "org.andy.Power.PowerOff"],
       note="Power state is owned by Android PowerManager; logind (org.freedesktop.login1.Manager.Reboot/PowerOff) is projected onto org.andy.Power."))
_set("swapon swapoff",
     P("denied", errno="EPERM", reason="host-owned", note="zram/swap is configured by Android init; no sys_admin over global swap."))
_set("settimeofday adjtimex clock_adjtime clock_adjtime64 stime",
     P("mediated", errno="EPERM", reason="host-owned", api=["org.andy.Time.SetTime"],
       note="Wall clock is owned by Android TimeDetector; timedated (org.freedesktop.timedate1.SetTime) is projected onto org.andy.Time."))
_set("clock_settime clock_settime64",
     P("mediated", errno="EPERM", reason="host-owned", api=["org.andy.Time.SetTime"],
       note="CLOCK_REALTIME belongs to Android TimeDetector; other clocks are not settable."))
_set("sethostname setdomainname",
     P("denied", errno="EPERM", reason="host-owned",
       note="The supervisor does not create a UTS namespace; the hostname is the Android one (read-only for Linux)."))
_set("syslog",
     P("denied", errno="EPERM", reason="android-integrity", gated_by=["selinux:syslog_read"],
       note="Android restricts kernel log access (kptr/dmesg_restrict + SELinux)."))
_set("acct", P("denied", errno="EPERM", reason="host-owned", note="Process accounting is global kernel state."))
_set("quotactl quotactl_fd", P("denied", errno="EPERM", reason="host-owned", note="Quotas on Android data partitions are owned by installd."))
_set("vhangup", P("denied", errno="EPERM", reason="capability", gated_by=["cap:CAP_SYS_TTY_CONFIG"]))
_set("bpf",
     P("denied", errno="EPERM", reason="android-integrity", gated_by=["selinux:bpf"],
       note="eBPF programs and maps are owned by Android bpfloader/netd; the session context has no bpf permission."))
_set("perf_event_open",
     P("denied", errno="EACCES", reason="android-integrity", gated_by=["sysctl:kernel.perf_event_paranoid=3", "selinux:perf_event"],
       note="Android sets perf_event_paranoid=3; only shell/profilers are allowed."))
_set("ptrace process_vm_readv process_vm_writev kcmp pidfd_getfd",
     P("native", gated_by=["selinux:process.ptrace"],
       note="Allowed within the session context for same-uid processes (debuggers, crash handlers); never across into Android domains."))
_set("io_uring_setup io_uring_enter io_uring_register",
     P("denied", errno="EACCES", reason="android-integrity", gated_by=["selinux:io_uring", "sysctl:kernel.io_uring_disabled"],
       note="Android restricts io_uring to an allowlist of domains; the session context is not on it. liburing users must fall back to epoll/AIO."))
_set("userfaultfd",
     P("native", gated_by=["selinux:anon_inode.userfaultfd", "sysctl:vm.unprivileged_userfaultfd"],
       note="Requires UFFD_USER_MODE_ONLY or the /dev/userfaultfd path; ART uses the same mechanism."))
_set("mount umount2 umount pivot_root fsopen fsconfig fsmount fspick move_mount open_tree open_tree_attr mount_setattr",
     P("mediated", errno="EPERM", reason="supervisor-only", api=["org.andy.Storage.Mount"],
       note="Only the supervisor builds the mount namespace (CLONE_NEWNS + pivot_root). Session processes have no CAP_SYS_ADMIN; removable storage is exposed through udisks2 projected onto org.andy.Storage."))
_set("statmount listmount", P("native", note="Read-only mount introspection of the private namespace."))
_set("chroot", P("native", gated_by=["cap:CAP_SYS_CHROOT"], note="Effective only for the supervisor; the session holds no capabilities."))
_set("unshare setns",
     P("native", gated_by=["cap:CAP_SYS_ADMIN", "kconfig:CONFIG_USER_NS"],
       note="Android GKI builds without CONFIG_USER_NS; only CLONE_NEWNS by the supervisor works. Rootless containers (bwrap/flatpak) fail with EINVAL/EPERM.",
       ))
_set("memfd_secret", P("native", gated_by=["kconfig:CONFIG_SECRETMEM"], note="Disabled in GKI; returns ENOSYS."))
_set("keyctl add_key request_key",
     P("native", gated_by=["selinux:key"], note="Session keyrings only; Android keystore is reached through org.andy.Secrets, not the kernel keyring."))
_set("landlock_create_ruleset landlock_add_rule landlock_restrict_self",
     P("native", gated_by=["kconfig:CONFIG_SECURITY_LANDLOCK"], note="Available when the GKI enables Landlock (android15-6.6+)."))
_set("lsm_get_self_attr lsm_set_self_attr lsm_list_modules", P("native", gated_by=["selinux:process.setcurrent"]))
_set("seccomp", P("native", note="Linux programs may install their own filters; andy installs none."))
_set("setuid setgid setreuid setregid setresuid setresgid setfsuid setfsgid setgroups setuid32 setgid32 setreuid32 setregid32 setresuid32 setresgid32 setfsuid32 setfsgid32 setgroups32 capset",
     P("native", gated_by=["cap:CAP_SETUID", "cap:CAP_SETGID"],
       note="Privilege changes work for the supervisor only; session authentication is mediated to Android credentials through org.andy.Auth (PAM module pam_andy)."))
_set("ioprio_set sched_setscheduler sched_setattr sched_setparam setpriority nice",
     P("native", gated_by=["cap:CAP_SYS_NICE"],
       note="Raising priority above the cgroup limits needs CAP_SYS_NICE; foreground boosting is done by the supervisor through the cgroup v2 top-app handoff."))
_set("mbind set_mempolicy set_mempolicy_home_node migrate_pages move_pages",
     P("native", gated_by=["kconfig:CONFIG_NUMA"], note="GKI arm64 is built without NUMA; calls return ENOSYS."))
_set("fanotify_init fanotify_mark", P("native", gated_by=["cap:CAP_SYS_ADMIN", "kconfig:CONFIG_FANOTIFY"], note="Unprivileged fanotify needs FAN_REPORT_FID (5.13+)."))
_set("name_to_handle_at", P("native"))
_set("open_by_handle_at", P("denied", errno="EPERM", reason="capability", gated_by=["cap:CAP_DAC_READ_SEARCH"]))
_set("mknod mknodat",
     P("native", gated_by=["cap:CAP_MKNOD"], note="FIFOs and sockets are allowed; device nodes are created only by the supervisor on the private /dev tmpfs."))
_set("personality", P("native", note="PER_LINUX/PER_LINUX32 and ADDR_NO_RANDOMIZE are honoured; other personas are rejected by the kernel."))
_set("nfsservctl vserver afs_syscall bdflush lookup_dcookie _sysctl uselib",
     P("denied", errno="ENOSYS", reason="not-implemented",
       note="Reserved slot; the kernel returns ENOSYS (sys_ni_syscall or CONFIG_USELIB=n in GKI)."))


def default_policy(name: str, grp: str) -> dict[str, Any]:
    if name in POLICY:
        return dict(POLICY[name])
    return P("native")


# ----------------------------------------------------------------------------- syscalls
def _kernel_tables() -> tuple[dict, dict]:
    a64 = {r[1]: {"nr": int(r[0]), "since": r[2], "entry": r[3]} for r in read_tsv("kernel-arm64.tsv")}
    a32 = {}
    for r in read_tsv("kernel-arm.tsv"):
        a32[r[1]] = {"nr": int(r[0]), "since": r[2], "entry": (r[4] if len(r) > 4 and r[4] else r[3])}
    return a64, a32


def _seccomp() -> dict[tuple[str, str], str]:
    out = {}
    for abi, name, app, system in read_tsv("bionic-seccomp.tsv"):
        out[(abi, name)] = f"{app}/{system}"
    return out


def _bionic() -> dict[str, list[str]]:
    by_sys: dict[str, set[str]] = defaultdict(set)
    for func, aliases, sysname, _arches in read_tsv("bionic-syscalls.tsv"):
        by_sys[sysname].add(func)
        if aliases != "-":
            by_sys[sysname].update(a for a in aliases.split(",") if a)
    return {k: sorted(v) for k, v in by_sys.items()}


def _protos() -> dict[str, list[str]]:
    out = {}
    for r in read_tsv("kernel-prototypes.tsv"):
        out[r[0]] = [a.strip() for a in r[1].split(";")] if len(r) > 1 and r[1].strip() not in ("", "void") else []
    return out


Y2038 = {"io_getevents": "io_pgetevents_time64", "io_pgetevents": "io_pgetevents_time64",
         "ppoll": "ppoll_time64", "pselect6": "pselect6_time64"}

GKI_ORDER = ["5.4", "5.10", "5.15", "6.1", "6.6", "6.12", "6.18"]


def derive_syscalls() -> dict[str, int]:
    a64, a32 = _kernel_tables()
    sec, bio, protos = _seccomp(), _bionic(), _protos()
    files: dict[str, dict[str, Any]] = {}
    for g in GROUPS:
        path = BINDINGS / "syscalls" / f"{g}.yaml"
        files[g] = load_binding(path) if path.exists() else {
            "title": f"{GROUPS[g]} system calls",
            "maintainers": None,
            "description": None,
            "group": g,
            "syscalls": {},
        }
    known = {n for f in files.values() for n in f["syscalls"]}
    added = 0
    for name in sorted(set(a64) | set(a32)):
        if name in known:
            continue
        g = group_of(name)
        e: dict[str, Any] = {}
        nr, entry, android = {}, {}, {}
        since = []
        for abi, tbl in (("arm64", a64), ("arm", a32)):
            if name in tbl:
                nr[abi] = tbl[name]["nr"]
                entry[abi] = tbl[name]["entry"]
                since.append(tbl[name]["since"])
                android[abi] = sec.get((abi, name), "block/block")
        e["nr"] = nr
        e["since_gki"] = min(since, key=GKI_ORDER.index)
        e["entry"] = entry
        ent = entry.get("arm64") or entry.get("arm")
        e["args"] = protos.get(ent, protos.get(ent.replace("compat_sys_", "sys_"), [])) if ent else []
        e["android"] = android
        if name in bio:
            e["bionic"] = bio[name]
        e["andy"] = default_policy(name, g)
        sup = SUPERSEDED_BY.get(name)
        if sup:
            e["superseded_by"] = sup
        if name in a32 and re.search(r"time32$", a32[name]["entry"]):
            # AArch32 32-bit time_t entry point; y2038-safe replacement on the same ABI.
            for repl in (f"{name}64", f"{name}_time64", Y2038.get(name, "")):
                if repl in a32:
                    e["y2038"] = repl
                    break
        e["review"] = "derived"
        e["evidence"] = "designed"
        files[g]["syscalls"][name] = e
        added += 1
    for g, doc in files.items():
        if not doc["syscalls"]:
            continue
        doc["maintainers"] = doc["maintainers"] or _maint()
        doc["description"] = doc["description"] or _syscall_desc(g)
        doc["syscalls"] = dict(sorted(doc["syscalls"].items()))
        _write("syscalls", f"syscalls/{g}.yaml", doc)
    return {"syscalls_added": added}


def _syscall_desc(g: str) -> str:
    return (
        f"{GROUPS[g]} as seen by Linux programs running under andy.\n\n"
        "Every entry records the kernel ABI facts (syscall numbers for AArch64 and the\n"
        "AArch32 compat table, the kernel entry point and its arguments), the Android\n"
        "zygote seccomp verdict for reference (`app/system`), and the andy contract:\n"
        "`native` (reaches the Android kernel unchanged, subject to the listed gates),\n"
        "`mediated` (refused by the kernel for session processes and provided by the\n"
        "named andy interface method instead) or `denied` (never available; the\n"
        "listed errno is what the kernel returns).\n"
    )


def _maint() -> list[str]:
    from .model import MAINTAINERS
    return list(MAINTAINERS)


def _write(kind: str, rel: str, doc: dict[str, Any]) -> None:
    path = BINDINGS / rel
    path.parent.mkdir(parents=True, exist_ok=True)
    order = ["title", "maintainers", "description"]
    body = {k: doc[k] for k in order if k in doc}
    body.update({k: v for k, v in doc.items() if k not in order and not k.startswith("$")})
    path.write_text(dump_binding(kind, rel, body))


# ----------------------------------------------------------------------------- posix
# libc function -> syscalls it ultimately issues (when not a 1:1 bionic stub).
POSIX_SYSCALLS: dict[str, list[str]] = {
    "open": ["openat"], "creat": ["openat"], "access": ["faccessat"], "stat": ["newfstatat"],
    "lstat": ["newfstatat"], "fstat": ["fstat"], "fstatat": ["newfstatat"], "mkdir": ["mkdirat"],
    "rmdir": ["unlinkat"], "unlink": ["unlinkat"], "rename": ["renameat2"], "renameat": ["renameat2"],
    "link": ["linkat"], "symlink": ["symlinkat"], "readlink": ["readlinkat"], "chmod": ["fchmodat"],
    "chown": ["fchownat"], "lchown": ["fchownat"], "mknod": ["mknodat"], "mkfifo": ["mknodat"],
    "mkfifoat": ["mknodat"], "pipe": ["pipe2"], "dup2": ["dup3"], "fork": ["clone"], "vfork": ["clone"],
    "posix_spawn": ["clone", "execve"], "posix_spawnp": ["clone", "execve"], "system": ["clone", "execve", "wait4"],
    "popen": ["pipe2", "clone", "execve"], "pclose": ["wait4"], "wait": ["wait4"], "waitpid": ["wait4"],
    "waitid": ["waitid"], "execl": ["execve"], "execle": ["execve"], "execlp": ["execve"], "execv": ["execve"],
    "execvp": ["execve"], "fexecve": ["execveat"], "_exit": ["exit_group"], "_Exit": ["exit_group"],
    "exit": ["exit_group"], "abort": ["rt_sigprocmask", "tgkill"], "raise": ["tgkill"], "kill": ["kill"],
    "killpg": ["kill"], "sleep": ["clock_nanosleep"], "usleep": ["clock_nanosleep"],
    "nanosleep": ["clock_nanosleep"], "alarm": ["setitimer"], "pause": ["rt_sigsuspend"],
    "sigsuspend": ["rt_sigsuspend"], "sigaction": ["rt_sigaction"], "signal": ["rt_sigaction"],
    "sigprocmask": ["rt_sigprocmask"], "pthread_sigmask": ["rt_sigprocmask"], "sigpending": ["rt_sigpending"],
    "sigwait": ["rt_sigtimedwait"], "sigwaitinfo": ["rt_sigtimedwait"], "sigtimedwait": ["rt_sigtimedwait"],
    "sigqueue": ["rt_sigqueueinfo"], "pthread_kill": ["tgkill"], "pthread_create": ["clone", "mmap", "mprotect"],
    "pthread_join": ["futex"], "pthread_mutex_lock": ["futex"], "pthread_mutex_unlock": ["futex"],
    "pthread_cond_wait": ["futex"], "pthread_cond_signal": ["futex"], "pthread_cond_broadcast": ["futex"],
    "pthread_cond_timedwait": ["futex"], "sem_wait": ["futex"], "sem_post": ["futex"], "sem_timedwait": ["futex"],
    "time": ["clock_gettime"], "gettimeofday": ["clock_gettime"], "clock_gettime": ["clock_gettime"],
    "clock_getres": ["clock_getres"], "clock_nanosleep": ["clock_nanosleep"], "clock_settime": ["clock_settime"],
    "times": ["times"], "clock": ["clock_gettime"], "select": ["pselect6"], "pselect": ["pselect6"],
    "poll": ["ppoll"], "getpid": ["getpid"], "getppid": ["getppid"], "isatty": ["ioctl"], "tcgetattr": ["ioctl"],
    "tcsetattr": ["ioctl"], "tcdrain": ["ioctl"], "tcflow": ["ioctl"], "tcflush": ["ioctl"], "tcsendbreak": ["ioctl"],
    "tcgetpgrp": ["ioctl"], "tcsetpgrp": ["ioctl"], "tcgetsid": ["ioctl"], "ttyname": ["readlinkat"],
    "ttyname_r": ["readlinkat"], "opendir": ["openat"], "fdopendir": ["fcntl"], "readdir": ["getdents64"],
    "readdir_r": ["getdents64"], "closedir": ["close"], "rewinddir": ["lseek"], "seekdir": ["lseek"],
    "telldir": ["lseek"], "scandir": ["openat", "getdents64"], "nftw": ["openat", "getdents64", "newfstatat"],
    "ftw": ["openat", "getdents64", "newfstatat"], "getcwd": ["getcwd"], "realpath": ["readlinkat", "newfstatat"],
    "tmpfile": ["openat"], "mkstemp": ["openat"], "mkdtemp": ["mkdirat"], "fopen": ["openat"], "fdopen": ["fcntl"],
    "freopen": ["openat", "dup3"], "fclose": ["close"], "fflush": ["write"], "fread": ["read"], "fwrite": ["write"],
    "fseek": ["lseek"], "fseeko": ["lseek"], "ftell": ["lseek"], "ftello": ["lseek"], "fsync": ["fsync"],
    "fdatasync": ["fdatasync"], "sync": ["sync"], "truncate": ["truncate"], "ftruncate": ["ftruncate"],
    "posix_fallocate": ["fallocate"], "posix_fadvise": ["fadvise64"], "posix_madvise": ["madvise"],
    "lockf": ["fcntl"], "flockfile": [], "mmap": ["mmap"], "munmap": ["munmap"], "mprotect": ["mprotect"],
    "msync": ["msync"], "mlock": ["mlock"], "munlock": ["munlock"], "mlockall": ["mlockall"],
    "munlockall": ["munlockall"], "shm_open": ["openat"], "shm_unlink": ["unlinkat"],
    "posix_typed_mem_open": [], "sysconf": ["sysinfo", "sched_getaffinity", "prlimit64"],
    "uname": ["uname"], "gethostname": ["uname"], "getrlimit": ["prlimit64"], "setrlimit": ["prlimit64"],
    "getrusage": ["getrusage"], "nice": ["setpriority", "getpriority"], "getpriority": ["getpriority"],
    "setpriority": ["setpriority"], "getuid": ["getuid"], "geteuid": ["geteuid"], "getgid": ["getgid"],
    "getegid": ["getegid"], "getgroups": ["getgroups"], "setuid": ["setuid"], "setgid": ["setgid"],
    "seteuid": ["setresuid"], "setegid": ["setresgid"], "setreuid": ["setreuid"], "setregid": ["setregid"],
    "getlogin": ["openat", "read"], "getlogin_r": ["openat", "read"], "getpwnam": ["openat", "read"],
    "getpwuid": ["openat", "read"], "getpwnam_r": ["openat", "read"], "getpwuid_r": ["openat", "read"],
    "getgrnam": ["openat", "read"], "getgrgid": ["openat", "read"], "getgrnam_r": ["openat", "read"],
    "getgrgid_r": ["openat", "read"], "getaddrinfo": ["socket", "connect", "sendto", "recvfrom", "openat"],
    "gethostbyname": ["socket", "connect", "sendto", "recvfrom"], "getnameinfo": ["socket", "connect", "sendto", "recvfrom"],
    "send": ["sendto"], "recv": ["recvfrom"], "accept": ["accept4"], "mq_open": ["mq_open"],
    "mq_close": ["close"], "mq_send": ["mq_timedsend"], "mq_receive": ["mq_timedreceive"],
    "mq_timedsend": ["mq_timedsend"], "mq_timedreceive": ["mq_timedreceive"], "mq_notify": ["mq_notify"],
    "mq_getattr": ["mq_getsetattr"], "mq_setattr": ["mq_getsetattr"], "mq_unlink": ["mq_unlink"],
    "aio_read": ["io_submit"], "aio_write": ["io_submit"], "aio_fsync": ["io_submit"], "aio_error": [],
    "aio_return": [], "aio_cancel": ["io_cancel"], "aio_suspend": ["io_getevents"], "lio_listio": ["io_submit"],
    "timer_create": ["timer_create"], "timer_delete": ["timer_delete"], "timer_settime": ["timer_settime"],
    "timer_gettime": ["timer_gettime"], "timer_getoverrun": ["timer_getoverrun"], "getitimer": ["getitimer"],
    "setitimer": ["setitimer"], "sched_yield": ["sched_yield"], "dlopen": ["openat", "mmap", "mprotect"],
    "fchdir": ["fchdir"], "chdir": ["chdir"], "umask": ["umask"], "utime": ["utimensat"], "utimes": ["utimensat"],
    "futimens": ["utimensat"], "utimensat": ["utimensat"], "statvfs": ["statfs"], "fstatvfs": ["fstatfs"],
    "posix_openpt": ["openat"], "grantpt": ["ioctl"], "unlockpt": ["ioctl"], "ptsname": ["ioctl"],
    "syslog": ["socket", "connect", "sendto"], "openlog": ["socket", "connect"], "closelog": ["close"],
    "setsid": ["setsid"], "getsid": ["getsid"], "setpgid": ["setpgid"], "getpgid": ["getpgid"],
    "getpgrp": ["getpgid"], "setpgrp": ["setpgid"], "pathconf": ["statfs"], "fpathconf": ["fstatfs"],
    "faccessat": ["faccessat"], "fchmodat": ["fchmodat"], "fchownat": ["fchownat"], "linkat": ["linkat"],
    "mkdirat": ["mkdirat"], "mknodat": ["mknodat"], "openat": ["openat"], "readlinkat": ["readlinkat"],
    "symlinkat": ["symlinkat"], "unlinkat": ["unlinkat"], "fchmod": ["fchmod"], "fchown": ["fchown"],
    "semget": ["semget"], "semop": ["semop"], "semctl": ["semctl"], "shmget": ["shmget"], "shmat": ["shmat"],
    "shmdt": ["shmdt"], "shmctl": ["shmctl"], "msgget": ["msgget"], "msgsnd": ["msgsnd"], "msgrcv": ["msgrcv"],
    "msgctl": ["msgctl"], "ftok": ["newfstatat"], "sigaltstack": ["sigaltstack"], "getcontext": [],
    "pthread_atfork": [], "fattach": [], "fdetach": [], "getmsg": [], "getpmsg": [], "putmsg": [], "putpmsg": [],
    "isastream": [], "ulimit": ["prlimit64"], "getdate": ["openat", "read"], "sigset": ["rt_sigaction", "rt_sigprocmask"],
    "sighold": ["rt_sigprocmask"], "sigrelse": ["rt_sigprocmask"], "sigignore": ["rt_sigaction"],
    "siginterrupt": ["rt_sigaction"], "sigpause": ["rt_sigsuspend"], "psiginfo": ["write"], "psignal": ["write"],
    "perror": ["write"], "getentropy": ["getrandom"], "posix_memalign": ["mmap"], "malloc": ["mmap", "brk"],
    "calloc": ["mmap", "brk"], "realloc": ["mmap", "mremap", "brk"], "free": ["munmap", "madvise"],
    "aligned_alloc": ["mmap"], "lockf64": ["fcntl"], "pread": ["pread64"], "pwrite": ["pwrite64"],
    "clock_getcpuclockid": [], "pthread_getcpuclockid": [], "sched_getparam": ["sched_getparam"],
    "sched_setparam": ["sched_setparam"], "sched_getscheduler": ["sched_getscheduler"],
    "sched_setscheduler": ["sched_setscheduler"], "sched_get_priority_max": ["sched_get_priority_max"],
    "sched_get_priority_min": ["sched_get_priority_min"], "sched_rr_get_interval": ["sched_rr_get_interval"],
    "pthread_setschedparam": ["sched_setscheduler"], "pthread_getschedparam": ["sched_getparam", "sched_getscheduler"],
    "pthread_setschedprio": ["sched_setparam"], "if_nameindex": ["socket", "ioctl"], "if_nametoindex": ["socket", "ioctl"],
    "if_indextoname": ["socket", "ioctl"], "sockatmark": ["ioctl"], "posix_spawn_file_actions_addopen": [],
}

# Headers whose functions never enter the kernel.
PURE_HEADERS = {
    "assert.h", "complex.h", "ctype.h", "fenv.h", "float.h", "inttypes.h", "iso646.h", "limits.h",
    "locale.h", "math.h", "regex.h", "search.h", "setjmp.h", "stdarg.h", "stdbool.h", "stddef.h",
    "stdint.h", "string.h", "strings.h", "tgmath.h", "wchar.h", "wctype.h", "fnmatch.h", "glob.h",
    "iconv.h", "langinfo.h", "libgen.h", "monetary.h", "nl_types.h", "wordexp.h", "arpa/inet.h",
    "byteswap.h", "endian.h", "ndbm.h", "netinet/in.h", "net/if.h", "ulimit.h", "utmpx.h", "spawn.h",
}


def derive_posix() -> dict[str, int]:
    bio = _bionic()
    libc_to_sys: dict[str, str] = {}
    for sysname, funcs in bio.items():
        for f in funcs:
            libc_to_sys.setdefault(f, sysname)
    a64, a32 = _kernel_tables()
    by_header: dict[str, dict[str, Any]] = defaultdict(dict)
    for func, header in read_tsv("posix-functions.tsv"):
        by_header[header][func] = None
    added = 0
    for header, funcs in sorted(by_header.items()):
        slug = header.replace("/", "-").removesuffix(".h") if header != "-" else "misc"
        rel = f"posix/{slug}.yaml"
        path = BINDINGS / rel
        doc = load_binding(path) if path.exists() else {
            "title": f"POSIX.1-2017 <{header}>" if header != "-" else "POSIX.1-2017 entry points without a header",
            "maintainers": _maint(),
            "description": (
                "POSIX.1-2017 interfaces and the system calls they reach on andy.\n"
                "`via: direct` is a one-to-one libc stub, `libc-composite` is built from\n"
                "several calls, `vdso` is served without entering the kernel and\n"
                "`userspace` never enters the kernel. Each syscall is bound in\n"
                "spec/bindings/syscalls, which is where its andy policy lives.\n"
            ),
            "header": header,
            "functions": {},
        }
        for f in sorted(funcs):
            if f in doc["functions"]:
                continue
            ent: dict[str, Any]
            if f in POSIX_SYSCALLS:
                sc = POSIX_SYSCALLS[f]
                if not sc:
                    ent = {"via": "userspace"}
                elif f in ("clock_gettime", "gettimeofday", "time", "clock_getres", "clock"):
                    ent = {"via": "vdso", "syscalls": sc}
                elif len(sc) == 1 and sc[0] == f:
                    ent = {"via": "direct", "syscalls": sc}
                else:
                    ent = {"via": "libc-composite", "syscalls": sc}
            elif f in libc_to_sys:
                ent = {"via": "direct", "syscalls": [libc_to_sys[f]]}
            elif f in a64 or f in a32:
                ent = {"via": "direct", "syscalls": [f]}
            elif header in PURE_HEADERS or header == "-":
                ent = {"via": "userspace"}
            else:
                ent = {"via": "userspace", "note": "No kernel interaction in bionic/glibc (unreviewed classification)."}
            ent["review"] = "derived"
            doc["functions"][f] = ent
            added += 1
        doc["functions"] = dict(sorted(doc["functions"].items()))
        _write("posix", rel, doc)
    return {"posix_added": added}


# ----------------------------------------------------------------------------- ioctl
IOCTL_FAMILY = {
    "binder": ("/dev/binderfs/*", "Binder IPC driver", "denied", "android-integrity",
               "The device node is absent from the session /dev (open fails with ENOENT). Binder belongs to the Android domains; Linux reaches Android services only through org.andy interfaces."),
    "binderfs": ("/dev/binderfs/binder-control", "binderfs control device", "denied", "android-integrity",
                 "Absent from the session /dev; the supervisor creates no binder devices for the session."),
    "dma_heap": ("/dev/dma_heap/*", "DMA-BUF heaps", "native", None,
                 "Exposed in the private /dev for Mesa and compositor allocators (system, system-uncached heaps)."),
    "dma_buf": ("dma-buf fd", "DMA-BUF objects", "native", None, "Operates on dma-buf fds received from the display path or dma_heap."),
    "sync_file": ("sync_file fd", "Explicit fences", "native", None, "Fences cross the Linux/Android boundary with SCM_RIGHTS."),
    "uinput": ("/dev/uinput", "User-level input devices", "mediated", "host-owned",
               "Absent from the session /dev. Virtual input devices are created by the Android side of andy; Linux clients use Wayland input and org.andy.Input."),
    "fuse": ("/dev/fuse", "FUSE", "native", None, "Mounting requires the supervisor; FUSE servers inside the namespace work once mounted."),
}


def derive_ioctl() -> dict[str, int]:
    fams: dict[str, list[list[str]]] = defaultdict(list)
    for r in read_tsv("ioctl-android.tsv"):
        fams[r[0]].append(r)
    added = 0
    for fam, rows in fams.items():
        rel = f"ioctl/{fam}.yaml"
        path = BINDINGS / rel
        dev, summ, mode, reason, note = IOCTL_FAMILY[fam]
        doc = load_binding(path) if path.exists() else {
            "title": f"{summ} ioctl interface",
            "maintainers": _maint(),
            "description": f"{summ}: every command of the upstream UAPI header and its andy contract.\n",
            "family": fam,
            "device": dev,
            "commands": {},
        }
        for _fam, name, d, typ, nr, arg in rows:
            if name in doc["commands"]:
                continue
            kind = "ioctl"
            if name.startswith("BC_"):
                kind = "protocol-command"
            elif name.startswith("BR_"):
                kind = "protocol-reply"
            andy = {"mode": mode}
            if mode != "native":
                andy["errno"] = "ENOENT"
            if reason:
                andy["reason"] = reason
            if fam == "uinput":
                andy["api"] = ["org.andy.Input.CreateDevice"]
            andy["note"] = note
            doc["commands"][name] = {"kind": kind, "dir": d, "type": typ, "nr": nr, "arg": arg, "andy": andy,
                                     "review": "derived"}
            added += 1
        _write("ioctl", rel, doc)
    return {"ioctl_added": added}


def derive_all() -> dict[str, int]:
    out: dict[str, int] = {}
    out.update(derive_syscalls())
    out.update(derive_posix())
    out.update(derive_ioctl())
    out.update(derive_interfaces())
    out.update(derive_projections())
    return out


# ----------------------------------------------------------------------------- interfaces
def derive_interfaces() -> dict[str, int]:
    from .seed.interfaces import IFACES

    added = 0
    for name, d in IFACES.items():
        rel = f"../interfaces/{name}.yaml"
        path = BINDINGS.parent / "interfaces" / f"{name}.yaml"
        if path.exists():
            continue
        doc: dict[str, Any] = {"title": d["title"], "maintainers": _maint(), "description": d["description"],
                               "interface": name, "version": 1, "android": d["android"]}
        if d.get("linux"):
            doc["linux"] = d["linux"]
        if d.get("types"):
            doc["types"] = d["types"]
        methods = {}
        for mn, md in d["methods"].items():
            md = dict(md)
            api = md.get("android", {}).get("api", [])
            if any(a.startswith("android.os.Build#MODEL") for a in api) and mn in ("GetSnapshot", "TailAudit"):
                md.pop("android")
            methods[mn] = md
        doc["methods"] = methods
        if d.get("errors"):
            doc["errors"] = d["errors"]
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(dump_binding("interface", f"interfaces/{name}.yaml", doc, base="spec"))
        added += 1
    return {"interfaces_added": added}


def derive_projections() -> dict[str, int]:
    from . import REPO
    from .seed.projections import MEMBER_VIA, NO_ANDROID_EQUIVALENT, VIA, implemented_members

    impl = implemented_members(REPO)
    by_iface: dict[str, list[list[str]]] = defaultdict(list)
    for r in read_tsv("dbus-interfaces.tsv"):
        by_iface[r[0]].append(r)
    added = 0
    for iface, rows in sorted(by_iface.items()):
        path = BINDINGS.parent / "projections" / f"{iface}.yaml"
        doc = load_binding(path) if path.exists() else {
            "title": f"{iface} projection",
            "maintainers": _maint(),
            "description": f"andyd's implementation of {iface} ({rows[0][5]}).\n",
            "interface": iface,
            "standard": rows[0][5],
            "members": {},
        }
        for _i, kind, member, _a, _b, _std in rows:
            if member in doc["members"]:
                continue
            e: dict[str, Any] = {"kind": kind}
            if member in impl.get(iface, set()):
                e["status"] = "implemented"
                e["via"] = MEMBER_VIA.get((iface, member), VIA[iface])
            elif member in NO_ANDROID_EQUIVALENT.get(iface, set()):
                e["status"] = "unsupported"
                e["error"] = "org.freedesktop.DBus.Error.NotSupported"
                e["note"] = "No Android framework equivalent; the modem is owned by the Android radio stack."
            else:
                e["status"] = "planned"
                if (iface, member) in MEMBER_VIA:
                    e["via"] = MEMBER_VIA[(iface, member)]
            e["review"] = "derived"
            doc["members"][member] = e
            added += 1
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(dump_binding("projection", f"projections/{iface}.yaml", doc, base="spec"))
    return {"projection_members_added": added}
