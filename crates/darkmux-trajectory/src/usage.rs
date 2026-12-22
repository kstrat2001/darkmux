//! The usage block a trajectory event carries, and the one reading of any reply's counts.

use serde::{Deserialize, Serialize};

/// `ceil(chars / 4)`: a crude estimate, for text no provider has counted.
pub const CHARS_PER_TOKEN: usize = 4;

pub fn estimate_tokens(text: &str) -> usize {
    text.chars().count().div_ceil(CHARS_PER_TOKEN)
}

/// Read field by field: a count that is not a whole number is unreported and costs the event nothing else.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Usage {
    /// `None` is unreported, never zero.
    pub prompt_tokens: Option<u64>,
    pub completion_tokens: Option<u64>,
    /// The provider's own; it can exceed prompt + completion. Why: #1444.
    pub total_tokens: Option<u64>,
    /// `None` is unreported, never zero. Whether it is inside `completion_tokens` depends on the provider.
    pub reasoning_tokens: Option<u64>,
    pub cached_tokens: Option<u64>,
    /// Omitted, not `null`, when unreported: only a caching provider sends it. Why: #3168.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_write_tokens: Option<u64>,
}

impl<'de> Deserialize<'de> for Usage {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let v = serde_json::Value::deserialize(d)?;
        let count = |k: &str| v.get(k).and_then(serde_json::Value::as_u64);
        Ok(Self {
            prompt_tokens: count("prompt_tokens"),
            completion_tokens: count("completion_tokens"),
            total_tokens: count("total_tokens"),
            reasoning_tokens: count("reasoning_tokens"),
            cached_tokens: count("cached_tokens"),
            cache_write_tokens: count("cache_write_tokens"),
        })
    }
}

impl Usage {
    pub fn counts(&self) -> UsageCounts {
        UsageCounts {
            prompt: self.prompt_tokens,
            completion: self.completion_tokens,
            total: self.total_tokens,
            reasoning: self.reasoning_tokens,
            cached: self.cached_tokens,
            cache_write: self.cache_write_tokens,
        }
    }
}

impl From<&UsageCounts> for Usage {
    fn from(c: &UsageCounts) -> Self {
        Self {
            prompt_tokens: c.prompt,
            completion_tokens: c.completion,
            total_tokens: c.total,
            reasoning_tokens: c.reasoning,
            cached_tokens: c.cached,
            cache_write_tokens: c.cache_write,
        }
    }
}

/// `None` is unreported, never zero. Deserializes through [`UsageCounts::from_provider`], the one parse.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct UsageCounts {
    pub prompt: Option<u64>,
    pub completion: Option<u64>,
    /// Never rebuilt when sent: Gemini and xAI report a total above prompt + completion. Why: #1444.
    pub total: Option<u64>,
    /// Inside `completion` at OpenAI and Azure, but not everywhere, so nothing adds or subtracts it. Why: #1444.
    pub reasoning: Option<u64>,
    /// Served from the provider's cache; a part of `prompt`.
    pub cached: Option<u64>,
    /// Written to the provider's cache; a part of `prompt`, as `cached` is. Why: #3168.
    pub cache_write: Option<u64>,
}

impl<'de> Deserialize<'de> for UsageCounts {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        Ok(Self::from_provider(&serde_json::Value::deserialize(d)?))
    }
}

impl UsageCounts {
    /// Field by field: a bad count is unreported and never sinks the rest of the block or the reply.
    pub fn from_provider(usage: &serde_json::Value) -> Self {
        let count = |path: &str| usage.pointer(path).and_then(serde_json::Value::as_u64);
        Self {
            prompt: count("/prompt_tokens"),
            completion: count("/completion_tokens"),
            total: count("/total_tokens"),
            reasoning: count("/completion_tokens_details/reasoning_tokens"),
            cached: count("/prompt_tokens_details/cached_tokens"),
            cache_write: count("/prompt_tokens_details/cache_write_tokens"),
        }
    }

