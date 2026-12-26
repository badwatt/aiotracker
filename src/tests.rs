use super::*;
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::sync::Notify;

#[derive(Default)]
struct Probe {
    calls: AtomicUsize,
    started: Notify,
    release: Notify,
}
struct Stub(Arc<Probe>);
impl Tracker for Stub {
    fn name(&self) -> &str {
        "stub"
    }
    fn features(&self) -> Features {
        Features {
            history: true,
            progress: true,
            favourites: true,
            ratings: true,
        }
    }
    async fn read(&self) -> Result<Snapshot> {
        std::future::pending().await
    }
    async fn send(&self, _: &str, e: &Event) -> Result<()> {
        self.0.calls.fetch_add(1, Ordering::SeqCst);
        if e.id == "slow" {
            self.0.started.notify_one();
            self.0.release.notified().await;
        }
        Ok(())
    }
}
async fn setup() -> (Arc<App<Stub>>, Arc<Probe>) {
    let app = App::new(Connection::open_in_memory().unwrap()).unwrap();
    let probe = Arc::new(Probe::default());
    app.install("key", Stub(probe.clone())).await;
    (app, probe)
}
async fn deliver(app: Arc<App<Stub>>, id: &str, event: &str) -> Result<StatusCode> {
    let e = serde_json::from_value(json!({"id":id,"event":event,"at":123,"metaId":"tt1"})).unwrap();
    push(
        State(app),
        Path(("key".into(), "movie".into(), "tt1.json".into())),
        Json(e),
    )
    .await
}

