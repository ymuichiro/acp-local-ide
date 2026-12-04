//! Bounded validation for the supported subset of ACP v1 form elicitation.
//!
//! The engine validates both session and supported setup forms. The preview
//! UIs apply corresponding checks independently. URL mode and unsupported
//! constraints still fail closed.

use serde_json::{Map, Value};
use std::collections::{BTreeMap, BTreeSet};

const MAX_SCHEMA_BYTES: usize = 64 * 1024;
const MAX_FIELDS: usize = 32;
const MAX_CHOICES: usize = 128;
const MAX_TEXT_BYTES: usize = 16 * 1024;
const MAX_SAFE_NUMBER: f64 = 9_007_199_254_740_991.0;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FormError {
    Invalid,
    Unsupported,
    Limit,
}

impl std::fmt::Display for FormError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::Invalid => "invalid elicitation form or answer",
            Self::Unsupported => "elicitation form constraint is not supported",
            Self::Limit => "elicitation form exceeds a limit",
        })
    }
}
impl std::error::Error for FormError {}

#[derive(Clone, Debug)]
enum Field {
    Text {
        min: usize,
        max: usize,
        choices: Option<BTreeSet<String>>,
        format: Option<TextFormat>,
    },
    Boolean,
    Numeric {
        integer: bool,
        min: Option<f64>,
        max: Option<f64>,
    },
    Multi {
        min: usize,
        max: usize,
        choices: BTreeSet<String>,
    },
}

#[derive(Clone, Copy, Debug)]
enum TextFormat {
    Date,
    DateTime,
    Email,
    Uri,
}

fn valid_date(bytes: &[u8]) -> bool {
    if bytes.len() != 10
        || bytes[4] != b'-'
        || bytes[7] != b'-'
        || ![0, 1, 2, 3, 5, 6, 8, 9]
            .into_iter()
            .all(|index| bytes[index].is_ascii_digit())
    {
        return false;
    }
    let number = |indices: &[usize]| {
        indices.iter().fold(0_u32, |number, &index| {
            number * 10 + u32::from(bytes[index] - b'0')
        })
    };
    let year = number(&[0, 1, 2, 3]);
    let month = number(&[5, 6]);
    let day = number(&[8, 9]);
    let leap = year.is_multiple_of(4) && (!year.is_multiple_of(100) || year.is_multiple_of(400));
    let max = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if leap => 29,
        2 => 28,
        _ => return false,
    };
    (1..=max).contains(&day)
}

fn valid_datetime(bytes: &[u8]) -> bool {
    if bytes.len() < 20
        || !valid_date(&bytes[..10])
        || !matches!(bytes[10], b'T' | b't')
        || bytes[13] != b':'
        || bytes[16] != b':'
        || ![11, 12, 14, 15, 17, 18]
            .into_iter()
            .all(|index| bytes[index].is_ascii_digit())
    {
        return false;
    }
    let number = |index: usize| (bytes[index] - b'0') * 10 + bytes[index + 1] - b'0';
    // Leap-second values need a maintained UTC leap-second table. Reject
    // them rather than accepting a date that cannot be verified here.
    if number(11) > 23 || number(14) > 59 || number(17) > 59 {
        return false;
    }
    let mut cursor = 19;
    if bytes[cursor] == b'.' {
        cursor += 1;
        let start = cursor;
        while cursor < bytes.len() && bytes[cursor].is_ascii_digit() {
            cursor += 1;
        }
        if cursor == start || cursor == bytes.len() {
            return false;
        }
    }
    match bytes[cursor] {
        b'Z' | b'z' => cursor + 1 == bytes.len(),
        b'+' | b'-' => {
            cursor + 6 == bytes.len()
                && bytes[cursor + 3] == b':'
                && [cursor + 1, cursor + 2, cursor + 4, cursor + 5]
                    .into_iter()
                    .all(|index| bytes[index].is_ascii_digit())
                && number(cursor + 1) <= 23
                && number(cursor + 4) <= 59
        }
        _ => false,
    }
}

