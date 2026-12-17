//! Conversion of values serialized by the browser.

use serde_json as json;

enum Task<'a> {
    Visit(&'a json::Value),
    Array(usize),
    Object(Vec<String>),
}

/// Convert a remote value to the JSON it represents. Values without a JSON
/// form, like functions and nodes, become a string naming their type.
pub fn to_json(remote: &json::Value) -> json::Value {
    let mut tasks = vec![Task::Visit(remote)];
    let mut values: Vec<json::Value> = Vec::new();

    while let Some(task) = tasks.pop() {
        match task {
            Task::Visit(remote) => {
                let kind = remote["type"].as_str().unwrap_or_default();
                let value = &remote["value"];
                match (kind, value) {
                    ("string" | "boolean", value) => values.push(value.clone()),
                    // Special numbers like NaN are strings.
                    ("number", value) => values.push(value.clone()),
                    ("bigint", value) => values.push(value.clone()),
                    ("null" | "undefined", _) => values.push(json::Value::Null),
                    ("array" | "set", json::Value::Array(items)) => {
                        tasks.push(Task::Array(items.len()));
                        tasks.extend(items.iter().rev().map(Task::Visit));
                    }
                    ("object" | "map", json::Value::Array(entries)) => {
                        let keys = entries
                            .iter()
                            .map(|entry| match &entry[0] {
                                json::Value::String(key) => key.clone(),
                                // A map's key can be any remote value.
                                key => remote_key_to_string(key),
                            })
                            .collect();
                        tasks.push(Task::Object(keys));
                        tasks.extend(
                            entries
                                .iter()
                                .rev()
                                .map(|entry| Task::Visit(&entry[1])),
                        );
                    }
                    ("date" | "regexp", value) => values.push(value.clone()),
                    (kind, _) => {
                        values.push(json::Value::String(format!("<{kind}>")))
                    }
                }
            }
            Task::Array(length) => {
                let items = values.split_off(values.len() - length);
                values.push(json::Value::Array(items));
            }
            Task::Object(keys) => {
                let items = values.split_off(values.len() - keys.len());
                values.push(json::Value::Object(
                    keys.into_iter().zip(items).collect(),
                ));
            }
        }
    }
    values.pop().unwrap_or(json::Value::Null)
}

fn remote_key_to_string(key: &json::Value) -> String {
    if key["type"].as_str() == Some("undefined") {
        return "undefined".to_string();
    }
    match to_json(key) {
        json::Value::String(s) => s,
        other => other.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use hegel::generators::{booleans, integers, text};
    use hegel::{Generator, TestCase};

    use super::*;

    const DEPTH_MAX: u32 = 4;

    /// Draws a JSON value together with its remote value serialization.
    #[hegel::composite]
    fn values(tc: &TestCase, depth: u32) -> (json::Value, json::Value) {
        let kinds = if depth < DEPTH_MAX { 5 } else { 3 };
        match tc.draw_silent(integers::<u8>().max_value(kinds)) {
            0 => (json::Value::Null, json::json!({"type": "null"})),
            1 => {
                let value = tc.draw_silent(booleans());
                (
                    value.into(),
                    json::json!({"type": "boolean", "value": value}),
                )
            }
            2 => {
                let value = tc.draw_silent(integers::<i32>());
                (
                    value.into(),
                    json::json!({"type": "number", "value": value}),
                )
            }
            3 => {
                let value = tc.draw_silent(text());
                (
                    value.clone().into(),
                    json::json!({"type": "string", "value": value}),
                )
            }
            4 => {
                let length = tc.draw_silent(integers::<usize>().max_value(3));
                let (plain, remote): (Vec<_>, Vec<_>) = (0..length)
                    .map(|_| tc.draw_silent(values(depth + 1)))
                    .unzip();
                (
                    plain.into(),
                    json::json!({"type": "array", "value": remote}),
                )
            }
            _ => {
                let length = tc.draw_silent(integers::<usize>().max_value(3));
                let mut plain = json::Map::new();
                let mut remote = Vec::new();
                for _ in 0..length {
                    let key = tc.draw_silent(text());
                    let (value_plain, value_remote) =
                        tc.draw_silent(values(depth + 1));
                    // An object has each key once.
                    if !plain.contains_key(&key) {
                        plain.insert(key.clone(), value_plain);
                        remote.push(json::json!([key, value_remote]));
                    }
                }
                (
                    plain.into(),
                    json::json!({"type": "object", "value": remote}),
                )
            }
        }
    }

    #[hegel::test]
    fn converts_serialized_json_back(tc: TestCase) {
        let (plain, remote) = tc.draw(values(0).print_as_debug());
        assert_eq!(to_json(&remote), plain);
    }

    #[test]
    fn names_values_without_a_json_form() {
        let remote = json::json!({"type": "array", "value": [
            {"type": "undefined"},
            {"type": "function"},
            {"type": "number", "value": "NaN"},
            {"type": "map", "value": [
                [{"type": "number", "value": 1}, {"type": "node"}],
                [{"type": "string", "value": "k"}, {"type": "null"}],
            ]},
        ]});
        assert_eq!(
            to_json(&remote),
            json::json!([null, "<function>", "NaN", {"1": "<node>", "k": null}])
        );

        let map = json::json!({"type": "map", "value": [
            [{"type": "undefined"}, {"type": "number", "value": 0}],
            [{"type": "function"}, {"type": "number", "value": 1}],
            [{"type": "symbol"}, {"type": "number", "value": 2}],
            [{"type": "object", "value": [["a", {"type": "number", "value": 3}]]}, {"type": "number", "value": 4}],
        ]});
        assert_eq!(
            to_json(&map),
            json::json!({"undefined": 0, "<function>": 1, "<symbol>": 2, "{\"a\":3}": 4})
        );
    }
}
