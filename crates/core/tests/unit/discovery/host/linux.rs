use super::*;

#[test]
fn parses_kernel_samples_without_counting_guest_twice() {
    let cpu = parse_cpu("cpu 100 20 30 40 50 60 70 80 90 100").unwrap();
    assert_eq!(cpu.total, 450);
    assert_eq!(cpu.idle, 90);
    assert!(parse_cpu("cpu0 1 2 3 4").is_none());
    assert!(parse_pressure("some avg10=0.00 avg60=0.00\nfull avg10=100.00").is_some());
    assert!(parse_pressure("some avg10=0.00").is_none());
}
