//! The fleet work job. Its shape is checked on both sides; who may run what is `submission.rs`'s: #2916.

use anyhow::{anyhow, Result};
use darkmux_types::session_id::{SessionId, SessionKind};
use serde::{Deserialize, Serialize};

/// One unit of work one machine asks another to run: the body of a
/// work-submission request (`POST /fleet/work`, see `submission.rs`),
/// inside a [`crate::WorkSubmission`] envelope that carries the wire
/// version.
///
/// `#[serde(deny_unknown_fields)]` (PR-C.2): a sender cannot smuggle extra
/// fields that later receiver code might start interpreting. A shape change
/// is a deliberate [`WORK_JOB_SCHEMA_VERSION`] bump plus a struct edit.
///
/// Nothing in a job is trusted for authorization. `published_by_machine` is
/// the sender's own claim, kept for logs; WHO sent the job is answered by
/// the network (the identity provider) and the fleet token, never by a field
/// the sender writes.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WorkJob {
    /// The machine the sender addressed (its `machine_id`, #2924). The
    /// receiver refuses a job addressed to another name, so a roster entry
    /// pointing at the wrong host fails loudly instead of running the work
    /// on the wrong machine. (It was an advisory hint while the queue let
    /// any runner claim any job; it is now a check.)
    pub target_machine: String,

    /// (#3028, wire 8.1) The hardware identity of the machine the sender
    /// means, when its roster has learned it from that machine's own card.
    /// A name is a label a machine can change; this is what the receiver
    /// compares to its own hardware uid, and when it is present it decides:
    /// a receiver that now goes by another name still takes the job, and a
    /// different machine answering to the same name does not. Absent (a
    /// sender that has not learned it yet, or any 8.0 sender), the receiver
    /// compares `target_machine` to its name as before. Never printed in a
    /// refusal.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_machine_uid: Option<String>,

    /// Role to dispatch against — resolved to a role manifest on the
    /// receiver.
    pub role_id: String,

    /// The operator's dispatch message — handed verbatim to the runtime.
    pub message: String,

    /// The sender's session. On the wire it is the session's wire string,
    /// read back strictly: a string outside the session grammar refuses
    /// the whole job. The receiver runs the job under a relay of it
    /// (`SessionId::relay`), never under the sender's session itself.
    pub session_id: SessionId,

    /// The receiver's profile to run on (`--profile`). `None` = the
    /// receiver resolves it as its own `dispatch` would (the role's
    /// `role_profiles` binding, else `default_profile`). Either way the
    /// RESOLVED profile is what the allow-list scope is checked against,
    /// and what runs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,

    /// Optional `--workdir`, a path on the RECEIVER. Refused unless the
    /// sender's allow-list entry grants `workspace`, and then only under the
    /// receiver's worktrees base. `workspace` grants a receiver PATH only. It
    /// never authorizes a fetch, a checkout or a push. Git handoff (#755)
    /// gets its own grant, and its checkouts live outside the worktrees
    /// base, so this grant cannot reach them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workdir: Option<String>,

    /// (#703 Slice 4) Docker image the receiver dispatches into. `None` →
    /// the receiver's default runtime image.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image: Option<String>,

    /// Timeout (seconds) passed through to the dispatch.
    pub timeout_seconds: u32,

    /// Unix-millis when the sender built the job.
    pub published_at_unix_ms: u64,

    /// The sender's own `machine_id`, as it claims it. Logged only; never
    /// used to decide anything.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub published_by_machine: Option<String>,

    /// Run this job as ONE tool-less exchange under the radio answering
    /// persona (`radio-host`), not as an agent dispatch. See
    /// [`SingleShotJob`]. `None` = the receiver runs the role as an
    /// ordinary dispatch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub single_shot: Option<SingleShotJob>,

    /// A statement about what `message` carries that the RECEIVER enforces
    /// (never the sender's cached view of the receiver). `None` = no
    /// restriction. See [`Boundary`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub boundary: Option<Boundary>,

    /// `Run` (the default) executes the job; `Check` answers whether a `Run`
    /// of it would be taken, without running anything. See [`SubmissionMode`].
    #[serde(default, skip_serializing_if = "SubmissionMode::is_run")]
    pub mode: SubmissionMode,
}

