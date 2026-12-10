# `AndyAgentCore`

Platform-signed Android system service (`org.andy.agentcore`) bridging Android
hardware, telephony, Camera2, audio, VirtualDisplay app windows, orientation,
and KeyMint TEE biometrics to the Linux container over a kernel
`SO_PEERCRED`-authenticated `AF_UNIX` socket (`/run/andy/mcp.sock`).

- `aosp/` — Android service source, `AndroidManifest.xml`, `privapp-permissions`,
  and SELinux policy (`aosp/sepolicy/`), built in AOSP via `Android.bp`.
- `src/` — Host JVM unit test suite verifying capability policy, sensitive-app
  redaction, TEE biometric gating, and payment payload validation:

```bash
gradle -p agent-core test
```
