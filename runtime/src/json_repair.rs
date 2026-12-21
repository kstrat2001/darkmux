//! Best-effort JSON repair for truncated compactor output: #401.

/// Balance-only: closes the open string and containers, so a document cut after `:`
/// or `,` still fails to parse. A well-formed input comes back unchanged: #401.
pub fn repair_truncated_json(input: &str) -> String {
    let mut in_string = false;
    let mut escaped = false;
    let mut bracket_stack: Vec<char> = Vec::new();

    for ch in input.chars() {
        if in_string {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_string = false;
            }
        } else {
            match ch {
                '"' => in_string = true,
                '{' => bracket_stack.push('{'),
                '[' => bracket_stack.push('['),
                '}' => {
                    // An unmatched close is left alone; no phantom opener is added.
                    if matches!(bracket_stack.last(), Some('{')) {
                        bracket_stack.pop();
                    }
                }
                ']' => {
                    if matches!(bracket_stack.last(), Some('[')) {
                        bracket_stack.pop();
                    }
                }
                _ => {}
            }
        }
    }

    // Unchanged, so a caller can detect no repair by string equality.
    if !in_string && bracket_stack.is_empty() && !escaped {
        return input.to_string();
    }

    let mut repaired = String::with_capacity(input.len() + bracket_stack.len() + 2);
    repaired.push_str(input);

    // The escaped char is unknown, so the dangling backslash goes.
    if escaped {
        repaired.pop();
    }

    if in_string {
        repaired.push('"');
    }

    while let Some(open) = bracket_stack.pop() {
        repaired.push(match open {
            '{' => '}',
            '[' => ']',
            _ => unreachable!("only opening braces are ever pushed onto the stack"),
        });
    }

    repaired
}

