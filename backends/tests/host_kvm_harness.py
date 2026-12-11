#!/usr/bin/env python3
"""
Host-side mock Android services (Varlink `org.andy.Framework`, `SCM_RIGHTS` `OMCA`
`camera.sock` and `SCM_RIGHTS` `wayland-0`) paired with `andy-venus vsock-host` to verify real
ARM64 `/dev/kvm` + `vhost-vsock-pci` cross-hypervisor FD virtualization end-to-end.
"""

from __future__ import annotations

import array
import mmap
import os
import socket
import struct
import sys
import threading
import time
from pathlib import Path

OMCA_MAGIC = 0x4F4D4341


def send_with_fd(sock: socket.socket, payload: bytes, fd: int) -> None:
    fds = array.array("i", [fd])
    sock.sendmsg([payload], [(socket.SOL_SOCKET, socket.SCM_RIGHTS, fds)])


def recv_with_fd(sock: socket.socket) -> tuple[bytes, list[int]]:
    fds = array.array("i")
    msg, ancdata, _, _ = sock.recvmsg(4096, socket.CMSG_SPACE(4 * 4))
    for cmsg_level, cmsg_type, cmsg_data in ancdata:
        if cmsg_level == socket.SOL_SOCKET and cmsg_type == socket.SCM_RIGHTS:
            fds.frombytes(cmsg_data[: len(cmsg_data) - (len(cmsg_data) % fds.itemsize)])
    return msg, list(fds)


def serve_framework(run_dir: Path, results: dict[str, bool]) -> None:
    p = run_dir / "org.andy.Framework"
    s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    s.bind(str(p))
    s.listen(4)
    conn, _ = s.accept()
    data = conn.recv(512)
    if data == b'{"method":"org.varlink.service.GetInfo","parameters":{}}\0':
        conn.sendall(b'{"parameters":{"product":"andy-framework"}}\0')
        results["framework"] = True
    conn.close()
    s.close()


def serve_camera(run_dir: Path, results: dict[str, bool]) -> None:
    p = run_dir / "camera.sock"
    s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    s.bind(str(p))
    s.listen(4)
    conn, _ = s.accept()
    data = conn.recv(512)
    if b"open_stream" in data:
        mfd = os.memfd_create("host-kvm-omca", os.MFD_CLOEXEC)
        os.ftruncate(mfd, 8192)
        mm = mmap.mmap(mfd, 8192, mmap.MAP_SHARED, mmap.PROT_READ | mmap.PROT_WRITE)
        mm[0:4] = struct.pack("<I", OMCA_MAGIC)
        mm[32:40] = struct.pack("<Q", 0)
        send_with_fd(conn, b'{"status":"stream_ready"}\n', mfd)
        time.sleep(0.08)
        # Mutate shared memory in-place (frame bytes 0x5A at offset 4096, then write_seq=1 at 32)
        mm[4096 : 4096 + 128] = b"\x5a" * 128
        mm[32:40] = struct.pack("<Q", 1)
        _ = conn.recv(64)
        results["camera"] = True
        mm.close()
        os.close(mfd)
    conn.close()
    s.close()


def serve_wayland(run_dir: Path, results: dict[str, bool]) -> None:
    p = run_dir / "wayland-0"
    s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    s.bind(str(p))
    s.listen(4)
    conn, _ = s.accept()
    kfd = os.memfd_create("host-kvm-xkb", os.MFD_CLOEXEC)
    keymap = b"xkb_keymap { xkb_keycodes { minimum = 8; }; };\x00"
    os.ftruncate(kfd, len(keymap))
    os.pwrite(kfd, keymap, 0)
    send_with_fd(conn, b"WL_KEYMAP", kfd)
    os.close(kfd)

    msg1, fds1 = recv_with_fd(conn)
    assert msg1 == b"WL_CREATE_POOL" and len(fds1) == 1, f"bad WL_CREATE_POOL: {msg1} {fds1}"
    pool_fd = fds1[0]

    msg2, _ = recv_with_fd(conn)
    assert msg2 == b"WL_COMMIT", f"bad WL_COMMIT: {msg2}"
    pixel = struct.unpack("<I", os.pread(pool_fd, 4, 64))[0]
    assert pixel == 0xCAFEBABE, f"expected 0xCAFEBABE from guest wl_shm, got {hex(pixel)}"
    os.close(pool_fd)
    conn.sendall(b"WL_FRAME_DONE")
    results["wayland"] = True
    conn.close()
    s.close()


def main() -> int:
    run_dir = Path(sys.argv[1])
    ready_file = Path(sys.argv[2])
    done_file = Path(sys.argv[3])
    run_dir.mkdir(parents=True, exist_ok=True)
    results: dict[str, bool] = {}

    threads = [
        threading.Thread(target=serve_framework, args=(run_dir, results), daemon=True),
        threading.Thread(target=serve_camera, args=(run_dir, results), daemon=True),
        threading.Thread(target=serve_wayland, args=(run_dir, results), daemon=True),
    ]
    for t in threads:
        t.start()

    while not all((run_dir / name).exists() for name in ("org.andy.Framework", "camera.sock", "wayland-0")):
        time.sleep(0.01)
    ready_file.write_text("ready\n")

    for t in threads:
        t.join(timeout=25.0)

    if results.get("framework") and results.get("camera") and results.get("wayland"):
        done_file.write_text("HOST_ALL_OK\n")
        return 0
    done_file.write_text(f"HOST_INCOMPLETE:{results}\n")
    return 1


if __name__ == "__main__":
    raise SystemExit(main())
