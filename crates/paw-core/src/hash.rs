use serde_json::Value;
use sha2::{Digest, Sha256};

/// Produce a deterministic SHA-256 hex digest of a JSON value, independent of object key order.
pub fn canonical_args_hash(value: &Value) -> String {
    let mut canonical = String::new();
    write_canonical(value, &mut canonical);
    let digest = Sha256::digest(canonical.as_bytes());
    let mut hex = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{byte:02x}");
    }
    hex
}

fn write_canonical(value: &Value, out: &mut String) {
    match value {
        Value::Null => out.push_str("null"),
        Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Value::Number(n) => out.push_str(&n.to_string()),
        Value::String(s) => {
            if let Ok(escaped) = serde_json::to_string(s) {
                out.push_str(&escaped);
            }
        }
        Value::Array(items) => {
            out.push('[');
            for (idx, item) in items.iter().enumerate() {
                if idx > 0 {
                    out.push(',');
                }
                write_canonical(item, out);
            }
            out.push(']');
        }
        Value::Object(map) => {
            let mut entries: Vec<(&String, &Value)> = map.iter().collect();
            entries.sort_by_key(|(a, _)| *a);
            out.push('{');
            for (idx, (k, v)) in entries.into_iter().enumerate() {
                if idx > 0 {
                    out.push(',');
                }
                if let Ok(escaped) = serde_json::to_string(k) {
                    out.push_str(&escaped);
                }
                out.push(':');
                write_canonical(v, out);
            }
            out.push('}');
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn key_order_does_not_change_canonical_hash() {
        let a = json!({"branch": "feat/x", "nested": {"z": 1, "a": 2}});
        let b = json!({"nested": {"a": 2, "z": 1}, "branch": "feat/x"});
        assert_eq!(canonical_args_hash(&a), canonical_args_hash(&b));
    }

    #[test]
    fn changing_any_value_changes_canonical_hash() {
        let a = json!({"branch": "feat/x", "force": false});
        let b = json!({"branch": "feat/x", "force": true});
        assert_ne!(canonical_args_hash(&a), canonical_args_hash(&b));
    }
}
