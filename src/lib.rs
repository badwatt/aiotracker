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
#[derive(Clone, Serialize, Deserialize)]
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
impl Event {
    fn field(&self) -> &'static str {
        match self.event.as_str() {
            "watchlisted" | "unwatchlisted" => "favourite",
            "rated" | "unrated" => "rating",
            "pause" => "progress",
            "stop" if !self.played => "progress",
            _ => "history",
        }
    }
    // Favourites are show-wide; ratings and plays can address an episode.
    fn ordering_key(&self, kind: &str) -> (String, &'static str) {
        let field = self.field();
        let target = if kind == "series" && field != "favourite" {
            (self.season, self.episode)
        } else {
            (None, None)
        };
        let key = json!([kind, self.meta_id, target.0, target.1]);
        (digest(&key.to_string()), field)
    }
}
mod oauth;
pub mod provider;
mod replica;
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
    replication: web::replicas::Runtime,
}
fn record_activity_row(
    db: &Connection,
    account_key: &str,
    provider: &str,
    kind: &str,
    detail: &str,
) {
    let _ = db.execute(
        "INSERT INTO activity(account,provider,kind,detail) VALUES(?,?,?,?)",
        params![account_key, provider, kind, detail],
    );
    let _ = db.execute("DELETE FROM activity WHERE created<unixepoch()-2592000", []);
    let _ = db.execute(
            "DELETE FROM activity WHERE account=?1 AND id NOT IN (SELECT id FROM activity WHERE account=?1 ORDER BY id DESC LIMIT 200)",
            [account_key],
        );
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
            CREATE TABLE IF NOT EXISTS event_clock(account TEXT, tracker TEXT, target TEXT, field TEXT, at INTEGER NOT NULL, PRIMARY KEY(account,tracker,target,field)) WITHOUT ROWID;
            CREATE TABLE IF NOT EXISTS users(name TEXT PRIMARY KEY,access TEXT UNIQUE NOT NULL,manifest TEXT UNIQUE NOT NULL,config TEXT);
            CREATE TABLE IF NOT EXISTS connections(access TEXT NOT NULL, service TEXT NOT NULL, config TEXT NOT NULL, binding TEXT NOT NULL UNIQUE, PRIMARY KEY(access,service));
            CREATE TABLE IF NOT EXISTS active_trackers(access TEXT PRIMARY KEY, service TEXT NOT NULL);
            CREATE TABLE IF NOT EXISTS alerts(account TEXT PRIMARY KEY, config TEXT NOT NULL, last_sent INTEGER NOT NULL DEFAULT 0);
            CREATE TABLE IF NOT EXISTS sync_status(account TEXT PRIMARY KEY, last_aio_request INTEGER NOT NULL DEFAULT 0, last_aio_kind TEXT NOT NULL DEFAULT '', last_pull INTEGER NOT NULL DEFAULT 0, last_push INTEGER NOT NULL DEFAULT 0, last_error_at INTEGER NOT NULL DEFAULT 0, last_error_kind TEXT NOT NULL DEFAULT '', last_error_detail TEXT NOT NULL DEFAULT '', tracker TEXT NOT NULL DEFAULT '');
            CREATE TABLE IF NOT EXISTS connection_health(access TEXT NOT NULL, service TEXT NOT NULL, state TEXT NOT NULL DEFAULT 'ok', error TEXT NOT NULL DEFAULT '', updated_at INTEGER NOT NULL DEFAULT 0, PRIMARY KEY(access,service));
            CREATE TABLE IF NOT EXISTS activity(id INTEGER PRIMARY KEY AUTOINCREMENT, account TEXT NOT NULL, kind TEXT NOT NULL, detail TEXT NOT NULL, created INTEGER NOT NULL DEFAULT(unixepoch()));
            CREATE INDEX IF NOT EXISTS activity_account ON activity(account, created DESC);
            CREATE TRIGGER IF NOT EXISTS remove_connection_health AFTER DELETE ON users BEGIN
              DELETE FROM connection_health WHERE access=old.access;
            END;
            CREATE TRIGGER IF NOT EXISTS remove_connections AFTER DELETE ON users BEGIN
              DELETE FROM oauth WHERE owner=old.access;
              DELETE FROM connections WHERE access=old.access;
              DELETE FROM active_trackers WHERE access=old.access;
            END;",
        )?;
        tx.execute_batch(replica::SCHEMA)?;
        if !tx.column_exists(None, "replicas", "since")? {
            tx.execute_batch("ALTER TABLE replicas ADD COLUMN since INTEGER NOT NULL DEFAULT 0;")?;
        }
        if !tx.column_exists(None, "activity", "provider")? {
            tx.execute_batch("ALTER TABLE activity ADD COLUMN provider TEXT NOT NULL DEFAULT '';")?;
            for provider in ["trakt", "wetrakr", "simkl", "mdblist"] {
                tx.execute(
                    "UPDATE activity SET provider=?1 WHERE lower(detail) GLOB ?1||'[: /]*'",
                    [provider],
                )?;
            }
        }
        tx.commit()?;
        Ok(Arc::new(Self {
            replication: Default::default(),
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
        self.alert_for(account_key, "push", subject, detail).await;
    }
    pub async fn alert_for(&self, account_key: &str, kind: &str, subject: &str, detail: &str) {
        self.dispatch_alert(account_key, kind, subject, detail, false)
            .await;
    }
    async fn dispatch_alert(
        &self,
        account_key: &str,
        kind: &str,
        subject: &str,
        detail: &str,
        force: bool,
    ) {
        let Some(notifier) = self.notifier() else {
            return;
        };
        let settings = {
            let db = self.db.lock().await;
            let raw = match db
                .query_row(
                    "SELECT config FROM alerts WHERE account=?",
                    [account_key],
                    |r| r.get::<_, String>(0),
                )
                .optional()
            {
                Ok(Some(raw)) => raw,
                _ => return,
            };
            let Ok(settings) = serde_json::from_str::<notify::NotificationSettings>(&raw) else {
                return;
            };
            if !settings.enabled() || !settings.accepts(kind) || settings.validate().is_err() {
                return;
            }
            let interval = i64::try_from(settings.min_interval_secs).unwrap_or(300);
            let claimed = if force {
                db.execute(
                    "UPDATE alerts SET last_sent=unixepoch() WHERE account=? AND config=?",
                    params![account_key, raw],
                )
            } else {
                db.execute(
                    "UPDATE alerts SET last_sent=unixepoch() WHERE account=? AND config=?
                     AND (last_sent<=unixepoch()-? OR last_sent>unixepoch())",
                    params![account_key, raw, interval],
                )
            };
            if !matches!(claimed, Ok(1)) {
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
    pub async fn record_aio(&self, token: &str, kind: &str, tracker: &str) {
        let key = digest(token);
        let db = self.db.lock().await;
        let _ = db.execute(
            "INSERT INTO sync_status(account,last_aio_request,last_aio_kind,tracker) VALUES(?,unixepoch(),?,?)
             ON CONFLICT(account) DO UPDATE SET last_aio_request=unixepoch(),last_aio_kind=excluded.last_aio_kind,tracker=excluded.tracker",
            params![key, kind, tracker],
        );
    }
    pub async fn record_sync_success(&self, token: &str, kind: &str, tracker: &str, detail: &str) {
        let key = digest(token);
        {
            let db = self.db.lock().await;
            let sql = match kind {
                "pull" => {
                    "INSERT INTO sync_status(account,last_pull,tracker) VALUES(?,unixepoch(),?) ON CONFLICT(account) DO UPDATE SET last_pull=unixepoch(),tracker=excluded.tracker"
                }
                _ => {
                    "INSERT INTO sync_status(account,last_push,tracker) VALUES(?,unixepoch(),?) ON CONFLICT(account) DO UPDATE SET last_push=unixepoch(),tracker=excluded.tracker"
                }
            };
            let _ = db.execute(sql, params![key, tracker]);
        }
        self.record_provider_activity(&key, tracker, kind, detail)
            .await;
    }
    pub async fn record_sync_error(&self, token: &str, kind: &str, tracker: &str, detail: &str) {
        let key = digest(token);
        {
            let db = self.db.lock().await;
            let _ = db.execute(
                "INSERT INTO sync_status(account,last_error_at,last_error_kind,last_error_detail,tracker) VALUES(?,unixepoch(),?,?,?)
                 ON CONFLICT(account) DO UPDATE SET last_error_at=unixepoch(),last_error_kind=excluded.last_error_kind,last_error_detail=excluded.last_error_detail,tracker=excluded.tracker",
                params![key, kind, detail, tracker],
            );
        }
        self.record_provider_activity(&key, tracker, kind, detail)
            .await;
    }
    pub async fn record_activity(&self, account_key: &str, kind: &str, detail: &str) {
        self.record_provider_activity(account_key, "", kind, detail)
            .await;
    }
    async fn record_provider_activity(
        &self,
        account_key: &str,
        provider: &str,
        kind: &str,
        detail: &str,
    ) {
        let db = self.db.lock().await;
        record_activity_row(&db, account_key, provider, kind, detail);
    }
    pub async fn mark_binding_health(&self, binding: &str, state: &str, error: &str) {
        let target: Option<(String, String, String)> = {
            let db = self.db.lock().await;
            db.query_row(
                "SELECT c.access,c.service,u.manifest FROM connections c JOIN users u ON u.access=c.access WHERE c.binding=?",
                [binding],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()
            .unwrap_or(None)
        };
        if let Some((access, service, manifest)) = target {
            self.set_health(&access, &service, &digest(&manifest), state, error)
                .await;
        }
    }
    pub async fn mark_token_health(&self, token: &str, service: &str, state: &str, error: &str) {
        let access: Option<String> = {
            let db = self.db.lock().await;
            db.query_row("SELECT access FROM users WHERE manifest=?", [token], |r| {
                r.get(0)
            })
            .optional()
            .unwrap_or(None)
        };
        if let Some(access) = access {
            self.set_health(&access, service, &digest(token), state, error)
                .await;
        }
    }
    async fn set_health(
        &self,
        access: &str,
        service: &str,
        account_key: &str,
        state: &str,
        error: &str,
    ) {
        let transition = {
            let db = self.db.lock().await;
            let previous: Option<String> = db
                .query_row(
                    "SELECT state FROM connection_health WHERE access=? AND service=?",
                    params![access, service],
                    |r| r.get(0),
                )
                .optional()
                .unwrap_or(None);
            let _ = db.execute(
                "INSERT INTO connection_health(access,service,state,error,updated_at) VALUES(?,?,?,?,unixepoch())
                 ON CONFLICT(access,service) DO UPDATE SET state=excluded.state,error=excluded.error,updated_at=excluded.updated_at",
                params![access, service, state, error],
            );
            if state == "ok" {
                previous.filter(|value| value != "ok").map(|_| true)
            } else if previous.as_deref().is_none_or(|value| value == "ok") {
                Some(false)
            } else {
                None
            }
        };
        let Some(recovered) = transition else {
            return;
        };
        if recovered {
            let detail = format!("{service} vuelve a funcionar correctamente.");
            self.record_provider_activity(account_key, service, "auth", &detail)
                .await;
            self.dispatch_alert(
                account_key,
                "auth",
                &format!("AIOTracker: conexion con {service} restaurada"),
                &detail,
                true,
            )
            .await;
        } else {
            let detail = format!("{service}: {error}");
            self.record_provider_activity(account_key, service, "auth", &detail)
                .await;
            self.alert_for(
                account_key,
                "auth",
                &format!("AIOTracker: conexion con {service} requiere atencion"),
                &detail,
            )
            .await;
        }
    }
    pub async fn health(&self) -> (StatusCode, Json<Value>) {
        let db = self.db.lock().await;
        let check: Result<String> = db
            .query_row("PRAGMA quick_check(1)", [], |r| r.get(0))
            .map_err(|_| INTERNAL);
        let ok = matches!(&check, Ok(value) if value == "ok");
        let sqlite = db
            .query_row("SELECT sqlite_version()", [], |r| r.get::<_, String>(0))
            .unwrap_or_default();
        (
            if ok {
                StatusCode::OK
            } else {
                StatusCode::SERVICE_UNAVAILABLE
            },
            Json(json!({
                "status": if ok { "ok" } else { "error" },
                "version": env!("CARGO_PKG_VERSION"),
                "sqlite": if ok { "ok" } else { "error" },
                "sqlite_version": sqlite
            })),
        )
    }
    pub async fn refresh(&self, token: &str) -> Result<Snapshot> {
        let account = self.account(token).await?;
        let snapshot = tokio::time::timeout(Duration::from_secs(16), account.tracker.read())
            .await
            .unwrap_or(Err(StatusCode::GATEWAY_TIMEOUT))?;
        self.observe_replicas(token, &account, &snapshot).await;
        Ok(snapshot)
    }
    async fn observe_replicas(&self, token: &str, account: &Arc<Account<T>>, snapshot: &Snapshot) {
        if replica::observe(self, token, account, snapshot)
            .await
            .is_err()
        {
            eprintln!("could not stage replica changes; will recheck on next pull");
        }
        self.replication.wake.notify_one();
    }
    pub fn router(self: Arc<Self>) -> Router {
        Router::new()
            .route("/healthz", get(healthz::<T>))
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
async fn healthz<T: Tracker>(State(app): State<Arc<App<T>>>) -> (StatusCode, Json<Value>) {
    app.health().await
}
async fn manifest<T: Tracker>(
    State(app): State<Arc<App<T>>>,
    Path(token): Path<String>,
) -> Result<Json<Value>> {
    let account = app.account(&token).await?;
    let f = account.tracker.features();
    app.record_aio(&token, "manifest", account.tracker.name())
        .await;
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
    app.record_aio(&token, "pull", t.name()).await;
    // Leave time for serialization before AIOStreams' 20s pull deadline.
    let read = tokio::time::timeout(Duration::from_secs(18), t.read()).await;
    let timed_out = read.is_err();
    let snapshot = match read.unwrap_or(Err(StatusCode::GATEWAY_TIMEOUT)) {
        Ok(snapshot) => snapshot,
        Err(error) => {
            let detail = if timed_out {
                format!(
                    "{}: AIOTracker agotó el plazo de lectura de 18 s (HTTP 504)",
                    t.name()
                )
            } else {
                format!("{} devolvio HTTP {}", t.name(), error.as_u16())
            };
            app.record_sync_error(&token, "pull", t.name(), &detail)
                .await;
            if matches!(error, StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN) {
                app.mark_token_health(
                    &token,
                    t.name(),
                    "needs_reauth",
                    &format!("HTTP {}", error.as_u16()),
                )
                .await;
            }
            if error != StatusCode::TOO_MANY_REQUESTS {
                app.alert_for(
                    &digest(&token),
                    "pull",
                    "AIOTracker: error leyendo el historial",
                    &detail,
                )
                .await;
            }
            return Err(error);
        }
    };
    app.observe_replicas(&token, &account, &snapshot).await;
    let response = snapshot.response(t.name(), q.since.as_deref())?;
    app.record_sync_success(
        &token,
        "pull",
        t.name(),
        &format!("{}: lectura correcta", t.name()),
    )
    .await;
    app.mark_token_health(&token, t.name(), "ok", "").await;
    Ok(Json(response))
}
async fn push<T: Tracker>(
    State(app): State<Arc<App<T>>>,
    Path((token, kind, file)): Path<(String, String, String)>,
    Json(e): Json<Event>,
) -> Result<StatusCode> {
    let account = app.account(&token).await?;
    let tracker = &account.tracker;
    app.record_aio(&token, "push", tracker.name()).await;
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
    let token_key = token.clone();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(13);
    let guard = tokio::time::timeout_at(deadline, account.write_lock.clone().lock_owned())
        .await
        .map_err(|_| StatusCode::GATEWAY_TIMEOUT)?;
    // A queued request must not use a revoked or superseded connection.
    if !Arc::ptr_eq(&account, &app.account(&token).await?) {
        return Err(StatusCode::SERVICE_UNAVAILABLE);
    }
    let (target, field) = e.ordering_key(&kind);
    // The manifest lock serializes this check with the receipt below. A later
    // completion supersedes an old pause, but a rewatch need not erase history.
    let seen: bool = app.db.lock().await.query_row(
        "SELECT EXISTS(SELECT 1 FROM delivered WHERE account=?1 AND event=?2 AND created>=unixepoch()-604800)
         OR EXISTS(SELECT 1 FROM event_clock WHERE account=?1 AND tracker=?3 AND target=?4
             AND (field=?5 OR (?5='progress' AND field='history')) AND at>?6)",
        params![key, e.id, tracker.name(), target, field, e.at], |r| r.get(0),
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
            app.record_sync_error(&token_key, "push", tracker.name(), &detail)
                .await;
            if matches!(status, StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN) {
                app.mark_token_health(
                    &token_key,
                    tracker.name(),
                    "needs_reauth",
                    &format!("HTTP {}", status.as_u16()),
                )
                .await;
            }
            if status != StatusCode::TOO_MANY_REQUESTS {
                app.alert_for(&key, "push", "AIOTracker: error enviando evento", &detail)
                    .await;
            }
            return Err(status);
        }
        {
            let mut db = app.db.lock().await;
            let tx = db.transaction().map_err(|_| INTERNAL)?;
            tx.execute(
                "INSERT INTO delivered(account,event) VALUES(?,?)
                 ON CONFLICT(account,event) DO UPDATE SET created=unixepoch()",
                params![key, e.id],
            )
            .map_err(|_| INTERNAL)?;
            // A bad client clock must never block future edits indefinitely.
            tx.execute(
                "INSERT INTO event_clock(account,tracker,target,field,at)
                 SELECT ?1,?2,?3,?4,?5 WHERE ?5 BETWEEN 1 AND unixepoch()+300
                 ON CONFLICT(account,tracker,target,field) DO UPDATE SET at=excluded.at",
                params![key, tracker.name(), target, field, e.at],
            )
            .map_err(|_| INTERNAL)?;
            replica::push(&tx, &key, tracker.name(), &kind, &e).map_err(|_| INTERNAL)?;
            tx.commit().map_err(|_| INTERNAL)?;
            app.replication.wake.notify_one();
            // Maintenance failure must not turn a committed delivery into a retry.
            if db
                .execute("DELETE FROM delivered WHERE created<unixepoch()-604800", [])
                .is_err()
            {
                eprintln!("delivery receipt cleanup failed");
            }
        }
        app.record_sync_success(
            &token_key,
            "push",
            tracker.name(),
            &format!("{}: evento enviado ({})", tracker.name(), e.event),
        )
        .await;
        app.mark_token_health(&token_key, tracker.name(), "ok", "")
            .await;
        Ok(StatusCode::NO_CONTENT)
    })
    .await
    .map_err(|_| INTERNAL)?
}
