use super::*;

#[test]
fn repair_limits_and_exit_classification_are_conservative() {
    for code in [1, 41, 124] {
        assert!(implementation_exit(code));
    }
    for code in [0, 125, 126, 127, 137, 130, -1] {
        assert!(!implementation_exit(code));
    }
    let limits = Limits {
        enabled: true,
        provider_remaining: 1,
        validation_remaining: 1,
        repair_remaining: 1,
        deadline_unix_seconds: 100,
        goal_deadline_unix_seconds: Some(100),
    };
    assert_eq!(limits.denial(99), None);
    assert_eq!(limits.denial(100), Some("repair_deadline_exhausted"));
    assert_eq!(
        Limits {
            repair_remaining: 0,
            ..limits
        }
        .denial(99),
        Some("repair_attempt_limit_exhausted")
    );
    assert_eq!(
        Limits {
            validation_remaining: 0,
            ..limits
        }
        .denial(99),
        Some("repair_attempt_limit_exhausted")
    );
}
