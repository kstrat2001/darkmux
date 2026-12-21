//! Model to profile defaults, by hardware: the first provider that matches wins. A starting point to tune.

use darkmux_hardware::HardwareSpec;
use darkmux_profiles::engine::ModelMeta;
use serde::{Deserialize, Serialize};

pub mod m_series_128;
pub mod m_series_64;
pub mod m_series_32;
pub mod generic;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TaskClass {
    /// Single turn: a review, a classification, a short summary.
    Fast,
    /// File-scoped work: a focused refactor or feature.
    Mid,
    /// Open-ended work: an audit, a multi-file refactor.
    Long,
}

impl TaskClass {
    pub fn parse(s: &str) -> Option<Self> {
        match s.to_ascii_lowercase().as_str() {
            "fast" | "single-turn" | "single" => Some(TaskClass::Fast),
            "mid" | "balanced" | "middle" => Some(TaskClass::Mid),
            "long" | "long-agentic" | "deep" | "agentic" => Some(TaskClass::Long),
            _ => None,
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            TaskClass::Fast => "fast",
            TaskClass::Mid => "mid",
            TaskClass::Long => "long",
        }
    }

    const fn column(self) -> usize {
        match self {
            TaskClass::Fast => 0,
            TaskClass::Mid => 1,
            TaskClass::Long => 2,
        }
    }