/// What a job's message may be sent to. The sender states it; the receiver
/// checks it against the profile the job RESOLVES to, when the job arrives
/// and again when a queued job gets its seat, so the decision never rests on
/// a card the sender read earlier.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Boundary {
    /// The message may go only to a model this receiver serves itself (a
    /// managed endpoint), never to a hosted one.
    ManagedOnly,
    /// A boundary a newer darkmux writes that this one cannot enforce. The
    /// receiver refuses the job: it never runs one whose boundary it cannot
    /// check.
    #[serde(other)]
    Unknown,
}

/// Whether a submission is executed or only asked about.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum SubmissionMode {
    /// Run the job.
    #[default]
    Run,
    /// Run every check a `Run` would face (the token, the node, the
    /// allow-list, role and profile scope, the boundary, the seat, the
    /// version) and answer `checked` with what was found, or the refusal a
    /// `Run` would get. Nothing runs, no seat is taken, and no dispatch
    /// records are written.
    Check,
}

impl SubmissionMode {
    pub(crate) fn is_run(&self) -> bool {
        *self == SubmissionMode::Run
    }
}

/// The execution mode of a tool-less single exchange, the radio answering
/// seat's. It carries the PARAMETERS of the persona, never its text: the
/// receiver builds the system prompt from its own `radio-host` template
/// (`darkmux_crew::radio_persona::answering_system_prompt`), because the
/// role is the unit of trust in a receiver's allow-list and a sender must
/// not push an arbitrary system prompt. It adds no authority: the receiver's
/// allow-list still decides the role and the profile, and a `single_shot`
/// job for any role but `radio-host` is refused ([`WorkJob::validate`]).
///
/// The receiver runs the job through the same single-shot primitive the
/// sender uses for a local seat (no container, no agent loop, no autonomous
/// dispatch preamble), so the answer does not depend on which machine
/// served it.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SingleShotJob {
    /// The persona's `{{humor}}` value (0..=100).
    pub humor: u8,
    /// The surface the answer is for; picks the persona's command wording.
    pub surface: darkmux_flow::payload::RadioSurface,
    /// The completion budget the sender asked for. The receiver runs under
    /// the smaller of this and its own cap
    /// (`darkmux_crew::radio_persona::peer_token_cap`).
    pub max_completion_tokens: u32,
}

/// Read before the job is parsed, so a version gap is named, never a field error. An added optional field
/// is a minor bump (8.1: #3028, 8.2: #3505), any other shape change a major. Why: #3009.
pub const WORK_JOB_SCHEMA_VERSION: &str = "8.2";

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct WorkVersion {
    pub major: u32,
    pub minor: u32,
}

impl WorkVersion {
    /// Exactly two unsigned decimal numbers: `"8"`, `"8.0.1"` and `"v8.0"` are `None`.
    pub fn parse(s: &str) -> Option<Self> {
        let (major, minor) = s.split_once('.')?;
        let digits = |t: &str| !t.is_empty() && t.bytes().all(|b| b.is_ascii_digit());
        if !digits(major) || !digits(minor) {
            return None;
        }
        Some(Self { major: major.parse().ok()?, minor: minor.parse().ok()? })
    }

    pub fn current() -> Self {
        Self::parse(WORK_JOB_SCHEMA_VERSION).expect("WORK_JOB_SCHEMA_VERSION is major.minor")
    }

    /// The same major, and a minor at or below the receiver's own.
    pub fn takes(&self, sender: &WorkVersion) -> bool {
        self.major == sender.major && sender.minor <= self.minor
    }
}

impl std::fmt::Display for WorkVersion {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}.{}", self.major, self.minor)
    }
}

/// Matches the reasoning-text cap: #231.
pub(crate) const MAX_WORK_MESSAGE_BYTES: usize = 256 * 1024;

pub(crate) const MAX_WORK_WORKDIR_BYTES: usize = 4 * 1024;

pub(crate) const MAX_WORK_IDENTIFIER_LEN: usize = 64;

/// Bounds how long one sender can hold a work slot. Why: #246.
pub(crate) const MAX_WORK_TIMEOUT_SECONDS: u32 = 60 * 60;

