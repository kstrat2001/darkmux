//! `darkmux init`'s edits of `profiles.json`: a value is found by its place in the document, never by a word in
//! the text, and every other byte is kept. Why: #2038, #3962.

use crate::init::{PLACEHOLDER_MODEL_ID, UtilityPlan};
use serde_json::Value;
use std::ops::Range;

/// One member of an object (`start` is its key's) or element of an array (its key is empty).
struct Node {
    key: String,
    start: usize,
    value: Range<usize>,
}

/// Past the whitespace at `at`, one `mark` if it is there, and the whitespace after it.
fn past(text: &str, at: usize, mark: char) -> usize {
    let rest = text[at..].trim_start();
    text.len() - rest.strip_prefix(mark).unwrap_or(rest).trim_start().len()
}

fn value_from(text: &str, start: usize) -> Option<Range<usize>> {
    let mut values = serde_json::Deserializer::from_str(&text[start..]).into_iter::<Value>();
    values.next()?.ok()?;
    Some(start..start + values.byte_offset())
}

fn node_at(text: &str, at: usize, keyed: bool) -> Option<Node> {
    let start = past(text, at, ',');
    let first = value_from(text, start)?;
    if !keyed {
        return Some(Node { key: String::new(), start, value: first });
    }
    let key = serde_json::from_str::<String>(&text[first.clone()]).ok()?;
    let value = value_from(text, past(text, first.end, ':'))?;
    Some(Node { key, start, value })
}

/// Empty for a value that is neither an object nor an array.
fn children(text: &str, container: &Range<usize>) -> Vec<Node> {
    let keyed = match text.as_bytes().get(container.start) {
        Some(b'{') => true,
        Some(b'[') => false,
        _ => return Vec::new(),
    };
    let mut nodes = Vec::new();
    let mut at = container.start + 1;
    while let Some(node) = node_at(text, at, keyed) {
        at = node.value.end;
        nodes.push(node);
    }
    nodes
}

/// The last of a repeated key, the one the loader reads.
fn member(text: &str, object: &Range<usize>, key: &str) -> Option<Node> {
    children(text, object).into_iter().rfind(|n| n.key == key)
}

/// `None` for text that is not one JSON document.
fn document(text: &str) -> Option<Range<usize>> {
    serde_json::from_str::<Value>(text).ok()?;
    value_from(text, text.len() - text.trim_start().len())
}

fn quoted(s: &str) -> String {
    Value::from(s).to_string()
}

fn replaced(text: &str, mut edits: Vec<(Range<usize>, String)>) -> String {
    edits.sort_by_key(|(at, _)| at.start);
    let mut out = text.to_string();
    for (at, new) in edits.into_iter().rev() {
        out.replace_range(at, &new);
    }
    out
}

/// The profile's model ids that are the placeholder, and its `default_model` when it names one of them.
fn profile_slots(text: &str, profile: &Node) -> Vec<Range<usize>> {
    let holds = |at: &Range<usize>| {
        serde_json::from_str::<String>(&text[at.clone()]).is_ok_and(|s| s == PLACEHOLDER_MODEL_ID)
    };
    let models = member(text, &profile.value, "models").filter(|m| text[m.value.clone()].starts_with('['));
    let mut slots: Vec<Range<usize>> = models
        .map(|m| children(text, &m.value))
        .unwrap_or_default()
        .into_iter()
        .filter_map(|model| member(text, &model.value, "id"))
        .map(|id| id.value)
        .filter(holds)
        .collect();
    if !slots.is_empty() {
        slots.extend(member(text, &profile.value, "default_model").map(|d| d.value).filter(holds));
    }
    slots
}

fn worker_slots(text: &str) -> Vec<(String, Vec<Range<usize>>)> {
    let Some(profiles) = document(text).and_then(|doc| member(text, &doc, "profiles")) else {
        return Vec::new();
    };
    children(text, &profiles.value)
        .into_iter()
        .map(|p| (profile_slots(text, &p), p.key))
        .filter(|(slots, _)| !slots.is_empty())
        .map(|(slots, name)| (name, slots))
        .collect()
}

/// The profiles [`fill_placeholder_models`] changes, in the file's order.
pub fn placeholder_profiles(registry_json: &str) -> Vec<String> {
    worker_slots(registry_json).into_iter().map(|(name, _)| name).collect()
}

/// `None` when no profile holds the placeholder.
pub fn fill_placeholder_models(registry_json: &str, model_id: &str) -> Option<String> {
    let edits: Vec<_> = worker_slots(registry_json)
        .into_iter()
        .flat_map(|(_, slots)| slots)
        .map(|at| (at, quoted(model_id)))
        .collect();
    (!edits.is_empty()).then(|| replaced(registry_json, edits))
}

