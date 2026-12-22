use super::*;
use std::os::unix::fs::{PermissionsExt, symlink};

#[tokio::test]
async fn bounded_transport_accepts_complete_proposals_without_exposing_credentials() {
    let temp = tempfile::tempdir().unwrap();
    let curl = temp.path().join("curl-fixture");
    let key_path = temp.path().join("key");
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&key_path)
        .unwrap()
        .write_all(b"fixture-key\n")
        .unwrap();
    fs::write(&curl, r#"#!/bin/sh
set -eu
case "$*" in
    *fixture-key*) exit 40;;
esac
case "$*" in
    *https://api.anthropic.com/v1/messages*)
        /usr/bin/grep -q 'x-api-key: fixture-key' || exit 41
        printf '%s\n200' '{"stop_reason":"end_turn","content":[{"type":"text","text":"{\"edits\":[]}"}]}'
        ;;
    *http://127.0.0.1:11434/api/chat*)
        /usr/bin/grep -q 'fixture-key' && exit 42
        printf '%s\n200' '{"done":true,"done_reason":"stop","message":{"role":"assistant","content":"{\"edits\":[]}"}}'
        ;;
    *) exit 43;;
esac
"#).unwrap();
    fs::set_permissions(&curl, fs::Permissions::from_mode(0o700)).unwrap();
    for service in [
        Service::Anthropic { key_path },
        Service::Ollama { port: 11434 },
    ] {
        let adapter = Adapter {
            curl: curl.clone(),
            model: "fixture".into(),
            service,
        };
        let (url, payload) = adapter.proposal_request("text with \"quotes\" and newline\n", 4096);
        assert!(payload["tools"].is_null());
        assert!(!payload.to_string().contains("fixture-key"));
        let response = adapter
            .request(&url, Some(payload), Duration::from_secs(3), None)
            .await
            .unwrap();
        assert!(adapter.proposal_result(response).unwrap().edits.is_empty());
        assert!(
            adapter
                .proposal_result(
                    json!({"stop_reason":"max_tokens", "done":true,"done_reason":"length"})
                )
                .is_err()
        );
    }
}

#[test]
fn complete_envelope_does_not_authorize_tools_or_unknown_edit_fields() {
    let adapter = Adapter {
        curl: PathBuf::new(),
        model: "fixture".into(),
        service: Service::Ollama { port: 11434 },
    };
    let mut response = json!({"done":true,"done_reason":"stop","message":{
        "role":"assistant", "content":r#"{"edits":[{"path":"obsolete.txt","content":null}]}"#,
    }});
    let result = adapter.proposal_result(response.clone()).unwrap();
    assert_eq!(result.edits[0].path, "obsolete.txt");
    assert!(result.edits[0].content.is_none());

    response["message"]["tool_calls"] = json!([{"function":{"name":"fixture_tool"}}]);
    assert_eq!(
        adapter.proposal_result(response.clone()).unwrap_err().code,
        ErrorCode::ProviderFailed
    );
    response["message"]
        .as_object_mut()
        .unwrap()
        .remove("tool_calls");
    response["message"]["content"] =
        json!(r#"{"edits":[{"path":"obsolete.txt","content":null,"extra":true}]}"#);
    assert_eq!(
        adapter.proposal_result(response).unwrap_err().code,
        ErrorCode::ProviderFailed
    );
}

#[tokio::test]
async fn transport_rejects_non_success_status_and_honors_cancellation() {
    let temp = tempfile::tempdir().unwrap();
    let curl = temp.path().join("curl-fixture");
    fs::write(&curl, "#!/bin/sh\nprintf '%s\\n302' '{\"done\":true}'\n").unwrap();
    fs::set_permissions(&curl, fs::Permissions::from_mode(0o700)).unwrap();
    let adapter = Adapter {
        curl,
        model: "fixture".into(),
        service: Service::Ollama { port: 11434 },
    };
    let error = adapter
        .request(
            "http://127.0.0.1:11434/api/chat",
            Some(json!({})),
            Duration::from_secs(3),
            None,
        )
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::ProviderFailed);

    let config = Config::default();
    let lease = tempfile::tempfile().unwrap();
    let (_sender, cancel) = watch::channel(true);
    let error = adapter
        .execute(
            Job {
                view: temp.path(),
                packet: b"{}",
                policy: &config,
                timeout: Duration::from_secs(config.agents.timeout_seconds),
                output_token_limit: None,
                lease: &lease,
            },
            cancel,
        )
        .await
        .result
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::Cancelled);
}