// Deliberately limited to ASCII dot-atom local parts and DNS-style labels.
// Quoted local parts and address literals are rejected rather than guessed.
fn valid_email(text: &str) -> bool {
    if !text.is_ascii() || text.len() > 254 {
        return false;
    }
    let Some((local, domain)) = text.split_once('@') else {
        return false;
    };
    if local.is_empty() || local.len() > 64 || domain.is_empty() || domain.len() > 253 {
        return false;
    }
    local.split('.').all(|part| {
        !part.is_empty()
            && part
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"!#$%&'*+/=?^_`{|}~-".contains(&byte))
    }) && domain.split('.').all(|label| {
        !label.is_empty()
            && label.len() <= 63
            && label.as_bytes()[0].is_ascii_alphanumeric()
            && label.as_bytes()[label.len() - 1].is_ascii_alphanumeric()
            && label
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
    })
}

fn valid_uri_component(text: &str, extra: &[u8]) -> bool {
    let bytes = text.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        let byte = bytes[index];
        if byte == b'%' {
            if index + 2 >= bytes.len()
                || !bytes[index + 1].is_ascii_hexdigit()
                || !bytes[index + 2].is_ascii_hexdigit()
            {
                return false;
            }
            index += 3;
        } else if byte.is_ascii_alphanumeric()
            || b"-._~!$&'()*+,;=".contains(&byte)
            || extra.contains(&byte)
        {
            index += 1;
        } else {
            return false;
        }
    }
    true
}

// ASCII RFC 3986 subset: IPv6/IPvFuture literals are deliberately excluded.
fn valid_uri(text: &str) -> bool {
    if !text.is_ascii() {
        return false;
    }
    let Some((scheme, rest)) = text.split_once(':') else {
        return false;
    };
    if !scheme
        .as_bytes()
        .first()
        .is_some_and(u8::is_ascii_alphabetic)
        || !scheme
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"+-.".contains(&byte))
    {
        return false;
    }
    let (before_fragment, fragment) = rest
        .split_once('#')
        .map_or((rest, None), |(head, tail)| (head, Some(tail)));
    if fragment.is_some_and(|value| !valid_uri_component(value, b":@/?")) {
        return false;
    }
    let (hierarchy, query) = before_fragment
        .split_once('?')
        .map_or((before_fragment, None), |(head, tail)| (head, Some(tail)));
    if query.is_some_and(|value| !valid_uri_component(value, b":@/?")) {
        return false;
    }
    let is_http = scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https");
    let path = if let Some(after_slashes) = hierarchy.strip_prefix("//") {
        let end = after_slashes.find('/').unwrap_or(after_slashes.len());
        let authority = &after_slashes[..end];
        let host_port = if let Some((userinfo, host)) = authority.rsplit_once('@') {
            if !valid_uri_component(userinfo, b":") {
                return false;
            }
            host
        } else {
            authority
        };
        let (host, port) = host_port
            .split_once(':')
            .map_or((host_port, None), |(host, port)| (host, Some(port)));
        if !valid_uri_component(host, b"")
            || (is_http && host.is_empty())
            || port.is_some_and(|value| !value.bytes().all(|byte| byte.is_ascii_digit()))
        {
            return false;
        }
        &after_slashes[end..]
    } else {
        if is_http {
            return false;
        }
        hierarchy
    };
    valid_uri_component(path, b":@/")
}

