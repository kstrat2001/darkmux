//! (#2301) `Output<T>`: the envelope every typed step output rides in; the consumer's deserialize is the validation.
//! `kind` is checked before `body`, and `hash` refuses a truncated or stale copy: never move a `ref` over a synced filesystem.

use anyhow::{anyhow, bail, Context, Result};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use std::path::Path;

/// The content ids (`Output::kind`) of the shared dispatch kinds' outputs (#2430): what a body is, not which mission
/// used it first. A port's name is its label (#2312).
pub mod labels {
    /// What an untyped producer (`procedural.shell`, `dispatch.internal`)
    /// hands off: text, with no wrapped body behind it.
    pub const TEXT: &str = "text";
    /// A plan of sites; written by `plan.sites` and `crawl.plan`, read by
    /// `dispatch.unit`.
    pub const PLAN: &str = "plan.sites";
    /// One `dispatch.unit` step's outcome; read by `dispatch.summary`.
    pub const UNIT_OUTCOME: &str = "dispatch.unit";
    /// `dispatch.summary`'s body.
    pub const SUMMARY: &str = "dispatch.summary";
}

/// The envelope's own schema version; a body versions independently.
pub const OUTPUT_SCHEMA_VERSION: &str = "1.0";

/// Who produced one step output. Every field is best-effort at the
/// producer: a value that genuinely is not known is empty rather than
/// invented, because provenance that guesses is worse than provenance that
/// admits a gap.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts-export", ts(export, export_to = "../../../ui/src/types/generated/"))]
pub struct Producer {
    /// The run this output belongs to.
    #[serde(default)]
    pub mission: String,
    #[serde(default)]
    pub task: String,
    #[serde(default)]
    pub step: String,
    /// The machine that produced it — the SAME `machine_id` every flow
    /// record is stamped with (`darkmux_types::config_access`), so an
    /// output and the records around it join without a second identity.
    #[serde(default)]
    pub machine_id: String,
}

impl Producer {
    /// The producer triple for a step, `machine_id` resolved by `darkmux_flow::resolve_machine_id` (hostname fallback)
    /// so it matches every flow record beside it (#2301).
    pub fn of(mission: &str, task: &str, step: &str) -> Self {
        Self {
            mission: mission.to_string(),
            task: task.to_string(),
            step: step.to_string(),
            machine_id: darkmux_flow::resolve_machine_id().unwrap_or_default(),
        }
    }
}

/// One typed step output: a body plus who made it and what it is.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts-export", ts(export, export_to = "../../../ui/src/types/generated/"))]
#[serde(bound(serialize = "T: Serialize", deserialize = "T: DeserializeOwned"))]
pub struct Output<T> {
    /// The ENVELOPE's version ([`OUTPUT_SCHEMA_VERSION`]).
    pub schema_version: String,
    /// The content id — what `body` is. Checked against the reader's
    /// expectation before `body` is looked at.
    pub kind: String,
    pub producer: Producer,
    /// RFC3339, stamped at wrap time.
    pub produced_at: String,
    /// blake3 (hex) over the canonicalized body — see the module doc's
    /// "Integrity". Empty only on a body read without an envelope.
    #[serde(default)]
    pub hash: String,
    pub body: T,
}

/// Blake3 over the body with every object's keys sorted, all the way down. The sort is explicit because cargo feature
/// unification can make `serde_json::Map` insertion-ordered (`preserve_order`), depending on the build (#2301).
pub fn body_hash(body: &serde_json::Value) -> String {
    let mut canonical = String::new();
    write_canonical(body, &mut canonical);
    blake3::hash(canonical.as_bytes()).to_hex().to_string()
}

/// Canonical form: object keys sorted recursively, arrays in their own order, scalars as serde_json writes them.
fn write_canonical(v: &serde_json::Value, out: &mut String) {
    match v {
        serde_json::Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort_unstable();
            out.push('{');
            for (i, key) in keys.into_iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                // Through serde_json so escaping matches the wire form.
                out.push_str(&serde_json::Value::String(key.clone()).to_string());
                out.push(':');
                write_canonical(&map[key], out);
            }
            out.push('}');
        }
        serde_json::Value::Array(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_canonical(item, out);
            }
            out.push(']');
        }
        // Numbers, strings, bools and null have exactly one serde_json
        // spelling each; there is nothing to canonicalize.
        other => out.push_str(&other.to_string()),
    }
}

