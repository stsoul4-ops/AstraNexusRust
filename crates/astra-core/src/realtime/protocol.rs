use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::config::POLLING_MAX_BATCH_BYTES;
use crate::error::{CoreError, CoreResult};

/// ASCII Record Separator (`0x1e`) used by Engine.IO v4 HTTP long-polling to delimit batched packets.
pub const ENGINE_IO_BATCH_SEPARATOR: char = '\x1e';

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EngineIoOpen {
    pub sid: String,
    #[serde(default)]
    pub upgrades: Vec<String>,
    #[serde(default = "default_ping_interval")]
    pub ping_interval: u64,
    #[serde(default = "default_ping_timeout")]
    pub ping_timeout: u64,
    #[serde(default)]
    pub max_payload: Option<usize>,
}

fn default_ping_interval() -> u64 {
    25_000
}

fn default_ping_timeout() -> u64 {
    20_000
}

#[derive(Debug, Clone, PartialEq)]
pub enum SocketIoPacket {
    /// `40` or `40{"token":"..."}` (default namespace `/`)
    Connect(Option<Value>),
    /// `41`
    Disconnect,
    /// `42["event", ...]` or `42<ackId>["event", ...]`
    Event {
        ack_id: Option<u64>,
        name: String,
        args: Vec<Value>,
    },
    /// `43<ackId>[...]`
    Ack { ack_id: u64, args: Vec<Value> },
    /// `44{"message":"..."}`
    ConnectError(Value),
}

#[derive(Debug, Clone, PartialEq)]
pub enum EngineIoPacket {
    /// `0{...}`
    Open(EngineIoOpen),
    /// `1`
    Close,
    /// `2` (or `2probe`)
    Ping(String),
    /// `3` (or `3probe`)
    Pong(String),
    /// `4<socket.io payload>`
    Message(SocketIoPacket),
    /// `5`
    Upgrade,
    /// `6`
    Noop,
}

impl SocketIoPacket {
    pub fn encode(&self) -> String {
        match self {
            Self::Connect(None) => "0".to_string(),
            Self::Connect(Some(auth)) => {
                format!("0{}", serde_json::to_string(auth).unwrap_or_default())
            }
            Self::Disconnect => "1".to_string(),
            Self::Event { ack_id, name, args } => {
                let mut arr = Vec::with_capacity(args.len() + 1);
                arr.push(Value::String(name.clone()));
                arr.extend(args.iter().cloned());
                let json = serde_json::to_string(&arr).unwrap_or_else(|_| "[]".to_string());
                match ack_id {
                    Some(id) => format!("2{id}{json}"),
                    None => format!("2{json}"),
                }
            }
            Self::Ack { ack_id, args } => {
                let json = serde_json::to_string(args).unwrap_or_else(|_| "[]".to_string());
                format!("3{ack_id}{json}")
            }
            Self::ConnectError(val) => {
                format!("4{}", serde_json::to_string(val).unwrap_or_default())
            }
        }
    }

    pub fn decode(raw: &str) -> CoreResult<Self> {
        let mut chars = raw.chars();
        let kind = chars
            .next()
            .ok_or_else(|| CoreError::Protocol("empty Socket.IO packet".into()))?;
        let mut rest = chars.as_str();

        // Skip optional custom namespace prefix `/ns,` if present (Astra uses default `/` namespace).
        if rest.starts_with('/')
            && let Some(comma) = rest.find(',')
        {
            rest = &rest[comma + 1..];
        }

        match kind {
            '0' => {
                if rest.is_empty() {
                    Ok(Self::Connect(None))
                } else {
                    let v: Value = serde_json::from_str(rest)?;
                    Ok(Self::Connect(Some(v)))
                }
            }
            '1' => Ok(Self::Disconnect),
            '2' => {
                let (ack_id, json_part) = split_optional_ack_id(rest);
                let arr: Vec<Value> = serde_json::from_str(json_part)?;
                if arr.is_empty() {
                    return Err(CoreError::Protocol("Socket.IO event missing name".into()));
                }
                let name = arr[0]
                    .as_str()
                    .ok_or_else(|| {
                        CoreError::Protocol("Socket.IO event name is not a string".into())
                    })?
                    .to_string();
                let args = arr.into_iter().skip(1).collect();
                Ok(Self::Event { ack_id, name, args })
            }
            '3' => {
                let (ack_id, json_part) = split_optional_ack_id(rest);
                let ack_id = ack_id.ok_or_else(|| {
                    CoreError::Protocol("Socket.IO ack packet missing ack_id".into())
                })?;
                let args: Vec<Value> = serde_json::from_str(json_part)?;
                Ok(Self::Ack { ack_id, args })
            }
            '4' => {
                let val = if rest.is_empty() {
                    Value::Null
                } else {
                    serde_json::from_str(rest).unwrap_or_else(|_| Value::String(rest.to_string()))
                };
                Ok(Self::ConnectError(val))
            }
            other => Err(CoreError::Protocol(format!(
                "unsupported Socket.IO packet type '{other}'"
            ))),
        }
    }
}

impl EngineIoPacket {
    pub fn encode(&self) -> String {
        match self {
            Self::Open(open) => format!("0{}", serde_json::to_string(open).unwrap_or_default()),
            Self::Close => "1".to_string(),
            Self::Ping(data) => format!("2{data}"),
            Self::Pong(data) => format!("3{data}"),
            Self::Message(sio) => format!("4{}", sio.encode()),
            Self::Upgrade => "5".to_string(),
            Self::Noop => "6".to_string(),
        }
    }