impl Field {
    fn validate(&self, value: &Value) -> Result<(), FormError> {
        match self {
            Self::Text {
                min,
                max,
                choices,
                format,
            } => {
                let text = value.as_str().ok_or(FormError::Invalid)?;
                let length = text.chars().count();
                if text.len() > MAX_TEXT_BYTES {
                    return Err(FormError::Limit);
                }
                if length < *min
                    || length > *max
                    || choices.as_ref().is_some_and(|c| !c.contains(text))
                    || format.is_some_and(|format| match format {
                        TextFormat::Date => !valid_date(text.as_bytes()),
                        TextFormat::DateTime => !valid_datetime(text.as_bytes()),
                        TextFormat::Email => !valid_email(text),
                        TextFormat::Uri => !valid_uri(text),
                    })
                {
                    return Err(FormError::Invalid);
                }
            }
            Self::Boolean => {
                if !value.is_boolean() {
                    return Err(FormError::Invalid);
                }
            }
            Self::Numeric { integer, min, max } => {
                let number = safe_number(value)?;
                if (*integer && number.fract() != 0.0)
                    || min.is_some_and(|min| number < min)
                    || max.is_some_and(|max| number > max)
                {
                    return Err(FormError::Invalid);
                }
            }
            Self::Multi { min, max, choices } => {
                let values = value.as_array().ok_or(FormError::Invalid)?;
                if values.len() < *min || values.len() > *max {
                    return Err(FormError::Invalid);
                }
                let mut seen = BTreeSet::new();
                for value in values {
                    let value = value.as_str().ok_or(FormError::Invalid)?;
                    if !choices.contains(value) || !seen.insert(value) {
                        return Err(FormError::Invalid);
                    }
                }
            }
        }
        Ok(())
    }
}

#[derive(Clone, Debug)]
pub struct FormSchema {
    fields: BTreeMap<String, Field>,
    required: BTreeSet<String>,
}

fn object(value: &Value) -> Result<&Map<String, Value>, FormError> {
    value.as_object().ok_or(FormError::Invalid)
}

fn check_keys(map: &Map<String, Value>, allowed: &[&str]) -> Result<(), FormError> {
    if map.keys().any(|key| !allowed.contains(&key.as_str())) {
        return Err(FormError::Unsupported);
    }
    if map
        .get("_meta")
        .is_some_and(|v| !v.is_null() && !v.is_object())
    {
        return Err(FormError::Invalid);
    }
    for key in ["title", "description"] {
        if let Some(value) = map.get(key).filter(|v| !v.is_null()) {
            let text = value.as_str().ok_or(FormError::Invalid)?;
            if text.len() > MAX_TEXT_BYTES {
                return Err(FormError::Limit);
            }
        }
    }
    Ok(())
}

fn nonnegative(map: &Map<String, Value>, key: &str) -> Result<Option<usize>, FormError> {
    map.get(key)
        .filter(|v| !v.is_null())
        .map(|value| {
            let number = value.as_u64().ok_or(FormError::Invalid)?;
            usize::try_from(number).map_err(|_| FormError::Limit)
        })
        .transpose()
}

fn safe_number(value: &Value) -> Result<f64, FormError> {
    let number = value.as_f64().ok_or(FormError::Invalid)?;
    if !number.is_finite() || number.abs() > MAX_SAFE_NUMBER {
        return Err(FormError::Limit);
    }
    Ok(number)
}

fn bound(map: &Map<String, Value>, key: &str, integer: bool) -> Result<Option<f64>, FormError> {
    map.get(key)
        .filter(|v| !v.is_null())
        .map(|value| {
            let number = safe_number(value)?;
            if integer && number.fract() != 0.0 {
                return Err(FormError::Invalid);
            }
            Ok(number)
        })
        .transpose()
}

fn choices(values: &Value, titled: bool) -> Result<BTreeSet<String>, FormError> {
    let values = values.as_array().ok_or(FormError::Invalid)?;
    if values.is_empty() || values.len() > MAX_CHOICES {
        return Err(FormError::Limit);
    }
    let mut result = BTreeSet::new();
    for value in values {
        let text = if titled {
            let entry = object(value)?;
            check_keys(entry, &["const", "title", "description", "_meta"])?;
            if !entry.get("title").is_some_and(Value::is_string) {
                return Err(FormError::Invalid);
            }
            entry
                .get("const")
                .and_then(Value::as_str)
                .ok_or(FormError::Invalid)?
        } else {
            value.as_str().ok_or(FormError::Invalid)?
        };
        if text.len() > MAX_TEXT_BYTES {
            return Err(FormError::Limit);
        }
        if !result.insert(text.to_owned()) {
            return Err(FormError::Invalid);
        }
    }
    Ok(result)
}

