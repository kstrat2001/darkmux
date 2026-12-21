//! (#2774) Validated thermal severity bands: a threshold comparison must not be unsatisfiable or tautological at its
//! knob's end value. A new knob goes through `no_knob_boundary_value_manufactures_a_transition_the_readings_never_justified`.

use crate::host_probe::thermal::THERMAL_STATES;

const BREAKER_RANK: u8 = (THERMAL_STATES.len() - 1) as u8;

const SOFT_MAX: u8 = BREAKER_RANK - 1;

fn rank_of_known(state: &str) -> Option<u8> {
    THERMAL_STATES.iter().position(|s| *s == state).map(|p| p as u8)
}

/// A known state strictly milder than `critical`: the only readings a soft tier is ever handed (the breaker runs first).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct SoftReading(u8);

impl SoftReading {
    /// `None` is the breaker signal callers use, so "breaker-class reading" has one definition. Why: #2774.
    pub fn of(state: &str) -> Option<Self> {
        match rank_of_known(state) {
            Some(r) if r <= SOFT_MAX => Some(Self(r)),
            _ => None,
        }
    }

    pub fn all() -> impl Iterator<Item = Self> {
        (0..=SOFT_MAX).map(Self)
    }

    pub fn name(self) -> &'static str {
        THERMAL_STATES[self.0 as usize]
    }
}

/// Guaranteed inhabited and proper: at least one reading in it and one outside it. `Band::new` is the only way in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Band {
    lo: u8,
    hi: u8,
    /// Narrower than [`SOFT_MAX`] when an earlier branch already claims the top (tier 2 stops below `pause_at`).
    universe_hi: u8,
}

impl Band {
    /// `None` (tier disarmed) when unsatisfiable or tautological. `hi` is clamped to `universe_hi` first, so the reachable
    /// extent decides, never the written one.
    fn new(lo: u8, hi: u8, universe_hi: u8) -> Option<Self> {
        let hi = hi.min(universe_hi);
        if lo > hi {
            return None; // unsatisfiable
        }
        if lo == 0 && hi == universe_hi {
            return None; // tautological — the complement is unreachable
        }
        Some(Self { lo, hi, universe_hi })
    }

    pub fn contains(self, reading: SoftReading) -> bool {
        reading.0 >= self.lo && reading.0 <= self.hi
    }

    pub fn a_member(self) -> SoftReading {
        SoftReading(self.lo)
    }

    /// Below the band when there is room below, above it otherwise.
    pub fn a_non_member(self) -> SoftReading {
        if self.lo > 0 {
            SoftReading(self.lo - 1)
        } else {
            SoftReading(self.hi + 1)
        }
    }
}

/// Invariant of the only constructor: `entry` and `recovery` are disjoint, or one reading both pauses and resumes.
/// Private fields keep the struct literal from bypassing it. Why: #2774.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PauseBands {
    entry: Band,
    recovery: Band,
}

impl PauseBands {
    fn new(entry: Band, recovery: Band) -> Option<Self> {
        if SoftReading::all().any(|r| entry.contains(r) && recovery.contains(r)) {
            return None;
        }
        Some(Self { entry, recovery })
    }

    pub fn entry(self) -> Band {
        self.entry
    }

    pub fn recovery(self) -> Band {
        self.recovery
    }
}

/// Rendered by both `darkmux doctor` and the dispatch-start warning, so the two cannot disagree. Why: #2774.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DisarmNote {
    pub tiers: &'static str,
    pub why: String,
    pub remedy: String,
}

/// Resolved once from `pause_at`/`resume_at`; tier logic reads these and never compares ranks itself.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ThermalBands {
    duty: Option<Band>,
    pause: Option<PauseBands>,
    notes: Vec<DisarmNote>,
}

