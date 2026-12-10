# AVB Signing & Flash Planning

Tools for signing custom Android Verified Boot (`vbmeta`) images and generating
read-only device flash plans:

- `andy-avb` — composes and verifies custom AVB `vbmeta` images and extracts
  `avb_custom_key.bin` for Tier-S bootloader relock
  (`python3 signing/andy-avb --help`).
- `andy-flash` — validates a probed `device.toml` + image bundle and prints a
  guided fastboot plan, hard-blocking bootloader relock on non-Tier-S devices
  (`python3 signing/andy-flash --help`).

> Private signing keys (`keys/`, `*.pem`, `*.pk8`) are gitignored and must never
> be committed to a repository.