fn parse_field(value: &Value) -> Result<Field, FormError> {
    let map = object(value)?;
    let kind = map
        .get("type")
        .and_then(Value::as_str)
        .ok_or(FormError::Invalid)?;
    let field = match kind {
        "string" => {
            check_keys(
                map,
                &[
                    "type",
                    "title",
                    "description",
                    "default",
                    "minLength",
                    "maxLength",
                    "enum",
                    "oneOf",
                    "pattern",
                    "format",
                    "_meta",
                ],
            )?;
            // Unknown constraints are never treated as unconstrained text.
            if map.get("pattern").is_some_and(|v| !v.is_null()) {
                return Err(FormError::Unsupported);
            }
            let format = match map.get("format").filter(|value| !value.is_null()) {
                None => None,
                Some(Value::String(value)) if value == "date" => Some(TextFormat::Date),
                Some(Value::String(value)) if value == "date-time" => Some(TextFormat::DateTime),
                Some(Value::String(value)) if value == "email" => Some(TextFormat::Email),
                Some(Value::String(value)) if value == "uri" => Some(TextFormat::Uri),
                Some(Value::String(_)) => return Err(FormError::Unsupported),
                Some(_) => return Err(FormError::Invalid),
            };
            let min = nonnegative(map, "minLength")?.unwrap_or(0);
            let max = nonnegative(map, "maxLength")?
                .unwrap_or(MAX_TEXT_BYTES)
                .min(MAX_TEXT_BYTES);
            if min > max {
                return Err(FormError::Invalid);
            }
            let enums = map.get("enum").filter(|v| !v.is_null());
            let titled = map.get("oneOf").filter(|v| !v.is_null());
            if enums.is_some() && titled.is_some() {
                return Err(FormError::Unsupported);
            }
            let options = match (enums, titled) {
                (Some(v), None) => Some(choices(v, false)?),
                (None, Some(v)) => Some(choices(v, true)?),
                (None, None) => None,
                _ => unreachable!(),
            };
            Field::Text {
                min,
                max,
                choices: options,
                format,
            }
        }
        "boolean" => {
            check_keys(map, &["type", "title", "description", "default", "_meta"])?;
            Field::Boolean
        }
        "integer" | "number" => {
            check_keys(
                map,
                &[
                    "type",
                    "title",
                    "description",
                    "default",
                    "minimum",
                    "maximum",
                    "_meta",
                ],
            )?;
            let integer = kind == "integer";
            let min = bound(map, "minimum", integer)?;
            let max = bound(map, "maximum", integer)?;
            if min.zip(max).is_some_and(|(min, max)| min > max) {
                return Err(FormError::Invalid);
            }
            Field::Numeric { integer, min, max }
        }
        "array" => {
            check_keys(
                map,
                &[
                    "type",
                    "title",
                    "description",
                    "default",
                    "items",
                    "minItems",
                    "maxItems",
                    "_meta",
                ],
            )?;
            let items = object(map.get("items").ok_or(FormError::Invalid)?)?;
            check_keys(items, &["type", "enum", "anyOf", "_meta"])?;
            let plain = items.get("enum").filter(|v| !v.is_null());
            let titled = items.get("anyOf").filter(|v| !v.is_null());
            let options = match (plain, titled) {
                (Some(values), None)
                    if items.get("type").is_none_or(|value| {
                        value.is_null() || value.as_str() == Some("string")
                    }) =>
                {
                    choices(values, false)?
                }
                (None, Some(values)) if items.get("type").is_none_or(Value::is_null) => {
                    choices(values, true)?
                }
                _ => return Err(FormError::Unsupported),
            };
            let min = nonnegative(map, "minItems")?.unwrap_or(0);
            let max = nonnegative(map, "maxItems")?
                .unwrap_or(MAX_CHOICES)
                .min(MAX_CHOICES);
            if min > max {
                return Err(FormError::Invalid);
            }
            Field::Multi {
                min,
                max,
                choices: options,
            }
        }
        _ => return Err(FormError::Unsupported),
    };
    if let Some(default) = map.get("default").filter(|v| !v.is_null()) {
        field.validate(default)?;
    }
    Ok(field)
}

