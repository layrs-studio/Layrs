use serde_json::{Value, json};

#[derive(Debug, Clone)]
pub struct Rendered {
    pub human: String,
    pub data: Value,
}

pub fn ok_json(data: Value) -> String {
    json!({ "ok": true, "data": data }).to_string()
}

pub fn error_json(message: &str) -> String {
    json!({ "ok": false, "error": { "message": message } }).to_string()
}

/// How to join the heads of `layers`, those that have several.
pub(crate) fn divergent(layers: &Value) -> Option<String> {
    let names = layers.as_array().into_iter().flatten();
    let joins = names.filter_map(Value::as_str).map(|name| {
        let quoted = quoted(name);
        format!(
            "Layer {name} has several heads: `layrs weave {quoted} --target {quoted}` joins them"
        )
    });
    let joins: Vec<_> = joins.collect();
    (!joins.is_empty()).then(|| joins.join("\n"))
}

/// `name` as an argument of a command to copy.
pub(crate) fn quoted(name: &str) -> String {
    if name
        .chars()
        .all(|c| c.is_alphanumeric() || "/_.:-".contains(c))
    {
        name.to_owned()
    } else {
        format!("\"{name}\"")
    }
}