/// The top-level `internal.utility`; a bare string is not a valid binding.
fn utility_node(registry_json: &str) -> Option<Node> {
    let internal = member(registry_json, &document(registry_json)?, "internal")?;
    member(registry_json, &internal.value, "utility").filter(|u| registry_json[u.value.clone()].starts_with('{'))
}

/// The bound id, inside its quotes.
pub fn utility_value_span(registry_json: &str) -> Option<(usize, usize)> {
    let id = member(registry_json, &utility_node(registry_json)?.value, "id")?.value;
    registry_json[id.clone()].starts_with('"').then(|| (id.start + 1, id.end - 1))
}

pub fn utility_n_ctx_span(registry_json: &str) -> Option<(usize, usize)> {
    let n_ctx = member(registry_json, &utility_node(registry_json)?.value, "n_ctx")?.value;
    let whole = registry_json[n_ctx.clone()].bytes().all(|b| b.is_ascii_digit());
    whole.then_some((n_ctx.start, n_ctx.end))
}

pub fn set_utility_binding(registry_json: &str, id: &str, n_ctx: Option<u32>) -> Option<String> {
    let (start, end) = utility_value_span(registry_json)?;
    let mut edits = vec![(start - 1..end + 1, quoted(id))];
    if let Some(n) = n_ctx {
        let (start, end) = utility_n_ctx_span(registry_json)?;
        edits.push((start..end, n.to_string()));
    }
    Some(replaced(registry_json, edits))
}

/// With the joining comma, so the file stays valid JSON and keeps its shape. Why: #3020.
pub fn remove_utility_binding(registry_json: &str) -> Option<String> {
    let binding = utility_node(registry_json)?;
    let before = registry_json[..binding.start].trim_end();
    let after = &registry_json[binding.value.end..];
    Some(if let Some(b) = before.strip_suffix(',') {
        // A sibling before: drop `, "utility": {..}`.
        format!("{b}{after}")
    } else if let Some(a) = after.trim_start().strip_prefix(',') {
        // A sibling after: drop `"utility": {..}, `.
        format!("{}{}", &registry_json[..binding.start], a.trim_start())
    } else {
        // The only member: keep the closing whitespace, drop the member's line.
        format!("{before}{after}")
    })
}

/// The values one fill means to change; nothing else in the file may differ. Why: #3962.
#[derive(Debug, Clone, Copy, Default)]
pub struct Fill<'a> {
    pub worker: Option<&'a str>,
    pub utility: Option<&'a UtilityPlan>,
}

impl Fill<'_> {
    /// `Err` unless `after` reads back as `before` with exactly this fill made.
    pub fn check(&self, before: &str, after: &str) -> Result<(), String> {
        let read_back: Value = serde_json::from_str(after)
            .map_err(|e| format!("the edit was not written: profiles.json would no longer parse ({e})"))?;
        if self.made_in(before).as_ref() != Some(&read_back) {
            return Err("the edit was not written: it would not change exactly the values init names in profiles.json".to_string());
        }
        Ok(())
    }

    /// On the parsed document, apart from the text edit it checks.
    fn made_in(&self, before: &str) -> Option<Value> {
        let mut doc: Value = serde_json::from_str(before).ok()?;
        if let Some(id) = self.worker {
            let profiles = doc.get_mut("profiles")?.as_object_mut()?;
            profiles.values_mut().for_each(|p| fill_profile(p, id));
        }
        if let Some(plan) = self.utility {
            apply_to_utility(&mut doc, plan)?;
        }
        Some(doc)
    }
}

fn fill_profile(profile: &mut Value, id: &str) {
    let mut held = false;
    for model in profile.get_mut("models").and_then(Value::as_array_mut).into_iter().flatten() {
        held |= fill_slot(model.get_mut("id"), id);
    }
    if held {
        fill_slot(profile.get_mut("default_model"), id);
    }
}

fn fill_slot(slot: Option<&mut Value>, id: &str) -> bool {
    match slot {
        Some(v) if v.as_str() == Some(PLACEHOLDER_MODEL_ID) => {
            *v = Value::from(id);
            true
        }
        _ => false,
    }
}

fn apply_to_utility(doc: &mut Value, plan: &UtilityPlan) -> Option<()> {
    match plan {
        UtilityPlan::Keep | UtilityPlan::Missing(_) => Some(()),
        UtilityPlan::Unbind(_) => doc.get_mut("internal")?.as_object_mut()?.remove("utility").map(|_| ()),
        UtilityPlan::Bind { id, n_ctx } => {
            let bound = doc.get_mut("internal")?.get_mut("utility")?.as_object_mut()?;
            let id = id.as_deref().map(|id| ("id", Value::from(id)));
            let n_ctx = n_ctx.map(|n| ("n_ctx", Value::from(n)));
            bound.extend(id.into_iter().chain(n_ctx).map(|(key, value)| (key.to_string(), value)));
            Some(())
        }
    }
}