#[test]
fn source_and_key_boundaries_are_checked() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("source.txt");
    fs::write(&path, "fixture\n").unwrap();
    let link = dir.path().join("linked.txt");
    symlink(&path, &link).unwrap();
    let context = proposal_context(dir.path(), b"{}").unwrap();
    assert!(context.contains("source.txt"));
    assert!(!context.contains("linked.txt"));
    assert!(read_key(&link).is_err());
    fs::write(&path, "a".repeat(MAX_INPUT + 1)).unwrap();
    assert!(proposal_context(dir.path(), b"{}").is_err());
}

#[test]
fn messages_usage_normalizes_cache_counts_and_inconsistent_values() {
    let anthropic = json!({"usage":{"input_tokens":10,"cache_creation_input_tokens":20,"cache_read_input_tokens":30,"output_tokens":8}});
    let usage = Usage::normalize(Selection::Anthropic, &anthropic);
    assert_eq!(usage.input_tokens, Some(60));
    assert_eq!(usage.cached_input_tokens, Some(30));
    assert_eq!(usage.total_tokens(), Some(68));
    let ollama = json!({"done":true,"prompt_eval_count":30,"eval_count":9});
    let usage = Usage::normalize(Selection::Ollama, &ollama);
    assert_eq!(usage.total_tokens(), Some(39));
    let partial = Usage::normalize(Selection::Ollama, &json!({"done":true,"eval_count":9}));
    assert_eq!(partial.output_tokens, Some(9));
    assert!(partial.total_tokens().is_none());
    assert_eq!(
        Usage::normalize(
            Selection::Ollama,
            &json!({"done":false,"prompt_eval_count":30,"eval_count":9})
        ),
        Usage::default()
    );
    assert_eq!(
        Usage::normalize(
            Selection::Ollama,
            &json!({"done":true,"prompt_eval_count":-1,"eval_count":9})
        ),
        Usage::default()
    );
    assert_eq!(
        Usage::normalize(
            Selection::Anthropic,
            &json!({"usage":{"output_tokens": "unknown"}})
        ),
        Usage::default()
    );
    for service in [
        Service::Ollama { port: 11434 },
        Service::Anthropic {
            key_path: PathBuf::new(),
        },
    ] {
        let adapter = Adapter {
            curl: PathBuf::new(),
            service,
            model: "fixture".into(),
        };
        let (_, packet) = adapter.proposal_request("fixture", 37);
        assert_eq!(
            packet["max_tokens"]
                .as_u64()
                .or_else(|| packet["options"]["num_predict"].as_u64()),
            Some(37)
        );
        assert_eq!(
            adapter
                .capabilities()
                .inference
                .maximum_request_output_tokens,
            Some(4096)
        );
        assert!(
            !adapter
                .capabilities()
                .inference
                .enforceable_total_token_limit
        );
    }
}

#[tokio::test]
async fn interrupted_transport_retains_explicit_unknown_usage() {
    let temp = tempfile::tempdir().unwrap();
    let curl = temp.path().join("curl-fixture");
    fs::write(&curl, "#!/bin/sh\nexec /bin/sleep 2\n").unwrap();
    fs::set_permissions(&curl, fs::Permissions::from_mode(0o700)).unwrap();
    let adapter = Adapter {
        curl,
        service: Service::Ollama { port: 11434 },
        model: "fixture".into(),
    };
    let config = Config::default();
    let lease = tempfile::tempfile().unwrap();
    let (_send, cancel) = watch::channel(false);
    let result = adapter
        .execute(
            Job {
                view: temp.path(),
                packet: b"{}",
                policy: &config,
                timeout: Duration::ZERO,
                output_token_limit: Some(10),
                lease: &lease,
            },
            cancel,
        )
        .await;
    assert_eq!(result.result.unwrap_err().code, ErrorCode::Timeout);
    assert_eq!(result.usage, Usage::default());
}
