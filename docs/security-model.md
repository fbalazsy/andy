# Security & Isolation Model

`andy` is designed to provide full bare-metal Linux capabilities alongside stock
Android without weakening Android's verified boot, SELinux, or application
isolation boundaries.

## Core Invariants

1. **Zero Root / `su` Escalation:** Neither Android nor the Linux container ships
   `su`, `magisk`, or writable `/system` mounts.
2. **Production Cleanliness:** `adb_enabled=0` and empty `AccessibilityServices`
   are enforced as invariants in production builds and blocked from modification
   through the agent broker.
3. **Kernel-Authenticated Local IPC:** Linux <-> Android control uses
   `AF_UNIX` sockets authenticated via kernel `SO_PEERCRED` UID checks and
   SELinux policy (`u:object_r:andy_*`). No localhost TCP server is exposed.
4. **User 0 Strict Scoping:** `AndyAgentCore` deliberately omits
   `INTERACT_ACROSS_USERS` permissions so secondary profiles remain unreachable.
5. **Sensitive App Protection:** Password managers, MFA authenticators, payment
   apps, and `FLAG_SECURE` windows are fail-closed against automated UI scraping
   and OTP exfiltration.
6. **Hardware TEE Biometrics:** Privileged Tier-2 operations (package install,
   telephony actions, peer enrollment, OTA apply) require hardware KeyMint TEE
   ECDSA P-256 `BiometricPrompt` confirmation.