impl<T: Serialize> Output<T> {
    /// Wrap `body` as `kind`, stamped and hashed now.
    pub fn wrap(kind: &str, body: T, producer: Producer) -> Self {
        let hash = serde_json::to_value(&body).map(|v| body_hash(&v)).unwrap_or_default();
        Self {
            schema_version: OUTPUT_SCHEMA_VERSION.to_string(),
            kind: kind.to_string(),
            producer,
            produced_at: darkmux_flow::ts_utc_now(),
            hash,
            body,
        }
    }

    /// The envelope as the string a `StepOutcome::output` carries.
    pub fn to_output_string(&self) -> Result<String> {
        serde_json::to_string(self).context("serializing a step output envelope")
    }
}

impl<T: DeserializeOwned> Output<T> {
    /// Read a step's `output` as an `Output<T>` of `expected_kind`: an envelope, a `ref` pointer or a bare path,
    /// plus a bare `T` from a pre-wrapper producer, accepted with the kind assumed.
    pub fn read(raw: &str, expected_kind: &str) -> Result<Self> {
        let raw = raw.trim();
        if raw.is_empty() {
            bail!("step output: expected a `{expected_kind}` output, got an empty string");
        }
        if raw.starts_with('{') {
            let doc: serde_json::Value = serde_json::from_str(raw)
                .with_context(|| format!("step output: parsing a `{expected_kind}` output as JSON"))?;
            if let Some(path) = ref_path(&doc) {
                return Self::read_path(Path::new(&path), expected_kind);
            }
            return Self::from_value(doc, expected_kind, "the step's own output");
        }
        Self::read_path(Path::new(raw), expected_kind)
    }

    /// Read `path`'s contents as an `Output<T>` of `expected_kind`.
    pub fn read_path(path: &Path, expected_kind: &str) -> Result<Self> {
        let text = std::fs::read_to_string(path).with_context(|| {
            format!(
                "step output: reading `{expected_kind}` from {} — a producing step's output must \
                 be inline JSON or a readable path to it",
                path.display()
            )
        })?;
        let doc: serde_json::Value = serde_json::from_str(&text)
            .with_context(|| format!("step output: {} is not valid JSON", path.display()))?;
        Self::from_value(doc, expected_kind, &path.display().to_string())
    }

    /// The kind check, then the body read — in that order, so a mis-wired
    /// graph is named as one rather than surfacing as a body field error.
    fn from_value(doc: serde_json::Value, expected_kind: &str, whence: &str) -> Result<Self> {
        let looks_wrapped = doc.get("kind").is_some() && doc.get("body").is_some();
        if !looks_wrapped {
            // Transition: a bare body from a producer that predates the
            // wrapper. Nothing to kind-check; the body read still is.
            let body: T = serde_json::from_value(doc).with_context(|| {
                format!("step output: reading {whence} as an unwrapped `{expected_kind}` body")
            })?;
            return Ok(Self {
                schema_version: OUTPUT_SCHEMA_VERSION.to_string(),
                kind: expected_kind.to_string(),
                producer: Producer::default(),
                produced_at: String::new(),
                // Nothing was stamped, so nothing is claimed — an empty
                // hash reads as "unverified", never as "verified empty".
                hash: String::new(),
                body,
            });
        }
        let found = doc.get("kind").and_then(serde_json::Value::as_str).unwrap_or("");
        if found != expected_kind {
            bail!(
                "step output: {whence} is a `{found}` output, but a `{expected_kind}` was \
                 expected — the graph wires this step to the wrong producer"
            );
        }
        // Integrity BEFORE the body read: a truncated or stale file must be
        // named as one, not surfaced as a confusing field error.
        let claimed = doc.get("hash").and_then(serde_json::Value::as_str).unwrap_or("");
        if !claimed.is_empty() {
            let actual = doc.get("body").map(body_hash).unwrap_or_default();
            if actual != claimed {
                bail!(
                    "step output: {whence} is a `{expected_kind}` whose body does not match its \
                     own hash — expected {}…, got {}…. A body is written once and never \
                     rewritten, so this is a partial write or a copy that is not the one this run \
                     produced; it is not safe to read",
                    &claimed[..claimed.len().min(12)],
                    &actual[..actual.len().min(12)]
                );
            }
        }
        let mut out: Self = serde_json::from_value(doc)
            .with_context(|| format!("step output: reading {whence} as a `{expected_kind}` envelope"))?;
        out.kind = expected_kind.to_string();
        Ok(out)
    }
}

