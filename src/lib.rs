use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, Path, Query, State},
    http::{StatusCode, header},
    middleware,
    routing::{get, post},
};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{collections::HashMap, sync::Arc, time::Duration};
use tokio::sync::Mutex;
pub mod mail;
pub mod notify;

pub type Result<T> = std::result::Result<T, StatusCode>;
const INTERNAL: StatusCode = StatusCode::INTERNAL_SERVER_ERROR;
const BAD: StatusCode = StatusCode::BAD_REQUEST;

#[derive(Clone, Copy, Serialize, Deserialize)]
pub struct Features {
    pub history: bool,
    pub progress: bool,
    pub favourites: bool,
    pub ratings: bool,
}
impl Features {
    fn events(self) -> Vec<&'static str> {
        let mut names = vec![];
        if self.history {
            names.extend(["played", "unplayed"]);
        }
        if self.progress {
            names.push("pause");
        }
        if self.history || self.progress {
            names.push("stop");
        }
        if self.favourites {
            names.extend(["watchlisted", "unwatchlisted"]);
        }
        if self.ratings {
            names.extend(["rated", "unrated"]);
        }
        names
    }
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Event {
    pub id: String,
    pub event: String,
    pub at: i64,
    pub meta_id: String,
    pub video_id: Option<String>,
    pub season: Option<u32>,
    pub episode: Option<u32>,
    pub rating: Option<f64>,
    pub ids: Option<Value>,
    pub position_ms: Option<u64>,
    pub duration_ms: Option<u64>,
    #[serde(default)]
    pub played: bool,
}
mod oauth;
pub mod provider;
pub mod web;
#[derive(Default, Serialize, Clone)]
pub struct Snapshot {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub watched: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub watchlist: Option<Vec<Value>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ratings: Option<Vec<Value>>,
    pub items: Vec<Value>,
}
impl Snapshot {
    fn response(mut self, source: &str, _since: Option<&str>) -> Result<Value> {
        self.items
            .sort_by_key(|v| std::cmp::Reverse(v["at"].as_i64()));
        self.items.truncate(500);
        let mut hash = Sha256::new();
        hash.update(source);
        // Resume points change independently and must always be returned.
        serde_json::to_writer(&mut hash, &(&self.watched, &self.watchlist, &self.ratings))
            .map_err(|_| INTERNAL)?;
        let version = format!("{:x}", hash.finalize());
        // Always return the complete blocks: AIOStreams records our version even
        // when its echo window skips a local edit, so honoring `since` here would
        // permanently hide that title until the tracker changes again.
        let mut response = serde_json::to_value(self).map_err(|_| INTERNAL)?;
        response["version"] = json!(version);
        Ok(response)
    }
}
pub trait Tracker: Send + Sync + 'static {
    fn name(&self) -> &str;
    fn features(&self) -> Features;
    fn events(&self) -> Vec<&'static str> {
        self.features().events()
    }
    fn read(&self) -> impl Future<Output = Result<Snapshot>> + Send;
    fn send(&self, kind: &str, event: &Event) -> impl Future<Output = Result<()>> + Send;
}
struct Account<T> {
    tracker: T,
    write_lock: Mutex<()>,
}
pub struct App<T> {
    db: Mutex<Connection>,
    accounts: tokio::sync::RwLock<HashMap<String, Arc<Account<T>>>>,
    notifier: std::sync::RwLock<Option<Arc<notify::Notifier>>>,
}
fn digest(s: &str) -> String {
    format!("{:x}", Sha256::digest(s))
}
impl<T: Tracker> App<T> {
    pub fn new(db: Connection) -> rusqlite::Result<Arc<Self>> {
        let oauth_schema: Option<String> = db
            .query_row(
                "SELECT sql FROM sqlite_master WHERE type='table' AND name='oauth'",
                [],
                |r| r.get(0),
            )
            .ok();
        match oauth_schema.as_deref() {
            Some(sql) if sql.to_ascii_uppercase().contains("UNIQUE") => {
                db.execute_batch(
                    "DROP TRIGGER IF EXISTS remove_oauth;
                    ALTER TABLE oauth RENAME TO oauth_legacy;
                    CREATE TABLE oauth(binding TEXT PRIMARY KEY, tokens TEXT NOT NULL, owner TEXT NOT NULL);
                    INSERT INTO oauth(binding,tokens,owner) SELECT binding,tokens,owner FROM oauth_legacy;
                    DROP TABLE oauth_legacy;",
                )?;
            }
            None => {
                db.execute_batch(
                    "CREATE TABLE oauth(binding TEXT PRIMARY KEY, tokens TEXT NOT NULL, owner TEXT NOT NULL);",
                )?;
            }
            _ => {}
        }
        db.execute_batch(
            "CREATE TABLE IF NOT EXISTS delivered(account TEXT, event TEXT, created INTEGER DEFAULT(unixepoch()), PRIMARY KEY(account,event));
            CREATE INDEX IF NOT EXISTS expiry ON delivered(created);
            CREATE TABLE IF NOT EXISTS users(name TEXT PRIMARY KEY,access TEXT UNIQUE NOT NULL,manifest TEXT UNIQUE NOT NULL,config TEXT);
            CREATE TABLE IF NOT EXISTS connections(access TEXT NOT NULL, service TEXT NOT NULL, config TEXT NOT NULL, binding TEXT NOT NULL UNIQUE, PRIMARY KEY(access,service));
            CREATE TABLE IF NOT EXISTS active_trackers(access TEXT PRIMARY KEY, service TEXT NOT NULL);
            CREATE TABLE IF NOT EXISTS alerts(account TEXT PRIMARY KEY, config TEXT NOT NULL, last_sent INTEGER NOT NULL DEFAULT 0);
            CREATE TRIGGER IF NOT EXISTS remove_connections AFTER DELETE ON users BEGIN
              DELETE FROM oauth WHERE owner=old.access;
              DELETE FROM connections WHERE access=old.access;
              DELETE FROM active_trackers WHERE access=old.access;
            END;",
        )?;
        Ok(Arc::new(Self {
            db: Mutex::new(db),
            accounts: Default::default(),
            notifier: Default::default(),
        }))
    }
    pub async fn install(&self, token: &str, tracker: T) {
        self.accounts.write().await.insert(
            digest(token),
            Arc::new(Account {
                tracker,
                write_lock: Mutex::new(()),
            }),
        );
    }
    async fn account(&self, token: &str) -> Result<Arc<Account<T>>> {
        self.accounts
            .read()
            .await
            .get(&digest(token))
            .cloned()
            .ok_or(StatusCode::NOT_FOUND)
    }
    pub fn notifier(&self) -> Option<Arc<notify::Notifier>> {
        self.notifier.read().ok().and_then(|guard| guard.clone())
    }
    pub fn set_notifier(&self, notifier: Option<Arc<notify::Notifier>>) {
        if let Ok(mut guard) = self.notifier.write() {
            *guard = notifier;
        }
    }
    pub async fn set_alert_settings(
        &self,
        token: &str,
        settings: &notify::NotificationSettings,
    ) -> rusqlite::Result<()> {
        let encoded = serde_json::to_string(settings).map_err(|_| rusqlite::Error::InvalidQuery)?;
        self.db.lock().await.execute(
            "INSERT INTO alerts(account,config) VALUES(?,?) ON CONFLICT(account) DO UPDATE SET config=excluded.config",
            params![digest(token), encoded],
        )?;
        Ok(())
    }
    pub async fn clear_alert_settings(&self, token: &str) -> rusqlite::Result<()> {
        self.db
            .lock()
            .await
            .execute("DELETE FROM alerts WHERE account=?", [digest(token)])?;
        Ok(())
    }
    pub async fn alert_settings(
        &self,
        token: &str,
    ) -> rusqlite::Result<Option<notify::NotificationSettings>> {
        let raw: Option<String> = self
            .db
            .lock()
            .await
            .query_row(
                "SELECT config FROM alerts WHERE account=?",
                [digest(token)],
                |r| r.get(0),
            )
            .optional()?;
        Ok(raw.and_then(|json| serde_json::from_str(&json).ok()))
    }
    pub async fn alert(&self, account_key: &str, subject: &str, detail: &str) {
        let notifier = self.notifier.read().ok().and_then(|guard| guard.clone());
        let Some(notifier) = notifier else { return };
        let settings = {
            let db = self.db.lock().await;
            let row: Option<(String, i64)> = match db
                .query_row(
                    "SELECT config,last_sent FROM alerts WHERE account=?",
                    [account_key],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()
            {
                Ok(row) => row,
                Err(_) => return,
            };
            let Some((raw, last_sent)) = row else { return };
            let Ok(settings) = serde_json::from_str::<notify::NotificationSettings>(&raw) else {
                return;
            };
            if !settings.enabled() {
                return;
            }
            let now: i64 = db
                .query_row("SELECT unixepoch()", [], |r| r.get(0))
                .unwrap_or(0);
            if now.saturating_sub(last_sent) < 300 {
                return;
            }
            if db
                .execute(
                    "UPDATE alerts SET last_sent=? WHERE account=?",
                    params![now, account_key],
                )
                .is_err()
            {
                return;
            }
            settings
        };
        let subject = subject.to_owned();
        let detail = detail.to_owned();
        tokio::spawn(async move {
            for (channel, result) in notifier.send(&settings, &subject, &detail).await {
                if let Err(error) = result {
                    eprintln!("notification {channel} failed: {error}");
                }
            }
        });
    }
    pub fn router(self: Arc<Self>) -> Router {
        Router::new()
            .route("/{token}/manifest.json", get(manifest::<T>))
            .route("/{token}/watch_state/pull.json", get(pull::<T>))
            .route("/{token}/watch_state/push/{kind}/{file}", post(push::<T>))
            .layer(DefaultBodyLimit::max(32768))
            .layer(middleware::map_response(
                |mut res: axum::response::Response| async move {
                    res.headers_mut().insert(
                        header::CACHE_CONTROL,
                        header::HeaderValue::from_static("private, no-store"),
                    );
                    res
                },
            ))
            .with_state(self)
    }
}
async fn manifest<T: Tracker>(
    State(app): State<Arc<App<T>>>,
    Path(token): Path<String>,
) -> Result<Json<Value>> {
    let account = app.account(&token).await?;
    let f = account.tracker.features();
    Ok(Json(json!({
        "id":format!("org.aiotracker.{}",account.tracker.name()),
        "name":"AIOTracker", "version":env!("CARGO_PKG_VERSION"),
        "types":["movie","series"], "catalogs":[],
        "resources":[{"name":"watch_state","types":["movie","series"],"idPrefixes":["tt","tmdb:","tvdb:"]}],
        "watchState":{
            "version":2, "push":{"events":account.tracker.events(),"bulk":false},
            "pull":{"items":f.progress||f.history,"watched":f.history,"watchlist":f.favourites,"ratings":f.ratings,"ttlSeconds":300}
        }
    })))
}
#[derive(Deserialize)]
struct Since {
    since: Option<String>,
}
async fn pull<T: Tracker>(
    State(app): State<Arc<App<T>>>,
    Path(token): Path<String>,
    Query(q): Query<Since>,
) -> Result<Json<Value>> {
    let account = app.account(&token).await?;
    let t = &account.tracker;
    let snapshot = match t.read().await {
        Ok(snapshot) => snapshot,
        Err(error) => {
            app.alert(
                &digest(&token),
                "AIOTracker: error leyendo el historial",
                &format!("{} devolvio HTTP {}", t.name(), error.as_u16()),
            )
            .await;
            return Err(error);
        }
    };
    Ok(Json(snapshot.response(t.name(), q.since.as_deref())?))
}
async fn push<T: Tracker>(
    State(app): State<Arc<App<T>>>,
    Path((token, kind, file)): Path<(String, String, String)>,
    Json(e): Json<Event>,
) -> Result<StatusCode> {
    let account = app.account(&token).await?;
    let tracker = &account.tracker;
    let f = tracker.features();
    if !matches!(kind.as_str(), "movie" | "series")
        || e.id.is_empty()
        || e.meta_id.is_empty()
        || file.strip_suffix(".json") != Some(e.video_id.as_ref().unwrap_or(&e.meta_id))
        || !tracker.events().contains(&e.event.as_str())
        || (e.event == "rated" && !e.rating.is_some_and(|v| (0.0..=10.0).contains(&v)))
    {
        return Err(BAD);
    }
    if matches!(e.event.as_str(), "pause" | "stop") {
        let finished = e.event == "stop" && e.played;
        if (finished && !f.history)
            || (!finished
                && (!f.progress
                    || e.duration_ms.unwrap_or_default() == 0
                    || e.position_ms.is_none()))
        {
            return Ok(StatusCode::NO_CONTENT);
        }
    }
    let key = digest(&token);
    // Serialize only writes for this account; never hold SQLite during network I/O.
    let _guard = account.write_lock.lock().await;
    let seen: bool = app
        .db
        .lock()
        .await
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM delivered WHERE account=? AND event=?)",
            params![key, e.id],
            |r| r.get(0),
        )
        .map_err(|_| INTERNAL)?;
    if !seen {
        match tokio::time::timeout(Duration::from_secs(13), tracker.send(&kind, &e)).await {
            Ok(Ok(())) => {}
            Ok(Err(status)) => {
                eprintln!(
                    "watch_state push {}/{} failed: {}",
                    tracker.name(),
                    e.event,
                    status.as_u16()
                );
                app.alert(
                    &key,
                    "AIOTracker: error enviando evento",
                    &format!(
                        "{}/{} devolvio HTTP {}",
                        tracker.name(),
                        e.event,
                        status.as_u16()
                    ),
                )
                .await;
                return Err(status);
            }
            Err(_) => {
                eprintln!(
                    "watch_state push {}/{} failed: timeout",
                    tracker.name(),
                    e.event
                );
                app.alert(
                    &key,
                    "AIOTracker: error enviando evento",
                    &format!("{}/{} supero el tiempo de espera", tracker.name(), e.event),
                )
                .await;
                return Err(StatusCode::GATEWAY_TIMEOUT);
            }
        }
        let db = app.db.lock().await;
        db.execute(
            "INSERT INTO delivered(account,event) VALUES(?,?)",
            params![key, e.id],
        )
        .map_err(|_| INTERNAL)?;
        db.execute("DELETE FROM delivered WHERE created<unixepoch()-604800", [])
            .map_err(|_| INTERNAL)?;
    }
    Ok(StatusCode::NO_CONTENT)
}