/// The `bool` says whether repair was needed, so a caller can record it.
pub fn parse_with_repair<T: serde::de::DeserializeOwned>(
    input: &str,
) -> Result<(T, bool), serde_json::Error> {
    match serde_json::from_str::<T>(input) {
        Ok(v) => Ok((v, false)),
        Err(_) => {
            let repaired = repair_truncated_json(input);
            let parsed = serde_json::from_str::<T>(&repaired)?;
            Ok((parsed, true))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde::Deserialize;

    #[derive(Debug, Deserialize, PartialEq)]
    struct TestEnv {
        name: String,
        items: Vec<String>,
    }


    #[test]
    fn well_formed_input_passes_through_unchanged() {
        let input = r#"{"name":"test","items":["a","b"]}"#;
        assert_eq!(repair_truncated_json(input), input);
    }

    #[test]
    fn well_formed_empty_object_unchanged() {
        assert_eq!(repair_truncated_json("{}"), "{}");
    }

    #[test]
    fn well_formed_with_nested_strings_unchanged() {
        let input = r#"{"a":{"b":"c\"d","e":[1,2]}}"#;
        assert_eq!(repair_truncated_json(input), input);
    }

    #[test]
    fn truncated_mid_string_value_gets_closing_quote_and_braces() {
        let input = r#"{"name":"test","items":["partial"#;
        let repaired = repair_truncated_json(input);
        let parsed: serde_json::Value = serde_json::from_str(&repaired)
            .expect("repaired input must parse");
        assert_eq!(parsed["name"], "test");
        assert_eq!(parsed["items"][0], "partial");
    }

    #[test]
    fn truncated_with_runaway_escapes_inside_string() {
        // The Beat 47 shape: a thousand literal `\n` escapes in an `active_files` string.
        let mut input = String::from(r#"{"current_truth":{"active_files":"/workspace/x.ts"#);
        for _ in 0..1000 {
            input.push_str("\\n");
        }
        let repaired = repair_truncated_json(&input);
        let parsed: serde_json::Value = serde_json::from_str(&repaired)
            .expect("repaired runaway-newline JSON must parse");
        let active_files = parsed["current_truth"]["active_files"].as_str().unwrap();
        assert!(active_files.starts_with("/workspace/x.ts"));
        assert!(active_files.len() > 1000);
    }

    #[test]
    fn truncated_mid_array_closes_array_and_outer_object() {
        let input = r#"{"items":["a","b""#;
        let repaired = repair_truncated_json(input);
        let parsed: serde_json::Value = serde_json::from_str(&repaired).unwrap();
        assert_eq!(parsed["items"][0], "a");
        assert_eq!(parsed["items"][1], "b");
    }

    #[test]
    fn truncated_just_after_opening_brace() {
        let input = r#"{"#;
        let repaired = repair_truncated_json(input);
        assert_eq!(repaired, "{}");
    }

    #[test]
    fn nested_object_truncated_after_inner_open() {
        let input = r#"{"a":{"b":{"#;
        let repaired = repair_truncated_json(input);
        assert_eq!(repaired, r#"{"a":{"b":{}}}"#);
    }

    #[test]
    fn trailing_backslash_in_string_gets_truncated() {
        let input = "{\"a\":\"hello\\";
        let repaired = repair_truncated_json(input);
        let parsed: serde_json::Value = serde_json::from_str(&repaired).unwrap();
        assert_eq!(parsed["a"], "hello");
    }

    #[test]
    fn escape_inside_string_does_not_break_state_tracking() {
        // `\"` inside a string is not a terminator.
        let input = r#"{"a":"contains \" quote","b":42}"#;
        assert_eq!(repair_truncated_json(input), input);
        let parsed: serde_json::Value = serde_json::from_str(input).unwrap();
        assert_eq!(parsed["a"], "contains \" quote");
    }

    #[test]
    fn unbalanced_close_does_not_underflow() {
        // A stray close is left in place and does not panic; the caller sees the parse error.
        let input = "}}";
        let repaired = repair_truncated_json(input);
        assert_eq!(repaired, "}}");
    }

    #[test]
    fn mixed_array_and_object_nesting_closed_in_correct_order() {
        let input = r#"{"a":[{"b":"#;
        let repaired = repair_truncated_json(input);
        // Balanced, but the missing value is unrecoverable, so it still fails to parse.
        assert_eq!(repaired, r#"{"a":[{"b":}]}"#);
    }


    #[test]
    fn parse_well_formed_returns_value_and_false() {
        let input = r#"{"name":"x","items":["a"]}"#;
        let (v, repaired) = parse_with_repair::<TestEnv>(input).unwrap();
        assert_eq!(v, TestEnv { name: "x".into(), items: vec!["a".into()] });
        assert!(!repaired, "well-formed input should not need repair");
    }

    #[test]
    fn parse_truncated_returns_value_and_true_after_repair() {
        let input = r#"{"name":"x","items":["a","partial"#;
        let (v, repaired) = parse_with_repair::<TestEnv>(input).unwrap();
        assert_eq!(v.name, "x");
        assert_eq!(v.items, vec!["a".to_string(), "partial".to_string()]);
        assert!(repaired, "truncated input should report repair=true");
    }

    #[test]
    fn parse_unrepairable_returns_err() {
        let input = "}}";
        let result = parse_with_repair::<TestEnv>(input);
        assert!(result.is_err(), "unrepairable input must surface the parse error");
    }


    /// The production trace behind #435: a truncated `active_files` string parses after repair.
    #[test]
    fn fixture_beat47_runaway_newlines_repairs_and_parses() {
        let raw = include_str!(
            "../tests/fixtures/compactor-malformed/beat47-runaway-newlines-active-files.json"
        );
        // Raw input must FAIL parse (that's why it's a fixture).
        assert!(
            serde_json::from_str::<serde_json::Value>(raw).is_err(),
            "fixture's raw form must reproduce the parse failure"
        );
        let repaired = repair_truncated_json(raw);
        serde_json::from_str::<serde_json::Value>(&repaired)
            .expect("repaired fixture must parse as serde_json::Value");
    }
}
