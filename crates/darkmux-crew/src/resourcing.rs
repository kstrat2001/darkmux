//! (#1475, #1512) The review resourcing resolver: each review role resolves independently through
//! `role_profiles`; staffing is a derived view of a mission, never a declared entity.

use darkmux_types::{BundleSelector, ProfileModel};


/// (#44) How a seat's model was chosen, stamped on every staffing for the envelope snapshot.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct StaffingProvenance {
    /// A plain string, not an enum, so snapshot consumers stay lenient to future kinds.
    pub kind: String,
    pub detail: String,
}

impl StaffingProvenance {
    /// (#1475) A seat staffed by the role->profile flip; `source` names which binding won.
    pub fn role_profile(role_id: &str, profile_name: &str, source: &str) -> Self {
        StaffingProvenance {
            kind: "role-profile".to_string(),
            detail: format!(
                "role \"{role_id}\" → profile \"{profile_name}\" ({source})"
            ),
        }
    }
}

/// `Default` serves only the lab's context-free `ArtifactBus` factory default, always overwritten
/// before any step reads it (#1530).
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct ResolvedSeatStaffing {
    pub name: String,
    /// (#1475) `None` only for hand-built test staffings.
    pub role_id: Option<String>,
    pub pm: ProfileModel,
    /// Always `1`, kept for envelope staffing snapshots: recall breadth is a `review.json` edit (#1512).
    pub k: u32,
    /// Judge-seat consensus depth; ignored by the probe and verify seats.
    pub passes: u32,
    pub max_tokens: Option<u32>,
    pub selector: Option<BundleSelector>,
    /// (#1475) `None` only for hand-built staffings.
    pub provenance: Option<StaffingProvenance>,
}

