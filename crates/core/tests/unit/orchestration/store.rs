use super::*;
#[test]
fn lifecycle_rejects_bypassing_validation_and_reopening_terminal_tasks() {
    assert!(State::Created.permits(State::Queued));
    assert!(!State::Queued.permits(State::Passed));
    assert!(State::Testing.permits(State::Passed));
    assert!(!State::Passed.permits(State::Running));
    assert!(State::Running.permits(State::Crashed));
    assert!(State::Recovering.permits(State::Waiting));
}
