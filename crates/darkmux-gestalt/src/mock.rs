//! In-memory [`ModelHost`] and [`ResourceProbe`], always compiled so that a dry run can plan against them.

use crate::facts::{Budget, CatalogFact, Facts, Pools, ResidentFact};
use crate::plan::OwnedTarget;
use crate::ports::{Deadline, HostError, LoadReport, ModelHost, ProbeError, ResourceProbe};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostOp {
    ListResident,
    ListCatalog,
    Load { model_key: String, identifier: String, min_ctx: u32 },
    Unload { identifier: String },
}

/// Unloading what is not resident is an error, so a plan that unloads twice fails a test. Why: #1279.
#[derive(Debug, Default)]
pub struct MockHost {
    pub residents: Vec<ResidentFact>,
    pub catalog: Vec<CatalogFact>,
    /// Every call, in order.
    pub ops: Vec<HostOp>,
    /// Taken by the next load. The attempt is still recorded in `ops`.
    pub fail_next_load: Option<HostError>,
    pub fail_next_unload: Option<HostError>,
    /// A model not listed states no limit.
    pub context_limits: std::collections::BTreeMap<String, u64>,
    /// Every load lands here, whatever was asked, as on a host that caps one.
    pub loads_at: Option<u64>,
}

impl MockHost {
    pub fn new() -> Self {
        Self::default()
    }

    /// `parallel` is 0, unknown: a test of the per-instance cap sets the field afterward. Why: #2772.
    pub fn resident(
        mut self,
        identifier: &str,
        model_key: &str,
        ctx: u64,
        est_bytes: Option<u64>,
    ) -> Self {
        self.residents.push(ResidentFact {
            identifier: identifier.to_string(),
            model_key: model_key.to_string(),
            ctx,
            est_bytes,
            parallel: 0,
        });
        self
    }

    pub fn cataloged(mut self, model_key: &str, size_bytes: u64) -> Self {
        self.catalog.push(CatalogFact {
            model_key: model_key.to_string(),
            size_bytes: Some(size_bytes),
        });
        self
    }

    pub fn context_limited(mut self, model_key: &str, limit: u64) -> Self {
        self.context_limits.insert(model_key.to_string(), limit);
        self
    }

    /// The catalog is always `Some`: build [`Facts`] by hand for a host without one.
    pub fn facts(&self, pools: Pools, budget: Budget) -> Facts {
        Facts {
            residents: self.residents.clone(),
            catalog: Some(self.catalog.clone()),
            pools,
            budget,
            utility_binding: None,
        }
    }
}

impl ModelHost for MockHost {
    fn list_resident(&mut self) -> Result<Vec<ResidentFact>, HostError> {
        self.ops.push(HostOp::ListResident);
        Ok(self.residents.clone())
    }

    fn list_catalog(&mut self) -> Result<Vec<CatalogFact>, HostError> {
        self.ops.push(HostOp::ListCatalog);
        Ok(self.catalog.clone())
    }

    fn load(
        &mut self,
        model_key: &str,
        identifier: &str,
        min_ctx: u32,
        _deadline: Deadline,
    ) -> Result<LoadReport, HostError> {
        self.ops.push(HostOp::Load {
            model_key: model_key.to_string(),
            identifier: identifier.to_string(),
            min_ctx,
        });
        if let Some(err) = self.fail_next_load.take() {
            return Err(err);
        }
        let ctx = self.loads_at.unwrap_or(u64::from(min_ctx));
        self.residents.push(ResidentFact {
            identifier: identifier.to_string(),
            model_key: model_key.to_string(),
            ctx,
            est_bytes: None,
            parallel: 0,
        });
        Ok(LoadReport { resolved_ctx: Some(ctx), ..Default::default() })
    }

    /// Records no op: it changes nothing.
    fn context_limit(&mut self, model_key: &str) -> Option<u64> {
        self.context_limits.get(model_key).copied()
    }

