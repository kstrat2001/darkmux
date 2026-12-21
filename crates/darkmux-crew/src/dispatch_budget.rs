//! One dispatch's token cap, `endpoints.<id>.limits.tokens_per_dispatch`: reaching it never stops the
//! dispatch, and a breach is judged on settled spend only, so the ceiling is soft. Why: #3035.

use darkmux_types::{BudgetPolicy, ModelEndpoint};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DispatchBreach {
    pub used: u64,
    pub budget: u64,
}

#[derive(Debug)]
pub struct DispatchBudget {
    budget: Option<u64>,
    policy: BudgetPolicy,
    /// What settled calls actually spent (no reservations).
    settled: u64,
    surfaced: bool,
}

impl DispatchBudget {
    /// A cap of `0` is no cap: a `0` on a darkmux bound means unbounded.
    pub fn new(budget: Option<u64>, policy: BudgetPolicy) -> Self {
        Self { budget: budget.filter(|n| *n > 0), policy, settled: 0, surfaced: false }
    }

    /// `Err` when the limits cannot be used as written, so a caller that skipped preflight never runs a
    /// typo'd cap as no cap.
    pub fn for_endpoint(ep: &ModelEndpoint) -> Result<Self, String> {
        let Some(limits) = crate::budget::checked_limits(ep)? else { return Ok(Self::new(None, BudgetPolicy::Off)) };
        let policy = limits.resolved_policy().map_err(|raw| format!("budget policy `{raw}` is not valid"))?;
        Ok(Self::new(limits.dispatch_cap(), policy))
    }

    pub fn counts(&self) -> bool {
        self.budget.is_some() && self.policy.counts()
    }

    pub fn budget(&self) -> Option<u64> {
        self.budget
    }

    pub fn settled(&self) -> u64 {
        self.settled
    }

    /// True when a counting bucket's SETTLED spend has reached its cap.
    pub fn exhausted(&self) -> bool {
        self.counts() && self.budget.is_some_and(|b| self.settled >= b)
    }

    /// See `crate::budget::conservative_spend` for what a call that reports no usage is charged.
    pub fn settle(&mut self, actual: u64) {
        self.settled = self.settled.saturating_add(actual);
    }

    /// Fires once per bucket.
    pub fn take_breach(&mut self) -> Option<DispatchBreach> {
        if self.surfaced || !self.exhausted() {
            return None;
        }
        self.surfaced = true;
        Some(DispatchBreach { used: self.settled, budget: self.budget.unwrap_or(0) })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_cap_counts_nothing() {
        for policy in [BudgetPolicy::Off, BudgetPolicy::Warn, BudgetPolicy::Wait] {
            let mut b = DispatchBudget::new(None, policy);
            for _ in 0..5 {
                b.settle(9_000_000);
            }
            assert!(!b.counts() && !b.exhausted());
            assert_eq!(b.take_breach(), None);
        }
    }

    #[test]
    fn off_never_breaches_even_past_the_cap() {
        let mut b = DispatchBudget::new(Some(100), BudgetPolicy::Off);
        b.settle(1_000);
        assert_eq!(b.take_breach(), None);
    }

    /// `wait` warns here: a dispatch's own spend never expires, so nothing would free room.
    #[test]
    fn warn_surfaces_the_breach_once_and_never_clamps() {
        for policy in [BudgetPolicy::Warn, BudgetPolicy::Wait] {
            let mut b = DispatchBudget::new(Some(1_000), policy);
            b.settle(1_200);
            assert_eq!(b.take_breach(), Some(DispatchBreach { used: 1_200, budget: 1_000 }));
            assert_eq!(b.take_breach(), None, "surfaced once");
            for _ in 0..3 {
                b.settle(10);
            }
            assert_eq!(b.settled(), 1_230);
        }
    }

    #[test]
    fn a_breach_counts_settled_spend() {
        let mut b = DispatchBudget::new(Some(10_000), BudgetPolicy::Warn);
        b.settle(500);
        assert_eq!(b.settled(), 500);
        assert!(!b.exhausted(), "500 spent of 10000");
        assert_eq!(b.take_breach(), None, "500 settled of 10000: no breach");
        b.settle(9_600);
        assert_eq!(b.take_breach(), Some(DispatchBreach { used: 10_100, budget: 10_000 }));
    }

    #[test]
    fn a_zero_cap_is_no_cap() {
        let mut n = DispatchBudget::new(Some(0), BudgetPolicy::Warn);
        n.settle(5_000);
        assert!(!n.counts() && !n.exhausted());
        assert_eq!(n.take_breach(), None);
        assert_eq!(n.budget(), None);
    }

    #[test]
    fn the_bucket_comes_from_the_endpoints_limits_on_either_kind() {
        let ep = |json: &str| -> ModelEndpoint { serde_json::from_str(json).unwrap() };
        for json in [
            r#"{"url":"https://h/v1","limits":{"tokens_per_dispatch":500}}"#,
            r#"{"managed":"lmstudio","limits":{"tokens_per_dispatch":500}}"#,
        ] {
            let b = DispatchBudget::for_endpoint(&ep(json)).unwrap();
            assert_eq!(b.budget(), Some(500), "{json}");
            assert!(b.counts(), "absent policy is warn once a cap is set: {json}");
        }
        let off = DispatchBudget::for_endpoint(&ep(r#"{"url":"https://h/v1","limits":{"tokens_per_dispatch":500,"policy":"off"}}"#)).unwrap();
        assert!(!off.counts());
        let none = DispatchBudget::for_endpoint(&ep(r#"{"url":"https://h/v1"}"#)).unwrap();
        assert_eq!(none.budget(), None);
        let typo = ep(r#"{"url":"https://h/v1","limits":{"tokens_per_dispatch":"500k"}}"#);
        assert!(DispatchBudget::for_endpoint(&typo).is_err(), "an unreadable cap is refused, never read as no cap");
    }

    #[test]
    fn concurrent_settles_account_every_call() {
        use std::sync::{Arc, Mutex};
        let bucket = Arc::new(Mutex::new(DispatchBudget::new(Some(1_000), BudgetPolicy::Warn)));
        let handles: Vec<_> = (0..16)
            .map(|_| {
                let bucket = Arc::clone(&bucket);
                std::thread::spawn(move || {
                    for _ in 0..20 {
                        bucket.lock().unwrap().settle(7);
                    }
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }
        assert_eq!(bucket.lock().unwrap().settled(), 16 * 20 * 7);
    }
}
