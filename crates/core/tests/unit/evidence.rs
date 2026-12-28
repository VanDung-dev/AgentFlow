use super::*;
use crate::process::BoundedOutput;
use std::os::unix::fs::symlink;

struct Fixture {
    _temp: tempfile::TempDir,
    config: Config,
    registry: Registry,
    run: Uuid,
    store: Store,
}

impl Fixture {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let state = root.join(".agentflow");
        project::private_directory(&state, true).unwrap();
        let project = project::Project {
            schema_version: 1,
            project_id: Uuid::new_v4(),
            invocation_directory: root.clone(),
            state_root: state.clone(),
            repository: root.clone(),
            git_common_dir: root.join(".git"),
        };
        let mut binding = OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(state.join("project.json"))
            .unwrap();
        serde_json::to_writer(&mut binding, &project).unwrap();
        let mut config = Config::default();
        config.bind_project(&project);
        let mut registry = Registry::open(Some(&state), true).unwrap();
        let session = Uuid::new_v4();
        let run = Uuid::new_v4();
        let db = registry.connection();
        db.execute("INSERT INTO sessions(id,project,repo,base,manifest) VALUES(?1,?2,?3,'base','manifest')",params![session.to_string(),project.project_id.to_string(),root.to_str().unwrap()]).unwrap();
        db.execute(
            "INSERT INTO workers VALUES(?1,'worker-01','workspace','branch')",
            [session.to_string()],
        )
        .unwrap();
        db.execute("INSERT INTO runs(id,engine,project,session,worker,revision,snapshot,base_image,limits,build_script,test_script,state) VALUES(?1,'engine',?2,?3,'worker-01','revision','snapshot','image','{}','build.sh','test.sh','running')",params![run.to_string(),project.project_id.to_string(),session.to_string()]).unwrap();
        let store = Store::reserve(
            &mut registry,
            &config,
            Reservation {
                run,
                session,
                worker: "worker-01",
                branch: "branch",
                task: Some("task"),
                attempt: Some(1),
            },
        )
        .unwrap()
        .unwrap();
        Self {
            _temp: temp,
            config,
            registry,
            run,
            store,
        }
    }
    fn capture() -> BoundedOutput {
        BoundedOutput {
            stdout: b"stdout\n".to_vec(),
            stderr: b"password=private\n".to_vec(),
            complete: true,
            started: true,
            ..Default::default()
        }
    }
}

#[test]
fn interrupted_publication_preserves_orphan_and_records_unavailable_manifest() {
    let mut fixture = Fixture::new();
    fixture.registry.connection().execute_batch("CREATE TRIGGER fail_event BEFORE INSERT ON project_events BEGIN SELECT RAISE(ABORT,'fixture crash'); END;").unwrap();
    assert!(
        fixture
            .store
            .log(&mut fixture.registry, "build", &Fixture::capture())
            .is_err()
    );
    let path = fixture
        .store
        .root
        .join(&fixture.store.directory)
        .join("build.log");
    assert!(path.is_file());
    assert!(!fs::read_to_string(&path).unwrap().contains("private"));
    assert_eq!(
        fixture
            .registry
            .connection()
            .query_row("SELECT count(*) FROM evidence_files", [], |row| row
                .get::<_, u32>(0))
            .unwrap(),
        0
    );
    fixture
        .registry
        .connection()
        .execute_batch("DROP TRIGGER fail_event; UPDATE runs SET state='interrupted';")
        .unwrap();
    assert_eq!(
        reconcile(&mut fixture.registry, true).unwrap(),
        vec![fixture.run.to_string()]
    );
    let report = inspect(&mut fixture.registry, &fixture.config, fixture.run).unwrap();
    assert!(report.manifest.is_none());
    assert_eq!(report.files[0].status, "unavailable");
    assert_eq!(report.orphaned_files.len(), 1);
    assert!(path.is_file());
    assert!(reconcile(&mut fixture.registry, true).unwrap().is_empty());
}

#[test]
fn build_repair_excerpt_uses_verified_executed_phase_and_redacts_diagnostics() {
    let mut fixture = Fixture::new();
    fixture
        .store
        .log(&mut fixture.registry, "build", &Fixture::capture())
        .unwrap();
    fixture
        .store
        .unavailable(
            &mut fixture.registry,
            "test_log".into(),
            "text/plain",
            true,
            "Build failed before tests ran.",
        )
        .unwrap();
    let manifest=serde_json::to_vec(&json!({"session_id":fixture.store.session,"run":{"run_id":fixture.run,"source_commit":"revision"},"files":fixture.store.files()})).unwrap();
    fixture
        .store
        .publish(
            &mut fixture.registry,
            Publication {
                kind: "manifest".into(),
                name: "manifest.json".into(),
                format: "application/json",
                bytes: manifest,
                required: true,
                truncated: false,
                detail: None,
            },
        )
        .unwrap();
    let report = inspect(&mut fixture.registry, &fixture.config, fixture.run).unwrap();
    let diagnostic = report.repair_excerpt(&fixture.config, "build").unwrap();
    assert!(diagnostic.contains("stdout"));
    assert!(!diagnostic.contains("private"));
    assert!(report.repair_excerpt(&fixture.config, "test").is_err());
    fs::write(
        fixture
            .store
            .root
            .join(&fixture.store.directory)
            .join("build.log"),
        "tampered",
    )
    .unwrap();
    let report = inspect(&mut fixture.registry, &fixture.config, fixture.run).unwrap();
    assert!(report.repair_excerpt(&fixture.config, "build").is_err());
}