impl ThermalBands {
    /// Refuses the whole ladder on an unrecognized token or a `pause_at` not strictly above `resume_at`; past those each
    /// tier's band is refused alone. Why: #2774.
    pub fn resolve(pause_at: &str, resume_at: &str) -> Self {
        let valid = THERMAL_STATES.join("|");
        let (Some(p), Some(r)) = (rank_of_known(pause_at), rank_of_known(resume_at)) else {
            let mut bad = Vec::new();
            if rank_of_known(pause_at).is_none() {
                bad.push(format!("pause_at=`{pause_at}`"));
            }
            if rank_of_known(resume_at).is_none() {
                bad.push(format!("resume_at=`{resume_at}`"));
            }
            return Self::disarmed(DisarmNote {
                tiers: "tiers 2, 3 and 4",
                why: format!(
                    "unrecognized thermal state: {} — valid: {valid}. A name this build does \
                     not know has no severity rank, so no band can be built from it: no \
                     duty-cycle, no pause/resume, no episode-count hold.",
                    bad.join(", ")
                ),
                remedy: format!("darkmux config set runtime.thermal.pause_at <{valid}>"),
            });
        };
        if p <= r {
            return Self::disarmed(DisarmNote {
                tiers: "tiers 2, 3 and 4",
                why: format!(
                    "pause_at=`{pause_at}` is not strictly more severe than \
                     resume_at=`{resume_at}` — the ladder needs a real band between them for \
                     the entry/resume holds to occupy, so with these equal (or inverted) every \
                     reading would be both hot enough to pause and cool enough to resume at \
                     once: no duty-cycle, no pause/resume, no episode-count hold."
                ),
                remedy: format!(
                    "darkmux config set runtime.thermal.resume_at <a state milder than \
                     {pause_at}> (valid: {valid})"
                ),
            });
        }

        let mut notes = Vec::new();

        let pause = Band::new(p, SOFT_MAX, SOFT_MAX)
            .zip(Band::new(0, r, SOFT_MAX))
            .and_then(|(entry, recovery)| PauseBands::new(entry, recovery));
        if pause.is_none() {
            notes.push(DisarmNote {
                tiers: "tiers 3 and 4",
                why: format!(
                    "pause_at=`{pause_at}` is the breaker's own threshold, so no soft-tier \
                     reading can ever reach it: a `{}` reading trips the breaker (pause + a \
                     crawl STOP file) before the pause/resume ladder is consulted.",
                    THERMAL_STATES[BREAKER_RANK as usize]
                ),
                remedy: format!(
                    "darkmux config set runtime.thermal.pause_at {}",
                    THERMAL_STATES[SOFT_MAX as usize]
                ),
            });
        }

        // Tier 2's ceiling stops one short of `pause_at`, since tier 3 returns first; with tier 3 disarmed it is the soft universe's.
        let duty_ceiling = pause.map_or(SOFT_MAX, |b| b.entry().a_non_member().0);
        let duty = Band::new(r, duty_ceiling, duty_ceiling);
        if duty.is_none() {
            notes.push(DisarmNote {
                tiers: "tier 2",
                why: format!(
                    "resume_at=`{resume_at}` is the mildest state there is, so every reading \
                     below pause_at=`{pause_at}` is inside the duty-cycle band and none is \
                     outside it — the governor could enter the duty cycle and never leave, \
                     pacing every turn of the run on a machine that is not hot.",
                ),
                remedy: format!(
                    "darkmux config set runtime.thermal.resume_at <a state between \
                     {} and {pause_at}> (valid: {valid})",
                    THERMAL_STATES[0]
                ),
            });
        }

        Self { duty, pause, notes }
    }

    fn disarmed(note: DisarmNote) -> Self {
        Self { duty: None, pause: None, notes: vec![note] }
    }

    pub fn duty(&self) -> Option<Band> {
        self.duty
    }

    pub fn pause(&self) -> Option<PauseBands> {
        self.pause
    }

    pub fn any_armed(&self) -> bool {
        self.duty.is_some() || self.pause.is_some()
    }