    /// The prompt is the uncached input plus the cache writes and reads: every input token a budget counts.
    /// Without `input_tokens` there is no prompt figure. Why: #3162.
    pub fn from_messages_usage(usage: &serde_json::Value) -> Self {
        let count = |k: &str| usage.get(k).and_then(serde_json::Value::as_u64);
        let read = count("cache_read_input_tokens");
        let write = count("cache_creation_input_tokens");
        let prompt = count("input_tokens").map(|i| i.saturating_add(write.unwrap_or(0)).saturating_add(read.unwrap_or(0)));
        let completion = count("output_tokens");
        let total = prompt.zip(completion).map(|(p, c)| p.saturating_add(c));
        Self { prompt, completion, total, reasoning: None, cached: read, cache_write: write }
    }

    pub fn of_reply(reply: &serde_json::Value) -> Self {
        reply.get("usage").map(Self::from_provider).unwrap_or_default()
    }

    pub fn of(usage: Option<&Usage>) -> Self {
        usage.map(Usage::counts).unwrap_or_default()
    }

    pub fn reported(&self) -> bool {
        self.prompt.is_some() || self.completion.is_some() || self.total.is_some()
    }

    /// The provider's total, else prompt + completion when both are known. `None` is an unknown spend, which a
    /// budget must never read as small. Why: #3067.
    pub fn total_tokens(&self) -> Option<u64> {
        let halves = match (self.prompt, self.completion) {
            (Some(p), Some(c)) => Some(p.saturating_add(c)),
            _ => None,
        };
        match self.total {
            Some(t) if t > 0 => Some(t),
            // 0 is unreported: beside both halves it is their sum, beside one half it is no total. Why: #3067.
            Some(0) if self.prompt.is_some() != self.completion.is_some() => None,
            reported => halves.or(reported),
        }
    }

