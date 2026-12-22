use super::*;

#[test]
fn rejects_cycles_unknown_dependencies_and_unordered_overlap() {
    let task = |id: &str, worker: &str, scope: &str| Task {
        id: id.into(),
        worker: worker.into(),
        description: "Implement".into(),
        acceptance: vec!["Build".into()],
        depends_on: vec![],
        requires_source: vec![],
        scope: vec![scope.into()],
        priority: 50,
        inference_budget: None,
    };
    let mut plan = Plan {
        validation: Validation {
            base_image: format!("sha256:{}", "a".repeat(64)),
            build_script: "build.sh".into(),
            test_script: "test.sh".into(),
        },
        protected_paths: vec![],
        inference_budget: None,
        tasks: vec![
            task("a", "worker-01", "src"),
            task("b", "worker-02", "SRC/file.rs"),
        ],
    };
    assert!(plan.check().is_err());
    plan.tasks[1].depends_on.push("a".into());
    assert!(plan.check().is_ok());
    plan.tasks[0].depends_on.push("b".into());
    assert!(plan.check().is_err());
    plan.tasks[0].depends_on = vec!["missing".into()];
    assert!(plan.check().is_err());
    for path in [
        "/absolute",
        "../file",
        "nested/.GiT/config",
        "x/.env.local",
        "dir//file",
    ] {
        assert!(!safe_path(path));
    }
}