    fn unload(&mut self, target: &OwnedTarget, _deadline: Deadline) -> Result<(), HostError> {
        self.ops.push(HostOp::Unload { identifier: target.identifier().to_string() });
        if let Some(err) = self.fail_next_unload.take() {
            return Err(err);
        }
        let before = self.residents.len();
        self.residents.retain(|r| r.identifier != target.identifier());
        if self.residents.len() == before {
            return Err(HostError::NotResident { identifier: target.identifier().to_string() });
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Default)]
pub struct MockProbe(pub Pools);

impl ResourceProbe for MockProbe {
    fn pools(&mut self) -> Result<Pools, ProbeError> {
        Ok(self.0.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::facts::{PoolFact, PoolId};
    use std::collections::BTreeMap;
    use std::time::Duration;

    fn deadline() -> Deadline {
        Deadline(Duration::from_secs(60))
    }

    #[test]
    fn mockhost_load_mutates_state() {
        let mut host = MockHost::new().cataloged("m", 5_000_000_000);
        host.load("m", "darkmux:m", 8_000, deadline()).expect("load succeeds");
        assert_eq!(
            host.ops,
            vec![HostOp::Load {
                model_key: "m".into(),
                identifier: "darkmux:m".into(),
                min_ctx: 8_000,
            }]
        );
        let residents = host.list_resident().expect("list succeeds");
        assert_eq!(
            residents,
            vec![ResidentFact {
                identifier: "darkmux:m".into(),
                model_key: "m".into(),
                ctx: 8_000,
                est_bytes: None,
                parallel: 0,
            }],
            "a follow-up list_resident sees the new resident — multi-step executor tests see state evolve"
        );
        assert_eq!(host.ops.len(), 2, "the list call is recorded too");
    }

    #[test]
    fn mockhost_double_unload_is_typed_error() {
        // Why: #1279.
        let mut host = MockHost::new();
        let target = OwnedTarget::claim("darkmux:m", None).unwrap();
        let err = host.unload(&target, deadline()).unwrap_err();
        assert_eq!(err, HostError::NotResident { identifier: "darkmux:m".into() });
        assert_eq!(host.ops, vec![HostOp::Unload { identifier: "darkmux:m".into() }]);
    }

    #[test]
    fn mockhost_scripted_failures_drain() {
        let mut host = MockHost::new().resident("darkmux:m", "m", 8_000, None);
        host.fail_next_load = Some(HostError::Timeout {
            phase: "load",
            waited: Duration::from_secs(60),
        });
        let err = host.load("m2", "darkmux:m2", 8_000, deadline()).unwrap_err();
        assert!(matches!(err, HostError::Timeout { phase: "load", .. }));
        host.load("m2", "darkmux:m2", 8_000, deadline()).expect("scripted failure drained");
        host.fail_next_unload = Some(HostError::CommandFailed { detail: "boom".into() });
        let target = OwnedTarget::claim("darkmux:m", None).unwrap();
        assert!(host.unload(&target, deadline()).is_err());
        host.unload(&target, deadline()).expect("drained — the real resident unloads");
    }

    #[test]
    fn mock_probe_returns_fixed_pools_and_facts_snapshot() {
        let pools: Pools = BTreeMap::from([(
            PoolId("unified".into()),
            PoolFact { capacity_bytes: 32, available_bytes: 10 },
        )]);
        let mut probe = MockProbe(pools.clone());
        assert_eq!(probe.pools().unwrap(), pools);

        let host = MockHost::new()
            .resident("darkmux:m", "m", 8_000, Some(42))
            .cataloged("m", 42);
        let facts = host.facts(pools.clone(), Budget::default());
        assert_eq!(facts.residents, host.residents);
        assert_eq!(facts.catalog.as_deref(), Some(host.catalog.as_slice()));
        assert_eq!(facts.pools, pools);
    }
}
