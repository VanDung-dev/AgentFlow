use super::*;
use rusqlite::params;

#[tokio::test]
async fn waiter_timeout_and_interrupt_do_not_change_the_supervised_session() {
    let fixture = tempfile::tempdir().unwrap();
    let directory = fixture.path().join("state");
    let session = Uuid::new_v4();
    let mut registry = Registry::open(Some(&directory), true).unwrap();
    registry.connection().execute("INSERT INTO orchestration_sessions(id,manifest,plan_digest,provider) VALUES(?1,'manifest','digest','codex')",[session.to_string()]).unwrap();
    registry.connection().execute("INSERT INTO orchestration_tasks(session,id,worker,priority,state) VALUES(?1,'task','worker-01',50,'waiting')",params![session.to_string()]).unwrap();
    let mut config = Config::default();
    config.execution.state_dir = Some(directory);
    let timeout = EventStream::open(&config, session, 0)
        .unwrap()
        .wait_until(
            Until::Terminal,
            Some(Duration::ZERO),
            std::future::pending(),
        )
        .await
        .unwrap();
    assert_eq!(timeout.status, WaitStatus::Timeout);
    assert_eq!(timeout.exit_code(), 75);
    let interrupted = EventStream::open(&config, session, 0)
        .unwrap()
        .wait_until(Until::Terminal, None, std::future::ready(Ok(())))
        .await
        .unwrap();
    assert_eq!(interrupted.status, WaitStatus::Interrupted);
    assert_eq!(interrupted.exit_code(), 130);
    let status: (String, bool) = registry
        .connection()
        .query_row(
            "SELECT state,cancel_requested FROM orchestration_tasks WHERE session=?1",
            [session.to_string()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(status, ("waiting".into(), false));
    assert!(registry.events_after(session, 0, 100).unwrap().is_empty());
}