impl FormSchema {
    /// Parse a deliberately bounded subset; unsupported constraints fail closed.
    pub fn parse(schema: &Value) -> Result<Self, FormError> {
        if serde_json::to_vec(schema)
            .map_err(|_| FormError::Invalid)?
            .len()
            > MAX_SCHEMA_BYTES
        {
            return Err(FormError::Limit);
        }
        let schema = object(schema)?;
        check_keys(
            schema,
            &[
                "type",
                "title",
                "description",
                "properties",
                "required",
                "_meta",
            ],
        )?;
        if schema
            .get("type")
            .is_some_and(|value| value.as_str() != Some("object"))
        {
            return Err(FormError::Invalid);
        }
        let mut fields = BTreeMap::new();
        if let Some(properties) = schema.get("properties") {
            let properties = object(properties)?;
            if properties.len() > MAX_FIELDS {
                return Err(FormError::Limit);
            }
            for (key, value) in properties {
                if key.is_empty()
                    || key.len() > 256
                    || matches!(key.as_str(), "__proto__" | "prototype" | "constructor")
                {
                    return Err(FormError::Invalid);
                }
                fields.insert(key.clone(), parse_field(value)?);
            }
        }
        let mut required = BTreeSet::new();
        if let Some(values) = schema.get("required").filter(|v| !v.is_null()) {
            let values = values.as_array().ok_or(FormError::Invalid)?;
            if values.len() > MAX_FIELDS {
                return Err(FormError::Limit);
            }
            for value in values {
                let name = value.as_str().ok_or(FormError::Invalid)?;
                if !fields.contains_key(name) || !required.insert(name.to_owned()) {
                    return Err(FormError::Invalid);
                }
            }
        }
        Ok(Self { fields, required })
    }