    fn description_label(self) -> &'static str {
        match self {
            TaskClass::Fast => "single-turn / fast tasks",
            TaskClass::Mid => "mid-range / mixed tasks",
            TaskClass::Long => "long agentic / multi-turn tasks",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Architecture {
    /// Few parameters are active per token, but all the weights are loaded.
    Moe,
    Dense,
    Unknown,
}

impl Architecture {
    fn label(self) -> &'static str {
        match self {
            Architecture::Moe => "MoE",
            Architecture::Dense => "dense",
            Architecture::Unknown => "unknown-arch",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum SizeBucket {
    Unknown,
    Tiny,   // < 8B
    Small,  // 8 – 15B
    Medium, // 15 – 50B
    Large,  // 50 – 100B
    Xl,     // 100B+
}

impl SizeBucket {
    const fn row(self) -> usize {
        match self {
            SizeBucket::Unknown => 0,
            SizeBucket::Tiny => 0,
            SizeBucket::Small => 1,
            SizeBucket::Medium => 2,
            SizeBucket::Large => 3,
            SizeBucket::Xl => 4,
        }
    }

    fn label(self) -> &'static str {
        match self {
            SizeBucket::Unknown => "unknown-size",
            SizeBucket::Tiny => "tiny",
            SizeBucket::Small => "small",
            SizeBucket::Medium => "medium",
            SizeBucket::Large => "large",
            SizeBucket::Xl => "XL",
        }
    }
}

#[derive(Debug, Clone)]
pub struct CompactorChoice {
    pub model_id: String,
    pub n_ctx: u32,
}

#[derive(Debug, Clone)]
pub struct ProfileSuggestion {
    pub primary_n_ctx: u32,
    pub context_tokens: u64,
    /// Also what puts a `runtime.compaction` block in the drafted profile.
    pub compactor: Option<CompactorChoice>,
    pub description: String,
    /// Becomes the profile entry's `_comment`.
    pub notes: Vec<String>,
}

pub const DEFAULT_COMPACTOR_ID: &str = "qwen3-4b-instruct-2507";

/// V4 of the compactor prompt, the best of six measured variants. Why: #402.
pub const DEFAULT_COMPACTION_INSTRUCTIONS: &str = "In `current_truth.active_files`, list each file or artifact the agent has read or modified, with one line per item naming WHAT was learned, decided, or changed about it. Format: `<path or URL>: <what was learned/decided/changed>`. Use a newline between items. This is the agent's working knowledge; the agent must NOT re-read these after compaction.

In `verify_criteria`, describe what an observer would RUN or LOOK AT to verify the agent's work is correct. Be specific about the verification ACTION (a command, an inspection step, a comparison) — NOT the expected outcome. Do NOT assume the work is done or correct; describe how someone would CHECK whether it is.

Reality-discipline (load-bearing): every slot must reflect what the excerpt SHOWS. Identifying an item ≠ completing it. Planning an edit ≠ making it. Naming a verification step ≠ running it. If the excerpt ends mid-task, every \"I will do X\" remains pending.";

pub fn classify_size_from_meta(meta: &ModelMeta) -> SizeBucket {
    if let Some(p) = meta.params_string.as_deref() {
        if let Some(b) = parse_param_bucket(p) {
            return b;
        }
    }
    classify_size_from_bytes(meta.size_bytes)
}

pub fn parse_param_bucket(params: &str) -> Option<SizeBucket> {
    let params = params.trim();
    let lower = params.to_ascii_lowercase();
    let stripped = lower.trim_end_matches('b').trim();
    if let Ok(parsed) = stripped.parse::<f32>() {
        return Some(bucket_from_billions(parsed));
    }
    // `35B-A3B` and other compound names.
    if let Some((first, _)) = stripped.split_once('-') {
        let first = first.trim().trim_end_matches('b').trim();
        if let Ok(parsed) = first.parse::<f32>() {
            return Some(bucket_from_billions(parsed));
        }
    }
    None
}

fn bucket_from_billions(b: f32) -> SizeBucket {
    if b < 8.0 {
        SizeBucket::Tiny
    } else if b < 15.0 {
        SizeBucket::Small
    } else if b < 50.0 {
        SizeBucket::Medium
    } else if b < 100.0 {
        SizeBucket::Large
    } else {
        SizeBucket::Xl
    }
}

/// Coarse: quantization varies widely.
fn classify_size_from_bytes(bytes: u64) -> SizeBucket {
    if bytes == 0 {
        return SizeBucket::Unknown;
    }
    let gb = bytes / (1024 * 1024 * 1024);
    if gb < 8 {
        SizeBucket::Tiny
    } else if gb < 16 {
        SizeBucket::Small
    } else if gb < 60 {
        SizeBucket::Medium
    } else if gb < 100 {
        SizeBucket::Large
    } else {
        SizeBucket::Xl
    }
}

pub fn classify_architecture(meta: &ModelMeta) -> Architecture {
    let Some(arch) = meta.architecture.as_deref() else {
        return Architecture::Unknown;
    };
    let lower = arch.to_ascii_lowercase();
    const MOE_NEEDLES: &[&str] = &[
        "moe",      // generic suffix (qwen3_5_moe, etc.)
        "a3b",      // Qwen 3.6 35B-A3B family
        "a10b",     // Qwen 3.5 122B-A10B family
        "gpt_oss",  // GPT-OSS family
        "next",     // Qwen3-Next is MoE despite the unmarked architecture tag
    ];
    if MOE_NEEDLES.iter().any(|n| lower.contains(n)) {
        Architecture::Moe
    } else {
        Architecture::Dense
    }
}

/// The compactor is not capped here: `suggest_profile_for` clamps it to the primary.
pub struct RuleResult {
    pub primary_n_ctx: u32,
    pub compactor: Option<CompactorChoice>,
}

/// `primary_n_ctx` is before the model's own cap.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rule {
    pub primary_n_ctx: u32,
    pub compactor_n_ctx: Option<u32>,
}

impl Rule {
    pub const fn solo(primary_n_ctx: u32) -> Self {
        Rule { primary_n_ctx, compactor_n_ctx: None }
    }

    pub const fn paired(primary_n_ctx: u32, compactor_n_ctx: u32) -> Self {
        Rule { primary_n_ctx, compactor_n_ctx: Some(compactor_n_ctx) }
    }
}

/// One row per [`SizeBucket`], Tiny to Xl; one column per [`TaskClass`]: Fast, Mid, Long.
pub struct RulesTable(pub [[Rule; 3]; 5]);

impl RulesTable {
    pub fn lookup(&self, bucket: SizeBucket, task: TaskClass, max_ctx: u32) -> RuleResult {
        let cell = self.0[bucket.row()][task.column()];
        RuleResult {
            primary_n_ctx: cell.primary_n_ctx.min(max_ctx),
            compactor: cell.compactor_n_ctx.map(|n_ctx| CompactorChoice {
                model_id: DEFAULT_COMPACTOR_ID.to_string(),
                n_ctx,
            }),
        }
    }
}

pub trait HeuristicsProvider: Sync {
    fn id(&self) -> &'static str;
    /// True only for the fallback, which no measurement backs; doctor warns when it is active.
    fn is_generic(&self) -> bool;
    fn matches(&self, hw: &HardwareSpec) -> bool;
    fn rules(&self) -> &'static RulesTable;
    fn suggest(&self, bucket: SizeBucket, task: TaskClass, max_ctx: u32) -> RuleResult {
        self.rules().lookup(bucket, task, max_ctx)
    }
    fn extra_notes(&self) -> &[&'static str] {
        &[]
    }
}

/// First match wins: specific providers go above `generic`.
static PROVIDERS: &[&dyn HeuristicsProvider] = &[
    &m_series_128::PROVIDER,
    &m_series_64::PROVIDER,
    &m_series_32::PROVIDER,
    &generic::PROVIDER,
];

pub fn active_provider(hw: &HardwareSpec) -> &'static dyn HeuristicsProvider {
    for p in PROVIDERS {
        if p.matches(hw) {
            return *p;
        }
    }
    // `generic` matches everything.
    &generic::PROVIDER
}

pub fn suggest_profile(meta: &ModelMeta, task: TaskClass) -> ProfileSuggestion {
    let hw = darkmux_hardware::detect();
    suggest_profile_for(meta, task, &hw)
}

pub fn suggest_profile_for(
    meta: &ModelMeta,
    task: TaskClass,
    hw: &HardwareSpec,
) -> ProfileSuggestion {
    let bucket = classify_size_from_meta(meta);
    let arch = classify_architecture(meta);
    let (max_ctx, ctx_unknown) = match meta.max_context_length {
        Some(c) => (c, false),
        None => (32_000, true),
    };

    let provider = active_provider(hw);
    let RuleResult { primary_n_ctx, compactor: compactor_raw } =
        provider.suggest(bucket, task, max_ctx);

    // A model's own cap can put the primary below the table's compactor.
    let compactor = compactor_raw.map(|c| CompactorChoice {
        model_id: c.model_id,
        n_ctx: c.n_ctx.min(primary_n_ctx),
    });

    // 90% of the window, leaving room for the runtime's per-turn overhead.
    let context_tokens = ((primary_n_ctx as f32) * 0.9).round() as u64;

    let mut notes = Vec::new();
    notes.push(format!(
        "Auto-drafted by `darkmux profile draft` from heuristics: provider={}, bucket={:?}, arch={:?}, task={:?}",
        provider.id(), bucket, arch, task
    ));
    for extra in provider.extra_notes() {
        notes.push((*extra).to_string());
    }
    if bucket == SizeBucket::Unknown {
        notes.push(
            "Model size is unknown (no parseable params or disk size) — defaulted to tiny rules; verify before relying on this."
                .to_string(),
        );
    }
    if ctx_unknown {
        notes.push(
            "Model does not declare maxContextLength — defaulted context limit to 32,000 for suggestion; adjust if needed."
                .to_string(),
        );
    }
    if max_ctx < primary_n_ctx {
        notes.push(format!(
            "Model claims maxContextLength={max_ctx} but suggestion is {primary_n_ctx} — adjust if needed."
        ));
    }
    if matches!(bucket, SizeBucket::Large | SizeBucket::Xl) {
        notes.push(
            "Large/XL model — verify combined RAM (primary + compactor + KV pre-alloc) fits before relying on this."
                .to_string(),
        );
    }
    if !meta.trained_for_tool_use {
        notes.push(
            "Model is NOT marked trainedForToolUse — agentic dispatch may be unreliable."
                .to_string(),
        );
    }

    let description = format_description(meta, bucket, arch, task);

    ProfileSuggestion {
        primary_n_ctx,
        context_tokens,
        compactor,
        description,
        notes,
    }
}

fn format_description(
    meta: &ModelMeta,
    bucket: SizeBucket,
    arch: Architecture,
    task: TaskClass,
) -> String {
    let display = if meta.display_name.is_empty() { &meta.model_key } else { &meta.display_name };
    format!(
        "{display} ({} {}) tuned for {}.",
        bucket.label(),
        arch.label(),
        task.description_label()
    )
}

/// Keyed by the profile's name, so it pastes into `profiles.json` and passes its unknown-key check.
#[derive(Debug, Clone, serde::Serialize, schemars::JsonSchema)]
pub struct ProfileDraft(pub std::collections::BTreeMap<String, DraftProfile>);

#[derive(Debug, Clone, serde::Serialize, schemars::JsonSchema)]
pub struct DraftProfile {
    #[serde(rename = "_comment")]
    pub comment: Vec<String>,
    pub description: String,
    pub models: Vec<DraftModel>,
    pub runtime: DraftRuntime,
}

#[derive(Debug, Clone, serde::Serialize, schemars::JsonSchema)]
pub struct DraftModel {
    pub id: String,
    pub n_ctx: u32,
}

#[derive(Debug, Clone, serde::Serialize, schemars::JsonSchema)]
pub struct DraftRuntime {
    pub context_tokens: u64,
    /// Only when the suggestion paired a compactor.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub compaction: Option<DraftCompaction>,
}

#[derive(Debug, Clone, serde::Serialize, schemars::JsonSchema)]
pub struct DraftCompaction {
    pub custom_instructions: String,
}

/// The compactor is the registry's `internal.utility` model, not a profile model, so `_comment` names it.
/// Why: #590, #2914.
pub fn draft_profile(name: &str, model_id: &str, suggestion: &ProfileSuggestion) -> ProfileDraft {
    let mut comment = suggestion.notes.clone();
    let mut compaction = None;
    if let Some(c) = suggestion.compactor.as_ref() {
        comment.push(format!(
            "compaction runs on the machine's utility model: set \"internal\": {{\"utility\": \
             {{\"id\": \"{}\", \"n_ctx\": {}}}}} at the top level of profiles.json",
            c.model_id, c.n_ctx
        ));
        compaction = Some(DraftCompaction { custom_instructions: DEFAULT_COMPACTION_INSTRUCTIONS.to_string() });
    }
    let profile = DraftProfile {
        comment,
        description: suggestion.description.clone(),
        models: vec![DraftModel { id: model_id.to_string(), n_ctx: suggestion.primary_n_ctx }],
        runtime: DraftRuntime { context_tokens: suggestion.context_tokens, compaction },
    };
    ProfileDraft(std::iter::once((name.to_string(), profile)).collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use darkmux_hardware::{HardwareSpec, Platform};

    /// In the `Xl` tier, which `m_series_128` claims.
    fn apple_silicon_128gb() -> HardwareSpec {
        HardwareSpec {
            platform: Platform::AppleSilicon,
            arch: "aarch64".into(),
            total_ram_gb: 128,
            physical_cores: 14,
            performance_cores: Some(10),
            efficiency_cores: Some(4),
            has_unified_memory: true,
        }
    }

    /// In the `Small` tier, which `m_series_32` claims.
    fn apple_silicon_32gb() -> HardwareSpec {
        HardwareSpec {
            platform: Platform::AppleSilicon,
            arch: "aarch64".into(),
            total_ram_gb: 32,
            physical_cores: 10,
            performance_cores: Some(8),
            efficiency_cores: Some(2),
            has_unified_memory: true,
        }
    }

    fn meta(key: &str, params: Option<&str>, arch: Option<&str>, max_ctx: u32, size: u64) -> ModelMeta {
        ModelMeta {
            model_key: key.into(),
            display_name: format!("{key} display"),
            publisher: "test".into(),
            size_bytes: size,
            params_string: params.map(|s| s.into()),
            architecture: arch.map(|s| s.into()),
            max_context_length: Some(max_ctx),
            trained_for_tool_use: true,
            model_type: "llm".into(),
            load_names: Vec::new(),
        }
    }

    /// `(primary n_ctx, compactor n_ctx)` per `[bucket][task]`, written independently of the tables.
    type Golden = [[(u32, Option<u32>); 3]; 5];
    const GOLDEN_128: Golden = [
        [(32_000, None), (64_000, None), (131_072, None)],
        [(32_000, None), (64_000, None), (131_072, None)],
        [(32_000, None), (101_000, Some(68_000)), (262_144, Some(120_000))],
        [(32_000, None), (64_000, Some(32_000)), (101_000, Some(64_000))],
        [(32_000, None), (50_000, Some(32_000)), (101_000, Some(64_000))],
    ];
    const GOLDEN_64: Golden = [
        [(32_000, None), (64_000, None), (131_072, None)],
        [(32_000, None), (64_000, None), (131_072, None)],
        [(32_000, None), (64_000, Some(32_000)), (131_072, Some(64_000))],
        [(32_000, None), (32_000, None), (64_000, Some(32_000))],
        [(16_000, None), (32_000, None), (32_000, None)],
    ];
    const GOLDEN_32: Golden = [
        [(32_000, None), (64_000, None), (131_072, None)],
        [(32_000, None), (64_000, None), (131_072, None)],
        [(32_000, None), (64_000, None), (64_000, Some(32_000))],
        [(16_000, None), (32_000, None), (64_000, None)],
        [(8_000, None), (16_000, None), (32_000, None)],
    ];
    const GOLDEN_GENERIC: Golden = [
        [(32_000, None), (32_000, None), (64_000, None)],
        [(32_000, None), (32_000, None), (64_000, None)],
        [(16_000, None), (32_000, None), (64_000, None)],
        [(8_000, None), (16_000, None), (32_000, None)],
        [(8_000, None), (16_000, None), (32_000, None)],
    ];
    const BUCKETS: [SizeBucket; 5] =
        [SizeBucket::Tiny, SizeBucket::Small, SizeBucket::Medium, SizeBucket::Large, SizeBucket::Xl];
    const TASKS: [TaskClass; 3] = [TaskClass::Fast, TaskClass::Mid, TaskClass::Long];

    fn goldens() -> [(&'static dyn HeuristicsProvider, &'static Golden); 4] {
        [
            (&m_series_128::PROVIDER, &GOLDEN_128),
            (&m_series_64::PROVIDER, &GOLDEN_64),
            (&m_series_32::PROVIDER, &GOLDEN_32),
            (&generic::PROVIDER, &GOLDEN_GENERIC),
        ]
    }

    #[test]
    fn every_provider_rules_table_is_pinned_cell_by_cell() {
        for (provider, golden) in goldens() {
            for (b, bucket) in BUCKETS.iter().enumerate() {
                for (t, task) in TASKS.iter().enumerate() {
                    let (want_ctx, want_compactor) = golden[b][t];
                    // No table reads the architecture.
                    let r = provider.suggest(*bucket, *task, u32::MAX);
                    let at = format!("{} {bucket:?}/{task:?}", provider.id());
                    assert_eq!(r.primary_n_ctx, want_ctx, "{at}: primary n_ctx");
                    assert_eq!(r.compactor.as_ref().map(|c| c.n_ctx), want_compactor, "{at}: compactor n_ctx");
                    if let Some(c) = &r.compactor {
                        assert_eq!(c.model_id, DEFAULT_COMPACTOR_ID, "{at}: compactor model");
                    }
                }
            }
        }
    }

    #[test]
    fn every_provider_caps_the_primary_at_max_ctx_but_not_the_compactor() {
        for (provider, golden) in goldens() {
            for (b, bucket) in BUCKETS.iter().enumerate() {
                for (t, task) in TASKS.iter().enumerate() {
                    let r = provider.suggest(*bucket, *task, 1_000);
                    let at = format!("{} {bucket:?}/{task:?}", provider.id());
                    assert_eq!(r.primary_n_ctx, 1_000, "{at}: primary capped");
                    assert_eq!(r.compactor.as_ref().map(|c| c.n_ctx), golden[b][t].1, "{at}: compactor uncapped");
                }
            }
        }
    }

    #[test]
    fn active_provider_picks_by_platform_and_ram_tier() {
        let at = |ram: u32| HardwareSpec { total_ram_gb: ram, ..apple_silicon_128gb() };
        assert_eq!(active_provider(&apple_silicon_32gb()).id(), "m-series-32");
        assert_eq!(active_provider(&at(8)).id(), "m-series-32");
        assert_eq!(active_provider(&at(33)).id(), "m-series-64");
        assert_eq!(active_provider(&at(64)).id(), "m-series-64");
        assert_eq!(active_provider(&at(65)).id(), "m-series-128");
        assert_eq!(active_provider(&apple_silicon_128gb()).id(), "m-series-128");
        let linux = HardwareSpec { platform: Platform::Linux, ..apple_silicon_128gb() };
        assert_eq!(active_provider(&linux).id(), "generic");
    }

    #[test]
    fn only_the_fallback_provider_is_generic() {
        for (provider, _) in goldens() {
            assert_eq!(provider.is_generic(), provider.id() == "generic", "{}", provider.id());
        }
        let linux = HardwareSpec { platform: Platform::Linux, ..apple_silicon_128gb() };
        assert!(active_provider(&linux).is_generic());
        assert!(!active_provider(&apple_silicon_32gb()).is_generic());
    }

    #[test]
    fn task_class_as_str_round_trips_through_parse() {
        for task in TASKS {
            assert_eq!(TaskClass::parse(task.as_str()), Some(task));
        }
        assert_eq!(TaskClass::Fast.as_str(), "fast");
        assert_eq!(TaskClass::Mid.as_str(), "mid");
        assert_eq!(TaskClass::Long.as_str(), "long");
    }

    #[test]
    fn format_description_names_size_arch_task_and_falls_back_to_the_key() {
        let mut m = meta("key-x", Some("4B"), None, 32_000, 0);
        let cases = [
            (SizeBucket::Tiny, Architecture::Moe, TaskClass::Fast, "(tiny MoE) tuned for single-turn / fast tasks."),
            (SizeBucket::Small, Architecture::Dense, TaskClass::Mid, "(small dense) tuned for mid-range / mixed tasks."),
            (SizeBucket::Medium, Architecture::Unknown, TaskClass::Long, "(medium unknown-arch) tuned for long agentic / multi-turn tasks."),
            (SizeBucket::Large, Architecture::Moe, TaskClass::Fast, "(large MoE)"),
            (SizeBucket::Xl, Architecture::Moe, TaskClass::Fast, "(XL MoE)"),
        ];
        for (bucket, arch, task, want) in cases {
            let d = format_description(&m, bucket, arch, task);
            assert!(d.starts_with("key-x display "), "{d}");
            assert!(d.contains(want), "{d} should contain {want}");
        }
        m.display_name.clear();
        assert_eq!(
            format_description(&m, SizeBucket::Tiny, Architecture::Dense, TaskClass::Fast),
            "key-x (tiny dense) tuned for single-turn / fast tasks."
        );
    }

    #[test]
    fn task_class_parses_aliases() {
        assert_eq!(TaskClass::parse("fast"), Some(TaskClass::Fast));
        assert_eq!(TaskClass::parse("Single-Turn"), Some(TaskClass::Fast));
        assert_eq!(TaskClass::parse("MID"), Some(TaskClass::Mid));
        assert_eq!(TaskClass::parse("long-agentic"), Some(TaskClass::Long));
        assert_eq!(TaskClass::parse("deep"), Some(TaskClass::Long));
        assert_eq!(TaskClass::parse("nonsense"), None);
    }

    #[test]
    fn parse_param_bucket_handles_real_strings() {
        assert_eq!(parse_param_bucket("4B"), Some(SizeBucket::Tiny));
        assert_eq!(parse_param_bucket("7.5B"), Some(SizeBucket::Tiny));
        assert_eq!(parse_param_bucket("8B"), Some(SizeBucket::Small));
        assert_eq!(parse_param_bucket("13B"), Some(SizeBucket::Small));
        assert_eq!(parse_param_bucket("32B"), Some(SizeBucket::Medium));
        assert_eq!(parse_param_bucket("35B"), Some(SizeBucket::Medium));
        assert_eq!(parse_param_bucket("70B"), Some(SizeBucket::Large));
        assert_eq!(parse_param_bucket("120B"), Some(SizeBucket::Xl));
        assert_eq!(parse_param_bucket("122B"), Some(SizeBucket::Xl));
        assert_eq!(parse_param_bucket("35B-A3B"), Some(SizeBucket::Medium));
        assert_eq!(parse_param_bucket("8x7B"), None);
    }

    #[test]
    fn unknown_size_and_context_are_disclosed_in_notes() {
        let m = meta("mystery-model", None, None, 0, 0);
        let mut m_no_ctx = m.clone();
        m_no_ctx.max_context_length = None;
        assert_eq!(classify_size_from_meta(&m_no_ctx), SizeBucket::Unknown);

        let s = suggest_profile_for(&m_no_ctx, TaskClass::Fast, &apple_silicon_128gb());
        assert!(s.description.contains("unknown-size"), "desc: {}", s.description);
        assert!(
            s.notes.iter().any(|n| n.contains("Model size is unknown")),
            "notes should name unknown size: {:?}",
            s.notes
        );
        assert!(
            s.notes.iter().any(|n| n.contains("does not declare maxContextLength")),
            "notes should name unknown context: {:?}",
            s.notes
        );
    }

    #[test]
    fn moe_detected_from_architecture() {
        let m = meta("x", Some("35B"), Some("qwen3_5_moe"), 262_144, 0);
        assert_eq!(classify_architecture(&m), Architecture::Moe);
        let m = meta("x", Some("70B"), Some("llama"), 131_072, 0);
        assert_eq!(classify_architecture(&m), Architecture::Dense);
        let m = meta("x", Some("120B"), Some("gpt_oss"), 131_072, 0);
        assert_eq!(classify_architecture(&m), Architecture::Moe);
        let m = meta("x", Some("4B"), None, 0, 0);
        assert_eq!(classify_architecture(&m), Architecture::Unknown);
    }

    // The 128 GB fixture, not this host: CI runs on another tier.
    #[test]
    fn medium_long_picks_bigctx_shape() {
        let m = meta("qwen3.6-35b-a3b", Some("35B"), Some("qwen3_5_moe"), 262_144, 0);
        let s = suggest_profile_for(&m, TaskClass::Long, &apple_silicon_128gb());
        assert_eq!(s.primary_n_ctx, 262_144);
        assert_eq!(s.compactor.as_ref().unwrap().n_ctx, 120_000);
    }

    #[test]
    fn medium_mid_picks_v15_5_shape() {
        let m = meta("qwen3.6-35b-a3b", Some("35B"), Some("qwen3_5_moe"), 262_144, 0);
        let s = suggest_profile_for(&m, TaskClass::Mid, &apple_silicon_128gb());
        assert_eq!(s.primary_n_ctx, 101_000);
        let c = s.compactor.as_ref().unwrap();
        assert_eq!(c.n_ctx, 68_000);
    }

    #[test]
    fn fast_never_pairs_compactor() {
        for params in &["4B", "13B", "35B", "70B", "120B"] {
            let m = meta("x", Some(params), Some("qwen3"), 32_000, 0);
            let s = suggest_profile(&m, TaskClass::Fast);
            assert!(s.compactor.is_none(), "fast w/ {params} got compactor");
        }
    }

    #[test]
    fn ctx_capped_at_max_context_length() {
        // The 128 GB Mid rule says 101K.
        let m = meta("x", Some("35B"), Some("qwen3_5_moe"), 40_000, 0);
        let s = suggest_profile_for(&m, TaskClass::Mid, &apple_silicon_128gb());
        assert_eq!(s.primary_n_ctx, 40_000);
    }

    #[test]
    fn tiny_models_skip_compactor_even_long() {
        let m = meta("phi", Some("4B"), Some("phi"), 131_072, 0);
        let s = suggest_profile(&m, TaskClass::Long);
        assert!(s.compactor.is_none());
    }

    #[test]
    fn draft_profile_emits_compaction_block_when_paired() {
        // The 128 GB Long rule pairs a compactor.
        let m = meta("qwen3.6-35b-a3b", Some("35B"), Some("qwen3_5_moe"), 262_144, 0);
        let s = suggest_profile_for(&m, TaskClass::Long, &apple_silicon_128gb());
        let json = serde_json::to_value(draft_profile("test", "qwen3.6-35b-a3b", &s)).unwrap();
        let obj = json.as_object().unwrap().get("test").unwrap();
        let compaction = obj.get("runtime").unwrap().get("compaction").unwrap();
        assert!(compaction.get("custom_instructions").is_some());
        // The compactor is the registry's utility model, never a profile model.
        assert_eq!(obj["models"].as_array().unwrap().len(), 1, "{obj}");
        assert!(compaction.get("model").is_none(), "{obj}");
        let comment = obj["_comment"].to_string();
        assert!(comment.contains("internal") && comment.contains("utility"), "names where the compactor goes: {comment}");
    }

    #[test]
    fn a_drafted_profile_has_no_unknown_keys() {
        for (m, task) in [
            (meta("qwen3.6-35b-a3b", Some("35B"), Some("qwen3_5_moe"), 262_144, 0), TaskClass::Long),
            (meta("phi", Some("4B"), Some("phi"), 32_000, 0), TaskClass::Fast),
        ] {
            let s = suggest_profile_for(&m, task, &apple_silicon_128gb());
            let doc = serde_json::json!({ "profiles": draft_profile("p", &m.model_key, &s) });
            let keys = darkmux_types::user_files::key_issues::<darkmux_types::ProfileRegistry>(
                &doc,
                &darkmux_types::user_files::no_retired,
            );
            assert_eq!(keys, vec![], "{doc}");
        }
    }

    #[test]
    fn a_drafted_profile_passes_the_registry_gate() {
        let m = meta("qwen3.6-35b-a3b", Some("35B"), Some("qwen3_5_moe"), 262_144, 0);
        let s = suggest_profile_for(&m, TaskClass::Long, &apple_silicon_128gb());
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("profiles.json");
        let doc = serde_json::json!({ "profiles": draft_profile("p", &m.model_key, &s) });
        std::fs::write(&path, doc.to_string()).unwrap();
        assert_eq!(darkmux_profiles::profiles::user_file_problem(&path), None);
    }

    #[test]
    fn draft_profile_omits_compaction_when_no_compactor() {
        let m = meta("phi", Some("4B"), Some("phi"), 32_000, 0);
        let s = suggest_profile(&m, TaskClass::Fast);
        let json = serde_json::to_value(draft_profile("phi-fast", "phi", &s)).unwrap();
        let obj = json.as_object().unwrap().get("phi-fast").unwrap();
        let runtime = obj.get("runtime").unwrap();
        assert!(runtime.get("compaction").is_none());
    }

    #[test]
    fn fallback_size_classifier_reads_disk_bytes() {
        let m = meta("x", None, None, 32_000, 39 * 1024 * 1024 * 1024);
        // ~39 GB → Medium per the byte-fallback table.
        assert_eq!(classify_size_from_meta(&m), SizeBucket::Medium);
    }

    #[test]
    fn moe_detected_for_qwen3_next() {
        let m = meta("qwen3-coder-next-mlx", Some("80B"), Some("qwen3_next"), 262_144, 0);
        assert_eq!(classify_architecture(&m), Architecture::Moe);
    }

    #[test]
    fn compactor_n_ctx_clamps_to_capped_primary() {
        let m = meta("constrained-medium", Some("35B"), Some("qwen3_5_moe"), 40_000, 0);
        let s = suggest_profile_for(&m, TaskClass::Mid, &apple_silicon_128gb());
        assert_eq!(s.primary_n_ctx, 40_000); // capped from canonical 101K
        let c = s.compactor.expect("Mid medium pairs a compactor");
        // The 128 GB Mid compactor is 68K before the clamp.
        assert!(
            c.n_ctx <= s.primary_n_ctx,
            "compactor n_ctx {} larger than primary {}",
            c.n_ctx,
            s.primary_n_ctx
        );
    }

    #[test]
    fn untrained_for_tool_use_adds_warning_note() {
        let mut m = meta("legacy", Some("7B"), Some("qwen2"), 4096, 0);
        m.trained_for_tool_use = false;
        let s = suggest_profile(&m, TaskClass::Fast);
        assert!(
            s.notes.iter().any(|n| n.contains("trainedForToolUse")),
            "expected tool-use warning in notes: {:?}",
            s.notes
        );
    }

    /// Why: #402.
    #[test]
    fn default_compaction_instructions_carries_v4_invariants() {
        let v = DEFAULT_COMPACTION_INSTRUCTIONS;

        assert!(
            v.contains("`current_truth.active_files`"),
            "DEFAULT_COMPACTION_INSTRUCTIONS must include per-slot framing for active_files"
        );
        assert!(
            v.contains("must NOT re-read"),
            "DEFAULT_COMPACTION_INSTRUCTIONS must instruct against post-compaction re-reading (the Beat 41 retrace lever)"
        );

        assert!(
            v.contains("`verify_criteria`"),
            "DEFAULT_COMPACTION_INSTRUCTIONS must include per-slot framing for verify_criteria"
        );
        assert!(
            v.contains("verification ACTION") || v.contains("verification action"),
            "DEFAULT_COMPACTION_INSTRUCTIONS verify_criteria framing must be action-focused"
        );

        assert!(
            v.contains("Reality-discipline") || v.contains("reality-discipline"),
            "DEFAULT_COMPACTION_INSTRUCTIONS must include a reality-discipline anchor"
        );
        assert!(
            v.contains("Identifying an item ≠ completing it"),
            "DEFAULT_COMPACTION_INSTRUCTIONS must carry the chained negative-constraint pattern (the V4-fingerprint that empirically beat V0-V3)"
        );
    }
}
