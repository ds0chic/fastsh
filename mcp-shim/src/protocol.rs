//! Only the envelope, call routing fields, and bounded handshake controls.
use anyhow::{ensure, Context, Result};
use serde::{
    de::{IgnoredAny, MapAccess, Visitor},
    Deserialize, Deserializer, Serialize,
};
use serde_json::{value::RawValue, Value};

#[derive(Clone, Debug, PartialEq, Eq, Hash, Deserialize, Serialize)]
#[serde(untagged)]
pub enum Id {
    Number(i64),
    Text(String),
}

impl Id {
    fn validate(&self) -> Result<()> {
        ensure!(
            !matches!(self, Self::Text(s) if s.len() > 2048),
            "request ID too long"
        );
        Ok(())
    }
}

fn result_object<'de, D: Deserializer<'de>>(d: D) -> Result<bool, D::Error> {
    struct Body;
    impl<'de> Visitor<'de> for Body {
        type Value = bool;
        fn expecting(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            out.write_str("an MCP result object")
        }
        fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<bool, A::Error> {
            while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
            Ok(true)
        }
    }
    d.deserialize_map(Body)
}

fn rpc_error<'de, D: Deserializer<'de>>(d: D) -> Result<bool, D::Error> {
    #[derive(Deserialize)]
    struct ErrorBody {
        #[serde(rename = "code")]
        _code: i64,
        #[serde(rename = "message")]
        _message: IgnoredAny,
    }
    ErrorBody::deserialize(d)?;
    Ok(true)
}

#[derive(Deserialize)]
pub struct Envelope {
    jsonrpc: String,
    pub id: Option<Id>,
    pub method: Option<String>,
    #[serde(default, deserialize_with = "result_object")]
    pub result: bool,
    #[serde(default, deserialize_with = "rpc_error")]
    error: bool,
}

impl Envelope {
    pub fn validate(&self) -> Result<()> {
        ensure!(self.jsonrpc == "2.0", "unexpected worker protocol");
        if let Some(id) = &self.id {
            id.validate()?;
            ensure!(
                self.method.is_none() && self.result != self.error,
                "expected a terminal reply"
            );
        } else {
            ensure!(
                !self.result
                    && !self.error
                    && self
                        .method
                        .as_ref()
                        .is_some_and(|s| s.starts_with("notifications/")),
                "expected a worker notification"
            );
        }
        Ok(())
    }
}

#[derive(Deserialize)]
struct Request<'a> {
    jsonrpc: String,
    id: Option<Id>,
    method: String,
    #[serde(borrow)]
    params: Option<&'a RawValue>,
}

#[derive(Deserialize)]
struct Tool<'a> {
    name: String,
    #[serde(borrow)]
    arguments: Option<&'a RawValue>,
}

#[derive(Deserialize)]
struct Action {
    action: String,
}

#[derive(Deserialize)]
struct Cancel {
    #[serde(rename = "requestId")]
    id: Id,
}

#[derive(Debug)]
pub enum Intent {
    Initialize(Option<String>),
    Initialized,
    Discover(Option<String>),
    Ping,
    List,
    Start,
    Cancel(Option<Id>),
    Other,
}

fn identity(params: &str, discover: bool) -> Option<String> {
    if params.len() > crate::frame::INLINE {
        return None;
    }
    let params: Value = serde_json::from_str(params).ok()?;
    let info = if discover {
        &params["_meta"]["io.modelcontextprotocol/clientInfo"]
    } else {
        &params["clientInfo"]
    };
    if !info.is_object() {
        return None;
    }
    let text = info.to_string();
    (text.len() <= 2048).then_some(text)
}

pub fn classify(line: &[u8]) -> Result<(Option<Id>, Intent)> {
    let req: Request<'_> = serde_json::from_slice(line)?;
    ensure!(req.jsonrpc == "2.0", "expected JSON-RPC 2.0");
    if let Some(id) = &req.id {
        id.validate()?;
    }
    let params = req.params.map_or("{}", RawValue::get);
    if req.method == "notifications/cancelled" {
        let target = serde_json::from_str::<Cancel>(params)
            .ok()
            .map(|cancel| cancel.id)
            .filter(|target| req.id.is_none() && target.validate().is_ok());
        return Ok((None, Intent::Cancel(target)));
    }
    let intent = match req.method.as_str() {
        "initialize" => Intent::Initialize(identity(params, false)),
        "notifications/initialized" => Intent::Initialized,
        "server/discover" => Intent::Discover(identity(params, true)),
        "ping" => Intent::Ping,
        "tools/list" => Intent::List,
        "tools/call" => {
            let may_start = match serde_json::from_str::<Tool<'_>>(params) {
                Ok(t) if t.name != "session" => false,
                Ok(t) => t
                    .arguments
                    .and_then(|v| serde_json::from_str::<Action>(v.get()).ok())
                    .is_none_or(|a| a.action == "start"),
                Err(_) => true,
            };
            if may_start {
                Intent::Start
            } else {
                Intent::Other
            }
        }
        _ => Intent::Other,
    };
    Ok((req.id, intent))
}

