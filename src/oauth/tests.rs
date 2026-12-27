use super::*;
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::sync::Notify;

async fn endpoint(router: Router) -> String {
    let socket = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/", socket.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(socket, router).await.unwrap() });
    url
}

#[tokio::test]
async fn exchange_rejects_malformed_tokens_without_replacing_credentials() {
    let client = Client::new();
    let mut info = ClientInfo::new(Trakt, "id".into(), "http://localhost".into());
    info.secret = "local-only".into();
    for (status, body, expected) in [
        (400, r#"{"error":"invalid_grant"}"#, 401),
        (403, r#"{"message":"access denied"}"#, 401),
        (429, r#"{"error":{"message":"slow down"}}"#, 429),
        (503, "unavailable", 502),
        (200, "not json", 502),
        (200, "{}", 502),
        (200, r#"{"access_token":"access"}"#, 502),
        (
            200,
            r#"{"access_token":"access","refresh_token":"new","expires_in":0}"#,
            502,
        ),
    ] {
        info.test_url = Some(
            endpoint(Router::new().route(
                "/",
                post(move |Json(fields): Json<Value>| async move {
                    assert_eq!(fields["client_secret"], "local-only");
                    (StatusCode::from_u16(status).unwrap(), body)
                }),
            ))
            .await,
        );
        let error = info
            .exchange(&client, Grant::Refresh("previous"))
            .await
            .err()
            .unwrap();
        assert_eq!(error.status.as_u16(), expected);
        assert!(!error.detail.contains("local-only"));
    }
}

#[tokio::test]
async fn disconnect_during_rotation_preserves_the_new_token_and_coalesces_retries() {
    let app = App::new(Connection::open_in_memory().unwrap()).unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let counter = calls.clone();
    let started = Arc::new(Notify::new());
    let signal = started.clone();
    let release = Arc::new(Notify::new());
    let wait = release.clone();
    let router = Router::new().route(
        "/",
        post(move || {
            let n = counter.fetch_add(1, Ordering::Relaxed);
            let wait = wait.clone();
            let signal = signal.clone();
            async move {
                if n > 0 {
                    return Err(StatusCode::UNAUTHORIZED);
                }
                signal.notify_one();
                wait.notified().await;
                Ok(Json(
                    json!({"access_token":"fresh","new_refresh_token":"next","expires_in":7200}),
                ))
            }
        }),
    );
    let mut info = ClientInfo::new(Wetrakr, "id".into(), String::new());
    info.test_url = Some(endpoint(router).await);
    let tokens = Tokens {
        access: "old".into(),
        refresh: "one-use".into(),
        expires: 0,
    };
    app.db
        .lock()
        .await
        .execute(
            "INSERT INTO oauth VALUES('binding',?,'owner')",
            [serde_json::to_string(&tokens).unwrap()],
        )
        .unwrap();
    let session = Arc::new(Session {
        info,
        tokens: Arc::new(Mutex::new(tokens)),
        binding: "binding".into(),
        app: Arc::downgrade(&app),
    });
    let first = session.clone();
    let request = tokio::spawn(async move { first.bearer(&Client::new(), None).await });
    started.notified().await;
    request.abort();
    assert!(request.await.unwrap_err().is_cancelled());
    release.notify_one();
    let client = Client::new();
    let (a, b) = tokio::join!(
        session.bearer(&client, None),
        session.bearer(&client, Some("old"))
    );
    assert_eq!(a.unwrap(), "fresh");
    assert_eq!(b.unwrap(), "fresh");
    assert_eq!(calls.load(Ordering::Relaxed), 1);
    let raw: String = app
        .db
        .lock()
        .await
        .query_row("SELECT tokens FROM oauth", [], |r| r.get(0))
        .unwrap();
    assert_eq!(
        serde_json::from_str::<Tokens>(&raw).unwrap().refresh,
        "next"
    );
}

#[tokio::test]
async fn refresh_failure_marks_connection_health_and_recovery_clears_it() {
    let app = App::new(Connection::open_in_memory().unwrap()).unwrap();
    {
        let db = app.db.lock().await;
        db.execute(
            "INSERT INTO users(name,access,manifest) VALUES('u','a','key')",
            [],
        )
        .unwrap();
        db.execute(
            "INSERT INTO connections(access,service,config,binding) VALUES('a','trakt','{}','binding')",
            [],
        )
        .unwrap();
        db.execute(
            "INSERT INTO oauth VALUES('binding',?,'a')",
            [serde_json::to_string(&Tokens {
                access: "old".into(),
                refresh: "r".into(),
                expires: 0,
            })
            .unwrap()],
        )
        .unwrap();
    }
    let calls = Arc::new(AtomicUsize::new(0));
    let counter = calls.clone();
    let router = Router::new().route(
        "/",
        post(move || {
            let counter = counter.clone();
            async move {
                if counter.fetch_add(1, Ordering::Relaxed) == 0 {
                    Err(StatusCode::BAD_REQUEST)
                } else {
                    Ok(Json(
                        json!({"access_token":"fresh","refresh_token":"next","expires_in":7200}),
                    ))
                }
            }
        }),
    );
    let mut info = ClientInfo::new(Trakt, "id".into(), "http://localhost".into());
    info.test_url = Some(endpoint(router).await);
    let session = Session {
        info,
        tokens: Arc::new(Mutex::new(Tokens {
            access: "old".into(),
            refresh: "r".into(),
            expires: 0,
        })),
        binding: "binding".into(),
        app: Arc::downgrade(&app),
    };
    let client = Client::new();
    assert_eq!(
        session.bearer(&client, None).await.unwrap_err(),
        StatusCode::UNAUTHORIZED
    );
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
    assert_eq!(state, "needs_reauth");
    assert_eq!(session.bearer(&client, None).await.unwrap(), "fresh");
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
