"""Download and parse the public upstream inventories into spec/inventory/*.tsv."""

from __future__ import annotations

import base64
import hashlib
import io
import re
import subprocess
import sys
import tarfile
import tempfile
import time
import urllib.error
import urllib.request
from pathlib import Path

import yaml

from . import INVENTORY, SPEC

UA = "andy-spec/1"


# --------------------------------------------------------------------------- fetch
def fetch(url: str, *, b64: bool = False, tries: int = 7) -> bytes:
    """GET with exponential backoff (raw.githubusercontent.com rate-limits bursts)."""
    last = None
    for i in range(tries):
        try:
            req = urllib.request.Request(url, headers={"User-Agent": UA})
            with urllib.request.urlopen(req, timeout=60) as r:
                data = r.read()
            return base64.b64decode(data) if b64 else data
        except urllib.error.HTTPError as e:
            last = e
            if e.code == 404:
                raise
        except (urllib.error.URLError, TimeoutError) as e:
            last = e
        time.sleep(min(60, 3 * (i + 1) ** 2))
    raise RuntimeError(f"fetch failed: {url}: {last}")


def sha(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()[:16]


def write_tsv(name: str, header: list[str], cols: list[str], rows: list[tuple]) -> None:
    INVENTORY.mkdir(parents=True, exist_ok=True)
    with open(INVENTORY / name, "w", encoding="utf-8") as f:
        for h in header:
            f.write(f"# {h}\n")
        f.write("# " + "\t".join(cols) + "\n")
        for r in rows:
            f.write("\t".join(str(x) for x in r) + "\n")


def read_tsv(name: str) -> list[list[str]]:
    rows = []
    for line in (INVENTORY / name).read_text(encoding="utf-8").splitlines():
        if line and not line.startswith("#"):
            rows.append(line.split("\t"))
    return rows


# --------------------------------------------------------------------------- kernel
ARM64_WANT = (
    "#define __ARCH_WANT_NEW_STAT\n#define __ARCH_WANT_SET_GET_RLIMIT\n"
    "#define __ARCH_WANT_SYS_CLONE3\n#define __ARCH_WANT_MEMFD_SECRET\n"
)


def _eval_define(defs: dict[str, str], x: str, depth: int = 0):
    x = x.strip().strip("()").strip()
    if re.fullmatch(r"\d+", x):
        return int(x)
    if re.fullmatch(r"0x[0-9a-fA-F]+", x):
        return int(x, 16)
    if x in defs and depth < 6:
        return _eval_define(defs, defs[x], depth + 1)
    return None


def parse_arm64(unistd_h: str) -> tuple[dict[str, int], dict[str, str]]:
    """asm-generic/unistd.h as seen by arm64 -> ({name: nr}, {name: 64-bit entry symbol})."""
    with tempfile.TemporaryDirectory() as td:
        src = Path(td) / "u.h"
        src.write_text(unistd_h)
        c = Path(td) / "u.c"
        c.write_text(ARM64_WANT + f'#include "{src}"\n')
        out = subprocess.run(["cc", "-E", "-dM", str(c)], capture_output=True, text=True, check=True).stdout
    defs = {m.group(1): m.group(2).strip() for m in re.finditer(r"^#define (\S+) (.+)$", out, re.M)}
    nrs = {}
    for k, v in defs.items():
        m = re.fullmatch(r"__NR_(\w+)", k)
        if not m or m.group(1) in ("syscalls", "arch_specific_syscall"):
            continue
        n = _eval_define(defs, v)
        if n is not None:
            nrs[m.group(1)] = n
    with tempfile.TemporaryDirectory() as td:
        src = Path(td) / "u.h"
        src.write_text(unistd_h)
        c = Path(td) / "u.c"
        c.write_text("#define __SYSCALL(nr, sym) @@ nr sym ;\n" + ARM64_WANT + f'#include "{src}"\n')
        out = subprocess.run(["cc", "-E", "-P", str(c)], capture_output=True, text=True, check=True).stdout
    by_nr = {}
    for m in re.finditer(r"@@\s*(\d+)\s+(\w+)\s*;", out):
        by_nr[int(m.group(1))] = m.group(2)
    entries = {name: by_nr.get(nr, "") for name, nr in nrs.items()}
    return nrs, entries


def parse_arm32(text: str, is_tbl: bool) -> tuple[dict[str, int], dict[str, tuple[str, str]]]:
    nrs, entries = {}, {}
    if is_tbl:
        for line in text.splitlines():
            line = line.split("#")[0].strip()
            c = line.split()
            if len(c) >= 3 and c[1] != "oabi" and c[2] != "-":
                nrs[c[2]] = int(c[0])
                entries[c[2]] = (c[3] if len(c) > 3 else "", c[4] if len(c) > 4 else "")
    else:
        for m in re.finditer(r"#define __NR_(\w+)\s+(\d+)", text):
            nrs[m.group(1)] = int(m.group(2))
    return nrs, entries


ARM_PRIVATE = {
    0x0F0001: "ARM_breakpoint", 0x0F0002: "ARM_cacheflush", 0x0F0003: "ARM_usr26",
    0x0F0004: "ARM_usr32", 0x0F0005: "ARM_set_tls", 0x0F0006: "ARM_get_tls",
}

# Entry points the kernel declares per architecture (not in include/linux/*.h).
PROTO_OVERRIDES = {
    "sys_mmap": ["unsigned long addr", "unsigned long len", "unsigned long prot", "unsigned long flags", "unsigned long fd", "unsigned long off"],
    "sys_rt_sigreturn": [], "sys_sigreturn_wrapper": [], "sys_rt_sigreturn_wrapper": [],
    "compat_sys_sigreturn": [], "compat_sys_rt_sigreturn": [],
    "sys_mmap2": ["unsigned long addr", "unsigned long len", "unsigned long prot", "unsigned long flags", "unsigned long fd", "unsigned long pgoff"],
    "compat_sys_aarch32_mmap2": ["unsigned long addr", "unsigned long len", "unsigned long prot", "unsigned long flags", "unsigned long fd", "unsigned long pgoff"],
    "sys_statfs64_wrapper": ["const char __user *path", "compat_size_t sz", "struct compat_statfs64 __user *buf"],
    "compat_sys_aarch32_statfs64": ["const char __user *path", "compat_size_t sz", "struct compat_statfs64 __user *buf"],
    "sys_fstatfs64_wrapper": ["unsigned int fd", "compat_size_t sz", "struct compat_statfs64 __user *buf"],
    "compat_sys_aarch32_fstatfs64": ["unsigned int fd", "compat_size_t sz", "struct compat_statfs64 __user *buf"],
    "sys_arm_fadvise64_64": ["int fd", "int advice", "loff_t offset", "loff_t len"],
    "compat_sys_aarch32_fadvise64_64": ["int fd", "int advice", "u32 offset_lo", "u32 offset_hi", "u32 len_lo", "u32 len_hi"],
    "arm_private": ["unsigned long arg0", "unsigned long arg1", "unsigned long arg2"],
    "sys_sync_file_range2": ["int fd", "unsigned int flags", "loff_t offset", "loff_t nbytes"],
}


def split_args(s: str) -> list[str]:
    out, depth, cur = [], 0, ""
    for ch in s:
        if ch in "([":
            depth += 1
        elif ch in ")]":
            depth -= 1
        if ch == "," and depth == 0:
            out.append(cur.strip())
            cur = ""
        else:
            cur += ch
    if cur.strip():
        out.append(cur.strip())
    return out


def parse_prototypes(text: str) -> dict[str, list[str]]:
    text = re.sub(r"/\*.*?\*/", " ", text, flags=re.S)
    protos = {}
    for m in re.finditer(r"asmlinkage\s+long\s+((?:compat_)?sys_\w+)\s*\(([^;]*?)\)\s*;", text, re.S):
        name, args = m.group(1), re.sub(r"\s+", " ", m.group(2)).strip()
        protos[name] = [] if args in ("void", "") else split_args(args)
    return protos


def sync_kernel(cfg: dict) -> dict:
    base = cfg["repo"]
    rows64: dict[str, dict] = {}
    rows32: dict[str, dict] = {}
    entries64: dict[str, str] = {}
    entries32: dict[str, tuple[str, str]] = {}
    shas = []
    for b in cfg["baselines"]:
        tag, gki = b["tag"], b["gki"]
        h = fetch(f"{base}/{tag}/include/uapi/asm-generic/unistd.h").decode()
        n64, e64 = parse_arm64(h)
        shas.append(f"{tag}:unistd.h={sha(h.encode())}")
        for name, nr in n64.items():
            rows64.setdefault(name, {"nr": nr, "since": gki})
            if rows64[name]["nr"] != nr:
                raise SystemExit(f"arm64 nr of {name} changed between baselines")
        entries64.update(e64)
        try:
            t = fetch(f"{base}/{tag}/arch/arm64/tools/syscall_32.tbl").decode()
            n32, e32 = parse_arm32(t, True)
        except urllib.error.HTTPError:
            t = fetch(f"{base}/{tag}/arch/arm64/include/asm/unistd32.h").decode()
            n32, e32 = parse_arm32(t, False)
            _, e32 = parse_arm32(fetch(f"{base}/{tag}/arch/arm/tools/syscall.tbl").decode(), True)
        shas.append(f"{tag}:arm32={sha(t.encode())}")
        for name, nr in n32.items():
            rows32.setdefault(name, {"nr": nr, "since": gki})
            if rows32[name]["nr"] != nr:
                raise SystemExit(f"arm nr of {name} changed between baselines")
        entries32.update(e32)
    # AArch32 private "syscalls" (swi 0x0f0000 + n) handled by the arm64 compat layer.
    for n, name in ARM_PRIVATE.items():
        rows32[name] = {"nr": n, "since": cfg["baselines"][0]["gki"]}
        entries32[name] = ("arm_private", "")
    last = cfg["baselines"][-1]["tag"]
    protos: dict[str, list[str]] = {}
    for p in cfg["prototypes"]:
        txt = fetch(f"{base}/{last}/{p}").decode()
        shas.append(f"{last}:{p}={sha(txt.encode())}")
        protos.update(parse_prototypes(txt))
    protos.update(PROTO_OVERRIDES)
    hdr = [
        "source: " + base,
        "baselines: " + ",".join(f"{b['gki']}={b['tag']}" for b in cfg["baselines"]),
        "digests: " + " ".join(shas),
    ]
    write_tsv(
        "kernel-arm64.tsv", hdr + ["ABI: AArch64 native (asm-generic/unistd.h with arm64 feature macros)"],
        ["nr", "name", "since_gki", "entry"],
        [(v["nr"], k, v["since"], entries64.get(k, "")) for k, v in sorted(rows64.items(), key=lambda kv: kv[1]["nr"])],
    )
    write_tsv(
        "kernel-arm.tsv", hdr + ["ABI: AArch32 EABI as served by arm64 compat (syscall_32.tbl / unistd32.h)"],
        ["nr", "name", "since_gki", "entry", "compat_entry"],
        [
            (v["nr"], k, v["since"], *(entries32.get(k, ("", ""))))
            for k, v in sorted(rows32.items(), key=lambda kv: kv[1]["nr"])
        ],
    )
    write_tsv(
        "kernel-prototypes.tsv", hdr + ["Argument lists of sys_*/compat_sys_* entry points"],
        ["entry", "args"],
        [(k, "; ".join(v) if v else "void") for k, v in sorted(protos.items())],
    )
    return {"arm64": len(rows64), "arm": len(rows32), "protos": len(protos)}


# --------------------------------------------------------------------------- bionic
def strip_comments(text: str) -> list[str]:
    return [l.split("#")[0].strip() for l in text.splitlines() if l.split("#")[0].strip()]


def parse_bionic_line(line: str):
    m = re.match(r"^([^\s(]+)\((.*)\)\s+([\w,]+)\s*$", line)
    if not m:
        return None
    head, params, arches = m.groups()
    name_part, _, sc = head.partition(":")
    func, _, aliases = name_part.partition("|")
    syscall = sc.split(":")[0] if sc else func
    syscall = re.sub(r"^__ARM_NR_", "ARM_", syscall)
    return {"func": func, "aliases": [a for a in aliases.split(",") if a], "syscall": syscall, "arches": arches.split(","), "params": params.strip()}


def arch_match(arches: list[str], abi: str) -> bool:
    mine = {"arm64": {"all", "arm64", "lp64"}, "arm": {"all", "arm", "lp32"}}[abi]
    return bool(mine & set(arches))


def sync_bionic(cfg: dict) -> dict:
    base = cfg["repo"]
    texts = {}
    for f in cfg["files"]:
        texts[f] = fetch(f"{base}/{f}?format=TEXT", b64=True).decode()
    parsed = {f: [p for p in map(parse_bionic_line, strip_comments(t)) if p] for f, t in texts.items() if f != "SECCOMP_PRIORITY.TXT"}
    hdr = ["source: " + base, "digests: " + " ".join(f"{f}={sha(t.encode())}" for f, t in texts.items())]
    rows = []
    for p in parsed["SYSCALLS.TXT"]:
        rows.append((p["func"], ",".join(p["aliases"]) or "-", p["syscall"], ",".join(p["arches"])))
    write_tsv("bionic-syscalls.tsv", hdr, ["func", "aliases", "syscall", "arches"], rows)

    def names(files, abi):
        return {p["syscall"] for f in files for p in parsed[f] if arch_match(p["arches"], abi)}

    policy = []
    for abi in ("arm64", "arm"):
        sysc = names(["SYSCALLS.TXT"], abi)
        app = (sysc | names(["SECCOMP_ALLOWLIST_COMMON.TXT", "SECCOMP_ALLOWLIST_APP.TXT"], abi)) - names(
            ["SECCOMP_BLOCKLIST_COMMON.TXT", "SECCOMP_BLOCKLIST_APP.TXT"], abi
        )
        system = (sysc | names(["SECCOMP_ALLOWLIST_COMMON.TXT", "SECCOMP_ALLOWLIST_SYSTEM.TXT"], abi)) - names(
            ["SECCOMP_BLOCKLIST_COMMON.TXT"], abi
        )
        blocked_app = names(["SECCOMP_BLOCKLIST_COMMON.TXT", "SECCOMP_BLOCKLIST_APP.TXT"], abi)
        for s in sorted(app | system | blocked_app):
            policy.append((abi, s, "allow" if s in app else "block", "allow" if s in system else "block"))
    write_tsv(
        "bionic-seccomp.tsv",
        hdr + ["Effective zygote seccomp set = (SYSCALLS + ALLOWLIST) - BLOCKLIST; syscalls absent here are killed (SIGSYS) in apps and system_server"],
        ["abi", "syscall", "app", "system"],
        policy,
    )
    prio = [l for l in strip_comments(texts["SECCOMP_PRIORITY.TXT"])]
    write_tsv("bionic-priority.tsv", hdr, ["syscall"], [(p,) for p in prio])
    return {"bionic": len(rows), "policy": len(policy)}


# --------------------------------------------------------------------------- posix
def sync_posix(cfg: dict) -> dict:
    blob = fetch(cfg["url"])
    funcs: dict[str, str] = {}
    headers: set[str] = set()
    with tarfile.open(fileobj=io.BytesIO(blob), mode="r:xz") as tf:
        for m in tf.getmembers():
            if not m.isfile():
                continue
            text = tf.extractfile(m).read().decode("utf-8", "replace")
            base = Path(m.name).name
            if "/man3p/" in m.name and base.endswith(".3p"):
                nm = re.search(r"\.SH NAME\s*\n(.*?)\n\.SH", text, re.S)
                names = []
                if nm:
                    line = nm.group(1).replace("\n", " ")
                    # NAME is "name[, name...] \\(em|\\- summary"; keep only C identifiers.
                    lhs = re.split(r"\\\(em|\\-", line, maxsplit=1)[0]
                    names = [n.strip() for n in lhs.split(",") if re.fullmatch(r"\s*[A-Za-z_]\w*\s*", n)]
                if not names:
                    names = [base[:-3]]
                hm = re.search(r"#include\s*<([\w./]+)>", text)
                hdr = hm.group(1) if hm else "-"
                for n in names:
                    funcs.setdefault(n, hdr)
            elif "/man0p/" in m.name and base.endswith(".0p"):
                headers.add(base[:-3])
    hdr = ["source: " + cfg["url"], "standard: " + cfg["standard"], "digest: " + sha(blob)]
    write_tsv("posix-functions.tsv", hdr, ["function", "header"], sorted(funcs.items()))
    write_tsv("posix-headers.tsv", hdr, ["header"], [(h,) for h in sorted(headers)])
    return {"functions": len(funcs), "headers": len(headers)}



# --------------------------------------------------------------------------- dbus
def _xml_members(text: str, iface: str) -> list[tuple]:
    import xml.etree.ElementTree as ET

    root = ET.fromstring(text)
    out = []
    for it in root.iter("interface"):
        if it.get("name") != iface:
            continue
        for m in it:
            if m.tag == "method":
                ins = "".join(a.get("type", "") for a in m.findall("arg") if a.get("direction", "in") == "in")
                outs = "".join(a.get("type", "") for a in m.findall("arg") if a.get("direction") == "out")
                out.append(("method", m.get("name"), ins, outs))
            elif m.tag == "signal":
                out.append(("signal", m.get("name"), "".join(a.get("type", "") for a in m.findall("arg")), ""))
            elif m.tag == "property":
                out.append(("property", m.get("name"), m.get("type"), m.get("access")))
    return out


_DBUS_T = {"s": "s", "o": "o", "u": "u", "i": "i", "b": "b", "t": "t", "x": "x", "d": "d", "y": "y", "q": "q", "n": "n", "h": "h", "g": "g", "v": "v"}


def _systemd_members(text: str, iface: str) -> list[tuple]:
    m = re.search(r"interface\s+" + re.escape(iface) + r"\s*\{(.*?)\n\s*\};", text, re.S)
    if not m:
        raise RuntimeError(f"{iface}: not found in docbook")
    body = re.sub(r"<[^>]+>", "", m.group(1))
    body = body.replace("&gt;", ">").replace("&lt;", "<").replace("&amp;", "&")
    out, section = [], None
    for line in body.splitlines():
        t = line.strip()
        if t in ("methods:", "signals:", "properties:"):
            section = t[:-1]
            continue
        if not t or t.startswith("@") or t.startswith("interface"):
            continue
        if section == "methods":
            mm = re.match(r"(\w+)\((.*)\);", t)
            if mm:
                args = [a.strip().split() for a in mm.group(2).split(",") if a.strip()]
                ins = "".join(a[1] for a in args if a[0] == "in")
                outs = "".join(a[1] for a in args if a[0] == "out")
                out.append(("method", mm.group(1), ins, outs))
        elif section == "signals":
            mm = re.match(r"(\w+)\((.*)\);", t)
            if mm:
                args = [a.strip().split() for a in mm.group(2).split(",") if a.strip()]
                out.append(("signal", mm.group(1), "".join(a[0] for a in args), ""))
        elif section == "properties":
            mm = re.match(r"(readonly|readwrite|writable)?\s*(\S+)\s+(\w+)\s*=", t)
            if mm:
                acc = {"readonly": "read", "readwrite": "readwrite", "writable": "readwrite", None: "readwrite"}[mm.group(1)]
                out.append(("property", mm.group(3), mm.group(2), acc))
    return out


def _bluez_members(text: str) -> list[tuple]:
    out, section = [], None
    lines = text.splitlines()
    for i, line in enumerate(lines):
        t = line.strip()
        nxt = lines[i + 1].strip() if i + 1 < len(lines) else ""
        if nxt and set(nxt) <= {"-", "=", "`", "~"} and len(nxt) >= 3:
            low = t.lower()
            section = "method" if low == "methods" else "signal" if low == "signals" else "property" if low == "properties" else (None if not t.startswith(("void", "dict", "array", "object", "string", "boolean", "int", "uint", "fd", "byte", "int16", "uint16", "uint32", "uint64", "int32")) else section)
        mm = re.match(r"^(\S+(?: \S+)*?)\s+(\w+)\((.*?)\)\s*(\[.*\])?$", t)
        if section in ("method", "signal") and mm and nxt and set(nxt) <= {"`", "~", "-", "^"}:
            out.append((section, mm.group(2), mm.group(3).strip(), mm.group(1)))
            continue
        mp = re.match(r"^(\S+(?: \S+)*?)\s+([A-Z]\w*)(?:\s+\[(.*?)\])?$", t)
        if section == "property" and mp and nxt and set(nxt) <= {"`", "~", "-", "^"}:
            flags = mp.group(3) or ""
            acc = "read" if "readonly" in flags else "readwrite"
            out.append(("property", mp.group(2), mp.group(1), acc + (",optional" if "optional" in flags else "") + (",experimental" if "experimental" in flags else "")))
    return out


def sync_dbus(cfgs: list) -> dict:
    rows, digests = [], []
    for c in cfgs:
        fmt = c["format"]
        ifaces = c["interfaces"]
        if fmt == "inline":
            for iface, members in ifaces.items():
                for kind, name, a, b in members:
                    rows.append((iface, kind, name, a or "-", b or "-", f'{c["project"]} {c["version"]}'))
            continue
        if fmt == "systemd-docbook":
            text = fetch(c["url"]).decode()
            digests.append(f'{c["project"]}={sha(text.encode())}')
            for iface in ifaces:
                for r in _systemd_members(text, iface):
                    rows.append((iface, *[x or "-" for x in r[:1]], r[1], r[2] or "-", r[3] or "-", f'{c["project"]} {c["version"]}'))
            continue
        items = ifaces.items() if isinstance(ifaces, dict) else [(i, i) for i in ifaces]
        for iface, doc in items:
            url = c["url"].format(interface=iface, doc=doc)
            data = fetch(url)
            digests.append(f"{iface}={sha(data)}")
            members = _bluez_members(data.decode()) if fmt == "bluez-rst" else _xml_members(data.decode(), iface)
            if not members:
                raise RuntimeError(f"{iface}: no members parsed from {url}")
            for kind, name, a, b in members:
                rows.append((iface, kind, name, a or "-", b or "-", f'{c["project"]} {c["version"]}'))
    rows.sort()
    write_tsv("dbus-interfaces.tsv", ["sources: spec/sources.yaml#dbus", "digests: " + " ".join(digests)],
              ["interface", "kind", "member", "in|type", "out|access", "standard"], rows)
    return {"members": len(rows), "interfaces": len({r[0] for r in rows})}


# --------------------------------------------------------------------------- ioctl
def sync_ioctl(cfg: dict) -> dict:
    rows = []
    shas = []
    for family, path in cfg["headers"].items():
        txt = fetch(f"{cfg['repo']}/{cfg['tag']}/{path}").decode()
        shas.append(f"{family}={sha(txt.encode())}")
        flat = re.sub(r"\\\n", " ", txt)
        for m in re.finditer(r"(?:#define\s+(\w+)[ \t]+|\b(\w+)[ \t]*=[ \t]*)_IO(WR|R|W)?\s*\(", flat):
            name = m.group(1) or m.group(2)
            i, depth, args = m.end(), 1, ""
            while i < len(flat) and depth:
                ch = flat[i]
                depth += (ch == "(") - (ch == ")")
                if depth:
                    args += ch
                i += 1
            a = split_args(args)
            ty, nr = a[0], a[1]
            arg = a[2] if len(a) > 2 else "-"
            rows.append((family, name, {None: "none", "R": "read", "W": "write", "WR": "readwrite"}[m.group(3)], ty, nr, arg))
    hdr = [f"source: {cfg['repo']}/{cfg['tag']}", "digests: " + " ".join(shas)]
    write_tsv("ioctl-android.tsv", hdr, ["family", "name", "dir", "type", "nr", "arg"], rows)
    return {"ioctls": len(rows)}


def sync_all(only: list[str] | None = None) -> dict:
    cfg = yaml.safe_load((SPEC / "sources.yaml").read_text())
    todo = {"kernel": sync_kernel, "bionic": sync_bionic, "posix": sync_posix, "ioctl": sync_ioctl, "dbus": sync_dbus}
    out = {}
    for k, fn in todo.items():
        if only and k not in only:
            continue
        print(f"sync {k} ...", file=sys.stderr)
        out[k] = fn(cfg[k])
    return out
