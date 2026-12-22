//! A port from `bind(0)` can be taken before the child binds it, so ports come from `test_ports`. Why: #2898.

// Each test binary that includes this file uses a different subset.
#![allow(dead_code)]

pub use darkmux_types::test_ports::{pick_fixture_port, FIXTURE_PORT_RANGE};

use std::process::Command;

/// An answer alone can come from whatever else holds the port. Why: #2898.
pub fn listener_pids(port: u16) -> Vec<u32> {
    listener_pids_from("lsof", port)
}

fn listener_pids_from(lsof: &str, port: u16) -> Vec<u32> {
    Command::new(lsof)
        .args(["-nP", "-t", &format!("-iTCP:{port}"), "-sTCP:LISTEN"])
        .output()
        .map(|o| {
            String::from_utf8_lossy(&o.stdout)
                .lines()
                .filter_map(|l| l.trim().parse().ok())
                .collect()
        })
        .unwrap_or_else(|e| {
            panic!("cannot run `{lsof}` ({e}); readiness needs it to tell the fixture from whatever else holds port {port}")
        })
}

pub fn os_ephemeral_range() -> Option<std::ops::RangeInclusive<u16>> {
    let text = std::fs::read_to_string("/proc/sys/net/ipv4/ip_local_port_range")
        .ok()
        .or_else(macos_port_range)?;
    let mut bounds = text
        .split_whitespace()
        .filter_map(|s| s.parse::<u16>().ok());
    Some(bounds.next()?..=bounds.next()?)
}

fn macos_port_range() -> Option<String> {
    let out = Command::new("sysctl")
        .args([
            "-n",
            "net.inet.ip.portrange.first",
            "net.inet.ip.portrange.last",
        ])
        .output()
        .ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_fixture_range_does_not_overlap_the_os_ephemeral_range() {
        let ephemeral = os_ephemeral_range().expect("reading the OS ephemeral port range");
        assert!(
            *ephemeral.end() < FIXTURE_PORT_RANGE.start
                || *ephemeral.start() >= FIXTURE_PORT_RANGE.end,
            "{FIXTURE_PORT_RANGE:?} overlaps the OS ephemeral range {ephemeral:?}"
        );
    }

    #[test]
    #[should_panic(expected = "no-such-lsof-2898")]
    fn readiness_fails_at_once_naming_lsof_when_it_cannot_run() {
        listener_pids_from("no-such-lsof-2898", 20_000);
    }
}
