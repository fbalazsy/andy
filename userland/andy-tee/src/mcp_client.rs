//! Line-delimited JSON-RPC 2.0 AF_UNIX client for `OmandyAndyBridge` Tier-2
//! `phone.approval.request` / biometric approval flow with strict timeout handling.

use crate::protocol::{ApprovalChallenge, SignedApproval};
use crate::verify::ApprovalError;
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, ErrorKind, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

#[derive(Debug, Clone)]
pub struct ApprovalOutcome {
    pub challenge: ApprovalChallenge,
    pub signed: SignedApproval,
}

/// Client talking to `/run/omandy/mcp.sock` for Tier-2 hardware biometric challenges.
pub struct McpApprovalClient {
    socket_path: PathBuf,
    timeout: Duration,
    next_id: AtomicU64,
}

impl McpApprovalClient {
    pub fn new(socket_path: impl Into<PathBuf>, timeout: Duration) -> Self {
        Self {
            socket_path: socket_path.into(),
            timeout,
            next_id: AtomicU64::new(1),
        }
    }

    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    /// Requests a single-use Tier-2 biometric challenge from `OmandyAndyBridge` and awaits
    /// either an inline signed approval (interactive BiometricPrompt mode) or follows up
    /// with `phone.approval.await` for the issued `challengeId`.
    pub fn request_biometric_approval(
        &self,
        tool: &str,
        arguments: &Value,
        human_summary: &str,
    ) -> Result<ApprovalOutcome, ApprovalError> {
        let req_res = self.call_tool(
            "phone.approval.request",
            json!({
                "tool": tool,
                "arguments": arguments,
                "summary": human_summary,
                "await_biometric": true,
                "timeout_ms": self.timeout.as_millis() as u64,
            }),
        )?;

        if req_res
            .get("isError")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            let text = extract_text(&req_res);
            return Err(classify_error(&text));
        }

        let sc = req_res
            .get("structuredContent")
            .ok_or_else(|| ApprovalError::Transport("missing structuredContent in approval response".into()))?;

        // Support both combined {challenge, approval} and direct ApprovalChallenge shapes.
        let (challenge, inline_approval) = if let Some(ch_val) = sc.get("challenge") {
            let ch: ApprovalChallenge = serde_json::from_value(ch_val.clone())
                .map_err(|e| ApprovalError::Transport(format!("decode challenge: {e}")))?;
            if sc
                .get("denied")
                .and_then(Value::as_bool)
                .unwrap_or(false)
            {
                let reason = sc
                    .get("reason")
                    .and_then(Value::as_str)
                    .unwrap_or("user cancelled BiometricPrompt");
                return Err(ApprovalError::Denied(reason.to_string()));
            }
            let signed = sc
                .get("approval")
                .and_then(|v| serde_json::from_value::<SignedApproval>(v.clone()).ok());
            (ch, signed)
        } else {
            let ch: ApprovalChallenge = serde_json::from_value(sc.clone())
                .map_err(|e| ApprovalError::Transport(format!("decode ApprovalChallenge: {e}")))?;
            (ch, None)
        };

        if let Some(signed) = inline_approval {
            return Ok(ApprovalOutcome { challenge, signed });
        }

        // Two-step flow: await physical fingerprint signature for challengeId.
        let wait_res = self.call_tool(
            "phone.approval.await",
            json!({
                "challenge_id": challenge.challenge_id,
                "timeout_ms": self.timeout.as_millis() as u64,
            }),
        )?;

        if wait_res
            .get("isError")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            let text = extract_text(&wait_res);
            return Err(classify_error(&text));
        }

        let wait_sc = wait_res
            .get("structuredContent")
            .ok_or_else(|| ApprovalError::Transport("missing structuredContent in approval.await".into()))?;

        if wait_sc
            .get("denied")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            let reason = wait_sc
                .get("reason")
                .and_then(Value::as_str)
                .unwrap_or("user denied BiometricPrompt");
            return Err(ApprovalError::Denied(reason.to_string()));
        }

        let signed: SignedApproval = if let Some(ap) = wait_sc.get("approval") {
            serde_json::from_value(ap.clone())
        } else {
            serde_json::from_value(wait_sc.clone())
        }
        .map_err(|e| ApprovalError::Transport(format!("decode SignedApproval: {e}")))?;

        Ok(ApprovalOutcome { challenge, signed })
    }

    pub fn call_tool(&self, name: &str, arguments: Value) -> Result<Value, ApprovalError> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let payload = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "tools/call",
            "params": {
                "name": name,
                "arguments": arguments,
            }
        });
        let raw_req = serde_json::to_string(&payload)
            .map_err(|e| ApprovalError::Transport(format!("encode request: {e}")))?;

        let mut stream = UnixStream::connect(&self.socket_path).map_err(|e| {
            ApprovalError::Transport(format!("connect {}: {e}", self.socket_path.display()))
        })?;
        stream
            .set_read_timeout(Some(self.timeout))
            .map_err(|e| ApprovalError::Transport(format!("set_read_timeout: {e}")))?;
        stream
            .set_write_timeout(Some(self.timeout))
            .map_err(|e| ApprovalError::Transport(format!("set_write_timeout: {e}")))?;

        stream
            .write_all(format!("{raw_req}\n").as_bytes())
            .map_err(|e| map_io_err("write", e))?;
        stream.flush().map_err(|e| map_io_err("flush", e))?;

        let mut reader = BufReader::new(stream);
        let mut line = String::new();
        let n = reader
            .read_line(&mut line)
            .map_err(|e| map_io_err("read", e))?;
        if n == 0 {
            return Err(ApprovalError::Transport(
                "MCP server closed connection without response".into(),
            ));
        }

        let parsed: Value = serde_json::from_str(line.trim())
            .map_err(|e| ApprovalError::Transport(format!("invalid JSON-RPC response: {e}")))?;
        if let Some(err) = parsed.get("error") {
            let msg = err
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("unknown JSON-RPC error");
            return Err(classify_error(msg));
        }
        parsed
            .get("result")
            .cloned()
            .ok_or_else(|| ApprovalError::Transport("missing result in JSON-RPC response".into()))
    }
}

fn map_io_err(op: &str, err: std::io::Error) -> ApprovalError {
    match err.kind() {
        ErrorKind::TimedOut | ErrorKind::WouldBlock => {
            ApprovalError::Timeout(format!("MCP {op} timed out waiting for BiometricPrompt"))
        }
        _ => ApprovalError::Transport(format!("MCP {op} failed: {err}")),
    }
}

fn extract_text(result: &Value) -> String {
    result
        .pointer("/content/0/text")
        .and_then(Value::as_str)
        .unwrap_or("approval rejected")
        .to_string()
}

fn classify_error(msg: &str) -> ApprovalError {
    let lower = msg.to_ascii_lowercase();
    if lower.contains("timeout") || lower.contains("timed out") {
        ApprovalError::Timeout(msg.to_string())
    } else if lower.contains("denied")
        || lower.contains("cancel")
        || lower.contains("rejected")
        || lower.contains("negative button")
    {
        ApprovalError::Denied(msg.to_string())
    } else {
        ApprovalError::Transport(msg.to_string())
    }
}
