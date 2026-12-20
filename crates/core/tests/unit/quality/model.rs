use super::*;

#[test]
fn a_required_gate_needs_passing_evidence_and_propagates_cancellation() {
    let mut report = Report {
        schema_version: 1,
        session: Uuid::nil(),
        subject: "worker-01".into(),
        revision: "revision".into(),
        policy_sha256: "policy".into(),
        assessment: Some(Uuid::nil()),
        protected_changes: Vec::new(),
        gates: vec![
            GateResult::new(Gate::Build, true, Outcome::Passed, "fixture"),
            GateResult::new(Gate::StaticAnalysis, true, Outcome::Passed, "fixture"),
            GateResult::new(Gate::Security, false, Outcome::Unavailable, "fixture"),
            GateResult::new(
                Gate::IndependentReview,
                true,
                Outcome::Unavailable,
                "fixture",
            ),
        ],
        eligible: false,
    };
    assert!(report.machine_passed());
    assert_eq!(report.check_exit_code(), 0);
    assert_eq!(
        report.exit_code(),
        1,
        "independent approval has not been recorded"
    );

    for (status, exit) in [
        (Outcome::Failed, 1),
        (Outcome::Skipped, 1),
        (Outcome::Unavailable, 1),
        (Outcome::Cancelled, 130),
    ] {
        report.gates[1].status = status;
        assert!(!report.machine_passed(), "{status:?}");
        assert_eq!(report.check_exit_code(), exit);
        assert_eq!(report.exit_code(), exit);
    }
}