#[test]
fn file_collision_and_digest_tampering_are_detected_without_overwriting_data() {
    let mut fixture = Fixture::new();
    let unrelated = fixture.store.root.join("unrelated");
    fs::write(&unrelated, "preserve").unwrap();
    let path = fixture
        .store
        .root
        .join(&fixture.store.directory)
        .join("build.log");
    symlink(&unrelated, &path).unwrap();
    assert!(
        fixture
            .store
            .log(&mut fixture.registry, "build", &Fixture::capture())
            .is_err()
    );
    assert_eq!(fs::read_to_string(&unrelated).unwrap(), "preserve");
    fs::remove_file(&path).unwrap();
    fixture
        .store
        .log(&mut fixture.registry, "build", &Fixture::capture())
        .unwrap();
    fs::write(&path, "tampered").unwrap();
    let report = inspect(&mut fixture.registry, &fixture.config, fixture.run).unwrap();
    assert_eq!(report.files[0].status, "unavailable");
    assert!(
        report.files[0]
            .detail
            .as_deref()
            .unwrap()
            .contains("digest")
    );
}

#[test]
fn unrecognized_test_reports_are_retained_with_explicit_missing_summary() {
    let mut fixture = Fixture::new();
    let artifact = Artifact {
        name: "report".into(),
        phase: "test".into(),
        path: "report.json".into(),
        format: ArtifactFormat::TestReport,
        required: true,
    };
    assert!(
        !fixture
            .store
            .artifact(&mut fixture.registry, &artifact, b"{\"other\":1}".to_vec())
            .unwrap()
    );
    let report = inspect(&mut fixture.registry, &fixture.config, fixture.run).unwrap();
    assert_eq!(report.files[0].status, "available");
    assert!(
        report.files[0]
            .detail
            .as_deref()
            .unwrap()
            .contains("summary unavailable")
    );
    fixture.store.policy.max_artifact_mib = 1;
    let oversized = Artifact {
        name: "large".into(),
        phase: "test".into(),
        path: "large".into(),
        format: ArtifactFormat::Text,
        required: true,
    };
    assert!(
        fixture
            .store
            .artifact(
                &mut fixture.registry,
                &oversized,
                vec![b'x'; 1024 * 1024 + 1]
            )
            .is_err()
    );
}

#[test]
fn only_a_finished_passing_run_with_intact_evidence_verifies_a_commit() {
    let mut fixture = Fixture::new();
    let revision = "a".repeat(40);
    for phase in ["build", "test"] {
        fixture
            .store
            .log(&mut fixture.registry, phase, &Fixture::capture())
            .unwrap();
    }
    let manifest = serde_json::to_vec(&json!({"session_id":fixture.store.session,"run":{"run_id":fixture.run,"source_commit":revision},"files":fixture.store.files()})).unwrap();
    fixture
        .store
        .publish(
            &mut fixture.registry,
            Publication {
                kind: "manifest".into(),
                name: "manifest.json".into(),
                format: "application/json",
                bytes: manifest,
                required: true,
                truncated: false,
                detail: None,
            },
        )
        .unwrap();
    let mut verify = |sql: &str| {
        fixture.registry.connection().execute_batch(sql).unwrap();
        verified_run(&fixture.config, &revision).map_err(|error| error.code)
    };
    let blocked = Err(ErrorCode::GateBlocked);
    assert_eq!(
        verify(&format!("UPDATE runs SET revision='{revision}'")),
        blocked
    );
    let build = "INSERT INTO evidence SELECT id,'build','{\"status\":\"passed\"}' FROM runs";
    assert_eq!(verify(build), blocked);
    let test = "INSERT INTO evidence SELECT id,'test','{\"status\":\"failed\"}' FROM runs";
    assert_eq!(verify(test), blocked);
    let passed = "UPDATE evidence SET result='{\"status\":\"passed\"}'";
    assert_eq!(verify(passed), blocked);
    assert_eq!(verify("UPDATE runs SET state='finished'"), Ok(fixture.run));

    // A quality gate can pass one script while another fails on the same commit.
    let other = "INSERT INTO runs(rowid,id,engine,project,session,worker,revision,snapshot,base_image,limits,build_script,test_script,state)
        SELECT 9,'other',engine,project,session,worker,revision,snapshot,base_image,limits,build_script,'unit.sh',state FROM runs;
        INSERT INTO evidence VALUES('other','build','{\"status\":\"passed\"}'),('other','test','{\"status\":\"failed\"}')";
    assert_eq!(verify(other), blocked);
    // A missing script never ran, so it says nothing about the commit.
    let phase = |build: &str| {
        format!(
            "UPDATE evidence SET result='{{\"status\":\"{build}\"}}' WHERE run='other' AND phase='build'"
        )
    };
    assert_eq!(verify(&phase("unavailable")), Ok(fixture.run));
    assert_eq!(verify(&phase("passed")), blocked);
    // Only a later pass of the same script clears a failure.
    assert_eq!(
        verify("UPDATE runs SET test_script='test.sh' WHERE id='other'"),
        blocked
    );
    assert_eq!(
        verify("UPDATE runs SET rowid=0 WHERE id='other'"),
        Ok(fixture.run)
    );
    assert_eq!(
        verified_run(&fixture.config, "abc").unwrap_err().code,
        ErrorCode::InvalidArguments
    );
    let log = fixture.store.directory.join("test.log");
    fs::write(fixture.store.root.join(log), "tampered").unwrap();
    assert_eq!(verify(""), blocked);
}