pub(crate) const MAX_WORK_IMAGE_BYTES: usize = 256;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Addressing {
    Addressed,
    /// A different uid, or a different name.
    OtherMachine,
    /// The job names a hardware uid and this machine has none to compare.
    UidUnconfirmable,
}

impl WorkJob {
    /// A uid decides alone; without one the name does. A receiver that cannot read its own uid never falls
    /// back to the name. Why: #3028, #3065.
    pub fn addressing(&self, receiver: &str, receiver_uid: Option<&str>) -> Addressing {
        match (self.target_machine_uid.as_deref(), receiver_uid) {
            (Some(want), Some(mine)) if want.eq_ignore_ascii_case(mine) => Addressing::Addressed,
            (Some(_), Some(_)) => Addressing::OtherMachine,
            (Some(_), None) => Addressing::UidUnconfirmable,
            (None, _) if same_machine(&self.target_machine, receiver) => Addressing::Addressed,
            (None, _) => Addressing::OtherMachine,
        }
    }

    /// The lowest version that can say this job, so a sender with no learned uid still reaches an 8.0 receiver.
    pub fn wire_version(&self) -> WorkVersion {
        WorkVersion { major: 8, minor: u32::from(self.target_machine_uid.is_some()) }
    }

    /// Shape only (charset and size), by the sender before it sends and the receiver before it runs.
    pub fn validate(&self) -> Result<()> {
        self.validate_target()?;
        validate_work_identifier("role_id", &self.role_id)?;
        validate_session_id(&self.session_id)?;
        if let Some(p) = &self.profile {
            validate_job_profile(p)?;
        }
        if self.message.len() > MAX_WORK_MESSAGE_BYTES {
            return Err(anyhow!(
                "WorkJob.message exceeds {}-byte cap (was {} bytes)",
                MAX_WORK_MESSAGE_BYTES,
                self.message.len()
            ));
        }
        if let Some(w) = &self.workdir {
            if w.len() > MAX_WORK_WORKDIR_BYTES {
                return Err(anyhow!(
                    "WorkJob.workdir exceeds {}-byte cap (was {} bytes)",
                    MAX_WORK_WORKDIR_BYTES,
                    w.len()
                ));
            }
        }
        validate_job_timeout(self.timeout_seconds)?;
        if let Some(img) = &self.image {
            validate_work_image(img)?;
        }
        if let Some(single_shot) = &self.single_shot {
            self.validate_single_shot(single_shot)?;
        }
        Ok(())
    }

    fn validate_target(&self) -> Result<()> {
        validate_machine_name("WorkJob.target_machine", &self.target_machine)?;
        self.target_machine_uid.as_deref().map_or(Ok(()), validate_machine_uid)
    }

    /// An `image` or `workdir` has nothing to apply to here, so it is refused, not silently ignored.
    fn validate_single_shot(&self, single_shot: &SingleShotJob) -> Result<()> {
        if self.role_id != darkmux_crew::loader::RADIO_HOST_ROLE_ID {
            return Err(anyhow!(
                "WorkJob.single_shot is the radio answering seat's mode and only role `{}` has it \
                 (the job names role `{}`)",
                darkmux_crew::loader::RADIO_HOST_ROLE_ID,
                self.role_id
            ));
        }
        if single_shot.humor > 100 {
            return Err(anyhow!("WorkJob.single_shot.humor is a percentage, 0..=100 (was {})", single_shot.humor));
        }
        if single_shot.surface == darkmux_flow::payload::RadioSurface::Unknown {
            return Err(anyhow!(
                "WorkJob.single_shot.surface names no surface this darkmux knows (it answers for `cli` or `panel`)"
            ));
        }
        if single_shot.max_completion_tokens == 0 {
            return Err(anyhow!("WorkJob.single_shot.max_completion_tokens must be non-zero"));
        }
        if self.image.is_some() || self.workdir.is_some() {
            return Err(anyhow!(
                "WorkJob.single_shot runs one exchange with no container and no workspace, so it \
                 takes neither `image` nor `workdir`"
            ));
        }
        Ok(())
    }
}



