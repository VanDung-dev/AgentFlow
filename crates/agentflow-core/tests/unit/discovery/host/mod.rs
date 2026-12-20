use super::*;

#[test]
fn utilization_uses_counter_deltas_and_rejects_invalid_samples() {
    let first = Counters {
        total: 100,
        idle: 40,
    };
    assert_eq!(
        utilization(
            first,
            Counters {
                total: 200,
                idle: 115
            }
        ),
        Some(25.0)
    );
    assert_eq!(utilization(first, first), None);
    assert_eq!(
        utilization(
            first,
            Counters {
                total: 120,
                idle: 61
            }
        ),
        None
    );
    assert_eq!(
        utilization(
            first,
            Counters {
                total: 99,
                idle: 55
            }
        ),
        None
    );
}