    pub fn disarm_notes(&self) -> &[DisarmNote] {
        &self.notes
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_breaker_rank_is_critical() {
        assert_eq!(THERMAL_STATES[BREAKER_RANK as usize], "critical");
        assert_eq!(THERMAL_STATES[SOFT_MAX as usize], "serious");
    }

    #[test]
    fn a_soft_reading_refuses_breaker_class_names() {
        assert_eq!(SoftReading::of("nominal").map(|r| r.name()), Some("nominal"));
        assert_eq!(SoftReading::of("serious").map(|r| r.name()), Some("serious"));
        assert_eq!(SoftReading::of("critical"), None, "critical is the breaker's");
        assert_eq!(SoftReading::of("unknown-9"), None, "so is a name we don't know");
        assert_eq!(SoftReading::of("Serious"), None, "…and an unnormalized one");
        assert_eq!(SoftReading::all().count(), 3);
    }

    #[test]
    fn band_new_refuses_the_two_unrepresentable_shapes() {
        assert_eq!(Band::new(0, SOFT_MAX, SOFT_MAX), None);
        assert_eq!(Band::new(0, 99, SOFT_MAX), None);
        assert_eq!(Band::new(BREAKER_RANK, SOFT_MAX, SOFT_MAX), None);
        let b = Band::new(1, SOFT_MAX, SOFT_MAX).expect("fair..=serious is a proper band");
        assert!(b.contains(SoftReading::of("fair").unwrap()));
        assert!(!b.contains(SoftReading::of("nominal").unwrap()));
    }

    /// Exercised directly: `resolve` refuses a non-strict pair first, so this invariant is unreachable through it.
    #[test]
    fn pause_bands_refuses_an_entry_that_overlaps_its_recovery() {
        let whole = |lo, hi| Band { lo, hi, universe_hi: SOFT_MAX };
        assert_eq!(PauseBands::new(whole(1, 2), whole(0, 1)), None);
        assert_eq!(PauseBands::new(whole(0, 1), whole(0, 0)), None);
        assert!(PauseBands::new(whole(2, 2), whole(0, 1)).is_some());
    }

    #[test]
    fn every_threshold_pair_yields_bands_that_are_neither_empty_nor_total() {
        let tokens: Vec<&str> =
            THERMAL_STATES.iter().copied().chain(["seroius", "", "Serious", "unknown-9"]).collect();
        let mut armed_pairs = 0;
        for pause_at in &tokens {
            for resume_at in &tokens {
                let bands = ThermalBands::resolve(pause_at, resume_at);
                let label = format!("pause_at={pause_at:?} resume_at={resume_at:?}");

                if !bands.any_armed() {
                    assert!(
                        !bands.disarm_notes().is_empty(),
                        "{label}: a disarmed ladder must say why"
                    );
                }
                if bands.duty().is_none() || bands.pause().is_none() {
                    assert!(
                        !bands.disarm_notes().is_empty(),
                        "{label}: a disarmed tier must say why"
                    );
                }

                let mut check = |b: Band, which: &str| {
                    armed_pairs += 1;
                    let inside = b.a_member();
                    let outside = b.a_non_member();
                    assert!(b.contains(inside), "{label}: {which} claims {inside:?} but excludes it");
                    assert!(
                        !b.contains(outside),
                        "{label}: {which} has no reachable complement — {outside:?} should be \
                         outside it"
                    );
                    assert!(SoftReading::all().any(|r| r == inside), "{label}: {which} member");
                    assert!(SoftReading::all().any(|r| r == outside), "{label}: {which} non-member");
                    assert!(
                        SoftReading::all().any(|r| b.contains(r)),
                        "{label}: {which} is uninhabited"
                    );
                    assert!(
                        SoftReading::all().any(|r| !b.contains(r)),
                        "{label}: {which} is total"
                    );
                };

                if let Some(d) = bands.duty() {
                    check(d, "the duty band");
                }
                if let Some(p) = bands.pause() {
                    check(p.entry(), "the pause-entry band");
                    check(p.recovery(), "the recovery band");
                    assert!(
                        !SoftReading::all().any(|r| p.entry().contains(r) && p.recovery().contains(r)),
                        "{label}: a reading is both hot enough to pause and cool enough to resume"
                    );
                }
            }
        }
        assert!(armed_pairs > 0, "the sweep must actually exercise some armed bands");
    }

    #[test]
    fn the_four_shipped_defect_configs_each_disarm_the_tier_they_broke() {
        let r1 = ThermalBands::resolve("fair", "fair");
        assert!(!r1.any_armed(), "an equal pair arms nothing");

        let r2 = ThermalBands::resolve("nominal", "nominal");
        assert!(!r2.any_armed());
        assert_eq!(Band::new(0, SOFT_MAX, SOFT_MAX), None, "the entry band itself is refused");

        let r3 = ThermalBands::resolve("seroius", "fair");
        assert!(!r3.any_armed(), "an unrecognized token arms nothing");
        assert!(r3.disarm_notes()[0].why.contains("unrecognized"));

        let r4 = ThermalBands::resolve("serious", "nominal");
        assert!(r4.duty().is_none(), "tier 2 must be disarmed, not enterable-and-permanent");
        assert!(r4.pause().is_some(), "…while tiers 3/4 stay armed: serious pauses, nominal recovers");
        assert_eq!(r4.disarm_notes().len(), 1);
        assert_eq!(r4.disarm_notes()[0].tiers, "tier 2");
    }

    #[test]
    fn the_default_pair_arms_all_three_tiers() {
        let b = ThermalBands::resolve("serious", "fair");
        let duty = b.duty().expect("tier 2 armed");
        let pause = b.pause().expect("tiers 3/4 armed");
        assert!(b.disarm_notes().is_empty());
        let n = SoftReading::of("nominal").unwrap();
        let f = SoftReading::of("fair").unwrap();
        let s = SoftReading::of("serious").unwrap();
        assert!(!duty.contains(n) && !pause.entry().contains(n));
        assert!(pause.recovery().contains(n));
        assert!(duty.contains(f));
        assert!(!pause.entry().contains(f));
        assert!(pause.recovery().contains(f), "fair is also where a pause recovers to");
        assert!(pause.entry().contains(s));
        assert!(!pause.recovery().contains(s));
        assert!(!duty.contains(s), "serious is tier 3's, not tier 2's");
    }

    #[test]
    fn pause_at_critical_disarms_only_the_pause_tiers() {
        let b = ThermalBands::resolve("critical", "fair");
        assert!(b.pause().is_none());
        let duty = b.duty().expect("tier 2 still has a band");
        assert!(duty.contains(SoftReading::of("fair").unwrap()));
        assert!(duty.contains(SoftReading::of("serious").unwrap()));
        assert!(!duty.contains(SoftReading::of("nominal").unwrap()));
        assert_eq!(b.disarm_notes().len(), 1);
        assert_eq!(b.disarm_notes()[0].tiers, "tiers 3 and 4");
    }
}
