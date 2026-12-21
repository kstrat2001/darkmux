//! This machine's hardware: the spec heuristics providers match on, its identity and its display line.

use std::process::Command;

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum Platform {
    AppleSilicon,
    MacIntel,
    Linux,
    Windows,
    Other,
}

impl Platform {
    pub fn label(&self) -> &'static str {
        match self {
            Platform::AppleSilicon => "Apple Silicon",
            Platform::MacIntel => "Intel Mac",
            Platform::Linux => "Linux",
            Platform::Windows => "Windows",
            Platform::Other => "(unknown platform)",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize)]
pub enum RamTier {
    /// Failed probe or unstated RAM size.
    Unknown,
    Small,
    Medium,
    Large,
    Xl,
}

impl RamTier {
    pub fn label(&self) -> &'static str {
        match self {
            RamTier::Unknown => "unknown",
            RamTier::Small => "small (<32 GB)",
            RamTier::Medium => "medium (32-64 GB)",
            RamTier::Large => "large (64-96 GB)",
            RamTier::Xl => "XL (96+ GB)",
        }
    }
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct HardwareSpec {
    pub platform: Platform,
    pub arch: String,
    pub total_ram_gb: u32,
    pub physical_cores: u32,
    pub performance_cores: Option<u32>,
    pub efficiency_cores: Option<u32>,
    /// CPU and GPU share one memory pool, as on Apple Silicon.
    pub has_unified_memory: bool,
}

impl HardwareSpec {
    pub fn ram_tier(&self) -> RamTier {
        match self.total_ram_gb {
            0 => RamTier::Unknown,
            1..=32 => RamTier::Small,
            33..=64 => RamTier::Medium,
            65..=96 => RamTier::Large,
            _ => RamTier::Xl,
        }
    }

    pub fn one_line_summary(&self) -> String {
        let p_label = self.platform.label();
        let cores_label = match (self.performance_cores, self.efficiency_cores) {
            (Some(p), Some(e)) => format!(" ({}P+{}E)", p, e),
            _ => String::new(),
        };
        let ram_part = if self.total_ram_gb == 0 {
            "unknown RAM".to_string()
        } else {
            format!("{} GB RAM ({})", self.total_ram_gb, self.ram_tier().label())
        };
        format!(
            "{p_label} {arch}, {ram_part}, {cores} cores{detail}{unified}",
            arch = self.arch,
            cores = self.physical_cores,
            detail = cores_label,
            unified = if self.has_unified_memory { ", unified memory" } else { "" }
        )
    }
}

pub fn detect() -> HardwareSpec {
    let arch = std::env::consts::ARCH.to_string();
    let os = std::env::consts::OS;
    let platform = match (os, arch.as_str()) {
        ("macos", "aarch64") => Platform::AppleSilicon,
        ("macos", "x86_64") => Platform::MacIntel,
        ("linux", _) => Platform::Linux,
        ("windows", _) => Platform::Windows,
        _ => Platform::Other,
    };
    let total_ram_gb = read_ram_gb(platform).unwrap_or(0);
    let physical_cores = read_physical_cores(platform).unwrap_or(0);
    let (performance_cores, efficiency_cores) = read_perf_efficiency_cores(platform);
    let has_unified_memory = matches!(platform, Platform::AppleSilicon);
    HardwareSpec {
        platform,
        arch,
        total_ram_gb,
        physical_cores,
        performance_cores,
        efficiency_cores,
        has_unified_memory,
    }
}

fn read_ram_gb(platform: Platform) -> Option<u32> {
    match platform {
        Platform::AppleSilicon | Platform::MacIntel => sysctl_u64("hw.memsize")
            .map(|bytes| (bytes / (1024 * 1024 * 1024)) as u32),
        Platform::Linux => read_linux_meminfo_gb(),
        _ => None,
    }
}

