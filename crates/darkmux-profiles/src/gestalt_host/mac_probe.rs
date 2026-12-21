//! [`MacProbe`]: Apple Silicon's unified memory as one pool, from kernel counters only: #1274, #1286.
//! Why `available_bytes` counts only free pages (the opposite tilt of crew's sampler): #1139.

// The pure helpers compile everywhere so their tests run on Linux mutation runners: #1662, #3100.
use darkmux_gestalt::{PoolFact, PoolId, Pools, ProbeError, ResourceProbe};

/// Why: #1274.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub const UNIFIED_POOL: &str = "unified";

/// macOS only; elsewhere `pools()` is `Unavailable`: #1274.
#[derive(Debug, Clone, Copy, Default)]
pub struct MacProbe;

impl ResourceProbe for MacProbe {
    fn pools(&mut self) -> Result<Pools, ProbeError> {
        probe_pools()
    }
}

#[cfg(target_os = "macos")]
fn probe_pools() -> Result<Pools, ProbeError> {
    use std::process::Command;
    let memsize = run_ok(Command::new("sysctl").args(["-n", "hw.memsize"]))
        .ok_or_else(|| ProbeError::Unavailable { detail: "`sysctl -n hw.memsize` failed".into() })?;
    let capacity_bytes = parse_memsize(&memsize).ok_or_else(|| ProbeError::Unavailable {
        detail: format!("could not parse `sysctl -n hw.memsize` output: {}", memsize.trim()),
    })?;
    let vm_stat = run_ok(&mut Command::new("vm_stat"))
        .ok_or_else(|| ProbeError::Unavailable { detail: "`vm_stat` failed".into() })?;
    let available_bytes = parse_vm_stat_free_bytes(&vm_stat).ok_or_else(|| ProbeError::Unavailable {
        detail: "could not parse `Pages free` out of vm_stat output".into(),
    })?;
    Ok(unified_pool(capacity_bytes, available_bytes))
}

#[cfg(not(target_os = "macos"))]
fn probe_pools() -> Result<Pools, ProbeError> {
    Err(ProbeError::Unavailable {
        detail: "the v1 resource probe is macOS-only (#1274 v1 scope) — no pool facts on this platform"
            .to_string(),
    })
}

/// The sampler's `run_ok` shape, kept local rather than a crew dependency.
#[cfg(target_os = "macos")]
fn run_ok(cmd: &mut std::process::Command) -> Option<String> {
    let out = cmd.output().ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

// Dead code off macOS, allowed rather than gated so their tests compile everywhere: #3100.

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn parse_memsize(s: &str) -> Option<u64> {
    s.trim().parse::<u64>().ok()
}

/// Free pages only (see the module docs); page size from the header, else 16384.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn parse_vm_stat_free_bytes(vm_stat: &str) -> Option<u64> {
    let page = vm_stat
        .lines()
        .next()
        .and_then(|l| l.split("page size of").nth(1))
        .and_then(|s| s.split_whitespace().next())
        .and_then(|n| n.parse::<u64>().ok())
        .unwrap_or(16384);
    let free = vm_stat
        .lines()
        .find(|l| l.trim_start().starts_with("Pages free"))
        .and_then(|l| l.rsplit(':').next())
        .and_then(|v| v.trim().trim_end_matches('.').parse::<u64>().ok())?;
    Some(free.saturating_mul(page))
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn unified_pool(capacity_bytes: u64, available_bytes: u64) -> Pools {
    Pools::from([(
        PoolId(UNIFIED_POOL.to_string()),
        PoolFact { capacity_bytes, available_bytes },
    )])
}

#[cfg(test)]
mod tests {
    use super::*;

    const VM_STAT: &str = "Mach Virtual Memory Statistics: (page size of 16384 bytes)\n\
        Pages free:                              228186.\n\
        Pages active:                           2733923.\n\
        Pages inactive:                         2115594.\n\
        Pages speculative:                        63114.\n\
        Pages throttled:                              0.\n\
        Pages wired down:                        450334.\n\
        Pages purgeable:                          11036.\n";

    #[test]
    fn free_bytes_counts_only_pages_free() {
        // Free pages only: inactive, speculative and purgeable are excluded: #1139.
        assert_eq!(parse_vm_stat_free_bytes(VM_STAT), Some(228_186 * 16_384));
    }

    #[test]
    fn free_bytes_defaults_page_size_when_header_absent() {
        let no_header = "Pages free: 1000.\nPages inactive: 5000.\n";
        assert_eq!(parse_vm_stat_free_bytes(no_header), Some(1000 * 16_384));
    }

    #[test]
    fn free_bytes_reads_page_size_from_header() {
        let four_k = "Mach Virtual Memory Statistics: (page size of 4096 bytes)\n\
            Pages free: 1000.\n";
        assert_eq!(parse_vm_stat_free_bytes(four_k), Some(1000 * 4_096));
    }

    #[test]
    fn free_bytes_missing_field_is_none() {
        let no_free = "Mach Virtual Memory Statistics: (page size of 16384 bytes)\n\
            Pages inactive: 5000.\n";
        assert_eq!(parse_vm_stat_free_bytes(no_free), None);
    }

    #[test]
    fn memsize_parses_trimmed_integer() {
        assert_eq!(parse_memsize("137438953472\n"), Some(137_438_953_472));
        assert_eq!(parse_memsize("not-a-number"), None);
    }

    #[test]
    fn unified_pool_shape() {
        let pools = unified_pool(137_438_953_472, 3_738_599_424);
        assert_eq!(pools.len(), 1);
        assert_eq!(
            pools.get(&PoolId("unified".into())),
            Some(&PoolFact { capacity_bytes: 137_438_953_472, available_bytes: 3_738_599_424 })
        );
    }

    /// The one test of the real shell-outs; off macOS it asserts `Unavailable`.
    #[test]
    fn probe_real_path_matches_platform_contract() {
        let mut probe = MacProbe;
        let result = probe.pools();
        #[cfg(target_os = "macos")]
        {
            let pools = result.expect("macOS kernel counters are always readable");
            let fact = pools.get(&PoolId("unified".into())).expect("one unified pool");
            assert!(fact.capacity_bytes > 0);
            assert!(fact.available_bytes <= fact.capacity_bytes);
        }
        #[cfg(not(target_os = "macos"))]
        {
            assert!(
                matches!(result, Err(ProbeError::Unavailable { .. })),
                "documented v1 scope: non-macOS is Unavailable"
            );
        }
    }
}
