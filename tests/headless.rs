use serde_json::{Value, json};
use std::{
    io::{BufRead, BufReader},
    process::{Command, Stdio},
};
#[tokio::test]
async fn only_addon_routes_exist() {
    let key = "a".repeat(48);
    let mut child = Command::new(env!("CARGO_BIN_EXE_aiotracker"))
        .env_clear()
        .envs([
            ("WEB_UI_ENABLED", "false"),
            ("REGISTRATION_ENABLED", "true"),
            ("MANIFEST_TOKEN", &key),
            ("DATABASE_PATH", ":memory:"),
            ("PRIMARY_TRACKER", "mdblist"),
            ("MDBLIST_API_KEY", "fake"),
            ("SYNC_RATINGS", "false"),
            ("LISTEN_ADDR", "127.0.0.1:0"),
        ])
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let line = BufReader::new(child.stdout.take().unwrap())
        .lines()
        .next()
        .unwrap()
        .unwrap();
    let base = format!("http://{}", line.split_whitespace().last().unwrap());
    let client = reqwest::Client::new();
    for route in [
        "",
        "login",
        "register",
        "admin",
        "configure",
        "users",
        "oauth/start",
        "oauth/callback/trakt",
    ] {
        let url = format!("{base}/{route}");
        for req in [client.get(&url), client.post(&url)] {
            assert_eq!(req.send().await.unwrap().status(), 404)
        }
    }
    let m = client
        .get(format!("{base}/{key}/manifest.json"))
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(m["watchState"]["pull"]["ratings"], false);
    assert_eq!(m["watchState"]["pull"]["watchlist"], true);
    let push = client
        .post(format!("{base}/{key}/watch_state/push/movie/tt1.json"))
        .json(&json!({"id":"a","event":"pause","at":123,"metaId":"tt1","positionMs":5}))
        .send()
        .await
        .unwrap();
    assert_eq!(push.status(), 204);
    child.kill().unwrap();
    child.wait().unwrap();
}
