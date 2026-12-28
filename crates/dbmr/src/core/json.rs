use serde_json::Value;

/// Parses JSON strings only if they represent objects (`{...}`) or arrays (`[...]`).
/// Plain scalars (`"12345"`, `"true"`, `"null"`, `"hello"`) are returned as strings.
/// Stops recursing past a bounded depth so deeply nested stringified JSON cannot
/// overflow the stack.
#[must_use]
pub fn json_safe_parse(val: &Value) -> Value {
    json_safe_parse_depth(val, 0)
}

const MAX_SAFE_PARSE_DEPTH: usize = 16;

fn json_safe_parse_depth(val: &Value, depth: usize) -> Value {
    if depth >= MAX_SAFE_PARSE_DEPTH {
        return val.clone();
    }
    match val {
        Value::String(s) => {
            let trimmed = s.trim();
            if (trimmed.starts_with('{') && trimmed.ends_with('}'))
                || (trimmed.starts_with('[') && trimmed.ends_with(']'))
            {
                if let Ok(parsed) = serde_json::from_str::<Value>(trimmed) {
                    return json_safe_parse_depth(&parsed, depth + 1);
                }
            }
            Value::String(s.clone())
        }
        Value::Array(arr) => Value::Array(
            arr.iter()
                .map(|v| json_safe_parse_depth(v, depth + 1))
                .collect(),
        ),
        Value::Object(map) => {
            let mut out = serde_json::Map::new();
            for (k, v) in map {
                out.insert(k.clone(), json_safe_parse_depth(v, depth + 1));
            }
            Value::Object(out)
        }
        scalar => scalar.clone(),
    }
}

/// Walk `path` inside a JSON object matching keys in a trimmed, ASCII-case-insensitive way.
pub(crate) fn json_path_mut_ci<'a>(v: &'a mut Value, path: &[String]) -> Option<&'a mut Value> {
    let mut cur = v;
    for seg in path {
        let want = seg.trim();
        let obj = cur.as_object_mut()?;
        let key = obj
            .keys()
            .find(|k| k.trim().eq_ignore_ascii_case(want))
            .cloned()?;
        cur = obj.get_mut(&key)?;
    }
    Some(cur)
}

/// Remove a dotted path (trimmed, ASCII-case-insensitive) from inside a JSON object.
pub(crate) fn remove_json_path_ci(json: &mut Value, dirs: &[&str], leaf: &str) {
    let key_of = |o: &serde_json::Map<String, Value>, want: &str| {
        let want = want.trim();
        o.keys()
            .find(|k| k.trim().eq_ignore_ascii_case(want))
            .cloned()
    };
    let mut cur = Some(json);
    for dir in dirs {
        cur = cur.and_then(|v| {
            let o = v.as_object_mut()?;
            let k = key_of(o, dir)?;
            o.get_mut(&k)
        });
    }
    if let Some(o) = cur.and_then(Value::as_object_mut) {
        if let Some(k) = key_of(o, leaf) {
            o.shift_remove(&k);
        }
    }
}

/// Recursively stringifies object/array values inside maps.
#[must_use]
pub fn json_stringify(val: &Value) -> Value {
    match val {
        Value::Object(map) => {
            let mut out = serde_json::Map::new();
            for (k, v) in map {
                if v.is_object() || v.is_array() {
                    #[allow(clippy::unwrap_used)]
                    out.insert(k.clone(), Value::String(serde_json::to_string(v).unwrap()));
                } else {
                    out.insert(k.clone(), v.clone());
                }
            }
            Value::Object(out)
        }
        Value::Array(arr) => Value::Array(arr.iter().map(json_stringify).collect()),
        scalar => scalar.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn test_scalar_pass_through() {
        assert_eq!(json_safe_parse(&json!("12345")), json!("12345"));
        assert_eq!(json_safe_parse(&json!("true")), json!("true"));
        assert_eq!(json_safe_parse(&json!("null")), json!("null"));
        assert_eq!(json_safe_parse(&json!("hello")), json!("hello"));
    }

    #[test]
    fn test_object_and_array_parsed() {
        assert_eq!(
            json_safe_parse(&json!(r#"{"a": 1, "b": "test"}"#)),
            json!({"a": 1, "b": "test"})
        );
        assert_eq!(json_safe_parse(&json!(r"[1, 2, 3]")), json!([1, 2, 3]));
    }

    #[test]
    fn test_big_int_fidelity() {
        let big = "9007199254740993";
        let parsed = json_safe_parse(&json!(format!(r#"{{"big": {big}}}"#)));
        assert_eq!(parsed["big"].to_string(), big);
    }
}
