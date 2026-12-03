use serde::{Deserialize, Serialize, Serializer};
use serde_json::{Map, Value};

use crate::peer::RpcError;

pub const JSONRPC: &str = "2.0";

#[derive(Clone, PartialEq, Eq, Hash, Debug)]
pub enum Id {
    Num(u64),
    Str(String),
    Other(String),
}

impl Id {
    pub fn from_json(v: &Value) -> Option<Self> {
        match v {
            Value::Number(n) => n.as_u64().map(Id::Num),
            Value::String(s) => Some(Id::Str(s.clone())),
            _ => None,
        }
    }

    pub fn as_num(&self) -> Option<u64> {
        match self {
            Id::Num(n) => Some(*n),
            Id::Str(s) => s.parse().ok(),
            Id::Other(_) => None,
        }
    }
}

impl Serialize for Id {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        match self {
            Id::Num(n) => s.serialize_u64(*n),
            Id::Str(t) => s.serialize_str(t),
            Id::Other(json) => serde_json::from_str::<Value>(json)
                .unwrap_or(Value::Null)
                .serialize(s),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct Request<'a, P> {
    pub jsonrpc: &'static str,
    pub id: u64,
    pub method: &'a str,
    pub params: P,
}

impl<'a, P> Request<'a, P> {
    pub fn new(id: u64, method: &'a str, params: P) -> Self {
        Self {
            jsonrpc: JSONRPC,
            id,
            method,
            params,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct Notification<'a, P> {
    pub jsonrpc: &'static str,
    pub method: &'a str,
    pub params: P,
}

impl<'a, P> Notification<'a, P> {
    pub fn new(method: &'a str, params: P) -> Self {
        Self {
            jsonrpc: JSONRPC,
            method,
            params,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct Response<'a, R, I = Id> {
    pub jsonrpc: &'static str,
    pub id: &'a I,
    pub result: R,
}

impl<'a, R, I> Response<'a, R, I> {
    pub fn new(id: &'a I, result: R) -> Self {
        Self {
            jsonrpc: JSONRPC,
            id,
            result,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct ErrorResponse<'a, I = Id> {
    pub jsonrpc: &'static str,
    pub id: Option<&'a I>,
    pub error: ErrorObject,
}

impl<'a, I> ErrorResponse<'a, I> {
    pub fn new(id: &'a I, error: ErrorObject) -> Self {
        Self {
            jsonrpc: JSONRPC,
            id: Some(id),
            error,
        }
    }
}

impl ErrorResponse<'_> {
    pub fn unaddressed(error: ErrorObject) -> Self {
        Self {
            jsonrpc: JSONRPC,
            id: None,
            error,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ErrorObject {
    pub code: i64,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
}

impl ErrorObject {
    pub fn new(code: i64, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            data: None,
        }
    }

    fn lenient(v: Value) -> Option<Self> {
        let Value::Object(mut fields) = v else {
            return None;
        };
        Some(Self {
            code: fields.get("code").and_then(Value::as_i64).unwrap_or(0),
            message: match fields.remove("message") {
                Some(Value::String(m)) => m,
                _ => "unknown error".to_string(),
            },
            data: fields.remove("data"),
        })
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Incoming {
    pub id: Option<Id>,
    pub odd_id: Option<Id>,
    pub method: Option<String>,
    pub params: Option<Value>,
    pub result: Option<Value>,
    pub error: Option<ErrorObject>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Malformed {
    NotJson,
    NotAnObject,
    Batch,
}

pub fn encode<T: Serialize>(msg: &T) -> Result<Vec<u8>, RpcError> {
    let mut line = serde_json::to_vec(msg).map_err(|e| RpcError::Encode(e.to_string()))?;
    line.push(b'\n');
    Ok(line)
}

pub fn decode(line: &[u8]) -> Result<Incoming, Malformed> {
    decode_object(line).map(incoming)
}

pub fn decode_object(line: &[u8]) -> Result<Map<String, Value>, Malformed> {
    match serde_json::from_slice::<Value>(line) {
        Ok(Value::Object(fields)) => Ok(fields),
        Ok(Value::Array(_)) => Err(Malformed::Batch),
        Ok(_) => Err(Malformed::NotAnObject),
        Err(_) => Err(Malformed::NotJson),
    }
}

fn incoming(mut fields: Map<String, Value>) -> Incoming {
    let id = fields.get("id").and_then(Id::from_json);
    let odd_id = match (&id, fields.get("id")) {
        (None, Some(raw)) => Some(Id::Other(raw.to_string())),
        _ => None,
    };
    let answered = fields.contains_key("result");
    Incoming {
        id,
        odd_id,
        method: match fields.remove("method") {
            Some(Value::String(m)) => Some(m),
            _ => None,
        },
        params: fields
            .remove("params")
            .filter(|p| p.is_object() || p.is_array()),
        result: fields.remove("result"),
        error: fields.remove("error").and_then(|e| match e {
            Value::Object(_) => ErrorObject::lenient(e),
            _ if answered => None,
            _ => Some(ErrorObject::new(0, "unknown error")),
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Value};

    #[test]
    fn each_outgoing_message_is_one_line_of_json() {
        let id = Id::Str("a\nb".into());
        let lines = [
            encode(&Request::new(7, "tools/call", json!({"text": "one\ntwo"}))).unwrap(),
            encode(&Notification::new(
                "notifications/cancelled",
                json!({"why": "x\ny"}),
            ))
            .unwrap(),
            encode(&Response::new(&id, json!({"ok": "\n"}))).unwrap(),
            encode(&ErrorResponse::new(
                &id,
                ErrorObject::new(-32601, "no\nway"),
            ))
            .unwrap(),
            encode(&ErrorResponse::unaddressed(ErrorObject::new(-32700, "bad"))).unwrap(),
        ];
        for line in &lines {
            assert_eq!(line.last(), Some(&b'\n'));
            assert_eq!(line.iter().filter(|&&b| b == b'\n').count(), 1);
            let v: Value = serde_json::from_slice(line).unwrap();
            assert_eq!(v["jsonrpc"], "2.0");
        }
        let request: Value = serde_json::from_slice(&lines[0]).unwrap();
        assert_eq!(
            request,
            json!({"jsonrpc": "2.0", "id": 7, "method": "tools/call", "params": {"text": "one\ntwo"}})
        );
        let unaddressed: Value = serde_json::from_slice(&lines[4]).unwrap();
        assert_eq!(unaddressed["id"], Value::Null);
        assert!(unaddressed["error"].get("data").is_none());
        let echoed: Value =
            serde_json::from_slice(&encode(&Response::new(&json!("x-1"), json!(null))).unwrap())
                .unwrap();
        assert_eq!(echoed["id"], "x-1");
    }

    #[test]
    fn a_string_id_that_is_a_number_matches() {
        let msg = decode(br#"{"jsonrpc":"2.0","id":"42","result":{}}"#).unwrap();
        assert_eq!(msg.id.as_ref().and_then(Id::as_num), Some(42));
        let msg = decode(br#"{"jsonrpc":"2.0","id":42,"result":{}}"#).unwrap();
        assert_eq!(msg.id, Some(Id::Num(42)));
        let msg = decode(br#"{"jsonrpc":"2.0","id":"abc","method":"ping"}"#).unwrap();
        assert_eq!(msg.id, Some(Id::Str("abc".into())));
        assert_eq!(Id::Num(42).as_num(), Some(42));
        assert_eq!(Id::Str("abc".into()).as_num(), None);
        let msg =
            decode(br#"{"jsonrpc":"2.0","id":null,"error":{"code":1,"message":"m"}}"#).unwrap();
        assert_eq!(msg.id, None);
    }

    #[test]
    fn a_field_of_the_wrong_type_is_absent_not_fatal() {
        let msg = decode(br#"{"id":{"x":1},"method":5,"params":"text","result":7}"#).unwrap();
        assert_eq!(msg.id, None);
        assert_eq!(msg.method, None);
        assert_eq!(msg.params, None);
        assert_eq!(msg.result, Some(json!(7)));
        assert_eq!(msg.error, None);

        let msg = decode(br#"{"id":-3,"method":"m","params":[1],"error":{"code":"x"}}"#).unwrap();
        assert_eq!(msg.id, None);
        assert_eq!(msg.method.as_deref(), Some("m"));
        assert_eq!(msg.params, Some(json!([1])));
        let error = msg
            .error
            .expect("an error object with bad fields is still an error");
        assert_eq!(error.code, 0);
        assert_eq!(error.message, "unknown error");

        let msg =
            decode(br#"{"id":1,"error":{"code":-32000,"message":"boom","data":[1]}}"#).unwrap();
        assert_eq!(
            msg.error,
            Some(ErrorObject {
                code: -32000,
                message: "boom".into(),
                data: Some(json!([1])),
            })
        );
    }

    #[test]
    fn an_error_that_is_not_an_object_is_still_an_error_when_there_is_no_result() {
        for error in ["null", "\"text\"", "5"] {
            let line = format!(r#"{{"jsonrpc":"2.0","id":1,"error":{error}}}"#);
            let msg = decode(line.as_bytes()).unwrap();
            assert_eq!(
                msg.error,
                Some(ErrorObject::new(0, "unknown error")),
                "{error}"
            );
        }
        let msg = decode(br#"{"jsonrpc":"2.0","id":1,"result":{},"error":null}"#).unwrap();
        assert_eq!((msg.error, msg.result), (None, Some(json!({}))));
    }

    #[test]
    fn an_id_hotl_cannot_use_is_kept_as_sent() {
        let msg = decode(br#"{"jsonrpc":"2.0","id":[1],"method":"m"}"#).unwrap();
        assert_eq!(msg.id, None);
        assert_eq!(msg.odd_id, Some(Id::Other("[1]".into())));
        let echoed: Value = serde_json::from_slice(
            &encode(&Response::new(&msg.odd_id.unwrap(), json!(null))).unwrap(),
        )
        .unwrap();
        assert_eq!(echoed["id"], json!([1]));
        let msg = decode(br#"{"jsonrpc":"2.0","id":"7","method":"m"}"#).unwrap();
        assert_eq!((msg.id, msg.odd_id), (Some(Id::Str("7".into())), None));
    }

    #[test]
    fn an_array_is_reported_as_a_batch() {
        assert_eq!(
            decode(br#"[{"id":1,"result":{}}]"#).err(),
            Some(Malformed::Batch)
        );
        assert_eq!(decode(b"not json").err(), Some(Malformed::NotJson));
        assert_eq!(decode(b"\xff\xfe").err(), Some(Malformed::NotJson));
        assert_eq!(decode(b"17").err(), Some(Malformed::NotAnObject));
        assert_eq!(decode(br#""text""#).err(), Some(Malformed::NotAnObject));
    }
}
