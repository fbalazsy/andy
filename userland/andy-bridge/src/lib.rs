//! Zero-friction continuity for `omandy` (`refphone`):
//! 1. Bidirectional Wayland <-> Android MIME clipboard sync (`text/plain`, `image/png`, `image/jpeg`)
//!    strictly honoring `EXTRA_IS_SENSITIVE`, protected banking/credential packages, and OTP guards.
//! 2. Smart `omandy-open` (`xdg-open`) router (`payme.sk` -> Example Bank, `tel:`/`geo:`/`sms:` ->
//!    Android via `OmandyAndyBridge`, standard web -> Linux Firefox).
//! 3. Android `Share Sheet` (`ACTION_SEND`) inbox ingestor staging PDFs/images/URLs into `~/Phone/Inbox/`.

pub mod clipboard;
pub mod router;
pub mod share;
