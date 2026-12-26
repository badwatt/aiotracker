use aiotracker::{App, Event, Features, Result, Snapshot, Tracker};
use serde_json::{Value, json};
use std::time::Instant;

struct Library(Snapshot);
impl Tracker for Library {
    fn name(&self) -> &str {
        "library"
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
        Ok(self.0.clone())
    }
    async fn send(&self, _: &str, _: &Event) -> Result<()> {
        unreachable!()
    }
}

// Run with cargo test --release --test large_pull -- --nocapture. No timing threshold in CI.
#[tokio::test]
async fn large_library_keeps_full_blocks_and_only_the_latest_resume_points() {
    let mut snapshot = Snapshot {
        watched: Some(json!({"movies":[],"episodes":[]})),
        ratings: Some(Vec::new()),
        watchlist: Some(Vec::new()),
        items: Vec::new(),
    };
    for i in 0..10_000 {
        let id = format!("tt{i:07}");
        snapshot.watched.as_mut().unwrap()["movies"]
            .as_array_mut()
            .unwrap()
            .push(json!(id));
        snapshot
            .ratings
            .as_mut()
            .unwrap()
            .push(json!({"metaId":id,"rating":8,"type":"movie"}));
        snapshot
            .watchlist
            .as_mut()
            .unwrap()
            .push(json!({"metaId":id,"type":"movie"}));
        snapshot
            .items
            .push(json!({"videoId":id,"at":(i*7919)%10000,"type":"movie","played":true}));
    }
    let app = App::new(rusqlite::Connection::open_in_memory().unwrap()).unwrap();
    app.install("key", Library(snapshot)).await;
    let socket = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!(
        "http://{}/key/watch_state/pull.json",
        socket.local_addr().unwrap()
    );
    tokio::spawn(async move { axum::serve(socket, app.router()).await.unwrap() });
    let client = reqwest::Client::new();
    let mut durations = Vec::new();
    let mut version = String::new();
    for _ in 0..if cfg!(debug_assertions) { 2 } else { 11 } {
        let start = Instant::now();
        let bytes = client
            .get(&url)
            .query(&[("since", &version)])
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .bytes()
            .await
            .unwrap();
        durations.push(start.elapsed());
        let data: Value = serde_json::from_slice(&bytes).unwrap();
        if version.is_empty() {
            version = data["version"].as_str().unwrap().to_owned();
        }
        assert_eq!(data["version"], version);
        for block in [
            &data["watchlist"],
            &data["ratings"],
            &data["watched"]["movies"],
        ] {
            assert_eq!(block.as_array().unwrap().len(), 10_000);
        }
        let items = data["items"].as_array().unwrap();
        assert_eq!(items.len(), 500);
        for (i, item) in items.iter().enumerate() {
            assert_eq!(item["at"], 9999 - i);
        }
    }
    durations.sort();
    println!(
        "median local HTTP pull: {:?}",
        durations[durations.len() / 2]
    );
}