    /// The total when known, else the halves reported, a floor: what every display sum shows. A budget charges an
    /// unknown spend through `darkmux_crew::budget::conservative_spend` instead. Why: #3067.
    pub fn floor_tokens(&self) -> u64 {
        let halves = self.prompt.unwrap_or(0).saturating_add(self.completion.unwrap_or(0));
        self.total_tokens().filter(|t| *t > 0).unwrap_or(halves)
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct TokenSum {
    pub prompt: u64,
    pub completion: u64,
    /// Each call's [`UsageCounts::floor_tokens`], never prompt + completion over the whole run.
    pub total: u64,
    /// `None` until a call reports the field.
    pub reasoning: Option<u64>,
    pub cached: Option<u64>,
    pub cache_write: Option<u64>,
}

impl TokenSum {
    pub fn add(&mut self, c: &UsageCounts) {
        self.prompt = self.prompt.saturating_add(c.prompt.unwrap_or(0));
        self.completion = self.completion.saturating_add(c.completion.unwrap_or(0));
        self.total = self.total.saturating_add(c.floor_tokens());
        if let Some(r) = c.reasoning {
            self.reasoning = Some(self.reasoning.unwrap_or(0).saturating_add(r));
        }
        if let Some(k) = c.cached {
            self.cached = Some(self.cached.unwrap_or(0).saturating_add(k));
        }
        if let Some(w) = c.cache_write {
            self.cache_write = Some(self.cache_write.unwrap_or(0).saturating_add(w));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_sum_of_calls_that_never_reported_cached_or_reasoning_has_none_not_zero() {
        let mut sum = TokenSum::default();
        sum.add(&UsageCounts { prompt: Some(10), completion: Some(5), ..Default::default() });
        sum.add(&UsageCounts { prompt: Some(3), completion: Some(2), ..Default::default() });
        assert_eq!((sum.prompt, sum.completion, sum.total), (13, 7, 20));
        assert_eq!((sum.cached, sum.reasoning), (None, None), "unreported is not zero");

        sum.add(&UsageCounts { prompt: Some(1), completion: Some(1), cached: Some(0), reasoning: Some(4), ..Default::default() });
        assert_eq!((sum.cached, sum.reasoning), (Some(0), Some(4)), "a reported zero is a reading, and the first report starts the sum");
        sum.add(&UsageCounts { prompt: Some(1), completion: Some(1), cached: Some(6), ..Default::default() });
        assert_eq!((sum.cached, sum.reasoning), (Some(6), Some(4)), "a later call that omits a field leaves it alone");
    }

    /// Why: #3067.
    #[test]
    fn a_call_reporting_one_half_adds_that_half_to_the_total() {
        let mut sum = TokenSum::default();
        sum.add(&UsageCounts { prompt: Some(900), ..Default::default() });
        sum.add(&UsageCounts { completion: Some(40), ..Default::default() });
        sum.add(&UsageCounts { prompt: Some(10), completion: Some(5), ..Default::default() });
        assert_eq!((sum.prompt, sum.completion, sum.total), (910, 45, 955));
        assert_eq!(UsageCounts { prompt: Some(900), ..Default::default() }.floor_tokens(), 900);
        assert_eq!(UsageCounts::default().floor_tokens(), 0, "nothing reported adds nothing");
        assert_eq!(UsageCounts { total: Some(7), prompt: Some(900), ..Default::default() }.floor_tokens(), 7, "the provider's total still wins");
        let zero_total = UsageCounts { prompt: Some(900), completion: Some(40), total: Some(0), ..Default::default() };
        assert_eq!(zero_total.floor_tokens(), 940, "a total of 0 beside halves is unreported (#3067)");
        assert_eq!(zero_total.total_tokens(), Some(940));
        // One half beside a reported 0: no total for a budget, and the display floors on the half.
        let one_half = UsageCounts { prompt: Some(900), total: Some(0), ..Default::default() };
        assert_eq!(one_half.total_tokens(), None, "a split missing a half is not a total, a zero beside it included");
        assert_eq!(one_half.floor_tokens(), 900);
    }

    #[test]
    fn the_provider_total_wins_and_the_split_is_only_the_fallback() {
        let c = UsageCounts { prompt: Some(9970), completion: Some(128), total: Some(11598), ..Default::default() };
        assert_eq!(c.total_tokens(), Some(11598), "a provider total above prompt + completion stands");
        let split = UsageCounts { prompt: Some(30), completion: Some(12), ..Default::default() };
        assert_eq!(split.total_tokens(), Some(42));
        let half = UsageCounts { completion: Some(12), ..Default::default() };
        assert_eq!(half.total_tokens(), None, "a split missing its prompt half is no total: the spend is unknown");
        let other_half = UsageCounts { prompt: Some(30), ..Default::default() };
        assert_eq!(other_half.total_tokens(), None);
        assert_eq!(UsageCounts::default().total_tokens(), None, "nothing reported is no total, not 0");
        assert!(!UsageCounts::default().reported());
    }

    #[test]
    fn a_provider_usage_block_reads_its_counts_and_details() {
        let v = serde_json::json!({
            "prompt_tokens": 75, "completion_tokens": 1186, "total_tokens": 1261,
            "completion_tokens_details": {"reasoning_tokens": 1024},
            "prompt_tokens_details": {"cached_tokens": 64},
        });
        let c = UsageCounts::from_provider(&v);
        assert_eq!(
            c,
            UsageCounts { prompt: Some(75), completion: Some(1186), total: Some(1261), reasoning: Some(1024), cached: Some(64), cache_write: None }
        );
        let via_serde: UsageCounts = serde_json::from_value(v).unwrap();
        assert_eq!(via_serde, c, "serde and the direct read are the same parse");
    }

    /// Why: #1444.
    #[test]
    fn provider_details_distinguish_unsaid_from_zero() {
        let base = serde_json::json!({"prompt_tokens": 100, "completion_tokens": 50, "total_tokens": 150});
        let absent = UsageCounts::from_provider(&base);
        assert_eq!((absent.reasoning, absent.cached), (None, None));
        let mut empty = base.clone();
        empty["completion_tokens_details"] = serde_json::json!({});
        empty["prompt_tokens_details"] = serde_json::json!({});
        let empty = UsageCounts::from_provider(&empty);
        assert_eq!((empty.reasoning, empty.cached), (None, None), "an empty object names no zero");
        let mut zero = base;
        zero["completion_tokens_details"] = serde_json::json!({"reasoning_tokens": 0});
        zero["prompt_tokens_details"] = serde_json::json!({"cached_tokens": 0});
        let zero = UsageCounts::from_provider(&zero);
        assert_eq!((zero.reasoning, zero.cached), (Some(0), Some(0)));
    }

    /// A recorded gemini-2.5-flash reply. Why: #1444.
    #[test]
    fn a_provider_total_above_the_split_survives_the_parse() {
        let c = UsageCounts::from_provider(&serde_json::json!({"prompt_tokens": 9970, "completion_tokens": 128, "total_tokens": 11598}));
        assert_eq!(c.total_tokens(), Some(11598));
    }

    #[test]
    fn a_provider_count_that_is_not_a_whole_number_reads_as_unreported() {
        for bad in [serde_json::json!(42.5), serde_json::json!("42"), serde_json::json!(-1), serde_json::Value::Null] {
            let c = UsageCounts::from_provider(&serde_json::json!({"total_tokens": bad, "completion_tokens": 3}));
            assert_eq!(c.total, None, "{bad}");
            assert_eq!(c.completion, Some(3), "one bad field does not sink the block");
        }
        let odd_details = serde_json::json!({"prompt_tokens": 1, "completion_tokens_details": "n/a"});
        assert_eq!(UsageCounts::from_provider(&odd_details).reasoning, None);
        let reply = serde_json::json!({"choices": [], "usage": {"prompt_tokens": 9}});
        assert_eq!(UsageCounts::of_reply(&reply).prompt, Some(9));
        assert_eq!(UsageCounts::of_reply(&serde_json::json!({"choices": []})), UsageCounts::default());
    }

    /// Why: #3168.
    #[test]
    fn cache_writes_are_their_own_count_on_both_dialects() {
        let m = UsageCounts::from_messages_usage(&serde_json::json!({
            "input_tokens": 4, "cache_creation_input_tokens": 100, "cache_read_input_tokens": 17_610, "output_tokens": 9,
        }));
        assert_eq!((m.prompt, m.cached, m.cache_write), (Some(17_714), Some(17_610), Some(100)), "prompt still counts every input token");
        let no_write = UsageCounts::from_messages_usage(&serde_json::json!({"input_tokens": 4, "output_tokens": 1}));
        assert_eq!(no_write.cache_write, None, "an unsent count is unreported, not zero");
        let chat = UsageCounts::from_provider(&serde_json::json!({
            "prompt_tokens": 50, "completion_tokens": 2, "prompt_tokens_details": {"cached_tokens": 30, "cache_write_tokens": 12},
        }));
        assert_eq!((chat.cached, chat.cache_write), (Some(30), Some(12)));
        assert_eq!(UsageCounts::from_provider(&serde_json::json!({"prompt_tokens": 1})).cache_write, None);
        let mut s = TokenSum::default();
        s.add(&UsageCounts { prompt: Some(1), ..Default::default() });
        assert_eq!(s.cache_write, None, "no call reported a write");
        s.add(&m);
        s.add(&UsageCounts { cache_write: Some(5), ..Default::default() });
        assert_eq!(s.cache_write, Some(105));
    }

    #[test]
    fn a_recorded_usage_block_carries_exactly_the_reported_counts() {
        let c = UsageCounts { prompt: Some(10), total: Some(12), cached: Some(4), cache_write: Some(3), ..Default::default() };
        let u = Usage::from(&c);
        assert_eq!(u.counts(), c, "recording and reading back are inverse");
        assert_eq!(u.completion_tokens, None, "an unreported count is recorded as unreported");
    }

    #[test]
    fn a_sum_adds_each_calls_own_total_and_keeps_details_tri_state() {
        let mut s = TokenSum::default();
        s.add(&UsageCounts { prompt: Some(10), completion: Some(2), total: Some(20), ..Default::default() });
        s.add(&UsageCounts { prompt: Some(5), completion: Some(1), ..Default::default() });
        s.add(&UsageCounts::default());
        s.add(&UsageCounts { completion: Some(7), ..Default::default() });
        assert_eq!((s.prompt, s.completion, s.total), (15, 10, 33), "a call with no known total adds the halves it reported (#3067)");
        assert_eq!(s.reasoning, None, "no call reported reasoning");
        s.add(&UsageCounts { reasoning: Some(0), ..Default::default() });
        assert_eq!(s.reasoning, Some(0), "a reported 0 is a 0");
    }
}
