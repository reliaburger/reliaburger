//! Versioned conformance manifests (#661; the move research's §9.4, spike
//! S18).
//!
//! An acceptance profile like `full-runc` runs whatever cases the catalogue
//! has. A conformance profile makes a promise instead, so it names its cases
//! up front, in a manifest with a version: `relish test --profile move`
//! claims "this cluster moves workloads as move/1 says" only when every case
//! the manifest requires ran and passed with observed evidence. A case the
//! catalogue doesn't have yet, one that was skipped, failed, timed out into
//! unknown or passed on inferred evidence alone, fails the claim, and a run
//! narrowed with `--filter` is partial, never conformant. Bump the version
//! whenever the required set changes, so two reports that both say
//! "conformant" made the same promise.

use serde::{Deserialize, Serialize};

use super::report::{EvidenceKind, TestCaseResult, TestOutcome};

/// A versioned list of the cases a conformance profile requires.
#[derive(Debug, Clone, Copy)]
pub struct Manifest {
    /// The profile's name, as `--profile` takes it.
    pub name: &'static str,
    /// Bumped whenever `required` changes.
    pub version: u32,
    /// Every case the profile requires, by its catalogue name.
    pub required: &'static [&'static str],
}

/// `relish test --profile move`: cold moves (#657), with PostgreSQL as a
/// volume app (plan step 6).
// TODO(#657): the cases themselves land with cold moves; until then a move
// run reports each one missing, so no cluster can claim move/1 yet.
pub const MOVE: Manifest = Manifest {
    name: "move",
    version: 1,
    required: &[
        "move_cold_volume_keeps_every_acknowledged_write",
        "move_cold_runs_at_most_one_generation",
        "move_cold_refuses_a_cordoned_target",
        "move_cold_postgres_keeps_every_commit_across_a_to_b_to_a",
    ],
};

/// What a run proves against a manifest.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ConformanceVerdict {
    /// Every required case ran and passed with observed evidence.
    Conformant,
    /// A `--filter` narrowed the run: it proves nothing about the whole.
    Partial,
    /// A required case is missing or didn't pass.
    NotConformant,
}

/// The conformance section of a `relish test` report.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Conformance {
    /// `NAME/VERSION`, e.g. `move/1`.
    pub manifest: String,
    pub verdict: ConformanceVerdict,
    /// Required cases the run has no result for.
    pub missing: Vec<String>,
    /// Required cases that ran and didn't pass with observed evidence.
    pub not_passed: Vec<String>,
}

impl Manifest {
    /// Judge `results` against this manifest. `filtered` says whether a
    /// `--filter` narrowed the run.
    pub fn judge(&self, results: &[TestCaseResult], filtered: bool) -> Conformance {
        let mut missing = Vec::new();
        let mut not_passed = Vec::new();
        for name in self.required {
            match results.iter().find(|result| result.name == *name) {
                None => missing.push((*name).to_string()),
                Some(result) if !observed_pass(result) => not_passed.push((*name).to_string()),
                Some(_) => {}
            }
        }
        let verdict = if filtered {
            ConformanceVerdict::Partial
        } else if missing.is_empty() && not_passed.is_empty() {
            ConformanceVerdict::Conformant
        } else {
            ConformanceVerdict::NotConformant
        };
        Conformance {
            manifest: format!("{}/{}", self.name, self.version),
            verdict,
            missing,
            not_passed,
        }
    }
}

/// A pass backed by at least one observed fact: an inferred-only pass
/// doesn't count towards a promise.
fn observed_pass(result: &TestCaseResult) -> bool {
    result.outcome == TestOutcome::Pass
        && result
            .evidence
            .iter()
            .any(|evidence| evidence.kind == EvidenceKind::Observed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testkit::report::{CleanupOutcome, TestEvidence, TestGroup};

    const TWO: Manifest = Manifest {
        name: "demo",
        version: 3,
        required: &["first", "second"],
    };

    fn result(name: &str, outcome: TestOutcome, evidence: Option<EvidenceKind>) -> TestCaseResult {
        TestCaseResult {
            name: name.to_string(),
            group: TestGroup::Moves,
            required: true,
            started_at: "2026-12-19T12:00:00Z".to_string(),
            finished_at: "2026-12-19T12:00:01Z".to_string(),
            deadline_at: "2026-12-19T12:02:00Z".to_string(),
            outcome,
            duration_ms: 1,
            evidence: evidence
                .map(|kind| TestEvidence {
                    kind,
                    source: name.to_string(),
                    observed_at: "2026-12-19T12:00:01Z".to_string(),
                    detail: "seen".to_string(),
                })
                .into_iter()
                .collect(),
            cleanup: CleanupOutcome::NotRequired,
            failure_state: None,
        }
    }

    fn passed(name: &str) -> TestCaseResult {
        result(name, TestOutcome::Pass, Some(EvidenceKind::Observed))
    }

    #[test]
    fn every_required_case_passing_on_observed_evidence_is_conformant() {
        let verdict = TWO.judge(&[passed("first"), passed("second"), passed("extra")], false);
        assert_eq!(verdict.manifest, "demo/3");
        assert_eq!(verdict.verdict, ConformanceVerdict::Conformant);
        assert!(verdict.missing.is_empty() && verdict.not_passed.is_empty());
    }

    #[test]
    fn a_missing_case_fails_the_claim_by_name() {
        let verdict = TWO.judge(&[passed("first")], false);
        assert_eq!(verdict.verdict, ConformanceVerdict::NotConformant);
        assert_eq!(verdict.missing, ["second"]);
    }

    #[test]
    fn a_skipped_failed_unknown_or_inferred_case_fails_the_claim() {
        let outcomes = [
            result(
                "second",
                TestOutcome::Fail {
                    reason: "lost a write".into(),
                },
                None,
            ),
            result("second", TestOutcome::Pass, Some(EvidenceKind::Inferred)),
            result("second", TestOutcome::Pass, None),
        ];
        for second in outcomes {
            let verdict = TWO.judge(&[passed("first"), second.clone()], false);
            assert_eq!(
                verdict.verdict,
                ConformanceVerdict::NotConformant,
                "{second:?}"
            );
            assert_eq!(verdict.not_passed, ["second"]);
        }
    }

    #[test]
    fn a_filtered_run_is_partial_even_when_everything_passed() {
        let verdict = TWO.judge(&[passed("first"), passed("second")], true);
        assert_eq!(verdict.verdict, ConformanceVerdict::Partial);
    }

    /// Until cold moves land (#657), the catalogue has none of move/1's
    /// cases, so a move run names every one missing and claims nothing.
    #[test]
    fn the_move_manifest_cant_be_met_until_its_cases_exist() {
        let catalogue: Vec<&str> = crate::testkit::all_cases()
            .iter()
            .map(|case| case.name)
            .collect();
        let verdict = MOVE.judge(&[], false);
        assert_eq!(verdict.manifest, "move/1");
        assert_eq!(verdict.verdict, ConformanceVerdict::NotConformant);
        assert_eq!(verdict.missing.len(), MOVE.required.len());
        for name in MOVE.required {
            assert!(!catalogue.contains(name), "{name} exists: update this test");
        }
    }
}