    /// Accept only an object whose provided values satisfy all supported rules.
    pub fn validate_answer(&self, answer: &Value) -> Result<(), FormError> {
        if serde_json::to_vec(answer)
            .map_err(|_| FormError::Invalid)?
            .len()
            > MAX_SCHEMA_BYTES
        {
            return Err(FormError::Limit);
        }
        let answer = object(answer)?;
        if self.required.iter().any(|key| !answer.contains_key(key)) {
            return Err(FormError::Invalid);
        }
        for (key, value) in answer {
            self.fields
                .get(key)
                .ok_or(FormError::Invalid)?
                .validate(value)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn validates_shared_date_and_datetime_cases() {
        let cases: Value =
            serde_json::from_str(include_str!("../test/fixtures/elicitation-date-cases.json"))
                .unwrap();
        for format in ["date", "date-time"] {
            let form = FormSchema::parse(&json!({"properties":{"when":{"type":"string","format":format}},"required":["when"]})).unwrap();
            for (group, expected) in [("valid", true), ("invalid", false)] {
                for value in cases[format][group].as_array().unwrap() {
                    assert_eq!(
                        form.validate_answer(&json!({"when":value})).is_ok(),
                        expected,
                        "{format}: {value}"
                    );
                }
            }
        }
        assert!(FormSchema::parse(&json!({"properties":{"d":{"type":"string","format":"date","default":"2024-02-29"}}})).is_ok());
        assert!(FormSchema::parse(&json!({"properties":{"d":{"type":"string","format":"date","default":"2023-02-29"}}})).is_err());
        assert!(FormSchema::parse(&json!({"properties":{"d":{"type":"string","format":"date-time","pattern":"^2024"}}})).is_err());
        assert!(FormSchema::parse(&json!({"properties":{"d":{"type":"string","format":"date-time","default":"2024-02-29T12:00:00"}}})).is_err());
    }

    #[test]
    fn validates_shared_email_and_uri_cases() {
        let cases: Value = serde_json::from_str(include_str!(
            "../test/fixtures/elicitation-string-formats.json"
        ))
        .unwrap();
        for format in ["email", "uri"] {
            let form = FormSchema::parse(&json!({"properties":{"value":{"type":"string","format":format}},"required":["value"]})).unwrap();
            for (group, expected) in [("valid", true), ("invalid", false)] {
                for value in cases[format][group].as_array().unwrap() {
                    assert_eq!(
                        form.validate_answer(&json!({"value":value})).is_ok(),
                        expected,
                        "{format}: {value}"
                    );
                }
            }
        }
        assert!(FormSchema::parse(&json!({"properties":{"v":{"type":"string","format":"email","default":"a..b@example.com"}}})).is_err());
        assert!(FormSchema::parse(&json!({"properties":{"v":{"type":"string","format":"uri","default":"https://example.com/%GG"}}})).is_err());
    }

    #[test]
    fn validates_choices_strings_numbers_booleans_and_multiselects() {
        let form = FormSchema::parse(&json!({"type":"object", "properties": {
            "answer":{"type":"string","minLength":1,"maxLength":3},
            "color":{"type":"string","oneOf":[{"const":"red","title":"Red"},{"const":"blue","title":"Blue"}]},
            "count":{"type":"integer","minimum":1,"maximum":3},
            "enabled":{"type":"boolean"},
            "tags":{"type":"array","items":{"enum":["a","b"]},"minItems":1}
        },"required":["answer","color","count","enabled","tags"]})).unwrap();
        let good =
            json!({"answer":"日本語","color":"red","count":2,"enabled":false,"tags":["a","b"]});
        assert!(form.validate_answer(&good).is_ok());
        assert!(
            form.validate_answer(
                &json!({"answer":"ok","color":"red","count":1.0,"enabled":false,"tags":["a"]})
            )
            .is_ok()
        );
        for invalid in [
            json!({"answer":"","color":"red","count":2,"enabled":false,"tags":["a"]}),
            json!({"answer":"ok","color":"green","count":2,"enabled":false,"tags":["a"]}),
            json!({"answer":"ok","color":"red","count":2.5,"enabled":false,"tags":["a"]}),
            json!({"answer":"ok","color":"red","count":2,"enabled":false,"tags":["a","a"]}),
            json!({"answer":"ok","color":"red","count":2,"enabled":false,"tags":["a"],"extra":true}),
            json!({"answer":"ok","color":"red","count":2,"enabled":false}),
        ] {
            assert!(form.validate_answer(&invalid).is_err());
        }
    }

    #[test]
    fn unsupported_constraints_and_ambiguous_schemas_fail_closed() {
        for schema in [
            json!({"properties":{"s":{"type":"string","pattern":"^a"}}}),
            json!({"properties":{"s":{"type":"string","format":"unknown"}}}),
            json!({"properties":{"s":{"type":"string","enum":["a"],"oneOf":[{"const":"a","title":"A"}]}}}),
            json!({"properties":{"s":{"type":"string","default":"x","enum":["a"]}}}),
            json!({"properties":{"constructor":{"type":"string"}}}),
            json!({"properties":{"s":{"type":"_future"}}}),
            json!({"properties":{"s":{"type":"integer","minimum":3,"maximum":1}}}),
            json!({"properties":{"s":{"type":"string"}},"required":["missing"]}),
        ] {
            assert!(FormSchema::parse(&schema).is_err());
        }
    }

    #[test]
    fn accepts_titled_multiselect_and_rejects_oversized_or_nonfinite_values() {
        let form = FormSchema::parse(&json!({"properties": {
            "choice":{"type":"array","items":{"anyOf":[
                {"const":"x","title":"First"}, {"const":"y","title":"Second"}]},"maxItems":1},
            "description":{"type":"string"},
            "size":{"type":"number"}
        }}))
        .unwrap();
        assert!(
            form.validate_answer(&json!({"choice":["x"], "size": 0.5}))
                .is_ok()
        );
        assert!(form.validate_answer(&json!({"choice":["x","y"]})).is_err());
        assert!(
            form.validate_answer(&json!({"description":"a".repeat(MAX_TEXT_BYTES + 1)}))
                .is_err()
        );
        assert!(
            form.validate_answer(&json!({"size":9_007_199_254_740_992_u64}))
                .is_err()
        );
    }
}
