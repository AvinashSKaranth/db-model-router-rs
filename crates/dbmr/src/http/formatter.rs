//! CSV / XML output (§20.5), Node `toCSV` / `toXML` parity on JSON rows.

use serde_json::Value;
use std::fmt::Write;

fn is_formula_leading(s: &str) -> bool {
    let trimmed = s.trim_start_matches(|c: char| c.is_whitespace() || c.is_control());
    trimmed.starts_with(['=', '+', '-', '@']) || s.starts_with(['\t', '\r', '\n'])
}

/// JS `String(v)` for scalars, `JSON.stringify` for objects; null → `""`. Text that a
/// spreadsheet would run as a formula (`= + - @`, optionally after whitespace/control chars,
/// or tab/CR/LF first) gets a leading `'`.
fn csv_cell(v: Option<&Value>) -> String {
    match v {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) if is_formula_leading(s) => {
            format!("'{s}")
        }
        Some(Value::String(s)) => s.clone(),
        Some(other) => other.to_string(),
    }
}

fn csv_quote(s: &str) -> String {
    let safe = if is_formula_leading(s) {
        format!("'{s}")
    } else {
        s.to_string()
    };
    if safe.contains([',', '"', '\n', '\r']) {
        format!("\"{}\"", safe.replace('"', "\"\""))
    } else {
        safe
    }
}

/// Raw text representation for XML (no spreadsheet formula prefix).
fn xml_text(v: &Value) -> String {
    let raw = match v {
        Value::Null => String::new(),
        Value::String(s) => s.clone(),
        other => other.to_string(),
    };
    // Strip illegal XML 1.0 control characters.
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        let ok = ch == '\t' || ch == '\n' || ch == '\r' || ch >= '\x20';
        if !ok {
            continue;
        }
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            _ => out.push(ch),
        }
    }
    out
}

/// Sanitize a JSON object key into a safe XML element name.
fn xml_tag(key: &str) -> String {
    let mut out = String::with_capacity(key.len());
    for (i, ch) in key.chars().enumerate() {
        let valid = ch.is_ascii_alphanumeric() || ch == '_' || (i > 0 && (ch == '-' || ch == '.'));
        out.push(if valid { ch } else { '_' });
    }
    if out.is_empty() || out.starts_with(|c: char| c.is_ascii_digit()) {
        out.insert(0, '_');
    }
    out
}

/// Header = union of keys across all rows (first-seen order); lines joined by `\n`, no trailing newline.
#[must_use]
pub fn format_csv(rows: &[Value]) -> String {
    if rows.is_empty() {
        return String::new();
    }
    let mut headers: Vec<&String> = Vec::new();
    for row in rows {
        if let Value::Object(map) = row {
            for k in map.keys() {
                if !headers.contains(&k) {
                    headers.push(k);
                }
            }
        }
    }
    if headers.is_empty() {
        return String::new();
    }
    let mut lines = vec![headers
        .iter()
        .map(|h| csv_quote(h.as_str()))
        .collect::<Vec<_>>()
        .join(",")];
    for row in rows {
        let line: Vec<String> = headers
            .iter()
            .map(|h| {
                let s = csv_cell(row.get(h.as_str()));
                if s.contains([',', '"', '\n', '\r']) {
                    format!("\"{}\"", s.replace('"', "\"\""))
                } else {
                    s
                }
            })
            .collect();
        lines.push(line.join(","));
    }
    lines.join("\n")
}

/// `<?xml ...?>` + `<records><record><key>value</key>...`; escapes `& < > "` and strips
/// illegal XML 1.0 control characters. Does not add spreadsheet formula prefixes.
#[must_use]
pub fn format_xml(rows: &[Value]) -> String {
    let mut out = String::from("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<records>\n");
    for row in rows {
        out.push_str("  <record>\n");
        if let Value::Object(m) = row {
            for (k, v) in m {
                let tag = xml_tag(k);
                let escaped = xml_text(v);
                let _ = writeln!(out, "    <{tag}>{escaped}</{tag}>");
            }
        }
        out.push_str("  </record>\n");
    }
    out.push_str("</records>\n");
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn node_parity() {
        let rows = [
            json!({"a":1,"b":"x,y","c":null,"d":{"k":1}}),
            json!({"a":2}),
        ];
        assert_eq!(
            format_csv(&rows),
            "a,b,c,d\n1,\"x,y\",,\"{\"\"k\"\":1}\"\n2,,,"
        );
        assert!(format_xml(&rows).contains("<d>{&quot;k&quot;:1}</d>"));
        let mixed = [json!({"a": 1}), json!({"a": 2, "b": "hi"})];
        assert_eq!(format_csv(&mixed), "a,b\n1,\n2,hi");
    }
}
