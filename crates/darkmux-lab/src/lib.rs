//! The workload harness: `lab`, `workloads` and `providers` need each other; `crawl` needs none of them.
//! Why: #515, #1959.

pub mod crawl;
pub mod lab;
pub mod providers;
pub mod user_files;
pub mod workloads;

/// A lab run is a measurement, so it opts out of the live channel and pins its role and runtimes. The crawl is
/// operator-visible work and does not. Why: #2928, #3363, #3831.
#[cfg(test)]
mod live_channel_conformance {
    #[test]
    fn every_lab_dispatch_opts_out_of_the_live_channel() {
        let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut builders = 0;
        for dir in ["providers", "lab"] {
            for e in std::fs::read_dir(src.join(dir)).unwrap().flatten() {
                let path = e.path();
                if path.extension().and_then(|x| x.to_str()) != Some("rs") {
                    continue;
                }
                let text = std::fs::read_to_string(&path).unwrap();
                // A struct literal, not a fn's return type.
                let opts = text
                    .match_indices("DispatchOpts {")
                    .filter(|(i, _)| {
                        !text[..*i]
                            .trim_end_matches(|c: char| c.is_alphanumeric() || c == ':' || c == '_')
                            .trim_end()
                            .ends_with("->")
                    })
                    .count();
                if opts == 0 {
                    continue;
                }
                builders += opts;
                assert_eq!(text.matches("live_channel: false,").count(), opts, "{path:?}: every DispatchOpts must opt out");
                assert!(!text.contains("live_channel: true"), "{path:?} opts in");
                assert_eq!(
                    text.matches("lab_inputs: Some(").count(),
                    opts,
                    "{path:?}: every lab DispatchOpts names its pinned inputs (lab_inputs: Some(..))"
                );
                assert!(!text.contains("declared_runtimes: Default::default()"), "{path:?}: a lab DispatchOpts drops the workload's runtimes");
                assert_eq!(text.matches("declared_runtimes: ").count(), opts, "{path:?}: every lab DispatchOpts sets declared_runtimes");
            }
        }
        assert!(builders >= 3, "the scan sees the lab's dispatches ({builders})");
    }
}