fn read_physical_cores(platform: Platform) -> Option<u32> {
    match platform {
        Platform::AppleSilicon | Platform::MacIntel => sysctl_u32("hw.physicalcpu")
            .or_else(|| sysctl_u32("hw.ncpu")),
        Platform::Linux => {
            // It lists logical CPUs, so count unique (physical id, core id) pairs; without those fields (ARM, containers)
            // the logical count is the best there is. Why: #906.
            let text = std::fs::read_to_string("/proc/cpuinfo").ok()?;
            let mut physical = std::collections::HashSet::new();
            let (mut phys_id, mut core_id): (Option<u32>, Option<u32>) = (None, None);
            let mut logical = 0u32;
            let parse_val = |line: &str| line.split(':').nth(1).and_then(|s| s.trim().parse::<u32>().ok());
            for line in text.lines() {
                if line.starts_with("processor") {
                    logical += 1;
                } else if line.starts_with("physical id") {
                    phys_id = parse_val(line);
                } else if line.starts_with("core id") {
                    core_id = parse_val(line);
                } else if line.trim().is_empty() {
                    if let (Some(p), Some(c)) = (phys_id, core_id) {
                        physical.insert((p, c));
                    }
                    phys_id = None;
                    core_id = None;
                }
            }
            // Trailing block with no terminating blank line.
            if let (Some(p), Some(c)) = (phys_id, core_id) {
                physical.insert((p, c));
            }
            if !physical.is_empty() {
                Some(physical.len() as u32)
            } else if logical > 0 {
                Some(logical)
            } else {
                None
            }
        }
        _ => None,
    }
}

fn read_perf_efficiency_cores(platform: Platform) -> (Option<u32>, Option<u32>) {
    if !matches!(platform, Platform::AppleSilicon) {
        return (None, None);
    }
    let p = sysctl_u32("hw.perflevel0.physicalcpu");
    let e = sysctl_u32("hw.perflevel1.physicalcpu");
    (p, e)
}

fn sysctl_u64(key: &str) -> Option<u64> {
    let out = Command::new("sysctl").args(["-n", key]).output().ok()?;
    if !out.status.success() {
        return None;
    }
    String::from_utf8_lossy(&out.stdout).trim().parse().ok()
}

fn sysctl_u32(key: &str) -> Option<u32> {
    sysctl_u64(key).and_then(|n| u32::try_from(n).ok())
}

fn read_linux_meminfo_gb() -> Option<u32> {
    let text = std::fs::read_to_string("/proc/meminfo").ok()?;
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("MemTotal:") {
            // "MemTotal:      131072000 kB"
            let kb: u64 = rest
                .split_whitespace()
                .next()?
                .parse()
                .ok()?;
            return Some((kb / (1024 * 1024)) as u32);
        }
    }
    None
}

/// The machine's identity, distinct from the operator's label. `None` is unknown: never fall back to a name.
/// Why: #640.
pub fn machine_uid() -> Option<&'static str> {
    static UID: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    UID.get_or_init(|| darkmux_platform::current().machine_uid()).as_deref()
}

/// `"<cpu brand> · <N> GB"`, carried by presence beats so a remote card can show it. `None` is not reported:
/// never a placeholder. Why: #2083.
pub fn spec_summary() -> Option<String> {
    static SUMMARY: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    SUMMARY
        .get_or_init(|| {
            let brand = probe_cpu_brand()?;
            Some(format_spec_summary(&brand, ram_installed_gb()))
        })
        .clone()
}

fn format_spec_summary(cpu_brand: &str, total_ram_gb: u32) -> String {
    if total_ram_gb > 0 {
        format!("{cpu_brand} · {total_ram_gb} GB")
    } else {
        cpu_brand.to_string()
    }
}

fn probe_cpu_brand() -> Option<String> {
    cpu_brand().map(str::to_string)
}

/// For display, never a planning budget: that is [`detect`]'s `total_ram_gb`, the usable figure. Why: #3275.
pub fn ram_installed_bytes() -> Option<u64> {
    static RAM: std::sync::OnceLock<Option<u64>> = std::sync::OnceLock::new();
    *RAM.get_or_init(|| darkmux_platform::current().ram_installed_bytes())
}