#[tokio::test]
async fn expired_event_can_be_redelivered_without_unrelated_traffic() {
    let (app, probe) = setup().await;
    deliver(app.clone(), "first", "played").await.unwrap();
    app.db
        .lock()
        .await
        .execute("UPDATE delivered SET created=unixepoch()-604801", [])
        .unwrap();
    for _ in 0..2 {
        deliver(app.clone(), "first", "played").await.unwrap();
    }
    assert_eq!(probe.calls.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn reconfiguration_during_delivery_does_not_duplicate_a_write() {
    let (app, probe) = setup().await;
    let first = tokio::spawn(deliver(app.clone(), "slow", "played"));
    probe.started.notified().await;
    let other = Arc::new(Probe::default());
    other.release.notify_one();
    app.install("key", Stub(other.clone())).await;
    let retry = tokio::spawn(deliver(app.clone(), "slow", "played"));
    tokio::task::yield_now().await;
    probe.release.notify_one();
    assert_eq!(first.await.unwrap(), Ok(StatusCode::NO_CONTENT));
    assert_eq!(retry.await.unwrap(), Ok(StatusCode::NO_CONTENT));
    assert_eq!(other.calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn disconnect_after_dispatch_still_records_success() {
    let (app, probe) = setup().await;
    let request = tokio::spawn(deliver(app.clone(), "slow", "played"));
    probe.started.notified().await;
    request.abort();
    assert!(request.await.unwrap_err().is_cancelled());
    probe.release.notify_one();
    deliver(app, "slow", "played").await.unwrap();
    assert_eq!(probe.calls.load(Ordering::SeqCst), 1);
}

#[tokio::test(start_paused = true)]
async fn stalled_requests_have_deadlines_and_failed_pushes_remain_retryable() {
    let (app, probe) = setup().await;
    assert_eq!(
        deliver(app.clone(), "slow", "played").await,
        Err(StatusCode::GATEWAY_TIMEOUT)
    );
    probe.release.notify_one();
    assert_eq!(
        deliver(app.clone(), "slow", "played").await,
        Ok(StatusCode::NO_CONTENT)
    );
    let result = tokio::time::timeout(
        Duration::from_secs(20),
        pull(State(app), Path("key".into()), Query(Since { since: None })),
    )
    .await;
    assert!(matches!(result, Ok(Err(StatusCode::GATEWAY_TIMEOUT))));
}

#[tokio::test]
async fn invalid_events_and_incomplete_scrobbles_never_reach_the_provider() {
    let (app, probe) = setup().await;
    for (id, event) in [("", "played"), ("x", "bogus"), ("y", "rated")] {
        assert_eq!(deliver(app.clone(), id, event).await, Err(BAD));
    }
    for event in ["pause", "stop"] {
        assert_eq!(
            deliver(app.clone(), "z", event).await,
            Ok(StatusCode::NO_CONTENT)
        );
    }
    assert_eq!(probe.calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn alert_cooldown_is_per_account_and_survives_clock_changes() {
    let (app, _) = setup().await;
    app.set_notifier(Some(Arc::new(notify::Notifier::new(None))));
    let mut cfg = notify::NotificationSettings::default();
    let key = digest("key");
    app.set_alert_settings("key", &cfg).await.unwrap();
    app.alert(&key, "test", "test").await;
    let last_sent = || async {
        app.db
            .lock()
            .await
            .query_row(
                "SELECT last_sent FROM alerts WHERE account=?",
                [&key],
                |r| r.get::<_, i64>(0),
            )
            .unwrap()
    };
    assert_eq!(last_sent().await, 0);
    cfg.email_enabled = true;
    cfg.email = "test@example.org".into();
    app.set_alert_settings("key", &cfg).await.unwrap();
    app.alert(&key, "test", "test").await;
    let first = last_sent().await;
    assert!(first > 0);
    app.db
        .lock()
        .await
        .execute("UPDATE alerts SET last_sent=last_sent-60", [])
        .unwrap();
    app.alert(&key, "test", "test").await;
    assert_eq!(last_sent().await, first - 60);
    app.db
        .lock()
        .await
        .execute("UPDATE alerts SET last_sent=last_sent+3600", [])
        .unwrap();
    app.alert(&key, "test", "test").await;
    assert!(last_sent().await < first + 3600);
    app.clear_alert_settings("key").await.unwrap();
    assert!(app.alert_settings("key").await.unwrap().is_none());
}

#[test]
fn rewatch_deduplication_precedes_the_resume_limit() {
    let mut data = Snapshot::default();
    data.items
        .push(json!({"videoId":"tt1","at":2000,"played":false}));
    for n in 0..600 {
        data.items
            .push(json!({"videoId":"tt1","at":2000,"played":true}));
        data.items
            .push(json!({"videoId":format!("tt1:1:{n}"),"at":n}));
    }
    let items = data.response("trakt", None).unwrap().snapshot.items;
    assert_eq!(items.len(), 500);
    assert_eq!(items[0]["played"], false);
    assert_eq!(items[1]["at"], 599);
    assert_eq!(items[499]["at"], 101);
}

#[tokio::test(start_paused = true)]
async fn waiting_writes_time_out_without_dispatch_and_recheck_the_account() {
    let (app, probe) = setup().await;
    let original = app.account("key").await.unwrap();
    let guard = original.write_lock.lock().await;
    assert_eq!(
        deliver(app.clone(), "expired", "played").await,
        Err(StatusCode::GATEWAY_TIMEOUT)
    );
    let queued = deliver(app.clone(), "queued", "played");
    tokio::pin!(queued);
    tokio::select! {
        biased;
        _ = &mut queued => panic!("write bypassed the manifest lock"),
        _ = tokio::task::yield_now()=>{}
    }
    app.install("key", Stub(probe.clone())).await;
    drop(guard);
    assert_eq!(queued.await, Err(StatusCode::SERVICE_UNAVAILABLE));
    assert_eq!(probe.calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn database_read_errors_prevent_dispatch_and_write_errors_never_acknowledge() {
    let (app, probe) = setup().await;
    app.db
        .lock()
        .await
        .execute_batch("PRAGMA query_only=ON;")
        .unwrap();
    assert_eq!(
        deliver(app.clone(), "readonly", "played").await,
        Err(INTERNAL)
    );
    app.db
        .lock()
        .await
        .execute_batch("PRAGMA query_only=OFF; DROP TABLE delivered;")
        .unwrap();
    assert_eq!(
        deliver(app.clone(), "missing", "played").await,
        Err(INTERNAL)
    );
    assert_eq!(probe.calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn cleanup_failure_is_not_a_failed_delivery() {
    let (app, probe) = setup().await;
    app.db.lock().await.execute_batch("INSERT INTO delivered VALUES('other','old',0);
        CREATE TRIGGER fail_cleanup BEFORE DELETE ON delivered BEGIN SELECT RAISE(ABORT,'busy'); END;").unwrap();
    for _ in 0..2 {
        assert_eq!(
            deliver(app.clone(), "id", "played").await,
            Ok(StatusCode::NO_CONTENT)
        );
    }
    assert_eq!(probe.calls.load(Ordering::SeqCst), 1);
}

#[test]
fn failed_schema_migration_rolls_back_instead_of_stranding_oauth_tokens() {
    // A legacy row violates the new NOT NULL constraint. Reopening must still see the original table.
    let uri = format!(
        "file:migration-{}?mode=memory&cache=shared",
        std::process::id()
    );
    let witness = Connection::open(&uri).unwrap();
    witness
        .execute_batch(
            "CREATE TABLE oauth(binding TEXT PRIMARY KEY,tokens TEXT,owner TEXT UNIQUE);
        INSERT INTO oauth VALUES('b',NULL,'owner');",
        )
        .unwrap();
    assert!(App::<Stub>::new(Connection::open(&uri).unwrap()).is_err());
    let count: i64 = witness
        .query_row("SELECT count(*) FROM oauth", [], |r| r.get(0))
        .unwrap();
    assert_eq!(count, 1);
}