    pub fn decode(raw: &str) -> CoreResult<Self> {
        let mut chars = raw.chars();
        let kind = chars
            .next()
            .ok_or_else(|| CoreError::Protocol("empty Engine.IO packet".into()))?;
        let rest = chars.as_str();
        match kind {
            '0' => {
                let open: EngineIoOpen = serde_json::from_str(rest)?;
                Ok(Self::Open(open))
            }
            '1' => Ok(Self::Close),
            '2' => Ok(Self::Ping(rest.to_string())),
            '3' => Ok(Self::Pong(rest.to_string())),
            '4' => Ok(Self::Message(SocketIoPacket::decode(rest)?)),
            '5' => Ok(Self::Upgrade),
            '6' => Ok(Self::Noop),
            other => Err(CoreError::Protocol(format!(
                "unsupported Engine.IO packet type '{other}'"
            ))),
        }
    }
}

/// Decodes an Engine.IO v4 HTTP polling response body (`packet1\x1epacket2\x1e...`).
pub fn decode_polling_payload(body: &str) -> CoreResult<Vec<EngineIoPacket>> {
    if body.is_empty() {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    for segment in body.split(ENGINE_IO_BATCH_SEPARATOR) {
        if segment.is_empty() {
            continue;
        }
        out.push(EngineIoPacket::decode(segment)?);
    }
    Ok(out)
}

/// Encodes Engine.IO packets into HTTP polling POST batches strictly bounded by `max_batch_bytes`
/// (default `POLLING_MAX_BATCH_BYTES = 9_000` so every POST stays safely under 16 KB TSPU!).
pub fn encode_polling_batches(packets: &[EngineIoPacket], max_batch_bytes: usize) -> Vec<String> {
    let limit = max_batch_bytes.max(512);
    let mut batches = Vec::new();
    let mut current = String::new();

    for pkt in packets {
        let encoded = pkt.encode();
        if current.is_empty() {
            current = encoded;
        } else if current.len() + 1 + encoded.len() <= limit {
            current.push(ENGINE_IO_BATCH_SEPARATOR);
            current.push_str(&encoded);
        } else {
            batches.push(std::mem::take(&mut current));
            current = encoded;
        }
    }
    if !current.is_empty() {
        batches.push(current);
    }
    batches
}

pub fn encode_default_polling_batches(packets: &[EngineIoPacket]) -> Vec<String> {
    encode_polling_batches(packets, POLLING_MAX_BATCH_BYTES)
}

fn split_optional_ack_id(s: &str) -> (Option<u64>, &str) {
    let digit_end = s.find(|c: char| !c.is_ascii_digit()).unwrap_or(s.len());
    if digit_end == 0 {
        (None, s)
    } else {
        let id = s[..digit_end].parse::<u64>().ok();
        (id, &s[digit_end..])
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn encodes_and_decodes_all_engine_and_socket_io_v4_packets() {
        let open_raw = r#"0{"sid":"abc123","upgrades":["websocket"],"pingInterval":25000,"pingTimeout":20000,"maxPayload":1000000}"#;
        let open = EngineIoPacket::decode(open_raw).expect("open");
        assert!(matches!(open, EngineIoPacket::Open(ref o) if o.sid == "abc123"));

        let connect =
            EngineIoPacket::Message(SocketIoPacket::Connect(Some(json!({"token": "tok_1"}))));
        assert_eq!(connect.encode(), r#"40{"token":"tok_1"}"#);
        assert_eq!(EngineIoPacket::decode(&connect.encode()).unwrap(), connect);

        let ev_ack = EngineIoPacket::Message(SocketIoPacket::Event {
            ack_id: Some(7),
            name: "chat:consume_view_once".into(),
            args: vec![json!({"channelId": "dm:a_b", "messageId": "m1"})],
        });
        let wire = ev_ack.encode();
        assert_eq!(
            wire,
            r#"427["chat:consume_view_once",{"channelId":"dm:a_b","messageId":"m1"}]"#
        );
        assert_eq!(EngineIoPacket::decode(&wire).unwrap(), ev_ack);

        let ack_resp = EngineIoPacket::decode(r#"437[{"ok":true,"text":"hi"}]"#).expect("ack");
        assert_eq!(
            ack_resp,
            EngineIoPacket::Message(SocketIoPacket::Ack {
                ack_id: 7,
                args: vec![json!({"ok": true, "text": "hi"})],
            })
        );

        let conn_err = EngineIoPacket::decode(r#"44{"message":"unauthorized"}"#).expect("err");
        assert_eq!(
            conn_err,
            EngineIoPacket::Message(SocketIoPacket::ConnectError(
                json!({"message": "unauthorized"})
            ))
        );
    }

    #[test]
    fn splits_polling_batches_under_9kb_tspu_limit() {
        let big = "x".repeat(3_500);
        let pkts: Vec<EngineIoPacket> = (0..5)
            .map(|i| {
                EngineIoPacket::Message(SocketIoPacket::Event {
                    ack_id: None,
                    name: "chat:typing".into(),
                    args: vec![json!({"i": i, "pad": big})],
                })
            })
            .collect();

        let batches = encode_default_polling_batches(&pkts);
        assert!(batches.len() >= 3);
        let mut decoded_all = Vec::new();
        for b in &batches {
            assert!(b.len() <= POLLING_MAX_BATCH_BYTES);
            decoded_all.extend(decode_polling_payload(b).expect("decode batch"));
        }
        assert_eq!(decoded_all.len(), 5);
    }
}