/// What a failed parse of a producing step's inline output says: that the output cap cut it, when it did.
fn inline_parse_context(raw: &str) -> String {
    let base = "step output: parsing a producing step's output as JSON";
    match crate::bounded_command::carries_cut_note(raw) {
        true => format!(
            "{base}: the producing command wrote more than the {}-byte output cap and its middle was cut, \
             so the text is no longer whole JSON; have it write the document to a file and print the path",
            crate::bounded_command::OUTPUT_CAP_BYTES
        ),
        false => base.to_string(),
    }
}

pub fn resolve_output_doc(raw: &str) -> Result<(serde_json::Value, String)> {
    let raw = raw.trim();
    if raw.is_empty() {
        bail!("step output: a producing step's output is empty — nothing to read");
    }
    let read_file = |p: &str| -> Result<(serde_json::Value, String)> {
        let text = std::fs::read_to_string(p).with_context(|| {
            format!(
                "step output: reading {p} — a producing step's output must be inline JSON, a \
                 readable path to it, or a `ref` naming one"
            )
        })?;
        let doc = serde_json::from_str(&text)
            .with_context(|| format!("step output: {p} is not valid JSON"))?;
        Ok((doc, p.to_string()))
    };
    if raw.starts_with('{') {
        let doc: serde_json::Value = serde_json::from_str(raw).with_context(|| inline_parse_context(raw))?;
        return match ref_path(&doc) {
            Some(p) => read_file(&p),
            None => Ok((doc, "the step's own output".to_string())),
        };
    }
    read_file(raw)
}

/// `{"ref": {"path": "…"}}` -> the path. Any other shape is not a ref.
fn ref_path(doc: &serde_json::Value) -> Option<String> {
    doc.get("ref")?.get("path")?.as_str().map(str::to_string)
}

/// The `{"ref": {"path": …}}` pointer a producer writes when its body lives in a file.
pub fn ref_output_string(path: &Path) -> String {
    serde_json::json!({ "ref": { "path": path.display().to_string() } }).to_string()
}