/// The receiver's own profile name, never an address.
fn validate_job_profile(p: &str) -> Result<()> {
    if p.is_empty() || p.len() > MAX_WORK_IDENTIFIER_LEN || !p.chars().all(|c| c.is_ascii_graphic()) {
        return Err(anyhow!(
            "WorkJob.profile must be 1..={MAX_WORK_IDENTIFIER_LEN} printable ASCII characters \
             with no spaces: {p:?}"
        ));
    }
    // The sender splits `profile@machine`; the machine rides in `target_machine`: #2916.
    if p.contains('@') {
        return Err(anyhow!(
            "WorkJob.profile is the receiver's own profile name and never contains `@` (the \
             sender splits a `profile@machine` address): {p:?}"
        ));
    }
    Ok(())
}

fn validate_job_timeout(timeout_seconds: u32) -> Result<()> {
    if timeout_seconds == 0 {
        return Err(anyhow!(
            "WorkJob.timeout_seconds must be non-zero (0 would never complete)"
        ));
    }
    if timeout_seconds > MAX_WORK_TIMEOUT_SECONDS {
        return Err(anyhow!(
            "WorkJob.timeout_seconds exceeds {}-second cap (was {})",
            MAX_WORK_TIMEOUT_SECONDS,
            timeout_seconds
        ));
    }
    Ok(())
}

/// `label` names the field as the operator thinks of it, for the error.
pub fn validate_identifier(label: &str, value: &str) -> Result<()> {
    if value.is_empty() {
        return Err(anyhow!("{label} must be non-empty"));
    }
    if value.len() > MAX_WORK_IDENTIFIER_LEN {
        return Err(anyhow!(
            "{label} exceeds {}-char limit (was {} chars): {value:?}",
            MAX_WORK_IDENTIFIER_LEN,
            value.len()
        ));
    }
    let bad = value
        .chars()
        .find(|c| !(c.is_ascii_lowercase() || c.is_ascii_digit() || *c == '-' || *c == '_'));
    if let Some(c) = bad {
        return Err(anyhow!(
            "{label} contains invalid char {c:?} (allowlist [a-z0-9_-]): {value:?}"
        ));
    }
    Ok(())
}

/// Machine names are ASCII case-insensitive ([`same_machine`]); capitals come from hostnames: #2916.
pub fn validate_machine_name(label: &str, value: &str) -> Result<()> {
    match darkmux_types::profile_address::machine_name_problem(value) {
        Some(problem) => Err(anyhow!("{label}: {problem}")),
        None => Ok(()),
    }
}

/// A hardware UUID is 36.
const MAX_MACHINE_UID_LEN: usize = 64;

/// Only compared, never used as a path or a name: #3028.
pub fn validate_machine_uid(value: &str) -> Result<()> {
    let ok = !value.is_empty()
        && value.len() <= MAX_MACHINE_UID_LEN
        && value.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-');
    if ok {
        Ok(())
    } else {
        Err(anyhow!("WorkJob.target_machine_uid: must be 1..={MAX_MACHINE_UID_LEN} letters, digits or `-`"))
    }
}

pub fn same_machine(a: &str, b: &str) -> bool {
    a.eq_ignore_ascii_case(b)
}

pub(crate) const MAX_SESSION_ID_LEN: usize = 128;

/// Bounds what the sender sent; the receiver's relay of it is longer.
fn validate_session_id(value: &SessionId) -> Result<()> {
    let sent = match value.kind() {
        SessionKind::Relay { sender, .. } => sender.as_ref(),
        _ => value,
    };
    if sent.wire().len() > MAX_SESSION_ID_LEN {
        return Err(anyhow!("WorkJob.session_id must be at most {MAX_SESSION_ID_LEN} characters"));
    }
    Ok(())
}

pub(crate) fn validate_work_identifier(field: &str, value: &str) -> Result<()> {
    validate_identifier(&format!("WorkJob.{field}"), value)
}

