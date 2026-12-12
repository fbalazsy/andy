//! Minimal synchronous Varlink server framing (https://varlink.org/Method-Call).
//!
//! Every message is one JSON object terminated by a NUL byte. Calls are
//! answered in order on the connection that carried them. `oneway` calls get
//! no reply; `more` and `upgrade` are rejected because no supervisor method
//! streams or switches protocols.

use serde::Deserialize;
use serde_json::{json, Map, Value};
use std::io::{self, BufRead, Write};

/// Upper bound for one incoming message, NUL excluded.
pub const MAX_MESSAGE_BYTES: usize = 64 * 1024;

pub const SERVICE_INTERFACE: &str = "org.varlink.service";

pub const SERVICE_DESCRIPTION: &str = "\
# The Varlink Service Interface is provided by every varlink service. It
# describes the service and the interfaces it implements.
interface org.varlink.service

# Get a list of all the interfaces a service provides and information
# about the implementation.
method GetInfo() -> (
  vendor: string,
  product: string,
  version: string,
  url: string,
  interfaces: []string
)

# Get the description of an interface that is implemented by this service.
method GetInterfaceDescription(interface: string) -> (description: string)

# The requested interface was not found.
error InterfaceNotFound (interface: string)

# The requested method was not found
error MethodNotFound (method: string)

# The interface defines the requested method, but the service does not
# implement it.
error MethodNotImplemented (method: string)

# One of the passed parameters is invalid.
error InvalidParameter (parameter: string)

# Client is denied access
error PermissionDenied ()

# Method is expected to be called with 'more' set to true, but wasn't
error ExpectedMore ()
";

pub mod errors {
    pub const INTERFACE_NOT_FOUND: &str = "org.varlink.service.InterfaceNotFound";
    pub const METHOD_NOT_FOUND: &str = "org.varlink.service.MethodNotFound";
    pub const INVALID_PARAMETER: &str = "org.varlink.service.InvalidParameter";
    pub const PERMISSION_DENIED: &str = "org.varlink.service.PermissionDenied";
}

/// One decoded method call.
#[derive(Debug, Clone, Deserialize)]
pub struct Call {
    pub method: String,
    #[serde(default)]
    pub parameters: Option<Value>,
    #[serde(default)]
    pub oneway: bool,
    #[serde(default)]
    pub more: bool,
    #[serde(default)]
    pub upgrade: bool,
}

impl Call {
    /// Parameters as an object; absent or `null` parameters are an empty object.
    pub fn parameters(&self) -> Value {
        match &self.parameters {
            Some(Value::Object(m)) => Value::Object(m.clone()),
            _ => Value::Object(Map::new()),
        }
    }
}

/// Outcome of a call: reply parameters or a qualified error with parameters.
#[derive(Debug, Clone, PartialEq)]
pub enum Reply {
    Ok(Value),
    Err { error: String, parameters: Value },
}

impl Reply {
    pub fn empty() -> Self {
        Reply::Ok(json!({}))
    }

    pub fn error(name: &str, parameters: Value) -> Self {
        Reply::Err {
            error: name.to_string(),
            parameters,
        }
    }

    pub fn invalid_parameter(parameter: &str) -> Self {
        Self::error(errors::INVALID_PARAMETER, json!({ "parameter": parameter }))
    }

    pub fn permission_denied() -> Self {
        Self::error(errors::PERMISSION_DENIED, json!({}))
    }

    pub fn is_ok(&self) -> bool {
        matches!(self, Reply::Ok(_))
    }

    pub fn error_name(&self) -> Option<&str> {
        match self {
            Reply::Ok(_) => None,
            Reply::Err { error, .. } => Some(error),
        }
    }

    pub fn to_json(&self) -> Value {
        match self {
            Reply::Ok(p) => json!({ "parameters": p }),
            Reply::Err { error, parameters } => json!({ "error": error, "parameters": parameters }),
        }
    }
}

/// Reads one NUL-terminated message. Returns `Ok(None)` on a clean end of stream.
pub fn read_message<R: BufRead>(reader: &mut R) -> io::Result<Option<Vec<u8>>> {
    let mut buf = Vec::new();
    loop {
        let available = match reader.fill_buf() {
            Ok(b) => b,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        if available.is_empty() {
            return if buf.is_empty() {
                Ok(None)
            } else {
                Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "message not terminated by NUL",
                ))
            };
        }
        if let Some(pos) = available.iter().position(|&b| b == 0) {
            buf.extend_from_slice(&available[..pos]);
            reader.consume(pos + 1);
            break;
        }
        let n = available.len();
        buf.extend_from_slice(available);
        reader.consume(n);
        if buf.len() > MAX_MESSAGE_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "message exceeds size limit",
            ));
        }
    }
    if buf.len() > MAX_MESSAGE_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "message exceeds size limit",
        ));
    }
    Ok(Some(buf))
}

/// Writes one reply followed by the NUL terminator.
pub fn write_reply<W: Write>(writer: &mut W, reply: &Reply) -> io::Result<()> {
    let mut buf = serde_json::to_vec(&reply.to_json())?;
    buf.push(0);
    writer.write_all(&buf)?;
    writer.flush()
}

/// Writes an intermediate `continues: true` reply followed by the NUL terminator.
pub fn write_continues_reply<W: Write>(writer: &mut W, parameters: Value) -> io::Result<()> {
    let mut buf = serde_json::to_vec(&json!({ "parameters": parameters, "continues": true }))?;
    buf.push(0);
    writer.write_all(&buf)?;
    writer.flush()
}

/// Method names declared in an interface description.
pub fn idl_methods(description: &str) -> Vec<String> {
    let mut interface = "";
    let mut out = Vec::new();
    for line in description.lines() {
        let line = line.trim();
        if let Some(rest) = line.strip_prefix("interface ") {
            interface = rest.trim();
        } else if let Some(rest) = line.strip_prefix("method ") {
            if let Some(name) = rest.split('(').next() {
                out.push(format!("{interface}.{}", name.trim()));
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn reads_consecutive_nul_terminated_messages() {
        let mut r = Cursor::new(b"{\"a\":1}\0{\"b\":2}\0".to_vec());
        assert_eq!(read_message(&mut r).unwrap().unwrap(), b"{\"a\":1}");
        assert_eq!(read_message(&mut r).unwrap().unwrap(), b"{\"b\":2}");
        assert!(read_message(&mut r).unwrap().is_none());
    }

    #[test]
    fn rejects_unterminated_and_oversized_messages() {
        let mut r = Cursor::new(b"{\"a\":1}".to_vec());
        assert!(read_message(&mut r).is_err());
        let mut big = vec![b' '; MAX_MESSAGE_BYTES + 1];
        big.push(0);
        assert!(read_message(&mut Cursor::new(big)).is_err());
    }

    #[test]
    fn service_description_declares_standard_methods() {
        assert_eq!(
            idl_methods(SERVICE_DESCRIPTION),
            vec![
                "org.varlink.service.GetInfo",
                "org.varlink.service.GetInterfaceDescription"
            ]
        );
    }
}
