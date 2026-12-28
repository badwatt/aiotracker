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
async fn stale_events_cannot_undo_newer_edits_across_retries() {
    let (app, probe) = setup().await;
    for (id, event, at, episode, calls) in [
        ("a", "unwatchlisted", 200, 1, 1),
        ("b", "watchlisted", 100, 2, 1), // same show
        ("c", "rated", 100, 1, 2),
        ("d", "unrated", 99, 1, 2),
        ("e", "unrated", 99, 2, 3),
        ("f", "played", 90, 1, 4),
        ("g", "unplayed", 89, 1, 4),
        ("h", "pause", 88, 1, 4),
        ("i", "pause", 91, 1, 5),
        ("j", "unplayed", 90, 1, 6), // equal timestamps retain arrival order
        ("k", "watchlisted", 201, 1, 7),
    ] {
        let event = serde_json::from_value(json!({"id":id,"event":event,"at":at,"metaId":"tt1",
            "season":1,"episode":episode,"rating":8,"positionMs":5,"durationMs":10}))
        .unwrap();
        let result = push(
            State(app.clone()),
            Path(("key".into(), "series".into(), "tt1.json".into())),
            Json(event),
        )
        .await;
        assert_eq!(result, Ok(StatusCode::NO_CONTENT));
        assert_eq!(probe.calls.load(Ordering::SeqCst), calls, "event {id}");
    }
}

#[tokio::test]
async fn clocks_survive_reopening_the_database_without_trusting_future_timestamps() {
    let (app, probe) = setup().await;
    deliver(app.clone(), "new", "unplayed").await.unwrap();
    let db = Arc::try_unwrap(app).ok().unwrap().db.into_inner();
    let app = App::new(db).unwrap();
    app.install("key", Stub(probe.clone())).await;
    for (id, at, expected) in [("late", 122, 1), ("future", i64::MAX, 2), ("valid", 124, 3)] {
        let event =
            serde_json::from_value(json!({"id":id,"event":"played","at":at,"metaId":"tt1"}))
                .unwrap();
        push(
            State(app.clone()),
            Path(("key".into(), "movie".into(), "tt1.json".into())),
            Json(event),
        )
        .await
        .unwrap();
        assert_eq!(probe.calls.load(Ordering::SeqCst), expected);
    }
}

