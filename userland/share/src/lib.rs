//! Session-side sharing between Linux and Android:
//!
//! * `clipboard`: Wayland <-> Android clipboard synchronisation (`org.andy.Clipboard`);
//! * `router`: URI handler routing, Android schemes go to `org.andy.Apps.OpenUri`;
//! * `share`: inbox for items shared from Android apps.

pub mod clipboard;
pub mod router;
pub mod share;