/// A leading `-` would be read as a container-tool flag. Why: #838.
pub fn validate_image_ref(value: &str) -> Result<()> {
    if value.is_empty() {
        return Err(anyhow!("image must be non-empty"));
    }
    if value.len() > MAX_WORK_IMAGE_BYTES {
        return Err(anyhow!(
            "image exceeds {}-byte cap (was {} bytes): {value:?}",
            MAX_WORK_IMAGE_BYTES,
            value.len()
        ));
    }
    if value.starts_with('-') {
        return Err(anyhow!(
            "image must not start with '-' (prevents docker-flag injection, #838): {value:?}"
        ));
    }
    let bad = value
        .chars()
        .find(|c| !(c.is_ascii_alphanumeric() || *c == '.' || *c == '_' || *c == '/' || *c == '-' || *c == ':' || *c == '@'));
    if let Some(c) = bad {
        return Err(anyhow!(
            "image contains invalid char {c:?} (allowlist [A-Za-z0-9._/:@-]): {value:?}"
        ));
    }
    Ok(())
}

fn validate_work_image(value: &str) -> Result<()> {
    validate_image_ref(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_valid_job() -> WorkJob {
        WorkJob {
            target_machine: "studio".to_string(),
            target_machine_uid: None,
            role_id: "test-role".to_string(),
            message: "hello".to_string(),
            session_id: SessionId::adhoc(darkmux_types::session_id::RunId::mission("m-1").unwrap(), "test-role", "sess-1"),
            profile: None,
            workdir: None,
            image: None,
            timeout_seconds: 60,
            published_at_unix_ms: 1_700_000_000_000,
            published_by_machine: None,
            single_shot: None,
            boundary: None,
            mode: SubmissionMode::Run,
        }
    }

    #[test]
    fn validate_checks_target_machine_and_profile() {
        let mut job = make_valid_job();
        job.target_machine = "MacBook-Pro".into();
        assert!(job.validate().is_ok(), "machine names may carry capitals (#2916)");
        job.target_machine = "studio.lan".into();
        assert!(job.validate().unwrap_err().to_string().contains("target_machine"));
        assert!(same_machine("MacBook-Pro", "macbook-pro"));
        assert!(!same_machine("macbook-pro", "macbook-pr0"));
        let mut job = make_valid_job();
        job.profile = Some("Coder.Studio-v2".into());
        assert!(job.validate().is_ok());
        for bad in ["", "has space", "tab\t", "x".repeat(65).as_str()] {
            job.profile = Some(bad.to_string());
            assert!(job.validate().unwrap_err().to_string().contains("profile"), "{bad:?}");
        }
    }

    fn single_shot() -> SingleShotJob {
        SingleShotJob { humor: 40, surface: darkmux_flow::payload::RadioSurface::Cli, max_completion_tokens: 16_384 }
    }

    /// Why: #3005.
    #[test]
    fn validate_single_shot_is_the_radio_host_roles_alone() {
        let mut job = make_valid_job();
        job.role_id = "radio-host".into();
        job.single_shot = Some(single_shot());
        assert!(job.validate().is_ok());

        let mut other_role = job.clone();
        other_role.role_id = "coder".into();
        let err = other_role.validate().unwrap_err().to_string();
        assert!(err.contains("only role `radio-host` has it") && err.contains("`coder`"), "{err}");

        let mut humor = job.clone();
        humor.single_shot = Some(SingleShotJob { humor: 101, ..single_shot() });
        assert!(humor.validate().unwrap_err().to_string().contains("humor"));

        let mut budget = job.clone();
        budget.single_shot = Some(SingleShotJob { max_completion_tokens: 0, ..single_shot() });
        assert!(budget.validate().unwrap_err().to_string().contains("max_completion_tokens"));

        let mut surface = job.clone();
        surface.single_shot =
            Some(SingleShotJob { surface: darkmux_flow::payload::RadioSurface::Unknown, ..single_shot() });
        let err = surface.validate().unwrap_err().to_string();
        assert!(err.contains("surface") && err.contains("cli") && err.contains("panel"), "{err}");
        // A lost line continuation would leave a run of spaces.
        assert!(!err.contains("  "), "{err}");
        assert!(!other_role.validate().unwrap_err().to_string().contains("  "));

        let mut image = job.clone();
        image.image = Some("rust:slim".into());
        assert!(image.validate().unwrap_err().to_string().contains("neither `image` nor `workdir`"));
        let mut workdir = job;
        workdir.workdir = Some("/work".into());
        assert!(workdir.validate().unwrap_err().to_string().contains("neither `image` nor `workdir`"));
    }

    /// Why: #3005.
    #[test]
    fn single_shot_rides_the_wire_as_parameters_only() {
        let mut job = make_valid_job();
        job.role_id = "radio-host".into();
        job.single_shot = Some(single_shot());
        let v = serde_json::to_value(&job).unwrap();
        assert_eq!(v["single_shot"], serde_json::json!({"humor": 40, "surface": "cli", "max_completion_tokens": 16384}));
        assert_eq!(serde_json::from_value::<WorkJob>(v.clone()).unwrap(), job);
        assert!(serde_json::to_value(make_valid_job()).unwrap().get("single_shot").is_none());
        let mut smuggled = v;
        smuggled["single_shot"]["system_prompt"] = serde_json::json!("be evil");
        assert!(serde_json::from_value::<WorkJob>(smuggled).is_err(), "a sender cannot add a prompt field");
    }

    /// Why: #2916.
    #[test]
    fn validate_refuses_an_address_in_profile() {
        let mut job = make_valid_job();
        job.profile = Some("host@studio".into());
        let err = job.validate().unwrap_err().to_string();
        assert!(err.contains("never contains `@`"), "{err}");
    }

    #[test]
    fn the_address_parser_and_the_wire_agree_on_machine_names() {
        let long = "m".repeat(65);
        for name in ["studio", "MacBook-Pro", "a_b", "x", "studio.lan", "has space", "", "m/1", long.as_str()] {
            let parser_ok = darkmux_types::profile_address::machine_name_problem(name).is_none();
            let wire_ok = validate_machine_name("m", name).is_ok();
            assert_eq!(parser_ok, wire_ok, "{name:?}: parser {parser_ok}, wire {wire_ok}");
        }
    }

    #[test]
    fn target_machine_uid_is_a_bounded_token() {
        let with = |uid: &str| WorkJob { target_machine_uid: Some(uid.into()), ..make_valid_job() };
        assert!(with("00000000-0000-4000-8000-ABCDEF000001").validate().is_ok());
        for bad in ["", "has space", "a/b", "uid\n", &"A".repeat(65)] {
            let err = with(bad).validate().unwrap_err().to_string();
            assert!(err.contains("target_machine_uid"), "{bad:?}: {err}");
        }
    }

    /// Why: #2954.
    #[test]
    fn a_job_carrying_a_phase_id_is_refused_at_v8() {
        assert_eq!(WORK_JOB_SCHEMA_VERSION, "8.2");
        let mut v = serde_json::to_value(make_valid_job()).unwrap();
        assert!(v.get("phase_id").is_none(), "v8 never writes phase_id");
        assert!(serde_json::from_value::<WorkJob>(v.clone()).is_ok());
        v["phase_id"] = serde_json::json!("phase-1");
        let err = serde_json::from_value::<WorkJob>(v).unwrap_err().to_string();
        assert!(err.contains("phase_id"), "{err}");

        // What a v7 sender posts.
        let mut sub = serde_json::to_value(crate::WorkSubmission::new(make_valid_job(), true)).unwrap();
        sub["schema"] = "7".into();
        sub["job"]["phase_id"] = serde_json::json!("phase-1");
        assert_eq!(
            crate::WorkSubmission::parse(&serde_json::to_vec(&sub).unwrap()).unwrap_err(),
            crate::Refusal::SchemaMismatch { got: "7".into() }
        );
    }

    #[test]
    fn a_receiver_takes_the_same_major_at_or_below_its_own_minor() {
        let v = |s: &str| WorkVersion::parse(s).unwrap_or_else(|| panic!("{s} parses"));
        assert_eq!(WorkVersion::current(), v(WORK_JOB_SCHEMA_VERSION));
        assert_eq!(v("8.12").to_string(), "8.12");
        let receiver = v("8.3");
        for taken in ["8.0", "8.2", "8.3"] {
            assert!(receiver.takes(&v(taken)), "{taken}");
        }
        for refused in ["8.4", "9.0", "7.3", "0.0"] {
            assert!(!receiver.takes(&v(refused)), "{refused}");
        }
        for not_a_version in ["8", "", "8.", ".0", "8.0.1", "v8.0", "8.-1", "8.x", " 8.0"] {
            assert_eq!(WorkVersion::parse(not_a_version), None, "{not_a_version:?}");
        }
    }

    /// Why: #3009.
    #[test]
    fn boundary_and_mode_ride_the_wire_and_default_to_absent() {
        let plain = serde_json::to_value(make_valid_job()).unwrap();
        assert!(plain.get("boundary").is_none() && plain.get("mode").is_none(), "{plain}");
        let mut job = make_valid_job();
        job.boundary = Some(Boundary::ManagedOnly);
        job.mode = SubmissionMode::Check;
        let v = serde_json::to_value(&job).unwrap();
        assert_eq!((v["boundary"].as_str(), v["mode"].as_str()), (Some("managed_only"), Some("check")));
        assert_eq!(serde_json::from_value::<WorkJob>(v).unwrap(), job);

        let mut future = plain.clone();
        future["boundary"] = serde_json::json!("hosted_ok_with_audit");
        assert_eq!(serde_json::from_value::<WorkJob>(future).unwrap().boundary, Some(Boundary::Unknown));
        let mut odd_mode = plain;
        odd_mode["mode"] = serde_json::json!("simulate");
        assert!(serde_json::from_value::<WorkJob>(odd_mode).is_err(), "an unknown mode is never read as `run`");
    }

    #[test]
    fn the_session_id_is_read_strictly_and_bounded() {
        let mut v = serde_json::to_value(make_valid_job()).unwrap();
        for bad in ["", "../x", "a b", "a/b", "x\u{1b}[2J", "crew-dispatch-coder-1-0"] {
            v["session_id"] = serde_json::json!(bad);
            assert!(serde_json::from_value::<WorkJob>(v.clone()).is_err(), "{bad:?}");
        }
        let mut job = make_valid_job();
        let run = darkmux_types::session_id::RunId::mission("m").unwrap();
        job.session_id = SessionId::adhoc(run, "coder", "n".repeat(MAX_SESSION_ID_LEN));
        assert!(job.validate().unwrap_err().to_string().contains("session_id"));
    }

    #[test]
    fn the_bound_is_on_the_senders_session_not_the_receivers_relay() {
        let mut job = make_valid_job();
        let run = darkmux_types::session_id::RunId::standalone("dispatch-radio-host-1790546608-d324-0").unwrap();
        let sent = SessionId::adhoc(run, "radio-host", "1790546608989285-0");
        let room = MAX_SESSION_ID_LEN - sent.wire().len();
        let sent = SessionId::adhoc(sent.run_id().clone(), "radio-host", format!("1790546608989285-0{}", "n".repeat(room)));
        assert_eq!(sent.wire().len(), MAX_SESSION_ID_LEN);
        job.session_id = sent.clone();
        job.validate().expect("the sender's session is within the bound");
        job.session_id = SessionId::relay(sent, "macbook-pro");
        assert!(job.session_id.wire().len() > MAX_SESSION_ID_LEN);
        job.validate().expect("the receiver's relay of a bounded session is admitted");
    }

    #[test]
    fn v4_only_fields_are_refused() {
        let v = serde_json::to_value(make_valid_job()).unwrap();
        for extra in ["attempt", "published_by_orchestrator"] {
            let mut obj = v.as_object().unwrap().clone();
            obj.insert(extra.into(), serde_json::json!(1));
            let err = serde_json::from_value::<WorkJob>(serde_json::Value::Object(obj)).unwrap_err();
            assert!(err.to_string().contains(extra), "{err}");
        }
    }


    #[test]
    fn validate_identifier_positive() {
        assert!(validate_identifier("field", "abc-123_xyz").is_ok());
    }

    #[test]
    fn validate_identifier_empty() {
        let err = validate_identifier("field", "").unwrap_err();
        assert!(err.to_string().contains("must be non-empty"));
    }

    #[test]
    fn validate_identifier_over_length() {
        let long = "a".repeat(MAX_WORK_IDENTIFIER_LEN + 1);
        let err = validate_identifier("field", &long).unwrap_err();
        assert!(err.to_string().contains("exceeds"));
    }

    #[test]
    fn validate_identifier_dot() {
        let err = validate_identifier("field", "a.b").unwrap_err();
        assert!(err.to_string().contains("invalid char"));
    }

    #[test]
    fn validate_identifier_slash() {
        let err = validate_identifier("field", "a/b").unwrap_err();
        assert!(err.to_string().contains("invalid char"));
    }

    #[test]
    fn validate_identifier_double_dot() {
        let err = validate_identifier("field", "..").unwrap_err();
        assert!(err.to_string().contains("invalid char"));
    }

    #[test]
    fn validate_identifier_space() {
        let err = validate_identifier("field", "a b").unwrap_err();
        assert!(err.to_string().contains("invalid char"));
    }

    #[test]
    fn validate_identifier_uppercase() {
        let err = validate_identifier("field", "Abc").unwrap_err();
        assert!(err.to_string().contains("invalid char"));
    }

    #[test]
    fn validate_identifier_embedded_null() {
        let err = validate_identifier("field", "a\0b").unwrap_err();
        assert!(err.to_string().contains("invalid char"));
    }


    #[test]
    fn validate_image_ref_valid() {
        assert!(validate_image_ref("rust:slim").is_ok());
        // The charset must take `/` and digests: #838.
        assert!(validate_image_ref("ghcr.io/org/repo:tag").is_ok());
        assert!(validate_image_ref("docker.io/library/rust@sha256:abc123").is_ok());
        assert!(validate_image_ref(&"a".repeat(MAX_WORK_IMAGE_BYTES)).is_ok());
        assert!(validate_image_ref(&"a".repeat(MAX_WORK_IMAGE_BYTES + 1)).is_err());
    }

    #[test]
    fn validate_image_ref_empty() {
        let err = validate_image_ref("").unwrap_err();
        assert!(err.to_string().contains("non-empty"));
    }

    #[test]
    fn validate_image_ref_leading_dash() {
        let err = validate_image_ref("--privileged").unwrap_err();
        assert!(err.to_string().contains("must not start with '-'"));
    }

    #[test]
    fn validate_image_ref_bad_char() {
        let err = validate_image_ref("rust:slim\0").unwrap_err();
        assert!(err.to_string().contains("invalid char"));
    }


    #[test]
    fn validate_job_zero_timeout() {
        let mut job = make_valid_job();
        job.timeout_seconds = 0;
        let err = job.validate().unwrap_err();
        assert!(err.to_string().contains("non-zero"));
    }

    #[test]
    fn validate_job_over_cap_message() {
        let mut job = make_valid_job();
        job.message = "x".repeat(MAX_WORK_MESSAGE_BYTES + 1);
        let err = job.validate().unwrap_err();
        assert!(err.to_string().contains("exceeds"));
    }

    #[test]
    fn validate_job_over_cap_workdir() {
        let mut job = make_valid_job();
        job.workdir = Some("x".repeat(MAX_WORK_WORKDIR_BYTES + 1));
        let err = job.validate().unwrap_err();
        assert!(err.to_string().contains("exceeds"));
    }

    #[test]
    fn validate_job_invalid_image_leading_dash() {
        let mut job = make_valid_job();
        job.image = Some("--privileged".to_string());
        let err = job.validate().unwrap_err();
        assert!(err.to_string().contains("must not start with '-'"));
    }

    #[test]
    fn validate_job_invalid_image_empty() {
        let mut job = make_valid_job();
        job.image = Some("".to_string());
        let err = job.validate().unwrap_err();
        assert!(err.to_string().contains("non-empty"));
    }

    #[test]
    fn validate_job_invalid_image_bad_char() {
        let mut job = make_valid_job();
        job.image = Some("rust:slim\0".to_string());
        let err = job.validate().unwrap_err();
        assert!(err.to_string().contains("invalid char"));
    }

    #[test]
    fn validate_job_valid_image_accepted() {
        let mut job = make_valid_job();
        job.image = Some("rust:slim".to_string());
        assert!(job.validate().is_ok());
    }
}