pub fn probe(id: &Id) -> Vec<u8> {
    format!(
        "{}\n",
        serde_json::json!({"jsonrpc":"2.0","id":id,"method":"tools/list","params":{}})
    )
    .into_bytes()
}

pub fn hello(mut result: Value) -> Result<Value> {
    ensure!(
        result["protocolVersion"].is_string()
            && result["capabilities"]["tools"].is_object()
            && result["serverInfo"]["name"].is_string(),
        "missing MCP identity or tool capability"
    );
    result
        .as_object_mut()
        .context("invalid initialize reply")?
        .remove("instructions");
    result["serverInfo"]
        .as_object_mut()
        .context("invalid server info")?
        .remove("version");
    Ok(result)
}

// Remove documentation only on known schema nodes. In particular, do not
// treat a property *named* description as documentation or touch enum data.
fn normalize(schema: &mut Value) {
    let Some(node) = schema.as_object_mut() else {
        return;
    };
    node.remove("title");
    node.remove("description");
    for key in ["properties", "$defs", "definitions"] {
        if let Some(map) = node.get_mut(key).and_then(Value::as_object_mut) {
            for child in map.values_mut() {
                normalize(child);
            }
        }
    }
    if let Some(items) = node.get_mut("items") {
        normalize(items);
    }
    for key in ["oneOf", "anyOf", "allOf"] {
        if let Some(branches) = node.get_mut(key).and_then(Value::as_array_mut) {
            for child in branches {
                normalize(child);
            }
        }
    }
}

fn canonical(mut list: Value) -> Result<Value> {
    ensure!(list.get("nextCursor").is_none(), "paginated tool catalog");
    let tools = list["tools"]
        .as_array_mut()
        .context("missing tool catalog")?;
    tools.sort_by(|a, b| a["name"].as_str().cmp(&b["name"].as_str()));
    ensure!(tools.len() == 3, "unexpected tool count");
    for (tool, name) in tools.iter_mut().zip(["run", "run_batch", "session"]) {
        ensure!(
            tool["name"] == name
                && tool["inputSchema"]["type"] == "object"
                && tool["inputSchema"]["properties"].is_object(),
            "unexpected fastsh tool schema"
        );
        let object = tool.as_object_mut().context("malformed tool")?;
        object.remove("description");
        object.remove("title");
        normalize(&mut tool["inputSchema"]);
    }
    Ok(list)
}

pub fn compatible(view: &Value, candidate: &Value) -> Result<()> {
    let old = canonical(view.clone())?;
    let mut new = canonical(candidate.clone())?;
    for i in 0..3 {
        let props = &old["tools"][i]["inputSchema"]["properties"];
        let schema = &mut new["tools"][i]["inputSchema"];
        if let Some(required) = schema.get("required") {
            for key in required.as_array().context("expected required keys")? {
                ensure!(
                    props
                        .get(key.as_str().context("invalid required key")?)
                        .is_some(),
                    "new required argument"
                );
            }
        }
        // Allow new, optional top-level inputs only. Existing constraints,
        // defaults, required arrays and all other metadata must still match.
        schema["properties"]
            .as_object_mut()
            .context("missing properties")?
            .retain(|key, _| props.get(key).is_some());
    }
    ensure!(old == new, "incompatible tool catalog");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn ids_and_cancellation_preserve_type_and_escaped_call_fields() -> Result<()> {
        let (id, intent) = classify(br#"{"jsonrpc":"2.0","method":"tools/call","params":{"arguments":{"action":"start"},"name":"session"},"id":7}"#)?;
        assert!(matches!(intent, Intent::Start));
        let (_, intent) = classify(
            br#"{"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":"7"}}"#,
        )?;
        let Intent::Cancel(Some(cancel)) = intent else {
            panic!()
        };
        assert_ne!(id, Some(cancel));
        let (_, missing) =
            classify(br#"{"jsonrpc":"2.0","method":"notifications/cancelled","params":{}}"#)?;
        assert!(matches!(missing, Intent::Cancel(None)));
        Ok(())
    }

    #[test]
    fn only_compatible_optional_and_documentation_changes_pass() -> Result<()> {
        let tools: Vec<_> = ["run","run_batch","session"].into_iter().map(|name| json!({
            "name":name, "description":"old", "inputSchema":{"type":"object","required":["cmd"],
            "properties":{"cmd":{"type":"string","description":"command"}, "description":{"type":"string"}}}
        })).collect();
        let first = json!({"tools":tools});
        let mut next = first.clone();
        next["tools"][0]["description"] = json!("clearer");
        next["tools"][0]["inputSchema"]["properties"]["cmd"]["description"] = json!("new");
        next["tools"][0]["inputSchema"]["properties"]["quiet"] = json!({"type":"boolean"});
        compatible(&first, &next)?;
        for (key, value) in [
            ("required", json!(["cmd", "quiet"])),
            ("additionalProperties", json!(false)),
        ] {
            let mut bad = next.clone();
            bad["tools"][0]["inputSchema"][key] = value;
            assert!(compatible(&first, &bad).is_err());
        }
        next["tools"][0]["inputSchema"]["properties"]["description"]["type"] = json!("number");
        assert!(compatible(&first, &next).is_err());
        Ok(())
    }
}