/// `0` when unknown.
fn ram_installed_gb() -> u32 {
    ram_installed_bytes().map_or(0, |b| (b / (1024 * 1024 * 1024)) as u32)
}

pub fn cpu_brand() -> Option<&'static str> {
    static BRAND: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    BRAND.get_or_init(|| darkmux_platform::current().cpu_brand()).as_deref()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore]
    fn machine_uid_present_on_this_mac() {
        // Needs a real Mac: run with `--ignored`.
        let uid = machine_uid().expect("expected IOPlatformUUID on macOS");
        assert!(uid.len() >= 32 && uid.contains('-'), "uuid-shaped: {uid}");
    }

    #[test]
    fn ram_tier_boundaries() {
        let mut hw = HardwareSpec {
            platform: Platform::AppleSilicon,
            arch: "aarch64".into(),
            total_ram_gb: 0,
            physical_cores: 0,
            performance_cores: None,
            efficiency_cores: None,
            has_unified_memory: true,
        };
        hw.total_ram_gb = 0;
        assert_eq!(hw.ram_tier(), RamTier::Unknown);
        hw.total_ram_gb = 16;
        assert_eq!(hw.ram_tier(), RamTier::Small);
        hw.total_ram_gb = 32;
        assert_eq!(hw.ram_tier(), RamTier::Small);
        hw.total_ram_gb = 33;
        assert_eq!(hw.ram_tier(), RamTier::Medium);
        hw.total_ram_gb = 64;
        assert_eq!(hw.ram_tier(), RamTier::Medium);
        hw.total_ram_gb = 65;
        assert_eq!(hw.ram_tier(), RamTier::Large);
        hw.total_ram_gb = 96;
        assert_eq!(hw.ram_tier(), RamTier::Large);
        hw.total_ram_gb = 128;
        assert_eq!(hw.ram_tier(), RamTier::Xl);
    }

    #[test]
    fn detect_runs_without_panic() {
        // The values depend on the machine.
        let spec = detect();
        assert!(!spec.arch.is_empty());
    }

    #[test]
    fn one_line_summary_includes_key_fields() {
        let hw = HardwareSpec {
            platform: Platform::AppleSilicon,
            arch: "aarch64".into(),
            total_ram_gb: 128,
            physical_cores: 16,
            performance_cores: Some(12),
            efficiency_cores: Some(4),
            has_unified_memory: true,
        };
        let s = hw.one_line_summary();
        assert!(s.contains("Apple Silicon"));
        assert!(s.contains("128 GB"));
        assert!(s.contains("XL"));
        assert!(s.contains("12P+4E"));
        assert!(s.contains("unified memory"));
    }

    #[test]
    fn one_line_summary_handles_unknown_ram() {
        let hw = HardwareSpec {
            platform: Platform::AppleSilicon,
            arch: "aarch64".into(),
            total_ram_gb: 0,
            physical_cores: 16,
            performance_cores: Some(12),
            efficiency_cores: Some(4),
            has_unified_memory: true,
        };
        let s = hw.one_line_summary();
        assert!(s.contains("unknown RAM"), "summary: {s}");
    }

    #[test]
    fn platform_label_human_readable() {
        assert_eq!(Platform::AppleSilicon.label(), "Apple Silicon");
        assert_eq!(Platform::Linux.label(), "Linux");
    }

    #[test]
    fn format_spec_summary_includes_brand_and_rounded_gb() {
        assert_eq!(format_spec_summary("Apple M5 Max", 128), "Apple M5 Max · 128 GB");
    }

    #[test]
    fn format_spec_summary_omits_gb_suffix_when_ram_unknown() {
        assert_eq!(format_spec_summary("Apple M5 Max", 0), "Apple M5 Max");
    }

    #[test]
    #[ignore]
    fn spec_summary_present_on_this_mac() {
        // Needs a real Mac: run with `--ignored`.
        let s = spec_summary().expect("expected a spec summary on macOS");
        assert!(s.contains("GB"), "expected a `· N GB` suffix: {s}");
    }
}
