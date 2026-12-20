use super::*;
use serde_json::{Value, json};

fn inspect_fixture(metadata: Value) -> Object {
    serde_json::from_value(metadata).unwrap()
}

#[test]
fn ownership_requires_the_full_id_and_each_run_label() {
    let id = "a".repeat(64);
    let run = RunIdentity {
        run: "run-id".into(),
        engine: "engine-id".into(),
        project: "project-id".into(),
        session: "session-id".into(),
        worker: "worker-01".into(),
        revision: "revision".into(),
        base_image: "".into(),
        build_script: "".into(),
        test_script: "".into(),
    };
    let resource = Resource {
        role: "build".into(),
        kind: "container".into(),
        name: "fixture-container".into(),
        id: Some(id.clone()),
    };
    let labels: BTreeMap<_, _> = run.labels("build").into_iter().collect();
    let good = json!({"Id":id,"Config":{"Labels":labels}});
    inspect_fixture(good.clone())
        .owned(&run, &resource)
        .unwrap();

    for key in labels.keys() {
        let mut mismatched = good.clone();
        mismatched["Config"]["Labels"][*key] = json!("wrong-owner");
        assert_eq!(
            inspect_fixture(mismatched)
                .owned(&run, &resource)
                .unwrap_err()
                .code,
            ErrorCode::UnsafeResource,
            "{key}"
        );
    }
    for invalid in ["b".repeat(64), "a".repeat(12)] {
        let mut mismatched = good.clone();
        mismatched["Id"] = json!(invalid);
        assert_eq!(
            inspect_fixture(mismatched)
                .owned(&run, &resource)
                .unwrap_err()
                .code,
            ErrorCode::UnsafeResource
        );
    }
}

#[test]
fn cleanup_retains_active_or_non_disposable_containers() {
    let resource = Resource {
        role: "build".into(),
        kind: "container".into(),
        name: "fixture".into(),
        id: None,
    };
    let safe = json!({
        "Id":"a".repeat(64), "Mounts":[{"Type":"tmpfs"}], "Config":{"User":"65532:65532"},
        "State":{"Running":false,"Status":"exited","ExitCode":0,"OOMKilled":false},
        "HostConfig":{"NanoCpus":250000000,"Memory":134217728,"MemorySwap":134217728,
            "PidsLimit":32,"Privileged":false,"ReadonlyRootfs":false,"NetworkMode":"none",
            "IpcMode":"none","CgroupnsMode":"private"}
    });
    inspect_fixture(safe.clone()).removable(&resource).unwrap();
    for (field, value) in [
        ("/State/Running", json!(true)),
        ("/HostConfig/Privileged", json!(true)),
        ("/Config/User", json!("0:0")),
        ("/Mounts/0/Type", json!("bind")),
        ("/Mounts/0/Type", json!("volume")),
        ("/Mounts", Value::Null),
    ] {
        let mut refused = safe.clone();
        *refused.pointer_mut(field).unwrap() = value;
        assert_eq!(
            inspect_fixture(refused)
                .removable(&resource)
                .unwrap_err()
                .code,
            ErrorCode::UnsafeResource,
            "{field}"
        );
    }
}

#[test]
fn cleanup_retains_external_image_aliases_and_attached_networks() {
    let image = Resource {
        role: "image".into(),
        kind: "image".into(),
        name: "fixture:local".into(),
        id: None,
    };
    let id = format!("sha256:{}", "a".repeat(64));
    let own_digest = format!("fixture@{id}");
    let safe = json!({"Id":id,"RepoTags":[image.name],"RepoDigests":[own_digest]});
    inspect_fixture(safe.clone()).removable(&image).unwrap();
    for (field, reference) in [
        ("RepoTags", "unrelated:latest"),
        ("RepoDigests", "unrelated@sha256:other"),
    ] {
        let mut referred = safe.clone();
        referred[field]
            .as_array_mut()
            .unwrap()
            .push(json!(reference));
        assert_eq!(
            inspect_fixture(referred)
                .removable(&image)
                .unwrap_err()
                .code,
            ErrorCode::UnsafeResource
        );
    }

    let network = Resource {
        role: "network".into(),
        kind: "network".into(),
        name: "fixture".into(),
        id: None,
    };
    inspect_fixture(json!({"Id":"a".repeat(64),"Containers":{}}))
        .removable(&network)
        .unwrap();
    for containers in [Value::Null, json!({"unrelated-container":{}})] {
        assert_eq!(
            inspect_fixture(json!({"Id":"a".repeat(64),"Containers":containers}))
                .removable(&network)
                .unwrap_err()
                .code,
            ErrorCode::UnsafeResource
        );
    }
}
