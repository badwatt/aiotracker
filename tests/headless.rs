use serde_json::{Value, json};
use std::{
    io::{BufRead, BufReader},
    process::{Command, Stdio},
};
const KEY: &str = "0123456789abcdef0123456789abcdef";
fn command() -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_aiotracker"));
    cmd.env_clear()
        .envs(std::env::vars_os().filter(|(k, _)| k == "LLVM_PROFILE_FILE"))
        .env("DATABASE_PATH", ":memory:")
        .env("LISTEN_ADDR", "127.0.0.1:0")
        .env("PRIMARY_TRACKER", "mdblist")
        .env("MDBLIST_API_KEY", "fake")
        .env("MANIFEST_TOKEN", KEY)
        .stdout(Stdio::piped());
    cmd
}

fn start(cmd: &mut Command) -> (std::process::Child, String) {
    let mut child = cmd.spawn().unwrap();
    let line = BufReader::new(child.stdout.take().unwrap())
        .lines()
        .next()
        .expect("server failed to start")
        .unwrap();
    let base = format!("http://{}", line.split_whitespace().last().unwrap());
    (child, base)
}

fn stop(mut child: std::process::Child) {
    #[cfg(unix)]
    {
        assert!(
            Command::new("kill")
                .args(["-TERM", &child.id().to_string()])
                .status()
                .unwrap()
                .success()
        );
        assert!(child.wait().unwrap().success());
    }
    #[cfg(not(unix))]
    {
        child.kill().unwrap();
        child.wait().unwrap();
    }
}

#[test]
fn invalid_configuration_fails_before_listening() {
    for (name, value, reason) in [
        ("WEB_UI_ENABLED", "yes", "WEB_UI_ENABLED"),
        ("MANIFEST_TOKEN", "short", "MANIFEST_TOKEN"),
        (
            "MANIFEST_TOKEN",
            "0123456789abcdef0123456789abcdef/",
            "MANIFEST_TOKEN",
        ),
        ("PRIMARY_TRACKER", "other", "unknown provider"),
        ("SYNC_HISTORY", "sometimes", "SYNC_HISTORY"),
        ("MDBLIST_API_KEY", "", "missing token"),
        ("MDBLIST_REFRESH_TOKEN", "test", "OAuth requires client ID"),
        ("NTFY_TOPIC", "a/b", "invalid ntfy topic"),
        (
            "NOTIFY_WEBHOOK",
            "ftp://invalid.local/x",
            "invalid webhook URL",
        ),
        ("NOTIFY_EMAIL", "test@example.org", "requires SMTP_HOST"),
        (
            "NOTIFY_MIN_INTERVAL_SECS",
            "abc",
            "NOTIFY_MIN_INTERVAL_SECS",
        ),
        ("NOTIFY_PULL", "sometimes", "NOTIFY_PULL"),
    ] {
        let out = command().env(name, value).output().unwrap();
        assert!(!out.status.success());
        assert!(
            String::from_utf8_lossy(&out.stderr).contains(reason),
            "{name}"
        );
    }
}

#[tokio::test]
async fn oauth_smtp_and_notification_configuration_survive_restart_and_disable() {
    let path = std::env::temp_dir().join(format!("aiotracker-test-{}.sqlite", std::process::id()));
    std::fs::File::create_new(&path).unwrap();
    let mut cmd = command();
    cmd.env("DATABASE_PATH", &path)
        .env("PRIMARY_TRACKER", "simkl")
        .env("SIMKL_CLIENT_ID", "test")
        .env("SIMKL_REFRESH_TOKEN", "refresh");
    for port in ["465", "587"] {
        let (child, base) = start(
            cmd.env("SMTP_HOST", "smtp.example.org")
                .env("SMTP_FROM", "a@example.org")
                .env("SMTP_PORT", port)
                .env("SMTP_USERNAME", "test")
                .env("SMTP_PASSWORD", "test")
                .env("NOTIFY_EMAIL", "test@example.org")
                .env("NTFY_TOPIC", "topic")
                .env("NOTIFY_MIN_INTERVAL_SECS", "60")
                .env("NOTIFY_PULL", "false"),
        );
        let res = reqwest::get(format!("{base}/{KEY}/manifest.json"))
            .await
            .unwrap();
        assert_eq!(res.status(), 200);
        stop(child);
        let db = rusqlite::Connection::open(&path).unwrap();
        let raw: String = db
            .query_row("SELECT config FROM alerts", [], |row| row.get(0))
            .unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&raw).unwrap()["ntfy_url"],
            "https://ntfy.sh"
        );
        let stored: Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(stored["min_interval_secs"], 60);
        assert_eq!(stored["notify_pull"], false);
    }
    let (child, base) = start(
        cmd.env_remove("NOTIFY_EMAIL")
            .env_remove("NTFY_TOPIC")
            .env_remove("SMTP_USERNAME")
            .env_remove("SMTP_PORT"),
    );
    assert_eq!(
        reqwest::get(format!("{base}/{KEY}/manifest.json"))
            .await
            .unwrap()
            .status(),
        200
    );
    stop(child);
    let db = rusqlite::Connection::open(&path).unwrap();
    let remaining: i64 = db
        .query_row("SELECT count(*) FROM alerts", [], |row| row.get(0))
        .unwrap();
    drop(db);
    std::fs::remove_file(path).unwrap();
    assert_eq!(remaining, 0, "old destinations must stop receiving alerts");
}

#[tokio::test]
async fn web_mode_starts_without_headless_settings() {
    let (child, base) = start(
        command()
            .env("WEB_UI_ENABLED", "true")
            .env("PUBLIC_URL", "http://127.0.0.1:8080")
            .env("ADMIN_EMAIL", "test@example.org")
            .env("TRAKT_CLIENT_ID", "test")
            .env("ADMIN_PASSWORD", "test account password for localhost")
            .env_remove("PRIMARY_TRACKER")
            .env_remove("MANIFEST_TOKEN"),
    );
    assert_eq!(
        reqwest::get(format!("{base}/login"))
            .await
            .unwrap()
            .status(),
        200
    );
    let health = reqwest::get(format!("{base}/healthz")).await.unwrap();
    assert_eq!(health.status(), 200);
    assert_eq!(health.json::<Value>().await.unwrap()["sqlite"], "ok");
    stop(child);
}

#[tokio::test]
async fn only_addon_routes_exist() {
    let key = KEY;
    let (child, base) = start(
        command()
            .env("WEB_UI_ENABLED", "false")
            .env("REGISTRATION_ENABLED", "true")
            .env("SYNC_RATINGS", "false"),
    );
    let client = reqwest::Client::new();
    for route in [
        "",
        "login",
        "register",
        "admin",
        "notifications",
        "sync",
        "select",
        "replicas",
        "replicas/preview",
        "configure",
        "users",
        "oauth/start",
        "oauth/callback/trakt",
        "login/totp",
        "totp",
        "sessions/revoke",
        "unlink",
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
    stop(child);
}
