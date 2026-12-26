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
#[cfg(test)]
mod tests;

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
#[derive(Serialize)]
struct PullResponse {
    version: String,
    #[serde(flatten)]
    snapshot: Snapshot,
}
impl Snapshot {
    fn response(mut self, source: &str, _since: Option<&str>) -> Result<PullResponse> {
        // Keep the latest play or resume point per video. Ties prefer playback
        // (loaded first); duplicates must not consume the 500-item budget.
        self.items
            .sort_by_cached_key(|v| std::cmp::Reverse(v["at"].as_i64()));
        let mut seen = std::collections::HashSet::new();
        self.items = self
            .items
            .into_iter()
            .filter(|item| {
                item["videoId"]
                    .as_str()
                    .is_none_or(|id| seen.insert(id.to_owned()))
            })
            .take(500)
            .collect();
        let mut hash = Sha256::new();
        hash.update(source);
        // Resume points change independently and must always be returned.
        serde_json::to_writer(&mut hash, &(&self.watched, &self.watchlist, &self.ratings))
            .map_err(|_| INTERNAL)?;
        let version = format!("{:x}", hash.finalize());
        // Always return the complete blocks: AIOStreams records our version even
        // when its echo window skips a local edit, so honoring `since` here would
        // permanently hide that title until the tracker changes again.
        Ok(PullResponse {
            version,
            snapshot: self,
        })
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
    write_lock: Arc<Mutex<()>>,
}
type Accounts<T> = HashMap<String, Arc<Account<T>>>;

fn replace_tracker<T>(accounts: &mut Accounts<T>, key: String, tracker: T) {
    // The delivery key is the manifest, not the current OAuth connection.
    let write_lock = accounts
        .get(&key)
        .map(|a| a.write_lock.clone())
        .unwrap_or_default();
    accounts.insert(
        key,
        Arc::new(Account {
            tracker,
            write_lock,
        }),
    );
}
pub struct App<T> {
    db: Mutex<Connection>,
    accounts: tokio::sync::RwLock<Accounts<T>>,
    notifier: std::sync::RwLock<Option<Arc<notify::Notifier>>>,
}
fn digest(s: &str) -> String {
    format!("{:x}", Sha256::digest(s))
}
impl<T: Tracker> App<T> {
    pub fn new(mut db: Connection) -> rusqlite::Result<Arc<Self>> {
        let tx = db.transaction()?;
        let oauth_schema: Option<String> = tx
            .query_row(
                "SELECT sql FROM sqlite_master WHERE type='table' AND name='oauth'",
                [],
                |r| r.get(0),
            )
            .optional()?;
        match oauth_schema.as_deref() {
            Some(sql) if sql.to_ascii_uppercase().contains("UNIQUE") => {
                tx.execute_batch(
                    "DROP TRIGGER IF EXISTS remove_oauth;
                    ALTER TABLE oauth RENAME TO oauth_legacy;
                    CREATE TABLE oauth(binding TEXT PRIMARY KEY, tokens TEXT NOT NULL, owner TEXT NOT NULL);
                    INSERT INTO oauth(binding,tokens,owner) SELECT binding,tokens,owner FROM oauth_legacy;
                    DROP TABLE oauth_legacy;",
                )?;
            }
            None => {
                tx.execute_batch(
                    "CREATE TABLE oauth(binding TEXT PRIMARY KEY, tokens TEXT NOT NULL, owner TEXT NOT NULL);",
                )?;
            }
            _ => {}
        }
        tx.execute_batch(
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
        tx.commit()?;
        Ok(Arc::new(Self {
            db: Mutex::new(db),
            accounts: Default::default(),
            notifier: Default::default(),
        }))
    }
    pub async fn install(&self, token: &str, tracker: T) {
        replace_tracker(&mut *self.accounts.write().await, digest(token), tracker);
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
        let Some(notifier) = self.notifier() else {
            return;
        };
        let settings = {
            let db = self.db.lock().await;
            let Ok(raw) = db.query_row(
                "SELECT config FROM alerts WHERE account=? AND (last_sent<=unixepoch()-300 OR last_sent>unixepoch())",
                [account_key],
                |r| r.get::<_, String>(0),
            ) else { return };
            let Ok(settings) = serde_json::from_str::<notify::NotificationSettings>(&raw) else {
                return;
            };
            if !settings.enabled() || settings.validate().is_err() {
                return;
            }
            // Atomically claim this window only for the configuration we validated.
            if !matches!(
                db.execute(
                    "UPDATE alerts SET last_sent=unixepoch() WHERE account=? AND config=?
                 AND (last_sent<=unixepoch()-300 OR last_sent>unixepoch())",
                    params![account_key, raw],
                ),
                Ok(1)
            ) {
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
) -> Result<Json<PullResponse>> {
    let account = app.account(&token).await?;
    let t = &account.tracker;
    // Leave time for serialization before AIOStreams' 20s pull deadline.
    let read = tokio::time::timeout(Duration::from_secs(18), t.read())
        .await
        .unwrap_or(Err(StatusCode::GATEWAY_TIMEOUT));
    let snapshot = match read {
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
    let deadline = tokio::time::Instant::now() + Duration::from_secs(13);
    let guard = tokio::time::timeout_at(deadline, account.write_lock.clone().lock_owned())
        .await
        .map_err(|_| StatusCode::GATEWAY_TIMEOUT)?;
    // A queued request must not use a revoked or superseded connection.
    if !Arc::ptr_eq(&account, &app.account(&token).await?) {
        return Err(StatusCode::SERVICE_UNAVAILABLE);
    }
    let seen: bool = app.db.lock().await.query_row(
        "SELECT EXISTS(SELECT 1 FROM delivered WHERE account=? AND event=? AND created>=unixepoch()-604800)",
        params![key, e.id], |r| r.get(0),
    ).map_err(|_| INTERNAL)?;
    if seen {
        return Ok(StatusCode::NO_CONTENT);
    }

    // Only dispatched writes outlive a disconnected caller. Keep the lock until
    // the receipt is durable so a retry cannot race an accepted remote write.
    tokio::spawn(async move {
        let _guard = guard;
        let tracker = &account.tracker;
        let result = tokio::time::timeout_at(deadline, tracker.send(&kind, &e))
            .await
            .unwrap_or(Err(StatusCode::GATEWAY_TIMEOUT));
        if let Err(status) = result {
            let detail = format!(
                "{}/{} devolvio HTTP {}",
                tracker.name(),
                e.event,
                status.as_u16()
            );
            eprintln!("watch_state push {detail}");
            app.alert(&key, "AIOTracker: error enviando evento", &detail)
                .await;
            return Err(status);
        }
        let db = app.db.lock().await;
        db.execute(
            "INSERT INTO delivered(account,event) VALUES(?,?)
             ON CONFLICT(account,event) DO UPDATE SET created=unixepoch()",
            params![key, e.id],
        )
        .map_err(|_| INTERNAL)?;
        // Maintenance failure must not turn a committed delivery into a retry.
        if db
            .execute("DELETE FROM delivered WHERE created<unixepoch()-604800", [])
            .is_err()
        {
            eprintln!("delivery receipt cleanup failed");
        }
        Ok(StatusCode::NO_CONTENT)
    })
    .await
    .map_err(|_| INTERNAL)?
}