#[tokio::test]
async fn clock_and_receipt_commit_together() {
    let (app, probe) = setup().await;
    app.db.lock().await.execute_batch("CREATE TRIGGER fail_clock BEFORE INSERT ON event_clock BEGIN SELECT RAISE(ABORT,'busy'); END;").unwrap();
    assert_eq!(deliver(app.clone(), "a", "played").await, Err(INTERNAL));
    app.db
        .lock()
        .await
        .execute_batch("DROP TRIGGER fail_clock")
        .unwrap();
    deliver(app, "a", "played").await.unwrap();
    assert_eq!(probe.calls.load(Ordering::SeqCst), 2);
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

#[tokio::test(start_paused = true)]
async fn sync_status_and_activity_are_recorded_without_private_data() {
    let (app, _) = setup().await;
    let key = digest("key");
    deliver(app.clone(), "event", "played").await.unwrap();
    {
        let db = app.db.lock().await;
        let (kind, push, aio): (String, i64, i64) = db
            .query_row(
                "SELECT last_aio_kind,last_push,last_aio_request FROM sync_status WHERE account=?",
                [&key],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!(kind, "push");
        assert!(push > 0 && aio > 0);
        let detail: String = db
            .query_row(
                "SELECT detail FROM activity WHERE account=? ORDER BY id DESC LIMIT 1",
                [&key],
                |r| r.get(0),
            )
            .unwrap();
        assert!(detail.contains("evento enviado") && !detail.contains("tt1"));
    }
    let _ = manifest(State(app.clone()), Path("key".into()))
        .await
        .unwrap();
    assert_eq!(
        app.db
            .lock()
            .await
            .query_row(
                "SELECT last_aio_kind FROM sync_status WHERE account=?",
                [&key],
                |r| r.get::<_, String>(0)
            )
            .unwrap(),
        "manifest"
    );
    let read = tokio::time::timeout(
        Duration::from_secs(20),
        pull(
            State(app.clone()),
            Path("key".into()),
            Query(Since { since: None }),
        ),
    )
    .await;
    assert!(matches!(read, Ok(Err(StatusCode::GATEWAY_TIMEOUT))));
    {
        let db = app.db.lock().await;
        let (kind, detail): (String, String) = db
            .query_row(
                "SELECT last_error_kind,last_error_detail FROM sync_status WHERE account=?",
                [&key],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(kind, "pull");
        assert_eq!(
            detail,
            "stub: AIOTracker agotó el plazo de lectura de 18 s (HTTP 504)"
        );
    }
}

#[tokio::test]
async fn activity_history_is_bounded_and_expires() {
    let (app, _) = setup().await;
    let key = digest("key");
    for i in 0..205 {
        app.record_activity(&key, "push", &format!("bulk-{i}"))
            .await;
    }
    let db = app.db.lock().await;
    let count: i64 = db
        .query_row(
            "SELECT COUNT(*) FROM activity WHERE account=?",
            [&key],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(count, 200);
    let oldest: String = db
        .query_row(
            "SELECT detail FROM activity WHERE account=? ORDER BY id ASC LIMIT 1",
            [&key],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(oldest, "bulk-5");
    db.execute("INSERT INTO activity(account,kind,detail,created) VALUES(?,'old','expired',unixepoch()-2592001)", [&key])
        .unwrap();
    drop(db);
    app.record_activity(&key, "pull", "fresh").await;
    let db = app.db.lock().await;
    let expired: i64 = db
        .query_row(
            "SELECT COUNT(*) FROM activity WHERE detail='expired'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(expired, 0);
}

async fn notification_stub() -> (String, Arc<tokio::sync::Mutex<Vec<String>>>) {
    let hits = Arc::new(tokio::sync::Mutex::new(Vec::new()));
    let log = hits.clone();
    let router = axum::Router::new().route(
        "/topic",
        axum::routing::post(move |body: String| {
            let log = log.clone();
            async move {
                log.lock().await.push(body);
                StatusCode::OK
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    (base, hits)
}

async fn wait_hits(hits: &Arc<tokio::sync::Mutex<Vec<String>>>, count: usize) {
    for _ in 0..100 {
        if hits.lock().await.len() >= count {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!(
        "expected at least {count} notification hits, got {}",
        hits.lock().await.len()
    );
}

#[tokio::test]
async fn connection_health_alerts_once_and_reports_recovery() {
    let app = App::<Stub>::new(Connection::open_in_memory().unwrap()).unwrap();
    app.db
        .lock()
        .await
        .execute(
            "INSERT INTO users(name,access,manifest) VALUES('u','a','key')",
            [],
        )
        .unwrap();
    let (base, hits) = notification_stub().await;
    let settings = notify::NotificationSettings {
        ntfy_url: base,
        ntfy_topic: "topic".into(),
        ntfy_enabled: true,
        ..Default::default()
    };
    app.set_alert_settings("key", &settings).await.unwrap();
    app.set_notifier(Some(Arc::new(notify::Notifier::new(None))));
    app.mark_token_health("key", "trakt", "needs_reauth", "HTTP 401")
        .await;
    wait_hits(&hits, 1).await;
    assert!(hits.lock().await[0].contains("trakt: HTTP 401"));
    app.mark_token_health("key", "trakt", "needs_reauth", "HTTP 401")
        .await;
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert_eq!(hits.lock().await.len(), 1);
    app.mark_token_health("key", "trakt", "ok", "").await;
    wait_hits(&hits, 2).await;
    assert!(hits.lock().await[1].contains("vuelve a funcionar"));
    let state: String = app
        .db
        .lock()
        .await
        .query_row(
            "SELECT state FROM connection_health WHERE access='a' AND service='trakt'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(state, "ok");
}

#[tokio::test]
async fn alert_types_and_configurable_interval_filter_notifications() {
    let (base, hits) = notification_stub().await;
    let app = App::<Stub>::new(Connection::open_in_memory().unwrap()).unwrap();
    let settings = notify::NotificationSettings {
        ntfy_url: base,
        ntfy_topic: "topic".into(),
        ntfy_enabled: true,
        notify_pull: false,
        notify_push: true,
        notify_auth: true,
        min_interval_secs: 30,
        ..Default::default()
    };
    app.set_alert_settings("key", &settings).await.unwrap();
    app.set_notifier(Some(Arc::new(notify::Notifier::new(None))));
    let key = digest("key");
    app.alert_for(&key, "pull", "S", "D").await;
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert_eq!(hits.lock().await.len(), 0);
    app.alert_for(&key, "push", "S", "D").await;
    wait_hits(&hits, 1).await;
    app.alert_for(&key, "push", "S", "D").await;
    tokio::time::sleep(Duration::from_millis(60)).await;
    assert_eq!(hits.lock().await.len(), 1);
    app.db
        .lock()
        .await
        .execute("UPDATE alerts SET last_sent=unixepoch()-31", [])
        .unwrap();
    app.alert_for(&key, "auth", "S", "D").await;
    wait_hits(&hits, 2).await;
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
