use aiotracker::*;
use reqwest::{Client, StatusCode};
use serde_json::{Value, json};
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};
struct Fake(Arc<AtomicUsize>);
impl Tracker for Fake {
    fn name(&self) -> &str {
        "test"
    }
    fn features(&self) -> Features {
        Features {
            history: true,
            progress: true,
            favourites: true,
            ratings: false,
        }
    }
    async fn read(&self) -> Result<Snapshot> {
        Ok(Snapshot {
            watched: Some(json!({"movies":["tt1"],"episodes":[]})),
            watchlist: Some(vec![json!({"type":"movie","metaId":"tt1"})]),
            items: vec![json!({"type":"movie","metaId":"tt2","progressPercent":25})],
            ratings: None,
        })
    }
    async fn send(&self, _: &str, _: &Event) -> Result<()> {
        if self.0.fetch_add(1, Ordering::SeqCst) == 0 {
            Err(StatusCode::BAD_GATEWAY)
        } else {
            Ok(())
        }
    }
}
#[tokio::test]
async fn protected_manifest_retry_and_version_gate() {
    let calls = Arc::new(AtomicUsize::new(0));
    let app = App::new(rusqlite::Connection::open_in_memory().unwrap()).unwrap();
    app.install("secret", Fake(calls.clone())).await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app.router()).await.unwrap() });
    let http = Client::new();
    for path in ["manifest.json", "watch_state/pull.json"] {
        assert_eq!(
            http.get(format!("{url}/bad/{path}"))
                .send()
                .await
                .unwrap()
                .status(),
            404
        );
    }
    let base = format!("{url}/secret");
    let manifest = http
        .get(format!("{base}/manifest.json"))
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(manifest["watchState"]["version"], 2);
    assert_eq!(manifest["resources"][0]["name"], "watch_state");
    let push = || {
        http.post(format!("{base}/watch_state/push/movie/tt1.json"))
            .json(&json!({"id":"a","at":123,"event":"played","metaId":"tt1","videoId":"tt1"}))
            .send()
    };
    assert_eq!(push().await.unwrap().status(), 502);
    let (a, b) = tokio::join!(push(), push());
    assert_eq!(a.unwrap().status(), 204);
    assert_eq!(b.unwrap().status(), 204);
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    let pull = format!("{base}/watch_state/pull.json");
    let data = http
        .get(&pull)
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(data["watchlist"][0]["metaId"], "tt1");
    assert_eq!(data["watched"]["movies"][0], "tt1");
    let cached = http
        .get(&pull)
        .query(&[("since", data["version"].as_str().unwrap())])
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(cached["version"], data["version"]);
    assert_eq!(cached["watched"]["movies"][0], "tt1");
    assert_eq!(cached["watchlist"][0]["metaId"], "tt1");
    assert_eq!(cached["items"], data["items"]);
    let health = http.get(format!("{url}/healthz")).send().await.unwrap();
    assert_eq!(health.status(), 200);
    let health: Value = health.json().await.unwrap();
    assert_eq!(health["status"], "ok");
    assert_eq!(health["sqlite"], "ok");
    assert_eq!(health["version"], env!("CARGO_PKG_VERSION"));
    assert!(
        health["sqlite_version"]
            .as_str()
            .is_some_and(|v| !v.is_empty())
    );
}
