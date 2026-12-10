//! Per-app `VirtualDisplay` -> Wayland `wl_surface` (`xdg_toplevel`) session manager.
//!
//! Every window request passes `WindowEmbeddingGuard` first; protected banking/credential,
//! `FLAG_SECURE`, biometric, and VoLTE windows are unconditionally rejected from
//! `VirtualDisplay` creation and redirected to native primary display 0.

use crate::guard::{BlockReason, EmbeddingDecision, WindowEmbedRequest, WindowEmbeddingGuard};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EmbeddedAndroidWindow {
    pub window_id: u64,
    pub package_name: String,
    pub virtual_display_id: i32,
    pub surface_id: u32,
    pub width: u32,
    pub height: u32,
    pub density_dpi: u32,
    pub frames_presented: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum OpenWindowResult {
    Embedded(EmbeddedAndroidWindow),
    RedirectedToNativePrimary {
        package_name: String,
        reason: BlockReason,
        display_id: i32,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum WindowInputEvent {
    PointerClick { x: i32, y: i32, button: u32 },
    TouchTap { x: i32, y: i32 },
    KeyPress { scancode: u32, pressed: bool },
}

pub struct VirtualDisplayWindowBridge {
    guard: WindowEmbeddingGuard,
    next_window_id: u64,
    next_display_id: i32,
    next_surface_id: u32,
    windows: BTreeMap<u64, EmbeddedAndroidWindow>,
}

impl Default for VirtualDisplayWindowBridge {
    fn default() -> Self {
        Self::new(WindowEmbeddingGuard::new())
    }
}

impl VirtualDisplayWindowBridge {
    pub fn new(guard: WindowEmbeddingGuard) -> Self {
        Self {
            guard,
            next_window_id: 1,
            next_display_id: 100, // VirtualDisplays start at 100 to never collide with physical 0/1
            next_surface_id: 10,
            windows: BTreeMap::new(),
        }
    }

    pub fn open_window(
        &mut self,
        req: &WindowEmbedRequest,
        width: u32,
        height: u32,
        density_dpi: u32,
    ) -> Result<OpenWindowResult, String> {
        if width < 160 || height < 160 || density_dpi < 120 {
            return Err("invalid VirtualDisplay dimensions or density".into());
        }
        match self.guard.evaluate(req) {
            EmbeddingDecision::FallbackToPrimaryNativeDisplay {
                reason,
                target_display_id,
            } => Ok(OpenWindowResult::RedirectedToNativePrimary {
                package_name: req.package_name.clone(),
                reason,
                display_id: target_display_id,
            }),
            EmbeddingDecision::AllowVirtualDisplay => {
                let win = EmbeddedAndroidWindow {
                    window_id: self.next_window_id,
                    package_name: req.package_name.clone(),
                    virtual_display_id: self.next_display_id,
                    surface_id: self.next_surface_id,
                    width,
                    height,
                    density_dpi,
                    frames_presented: 0,
                };
                self.next_window_id += 1;
                self.next_display_id += 1;
                self.next_surface_id += 1;
                self.windows.insert(win.window_id, win.clone());
                Ok(OpenWindowResult::Embedded(win))
            }
        }
    }

    /// Handles `xdg_toplevel.configure` resize from Hyprland -> resizes the Android `VirtualDisplay`.
    pub fn resize_window(
        &mut self,
        window_id: u64,
        new_width: u32,
        new_height: u32,
    ) -> Result<&EmbeddedAndroidWindow, String> {
        if new_width < 160 || new_height < 160 {
            return Err("resize dimensions below minimum 160x160".into());
        }
        let win = self
            .windows
            .get_mut(&window_id)
            .ok_or_else(|| format!("unknown window_id {window_id}"))?;
        win.width = new_width;
        win.height = new_height;
        Ok(win)
    }

    /// Enforces runtime `FLAG_SECURE` escalation: if an already-embedded app transitions to a
    /// `FLAG_SECURE` screen (e.g., an in-app payment/password modal), immediately tear down its
    /// `VirtualDisplay` and signal fallback to primary display 0.
    pub fn on_frame_commit(
        &mut self,
        window_id: u64,
        frame_is_flag_secure: bool,
    ) -> Result<Option<OpenWindowResult>, String> {
        if frame_is_flag_secure {
            let removed = self
                .windows
                .remove(&window_id)
                .ok_or_else(|| format!("unknown window_id {window_id}"))?;
            return Ok(Some(OpenWindowResult::RedirectedToNativePrimary {
                package_name: removed.package_name,
                reason: BlockReason::FlagSecureWindow,
                display_id: 0,
            }));
        }
        let win = self
            .windows
            .get_mut(&window_id)
            .ok_or_else(|| format!("unknown window_id {window_id}"))?;
        win.frames_presented += 1;
        Ok(None)
    }

    /// Translates a Wayland surface input event into coordinates bound to the window's `VirtualDisplay`.
    pub fn route_input(
        &self,
        window_id: u64,
        ev: &WindowInputEvent,
    ) -> Result<(i32, WindowInputEvent), String> {
        let win = self
            .windows
            .get(&window_id)
            .ok_or_else(|| format!("unknown window_id {window_id}"))?;
        let clamped = match *ev {
            WindowInputEvent::PointerClick { x, y, button } => WindowInputEvent::PointerClick {
                x: x.clamp(0, win.width as i32 - 1),
                y: y.clamp(0, win.height as i32 - 1),
                button,
            },
            WindowInputEvent::TouchTap { x, y } => WindowInputEvent::TouchTap {
                x: x.clamp(0, win.width as i32 - 1),
                y: y.clamp(0, win.height as i32 - 1),
            },
            other => other,
        };
        Ok((win.virtual_display_id, clamped))
    }

    pub fn close_window(&mut self, window_id: u64) -> Option<EmbeddedAndroidWindow> {
        self.windows.remove(&window_id)
    }

    pub fn active_windows(&self) -> Vec<&EmbeddedAndroidWindow> {
        self.windows.values().collect()
    }
}
