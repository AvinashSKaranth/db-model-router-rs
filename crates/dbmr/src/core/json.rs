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

/// Walk `path` inside a JSON object matching keys in a trimmed, ASCII-case-insensitive way,
/// invoking `f` on every matching leaf (so duplicate case-variant keys are all visited).
pub(crate) fn visit_json_path_mut_ci<E>(
    v: &mut Value,
    path: &[String],
    f: &mut impl FnMut(&mut Value) -> Result<(), E>,
) -> Result<bool, E> {
    let Some((seg, rest)) = path.split_first() else {
        f(v)?;
        return Ok(true);
    };
    let want = seg.trim();
    let Some(obj) = v.as_object_mut() else {
        return Ok(false);
    };
    let keys: Vec<String> = obj
        .keys()
        .filter(|k| k.trim().eq_ignore_ascii_case(want))
        .cloned()
        .collect();
    let mut visited = false;
    for key in keys {
        if let Some(child) = obj.get_mut(&key) {
            if visit_json_path_mut_ci(child, rest, f)? {
                visited = true;
            }
        }
    }
    Ok(visited)
}

/// Remove every dotted path match (trimmed, ASCII-case-insensitive) from inside a JSON object.
pub(crate) fn remove_json_path_ci(json: &mut Value, dirs: &[&str], leaf: &str) {
    let Some(obj) = json.as_object_mut() else {
        return;
    };
    if let Some((dir, rest)) = dirs.split_first() {
        let want = dir.trim();
        let keys: Vec<String> = obj
            .keys()
            .filter(|k| k.trim().eq_ignore_ascii_case(want))
            .cloned()
            .collect();
        for key in keys {
            if let Some(child) = obj.get_mut(&key) {
                remove_json_path_ci(child, rest, leaf);
            }
        }
        return;
    }
    let want = leaf.trim();
    let keys: Vec<String> = obj
        .keys()
        .filter(|k| k.trim().eq_ignore_ascii_case(want))
        .cloned()
        .collect();
    for key in keys {
        obj.shift_remove(&key);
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