/// The one place a reader turns a "no output at all" into an error that
/// names what it wanted.
pub fn missing_output(what: &str, expected_kind: &str) -> anyhow::Error {
    anyhow!("step output: {what} produced no output, so no `{expected_kind}` could be read")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_cut_json_output_says_it_was_cut() {
        let cut = format!("{{\"items\": [1,\n{}2]}}", "\n[darkmux cut 99 bytes from the middle of stdout: ...]\n");
        let err = format!("{:#}", resolve_output_doc(&cut).unwrap_err());
        assert!(err.contains("middle was cut") && err.contains("output cap"), "{err}");
        let malformed = format!("{:#}", resolve_output_doc("{\"items\": [1,").unwrap_err());
        assert!(malformed.contains("as JSON") && !malformed.contains("was cut"), "{malformed}");
    }
    use serde::{Deserialize, Serialize};

    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
    struct Body {
        schema_version: String,
        n: u64,
        #[serde(default)]
        note: String,
    }

    fn body() -> Body {
        Body { schema_version: "1.0".into(), n: 7, note: "hi".into() }
    }

    #[serial_test::serial]
    #[test]
    fn an_envelope_round_trips_through_its_own_output_string() {
        let out = Output::wrap("dispatch.unit", body(), Producer::of("m-1", "t-1", "s-1"));
        let text = out.to_output_string().unwrap();
        let back: Output<Body> = Output::read(&text, "dispatch.unit").unwrap();
        assert_eq!(back.body, body());
        assert_eq!(back.kind, "dispatch.unit");
        assert_eq!(back.schema_version, OUTPUT_SCHEMA_VERSION);
        assert_eq!(back.producer.mission, "m-1");
        assert_eq!(back.producer.step, "s-1");
        assert!(!back.produced_at.is_empty(), "stamped at wrap time");
    }

    #[test]
    fn the_wrong_kind_is_refused_naming_both() {
        let text = Output::wrap(labels::PLAN, body(), Producer::default()).to_output_string().unwrap();
        let err = Output::<Body>::read(&text, "dispatch.summary").unwrap_err().to_string();
        assert!(err.contains(labels::PLAN) && err.contains("dispatch.summary"), "{err}");
    }

    #[test]
    fn a_body_that_does_not_match_fails_by_field_name() {
        let text = serde_json::json!({
            "schema_version": "1.0", "kind": "dispatch.summary", "producer": {},
            "produced_at": "", "body": {"schema_version": "1.0", "note": "no n"}
        })
        .to_string();
        let err = format!("{:#}", Output::<Body>::read(&text, "dispatch.summary").unwrap_err());
        assert!(err.contains('n'), "{err}");
    }

    #[test]
    fn a_bare_path_string_reads_the_file_it_names() {
        let dir = tempfile::TempDir::new().unwrap();
        let p = dir.path().join("plan.json");
        std::fs::write(&p, serde_json::to_string(&body()).unwrap()).unwrap();
        // An UNWRAPPED body at a path — the crawl plan's shape today.
        let back: Output<Body> = Output::read(&p.display().to_string(), labels::PLAN).unwrap();
        assert_eq!(back.body, body());
        assert_eq!(back.kind, labels::PLAN, "an unwrapped body takes the expected kind");
    }

    #[test]
    fn a_ref_pointer_reads_the_wrapped_envelope_it_names_and_still_kind_checks() {
        let dir = tempfile::TempDir::new().unwrap();
        let p = dir.path().join("out.json");
        std::fs::write(&p, Output::wrap(labels::PLAN, body(), Producer::default()).to_output_string().unwrap())
            .unwrap();
        let pointer = ref_output_string(&p);
        assert_eq!(Output::<Body>::read(&pointer, labels::PLAN).unwrap().body, body());
        let err = Output::<Body>::read(&pointer, "dispatch.unit").unwrap_err().to_string();
        assert!(err.contains(labels::PLAN) && err.contains("dispatch.unit"), "{err}");
    }

    #[test]
    fn an_empty_or_missing_output_names_what_was_wanted() {
        let err = Output::<Body>::read("   ", "dispatch.summary").unwrap_err().to_string();
        assert!(err.contains("dispatch.summary") && err.contains("empty"), "{err}");
        assert!(missing_output("task `t`", labels::PLAN).to_string().contains(labels::PLAN));
    }

    #[test]
    fn a_byte_flipped_in_a_written_body_is_refused_by_hash() {
        let dir = tempfile::TempDir::new().unwrap();
        let p = dir.path().join("plan.json");
        let text = Output::wrap(labels::PLAN, body(), Producer::default()).to_output_string().unwrap();
        assert!(Output::<Body>::read_path(&p, labels::PLAN).is_err(), "nothing written yet");
        std::fs::write(&p, &text).unwrap();
        assert_eq!(Output::<Body>::read_path(&p, labels::PLAN).unwrap().body, body());

        // Flip one byte INSIDE the body — still valid JSON, still the right
        // kind, still every required field: only the hash catches it.
        std::fs::write(&p, text.replace("\"n\":7", "\"n\":8")).unwrap();
        let err = Output::<Body>::read_path(&p, labels::PLAN).unwrap_err().to_string();
        assert!(err.contains("does not match its own hash"), "{err}");
        assert!(err.contains(labels::PLAN), "the refusal names the kind: {err}");
    }

    #[test]
    fn field_order_never_changes_the_digest() {
        // (#2301) Keys parsed out of order, so this holds whether `serde_json::Map` is sorted or insertion-ordered.
        let a: serde_json::Value = serde_json::from_str(r#"{"a":1,"b":2}"#).unwrap();
        let b: serde_json::Value = serde_json::from_str(r#"{"b":2,"a":1}"#).unwrap();
        assert_eq!(body_hash(&a), body_hash(&b));
        assert_ne!(body_hash(&a), body_hash(&serde_json::json!({"a": 1, "b": 3})));
    }

    #[test]
    fn the_digest_sorts_nested_objects_too_and_keeps_array_order() {
        // Mutation guard: a top-level-only sort passes the test above and fails this.
        let a: serde_json::Value = serde_json::from_str(
            r#"{"z":{"inner_b":2,"inner_a":1},"items":[{"y":2,"x":1},{"n":null,"m":[3,4]}],"a":"s"}"#,
        )
        .unwrap();
        let b: serde_json::Value = serde_json::from_str(
            r#"{"a":"s","items":[{"x":1,"y":2},{"m":[3,4],"n":null}],"z":{"inner_a":1,"inner_b":2}}"#,
        )
        .unwrap();
        assert_eq!(body_hash(&a), body_hash(&b), "nested key order must not move the digest");

        // Array order is data: a canonicalizer that sorted arrays would accept a reordered units list.
        let reordered: serde_json::Value =
            serde_json::from_str(r#"{"a":"s","items":[{"m":[3,4],"n":null},{"x":1,"y":2}],"z":{"inner_a":1,"inner_b":2}}"#)
                .unwrap();
        assert_ne!(body_hash(&a), body_hash(&reordered), "array order is data, not formatting");
        let inner_swapped: serde_json::Value =
            serde_json::from_str(r#"{"a":"s","items":[{"x":1,"y":2},{"m":[4,3],"n":null}],"z":{"inner_a":1,"inner_b":2}}"#)
                .unwrap();
        assert_ne!(body_hash(&a), body_hash(&inner_swapped), "and so is order INSIDE a nested array");
    }

    #[test]
    fn a_key_needing_escaping_hashes_through_its_wire_spelling() {
        // The key is written through serde_json, so a quote or a backslash
        // in a key cannot forge a colliding canonical string.
        let a: serde_json::Value = serde_json::from_str(r#"{"a\"b":1,"c":2}"#).unwrap();
        let b: serde_json::Value = serde_json::from_str(r#"{"c":2,"a\"b":1}"#).unwrap();
        assert_eq!(body_hash(&a), body_hash(&b));
        assert_ne!(body_hash(&a), body_hash(&serde_json::json!({"a\"b": 1, "c": 3})));
        // A key whose TEXT carries the delimiters must not collide with a
        // differently-shaped object: the wire spelling keeps them apart.
        assert_ne!(body_hash(&a), body_hash(&serde_json::json!({"a": 1, "b": 1, "c": 2})));
    }

    #[test]
    #[serial_test::serial] // scopes DARKMUX_HOME + DARKMUX_MACHINE_ID, process-globals
    fn the_producer_names_the_same_machine_a_flow_record_would() {
        // (#2301) With no config and no env, `config_access::machine_id()` is `None`; the producer must still name the machine.
        let home = tempfile::TempDir::new().unwrap();
        let prior_home = std::env::var("DARKMUX_HOME").ok();
        let prior_id = std::env::var("DARKMUX_MACHINE_ID").ok();
        std::env::set_var("DARKMUX_HOME", home.path());
        std::env::remove_var("DARKMUX_MACHINE_ID");

        let p = Producer::of("m-1", "t-1", "s-1");
        assert!(!p.machine_id.is_empty(), "a producer with no config still names its machine");
        assert_eq!(
            Some(p.machine_id.clone()),
            darkmux_flow::resolve_machine_id(),
            "and names the SAME one a flow record written beside it would"
        );

        // And an operator-named machine still wins, same as on a record.
        std::env::set_var("DARKMUX_MACHINE_ID", "studio");
        assert_eq!(Producer::of("m", "t", "s").machine_id, "studio");

        match prior_id {
            Some(v) => std::env::set_var("DARKMUX_MACHINE_ID", v),
            None => std::env::remove_var("DARKMUX_MACHINE_ID"),
        }
        match prior_home {
            Some(v) => std::env::set_var("DARKMUX_HOME", v),
            None => std::env::remove_var("DARKMUX_HOME"),
        }
    }
}
