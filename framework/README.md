# `AndyFramework`

Platform-signed Android system service (`org.andy.framework`) implementing the
`org.andy.*` Varlink interfaces over Android hardware, telephony, Camera2,
audio, VirtualDisplay app windows, orientation, and KeyMint TEE biometrics on a
kernel `SO_PEERCRED`-authenticated `AF_UNIX` socket
(`/run/andy/org.andy.Framework`, `/data/andy/run/org.andy.Framework` on the
Android side).

- `src/org/andy/framework/varlink/` — Generated Varlink server stubs from
  `spec/interfaces/` (`./tools/andy-spec gen`).
- `src/org/andy/framework/impl/` & `src/org/andy/framework/service/` — Android
  service implementations, `AndroidManifest.xml`, `privapp-permissions`, and
  SELinux policy (`sepolicy/`), built in AOSP via `Android.bp`.
