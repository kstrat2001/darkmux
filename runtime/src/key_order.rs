//! One JSON key order in both builds, whatever serde_json features unify to: #3112.

use serde_json::Value;

/// `value` with every object, at every depth, in key order.
pub fn sorted(mut value: Value) -> Value {
    value.sort_all_objects();
    value
}

/// Why an opaque value a reply hands over is sorted as it is read: #3112.
pub fn sorted_option<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<Value>, D::Error> {
    <Option<Value> as serde::Deserialize>::deserialize(d).map(|v| v.map(sorted))
}
