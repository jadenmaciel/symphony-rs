use serde_json::Value;

const SECRET_KEYS: &[&str] = &[
    "token",
    "authorization",
    "api_key",
    "apikey",
    "secret",
    "password",
];

pub fn redact_secrets(value: Value) -> Value {
    match value {
        Value::Object(map) => Value::Object(
            map.into_iter()
                .map(|(key, value)| {
                    if SECRET_KEYS
                        .iter()
                        .any(|needle| key.to_ascii_lowercase().contains(needle))
                    {
                        (key, Value::String("***REDACTED***".to_string()))
                    } else {
                        (key, redact_secrets(value))
                    }
                })
                .collect(),
        ),
        Value::Array(values) => Value::Array(values.into_iter().map(redact_secrets).collect()),
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn recursively_redacts_secret_names() {
        let redacted = redact_secrets(json!({"nested": {"api_key": "x"}, "safe": "y"}));
        assert_eq!(redacted["nested"]["api_key"], "***REDACTED***");
        assert_eq!(redacted["safe"], "y");
    }
}
