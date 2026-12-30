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
    let layers = layers.as_array().into_iter().flatten();
    let joins = layers.map(|layer| {
        let name = layer["name"].as_str().unwrap_or("");
        let label = quoted(layer["label"].as_str().unwrap_or(""));
        format!("Layer {name} has several heads: `layrs weave {label} --target {label}` joins them")
    });
    let joins: Vec<_> = joins.collect();
    (!joins.is_empty()).then(|| joins.join("\n"))
}

/// `label` (`WorkspaceState::layer_label`) as an argument of a command to copy.
pub(crate) fn quoted(label: &str) -> String {
    if label.contains(' ') {
        format!("\"{label}\"")
    } else {
        label.to_owned()
    }
}
