use super::*;
use chrono::DateTime;
use reqwest::{Client, RequestBuilder};
use std::str::FromStr;
mod import;
#[cfg(test)]
mod resilience_tests;
#[cfg(test)]
mod tests;
const UP: StatusCode = StatusCode::BAD_GATEWAY;
#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Service {
    Trakt,
    Wetrakr,
    Simkl,
    Mdblist,
}
use Service::*;
impl Service {
    pub fn key(self) -> &'static str {
        match self {
            Trakt => "trakt",
            Wetrakr => "wetrakr",
            Simkl => "simkl",
            Mdblist => "mdblist",
        }
    }
}
impl FromStr for Service {
    type Err = &'static str;
    fn from_str(s: &str) -> std::result::Result<Self, Self::Err> {
        [Trakt, Wetrakr, Simkl, Mdblist]
            .into_iter()
            .find(|p| p.key() == s)
            .ok_or("unknown provider")
    }
}
#[derive(Clone, Serialize, Deserialize)]
pub struct Config {
    pub service: Service,
    pub client_id: String,
    pub token: String,
    pub features: Features,
}
#[derive(Default)]
struct Reads {
    pending: std::sync::Weak<tokio::sync::OnceCell<Result<Snapshot>>>,
    dirty: bool,
    progress_dirty: bool,
}

pub struct Remote {
    reads: Mutex<Reads>,
    load_lock: Mutex<()>,
    cfg: Config,
    http: Client,
    base: String,
    cache: Mutex<Option<import::SimklCache>>,
    wetrakr_cache: Mutex<Option<import::WetrakrCache>>,
    wetrakr_cooldown: Mutex<Option<std::time::Instant>>,
    activity_cache: Mutex<Option<import::ActivityCache>>,
    pub(crate) session: Option<oauth::Session>,
}
impl Remote {
    pub fn new(cfg: Config) -> std::result::Result<Self, &'static str> {
        if cfg.token.trim().is_empty()
            || (cfg.service != Mdblist && cfg.client_id.trim().is_empty())
            || cfg.features.events().is_empty()
        {
            return Err("missing token, client ID or sync features");
        }
        let base = match cfg.service {
            Trakt => "https://api.trakt.tv",
            Wetrakr => "https://api.wetrakr.com",
            Simkl => "https://api.simkl.com",
            Mdblist => "https://api.mdblist.com",
        }
        .into();
        let http = Client::builder()
            .user_agent("AIOTracker/0.1.0")
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(10))
            .build()
            .map_err(|_| "HTTP client initialization failed")?;
        Ok(Self {
            cfg,
            http,
            base,
            cache: Mutex::new(None),
            wetrakr_cache: Mutex::new(None),
            wetrakr_cooldown: Mutex::new(None),
            reads: Mutex::default(),
            load_lock: Mutex::new(()),
            activity_cache: Mutex::new(None),
            session: None,
        })
    }
    #[cfg(test)]
    pub(crate) fn test_origin(&mut self, base: &str) {
        self.base = base.into();
    }
    async fn wetrakr_rate_limited(&self) -> bool {
        self.wetrakr_cooldown
            .lock()
            .await
            .is_some_and(|until| until > std::time::Instant::now())
    }
    async fn invalidate_snapshot(&self, progress_only: bool) {
        // Detach any pre-write flight immediately, without delaying the push
        // behind an HTTP read. The next loader discards its stale cache.
        let mut reads = self.reads.lock().await;
        reads.pending = Default::default();
        reads.dirty |= !progress_only;
        reads.progress_dirty |= progress_only;
    }
    fn request(&self, path: &str, body: Option<&Value>) -> RequestBuilder {
        let url = format!("{}{path}", self.base);
        let req = match body {
            Some(v) => self.http.post(url).json(v),
            None => self.http.get(url),
        };
        if self.cfg.service == Mdblist && self.session.is_none() {
            return req.query(&[("apikey", &self.cfg.token)]);
        }
        let key = self.cfg.service.key();
        let req = if self.session.is_none() {
            req.bearer_auth(&self.cfg.token)
        } else {
            req
        };
        if self.cfg.service == Mdblist {
            return req;
        }
        let req = req.header(format!("{key}-api-key"), &self.cfg.client_id);
        match self.cfg.service {
            Trakt => req.header("trakt-api-version", "2"),
            Wetrakr => req.header("wetrakr-api-version", "1"),
            Simkl => req.query(&[
                ("app-name", "aiotracker"),
                ("app-version", env!("CARGO_PKG_VERSION")),
            ]),
            _ => req,
        }
    }
    async fn execute(&self, req: RequestBuilder) -> Result<reqwest::Response> {
        if self.cfg.service == Wetrakr && self.wetrakr_rate_limited().await {
            return Err(StatusCode::TOO_MANY_REQUESTS);
        }
        let res = if let Some(session) = &self.session {
            let token = session.bearer(&self.http, None).await?;
            let response = req
                .try_clone()
                .ok_or(INTERNAL)?
                .bearer_auth(&token)
                .send()
                .await
                .map_err(|_| UP)?;
            if response.status() == StatusCode::UNAUTHORIZED {
                let renewed = session.bearer(&self.http, Some(&token)).await?;
                req.bearer_auth(renewed).send().await.map_err(|_| UP)?
            } else {
                response
            }
        } else {
            req.send().await.map_err(|_| UP)?
        };
        let status = res.status();
        if self.cfg.service == Simkl
            && matches!(
                status,
                StatusCode::TOO_MANY_REQUESTS | StatusCode::BAD_REQUEST
            )
        {
            let header_delay = wetrakr_retry_delay(&res);
            let bytes = res.bytes().await.map_err(|_| UP)?;
            let error = serde_json::from_slice::<Value>(&bytes)
                .ok()
                .and_then(|value| {
                    value["error"]
                        .as_str()
                        .map(|text| text.to_ascii_lowercase())
                })
                .unwrap_or_default();
            if status == StatusCode::BAD_REQUEST {
                if error == "rate_limit" {
                    // Simkl holds a short per-user write lock and asks to retry shortly.
                    *self.wetrakr_cooldown.lock().await =
                        Some(std::time::Instant::now() + Duration::from_secs(2));
                    return Err(StatusCode::TOO_MANY_REQUESTS);
                }
                return Err(StatusCode::UNPROCESSABLE_ENTITY);
            }
            // A per-second 429 may carry the daily reset header; ignore it.
            let delay = if error == "rate_limit" {
                1
            } else {
                header_delay
            };
            *self.wetrakr_cooldown.lock().await =
                Some(std::time::Instant::now() + Duration::from_secs(delay));
            eprintln!("provider simkl rate limited; retry after {delay}s");
            return Err(StatusCode::TOO_MANY_REQUESTS);
        }
        if status == StatusCode::TOO_MANY_REQUESTS {
            let delay = wetrakr_retry_delay(&res);
            *self.wetrakr_cooldown.lock().await =
                Some(std::time::Instant::now() + Duration::from_secs(delay));
            eprintln!(
                "provider {} rate limited; retry after {delay}s",
                self.name()
            );
        }
        match status.as_u16() {
            200..=299 => Ok(res),
            401 | 403 | 429 => Err(status),
            408 => Err(UP),
            // Other 4xx responses reject this request permanently; retrying would block the queue.
            400..=499 => Err(StatusCode::UNPROCESSABLE_ENTITY),
            _ => Err(UP),
        }
    }
    async fn write(&self, path: &str, body: Value) -> Result<()> {
        let res = self
            .execute(self.request(path, Some(&body)))
            .await
            .inspect_err(|status| {
                eprintln!(
                    "provider {} write {} failed: {}",
                    self.name(),
                    path,
                    status.as_u16()
                );
            })?;
        let bytes = res.bytes().await.map_err(|_| UP)?;
        let remove = path.ends_with("/remove")
            || path.ends_with("/remove/all")
            || path == "/watchlist/items";
        if bytes.is_empty() {
            return Ok(());
        }
        let v: Value = serde_json::from_slice(&bytes).map_err(|_| UP)?;
        // A missing item is already removed. Never log the upstream payload:
        // it can contain private history, identifiers and authentication data.
        if (!remove && has_errors(&v["not_found"]))
            || ["errored", "errors", "error"]
                .iter()
                .any(|k| has_errors(&v[*k]) && !(remove && only_nothing_to_remove(&v[*k])))
        {
            eprintln!("provider {} rejected write to {path}", self.name());
            return Err(StatusCode::UNPROCESSABLE_ENTITY);
        }
        Ok(())
    }
}
fn wetrakr_retry_delay(res: &reqwest::Response) -> u64 {
    let parse = |name: &str| {
        res.headers()
            .get(name)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.trim().parse::<u64>().ok())
    };
    parse("retry-after")
        .or_else(|| parse("x-quota-reset"))
        .or_else(|| parse("ratelimit-reset"))
        .unwrap_or(60)
        .clamp(1, 86_400)
}
fn only_nothing_to_remove(value: &Value) -> bool {
    match value {
        Value::Object(object) => {
            if let Some(error) = object.get("error") {
                return error
                    .as_str()
                    .is_some_and(|text| text.eq_ignore_ascii_case("Nothing to remove"));
            }
            !object.is_empty() && object.values().all(only_nothing_to_remove)
        }
        Value::Array(items) => !items.is_empty() && items.iter().all(only_nothing_to_remove),
        Value::String(text) => text.eq_ignore_ascii_case("Nothing to remove"),
        _ => false,
    }
}
fn has_errors(v: &Value) -> bool {
    match v {
        Value::Object(o) => o.values().any(has_errors),
        Value::Array(a) => !a.is_empty(),
        Value::Number(n) => n.as_u64() != Some(0),
        Value::String(s) => !s.is_empty(),
        _ => v == true,
    }
}
pub(crate) fn identifiers(e: &Event) -> Result<Value> {
    let mut ids = json!({});
    for key in ["imdb", "tmdb", "tvdb"] {
        let supplied = e.ids.as_ref().and_then(|v| v.get(key));
        let fallback = if key == "imdb" {
            Some(e.meta_id.as_str())
        } else {
            e.meta_id.strip_prefix(&format!("{key}:"))
        };
        let text = supplied
            .and_then(Value::as_str)
            .or(fallback)
            .unwrap_or_default();
        if key == "imdb" {
            if valid_imdb(text) {
                ids[key] = json!(text)
            }
        } else if let Some(n) = supplied
            .and_then(Value::as_u64)
            .or_else(|| text.parse().ok())
            .filter(|n| *n > 0)
        {
            ids[key] = json!(n)
        }
    }
    if ids.as_object().is_none_or(|ids| ids.is_empty())
        && let Some(n) = e
            .meta_id
            .strip_prefix("simkl:")
            .and_then(|value| value.parse::<u64>().ok())
            .or_else(|| e.ids.as_ref().and_then(|value| value["simkl"].as_u64()))
            .filter(|n| *n > 0)
    {
        ids["simkl"] = json!(n);
    }
    if ids.as_object().is_none_or(|ids| ids.is_empty()) {
        return Err(BAD);
    }
    Ok(ids)
}
pub(crate) fn valid_imdb(s: &str) -> bool {
    s.strip_prefix("tt")
        .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
}
pub(crate) fn valid_meta(s: &str) -> bool {
    valid_imdb(s)
        || ["tmdb:", "tvdb:", "simkl:"].iter().any(|prefix| {
            s.strip_prefix(prefix).is_some_and(|n| {
                !n.is_empty()
                    && n.bytes().all(|b| b.is_ascii_digit())
                    && n.parse::<u64>().is_ok_and(|n| n > 0)
            })
        })
}
pub(crate) fn preferred_meta(ids: &Value) -> Option<String> {
    if let Some(imdb) = ids["imdb"].as_str().filter(|s| valid_imdb(s)) {
        return Some(imdb.into());
    }
    for key in ["tmdb", "tvdb"] {
        if let Some(n) = ids[key]
            .as_u64()
            .or_else(|| ids[key].as_str()?.parse().ok())
            .filter(|n| *n > 0)
        {
            return Some(format!("{key}:{n}"));
        }
    }
    None
}
fn mdblist_meta_from_ids(ids: &Value) -> Option<String> {
    if let Some(imdb) = ids["imdbid"]
        .as_str()
        .or(ids["imdb"].as_str())
        .filter(|s| valid_imdb(s))
    {
        return Some(imdb.into());
    }
    for key in ["tmdb", "tvdb"] {
        let field = if key == "tmdb" { "tmdbid" } else { "tvdbid" };
        if let Some(n) = ids[field]
            .as_u64()
            .or_else(|| ids[field].as_str()?.parse().ok())
            .or_else(|| ids[key].as_u64())
            .or_else(|| ids[key].as_str()?.parse().ok())
            .filter(|n| *n > 0)
        {
            return Some(format!("{key}:{n}"));
        }
    }
    None
}
pub(crate) struct MatchCandidate {
    pub title: String,
    pub year: i64,
    pub meta: String,
    pub trakt: i64,
    pub tmdb: Option<u64>,
    pub poster: Option<String>,
}
#[derive(Clone)]
pub(crate) struct MetaInfo {
    pub title: String,
    pub year: i64,
    pub poster: Option<String>,
    pub tmdb: Option<u64>,
}
fn number_id(value: &Value) -> Option<u64> {
    value
        .as_u64()
        .or_else(|| value.as_str()?.parse().ok())
        .filter(|n| *n > 0)
}
fn simkl_poster(item: &Value) -> Option<String> {
    let path = item["poster"].as_str()?.trim();
    if path.is_empty() {
        return None;
    }
    if path.starts_with("https://") {
        Some(path.into())
    } else {
        Some(format!("https://simkl.in/posters/{path}_m.webp"))
    }
}
impl Tracker for Remote {
    fn name(&self) -> &str {
        self.cfg.service.key()
    }
    fn features(&self) -> Features {
        self.cfg.features
    }
    fn events(&self) -> Vec<&'static str> {
        let mut events = self.features().events();
        if self.cfg.service == Simkl {
            events.retain(|name| *name != "unwatchlisted");
        }
        events
    }
    async fn read(&self) -> Result<Snapshot> {
        loop {
            let flight = {
                let mut reads = self.reads.lock().await;
                if let Some(pending) = reads.pending.upgrade() {
                    pending
                } else {
                    let pending = Arc::new(tokio::sync::OnceCell::new());
                    reads.pending = Arc::downgrade(&pending);
                    pending
                }
            };
            flight
                .get_or_init(|| async {
                    // Serialize cache publication across writes. OnceCell lets a waiter
                    // take over if the first caller disconnects during the request.
                    let _guard = self.load_lock.lock().await;
                    let mut reads = self.reads.lock().await;
                    if reads.dirty || reads.progress_dirty {
                        if reads.dirty {
                            *self.activity_cache.lock().await = None;
                            *self.wetrakr_cache.lock().await = None;
                        } else {
                            if let Some(cache) = self.activity_cache.lock().await.as_mut() {
                                cache.progress_dirty = true;
                            }
                            if let Some(cache) = self.wetrakr_cache.lock().await.as_mut() {
                                cache.invalidate_playback();
                            }
                        }
                        reads.dirty = false;
                        reads.progress_dirty = false;
                    }
                    drop(reads);
                    self.load().await
                })
                .await;
            // A push overtook the read. Join the new flight rather than returning
            // pre-write data to AIOStreams. The caller's deadline bounds retries.
            if !self
                .reads
                .lock()
                .await
                .pending
                .ptr_eq(&Arc::downgrade(&flight))
            {
                continue;
            }
            return match Arc::try_unwrap(flight) {
                Ok(cell) => cell.into_inner().expect("completed read"),
                Err(cell) => cell.get().expect("completed read").clone(),
            };
        }
    }
    async fn send(&self, kind: &str, e: &Event) -> Result<()> {
        if let Some((path, body)) = self.payload(kind, e)? {
            self.write(&path, body).await?;
            self.invalidate_snapshot(path.starts_with("/scrobble/"))
                .await;
        }
        Ok(())
    }
}

impl Remote {
    pub(crate) async fn trakt_meta(&self, kind: &str, id: &str) -> Result<Option<MetaInfo>> {
        if self.cfg.service != Trakt || !valid_meta(id) {
            return Ok(None);
        }
        let movie = kind == "movie";
        let (path, search_type) = if valid_imdb(id) {
            (
                format!("/{}/{id}", if movie { "movies" } else { "shows" }),
                None,
            )
        } else if let Some((provider, value)) = id.split_once(':') {
            if !matches!(provider, "tmdb" | "tvdb")
                || value.is_empty()
                || value.parse::<u64>().is_err()
            {
                return Ok(None);
            }
            (
                format!("/search/{provider}/{value}"),
                Some(if movie { "movie" } else { "show" }),
            )
        } else {
            return Ok(None);
        };
        let req = if let Some(search_type) = search_type {
            self.request(&path, None).query(&[("type", search_type)])
        } else {
            self.request(&path, None).query(&[("extended", "full")])
        };
        let res = match self.execute(req).await {
            Ok(res) => res,
            Err(StatusCode::UNPROCESSABLE_ENTITY) => return Ok(None),
            Err(status) => return Err(status),
        };
        let value: Value = res.json().await.map_err(|_| UP)?;
        let entity = if search_type.is_some() {
            let field = if movie { "movie" } else { "show" };
            let Some(entity) = value
                .as_array()
                .and_then(|rows| rows.first())
                .map(|row| &row[field])
            else {
                return Ok(None);
            };
            entity.clone()
        } else {
            value
        };
        let title = entity["title"].as_str().unwrap_or_default().trim();
        Ok((!title.is_empty()).then(|| MetaInfo {
            title: title.chars().take(200).collect(),
            year: entity["year"].as_i64().unwrap_or(0),
            poster: None,
            tmdb: number_id(&entity["ids"]["tmdb"]),
        }))
    }
    pub(crate) async fn trakt_search(&self, query: &str) -> Result<Vec<MatchCandidate>> {
        if self.cfg.service != Trakt {
            return Err(BAD);
        }
        let query = query.trim();
        if query.is_empty() {
            return Ok(Vec::new());
        }
        let req = self.request("/search/show", None).query(&[
            ("query", query),
            ("limit", "10"),
            ("extended", "full"),
        ]);
        let res = self.execute(req).await?;
        let value: Value = res.json().await.map_err(|_| UP)?;
        let mut result = Vec::new();
        for row in value.as_array().into_iter().flatten() {
            let show = &row["show"];
            let Some(title) = show["title"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                continue;
            };
            let Some(meta) = preferred_meta(&show["ids"]) else {
                continue;
            };
            let trakt = show["ids"]["trakt"].as_i64().unwrap_or(0);
            result.push(MatchCandidate {
                title: title.chars().take(200).collect(),
                year: show["year"].as_i64().unwrap_or(0),
                meta,
                trakt,
                tmdb: number_id(&show["ids"]["tmdb"]),
                poster: None,
            });
        }
        Ok(result)
    }
    pub(crate) async fn trakt_seasons(&self, trakt: i64, meta: &str) -> Result<Vec<(u32, usize)>> {
        if self.cfg.service != Trakt {
            return Ok(Vec::new());
        }
        let path = if trakt > 0 {
            format!("/shows/{trakt}/seasons")
        } else if valid_meta(meta) {
            format!("/shows/{meta}/seasons")
        } else {
            return Ok(Vec::new());
        };
        let req = self.request(&path, None).query(&[("extended", "episodes")]);
        let res = match self.execute(req).await {
            Ok(res) => res,
            Err(StatusCode::UNPROCESSABLE_ENTITY) => return Ok(Vec::new()),
            Err(status) => return Err(status),
        };
        let value: Value = res.json().await.map_err(|_| UP)?;
        let mut result: Vec<(u32, usize)> = value
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|season| {
                let number = u32::try_from(season["number"].as_u64()?).ok()?;
                let episodes = season["episodes"].as_array().map_or(0, Vec::len);
                (episodes > 0).then_some((number, episodes))
            })
            .collect();
        result.sort_by_key(|(number, _)| *number);
        Ok(result)
    }
    pub(crate) async fn match_meta(&self, kind: &str, id: &str) -> Result<Option<MetaInfo>> {
        match self.cfg.service {
            Trakt => self.trakt_meta(kind, id).await,
            Mdblist => self.mdblist_meta(kind, id).await,
            Simkl => self.simkl_meta(kind, id).await,
            _ => Ok(None),
        }
    }
    async fn simkl_meta(&self, kind: &str, id: &str) -> Result<Option<MetaInfo>> {
        if self.cfg.service != Simkl || id.len() > 200 {
            return Ok(None);
        }
        let (key, value) = if valid_imdb(id) {
            ("imdb", id.to_string())
        } else if let Some(value) = id
            .strip_prefix("tmdb:")
            .or_else(|| id.strip_prefix("tvdb:"))
            .or_else(|| id.strip_prefix("simkl:"))
            .filter(|value| {
                !value.is_empty()
                    && value.bytes().all(|b| b.is_ascii_digit())
                    && value.parse::<u64>().is_ok_and(|n| n > 0)
            })
        {
            (
                if id.starts_with("tmdb:") {
                    "tmdb"
                } else if id.starts_with("tvdb:") {
                    "tvdb"
                } else {
                    "simkl"
                },
                value.to_string(),
            )
        } else {
            return Ok(None);
        };
        let mut req = self
            .request("/search/id", None)
            .query(&[(key, value.as_str())]);
        if key == "tmdb" {
            req = req.query(&[("type", if kind == "movie" { "movie" } else { "show" })]);
        }
        let res = match self.execute(req).await {
            Ok(res) => res,
            Err(StatusCode::UNPROCESSABLE_ENTITY) => return Ok(None),
            Err(status) => return Err(status),
        };
        let value: Value = res.json().await.map_err(|_| UP)?;
        for item in value.as_array().into_iter().flatten() {
            let matches = if kind == "movie" {
                item["type"].as_str() == Some("movie")
            } else {
                matches!(item["type"].as_str(), Some("tv" | "anime"))
            };
            if !matches {
                continue;
            }
            let title = item["title"].as_str().unwrap_or_default().trim();
            if !title.is_empty() {
                return Ok(Some(MetaInfo {
                    title: title.chars().take(200).collect(),
                    year: item["year"].as_i64().unwrap_or(0),
                    poster: simkl_poster(item),
                    tmdb: number_id(&item["ids"]["tmdb"]),
                }));
            }
        }
        Ok(None)
    }
    async fn mdblist_meta(&self, kind: &str, id: &str) -> Result<Option<MetaInfo>> {
        if self.cfg.service != Mdblist || id.len() > 200 {
            return Ok(None);
        }
        let media = if kind == "movie" { "movie" } else { "show" };
        if let Some(tmdb) = id
            .strip_prefix("tmdb:")
            .and_then(|value| value.parse::<u64>().ok())
            .filter(|n| *n > 0)
        {
            let req = self.request(&format!("/tmdb/{media}/{tmdb}"), None);
            let res = match self.execute(req).await {
                Ok(res) => res,
                Err(StatusCode::UNPROCESSABLE_ENTITY) => return Ok(None),
                Err(status) => return Err(status),
            };
            let value: Value = res.json().await.map_err(|_| UP)?;
            let title = value["title"].as_str().unwrap_or_default().trim();
            if !title.is_empty() {
                let poster = value["poster"]
                    .as_str()
                    .filter(|poster| !poster.is_empty())
                    .map(|poster| poster.replace("/t/p/original/", "/t/p/w300/"));
                return Ok(Some(MetaInfo {
                    title: title.chars().take(200).collect(),
                    year: value["year"].as_i64().unwrap_or(0),
                    poster,
                    tmdb: Some(tmdb),
                }));
            }
        }
        let req = self.request(&format!("/search/{media}"), None).query(&[
            ("query", id),
            ("quick_search", "true"),
            ("limit", "1"),
        ]);
        let res = match self.execute(req).await {
            Ok(res) => res,
            Err(StatusCode::UNPROCESSABLE_ENTITY) => return Ok(None),
            Err(status) => return Err(status),
        };
        let value: Value = res.json().await.map_err(|_| UP)?;
        let Some(item) = value["search"].as_array().and_then(|items| items.first()) else {
            return Ok(None);
        };
        let title = item["title"].as_str().unwrap_or_default().trim();
        if title.is_empty() {
            return Ok(None);
        }
        let tmdb = number_id(&item["ids"]["tmdbid"]).or_else(|| number_id(&item["ids"]["tmdb"]));
        let poster = match tmdb {
            Some(tmdb) => self.mdblist_poster(kind, tmdb).await.unwrap_or(None),
            None => None,
        };
        Ok(Some(MetaInfo {
            title: title.chars().take(200).collect(),
            year: item["year"].as_i64().unwrap_or(0),
            poster,
            tmdb,
        }))
    }
    pub(crate) async fn mdblist_poster(&self, kind: &str, tmdb: u64) -> Result<Option<String>> {
        if self.cfg.service != Mdblist || tmdb == 0 {
            return Ok(None);
        }
        let media = if kind == "movie" { "movie" } else { "show" };
        let req = self.request(&format!("/tmdb/{media}/{tmdb}"), None);
        let res = match self.execute(req).await {
            Ok(res) => res,
            Err(StatusCode::UNPROCESSABLE_ENTITY) => return Ok(None),
            Err(status) => return Err(status),
        };
        let value: Value = res.json().await.map_err(|_| UP)?;
        let Some(poster) = value["poster"].as_str().filter(|poster| !poster.is_empty()) else {
            return Ok(None);
        };
        Ok(Some(poster.replace("/t/p/original/", "/t/p/w300/")))
    }
    pub(crate) async fn match_poster(
        &self,
        kind: &str,
        tmdb: Option<u64>,
    ) -> Result<Option<String>> {
        match (self.cfg.service, tmdb) {
            (Mdblist, Some(tmdb)) => self.mdblist_poster(kind, tmdb).await,
            _ => Ok(None),
        }
    }
    pub(crate) async fn match_search(
        &self,
        kind: &str,
        query: &str,
    ) -> Result<Vec<MatchCandidate>> {
        match self.cfg.service {
            Trakt => self.trakt_search(query).await,
            Mdblist => self.mdblist_search(kind, query).await,
            Simkl => self.simkl_search(kind, query).await,
            _ => Err(BAD),
        }
    }
    async fn simkl_search(&self, kind: &str, query: &str) -> Result<Vec<MatchCandidate>> {
        if self.cfg.service != Simkl {
            return Err(BAD);
        }
        let query = query.trim();
        if query.is_empty() {
            return Ok(Vec::new());
        }
        let media = if kind == "movie" { "movie" } else { "all" };
        let req = self
            .request(&format!("/search/{media}"), None)
            .query(&[("q", query), ("limit", "20")]);
        let res = self.execute(req).await?;
        let value: Value = res.json().await.map_err(|_| UP)?;
        let mut result = Vec::new();
        for item in value.as_array().into_iter().flatten() {
            let endpoint = item["endpoint_type"].as_str().unwrap_or_default();
            let matches = if kind == "movie" {
                endpoint == "movies"
            } else {
                matches!(endpoint, "tv" | "anime")
            };
            if !matches {
                continue;
            }
            let Some(title) = item["title"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                continue;
            };
            let Some(simkl) = item["ids"]["simkl_id"]
                .as_u64()
                .or_else(|| item["ids"]["simkl"].as_u64())
                .filter(|n| *n > 0)
            else {
                continue;
            };
            result.push(MatchCandidate {
                title: title.chars().take(200).collect(),
                year: item["year"].as_i64().unwrap_or(0),
                meta: format!("simkl:{simkl}"),
                trakt: 0,
                tmdb: number_id(&item["ids"]["tmdb"]),
                poster: simkl_poster(item),
            });
            if result.len() == 10 {
                break;
            }
        }
        Ok(result)
    }
    async fn mdblist_search(&self, kind: &str, query: &str) -> Result<Vec<MatchCandidate>> {
        if self.cfg.service != Mdblist {
            return Err(BAD);
        }
        let query = query.trim();
        if query.is_empty() {
            return Ok(Vec::new());
        }
        let media = if kind == "movie" { "movie" } else { "show" };
        let req = self
            .request(&format!("/search/{media}"), None)
            .query(&[("query", query), ("limit", "10")]);
        let res = self.execute(req).await?;
        let value: Value = res.json().await.map_err(|_| UP)?;
        let mut result = Vec::new();
        for item in value["search"].as_array().into_iter().flatten() {
            let Some(title) = item["title"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                continue;
            };
            let Some(meta) = mdblist_meta_from_ids(&item["ids"]) else {
                continue;
            };
            result.push(MatchCandidate {
                title: title.chars().take(200).collect(),
                year: item["year"].as_i64().unwrap_or(0),
                meta,
                trakt: 0,
                tmdb: number_id(&item["ids"]["tmdbid"]).or_else(|| number_id(&item["ids"]["tmdb"])),
                poster: None,
            });
        }
        Ok(result)
    }
    pub(crate) async fn match_seasons(&self, trakt: i64, meta: &str) -> Result<Vec<(u32, usize)>> {
        if self.cfg.service == Trakt {
            self.trakt_seasons(trakt, meta).await
        } else {
            Ok(Vec::new())
        }
    }
    pub(crate) async fn retry_delay(&self) -> u64 {
        self.wetrakr_cooldown
            .lock()
            .await
            .map(|end| {
                end.saturating_duration_since(std::time::Instant::now())
                    .as_secs()
                    + 1
            })
            .unwrap_or(60)
    }

    pub(crate) async fn send_batch(&self, changes: &[&crate::replica::Change]) -> Result<()> {
        let first = changes.first().ok_or(BAD)?;
        let Some((path, mut body)) = self.payload(&first.kind, &first.event)? else {
            return Ok(());
        };
        for change in &changes[1..] {
            let (other, mut data) = self.payload(&change.kind, &change.event)?.ok_or(BAD)?;
            if other != path || change.kind != first.kind {
                return Err(BAD);
            }
            let key = if first.kind == "movie" {
                "movies"
            } else {
                "shows"
            };
            body[key]
                .as_array_mut()
                .ok_or(BAD)?
                .append(data[key].as_array_mut().ok_or(BAD)?);
        }
        self.write(&path, body).await
    }

    fn payload(&self, kind: &str, e: &Event) -> Result<Option<(String, Value)>> {
        let service = self.cfg.service;
        let movie = kind == "movie";
        let ids = identifiers(e)?;
        let favourite = matches!(e.event.as_str(), "watchlisted" | "unwatchlisted");
        let rating = matches!(e.event.as_str(), "rated" | "unrated");
        let remove = e.event.starts_with("un");
        if !movie && !favourite && !rating && (e.season.is_none() || e.episode.is_none()) {
            return Err(BAD);
        }
        if e.episode.is_some() && e.season.is_none() {
            return Err(BAD);
        }
        if e.event == "pause" || (e.event == "stop" && !e.played) {
            let progress = (100.0 * e.position_ms.ok_or(BAD)? as f64
                / e.duration_ms.filter(|n| *n > 0).ok_or(BAD)? as f64)
                .min(99.9);
            // Providers validate decimal precision strictly (MDBList allows 5 digits total).
            let progress = (progress * 100.0).round() / 100.0;
            if service == Trakt && progress < 1.0 {
                // Trakt discards scrobbles below 1% with HTTP 422; not a retryable failure.
                return Ok(None);
            }
            let body = if movie {
                json!({"movie":{"ids":ids},"progress":progress})
            } else if service == Mdblist {
                json!({"show":{"ids":ids,"season":e.season,"episode":e.episode},"progress":progress})
            } else {
                json!({"show":{"ids":ids},"episode":{"season":e.season,"number":e.episode},"progress":progress})
            };
            let path = if service == Mdblist {
                "/scrobble/pause?min_progress=100"
            } else {
                "/scrobble/pause"
            };
            return Ok(Some((path.into(), body)));
        }
        let mut leaf = json!({});
        let path = if rating {
            if service == Simkl && e.season.is_some() {
                return Err(StatusCode::UNPROCESSABLE_ENTITY);
            }
            if let Some(r) = e.rating.filter(|_| !remove) {
                leaf["rating"] = match service {
                    Wetrakr => json!(r),
                    Mdblist => json!((r.max(1.) * 2.).round() / 2.),
                    _ => json!(r.round().max(1.) as u8),
                }
            }
            "/sync/ratings"
        } else {
            if !favourite && !remove && e.at > 0 {
                leaf[if service == Wetrakr {
                    "tracked_at"
                } else {
                    "watched_at"
                }] = json!(DateTime::from_timestamp(e.at, 0).ok_or(BAD)?.to_rfc3339());
            }
            match service {
                Wetrakr => {
                    leaf["status"] = json!(if favourite { "planning" } else { "watched" });
                    "/sync/tracking"
                }
                Mdblist if favourite => {
                    if remove {
                        "/watchlist/items"
                    } else {
                        "/watchlist/items/add"
                    }
                }
                Mdblist => "/sync/watched",
                Trakt if favourite => "/sync/watchlist",
                Simkl if favourite && !remove => {
                    leaf["to"] = json!("plantowatch");
                    "/sync/add-to-list"
                }
                Simkl if remove && (favourite || movie) => {
                    // A bare Simkl remove deletes the entire library entry, including history.
                    return Err(StatusCode::UNPROCESSABLE_ENTITY);
                }
                _ => "/sync/history",
            }
        };
        let mut target = if let Some(season) = e.season.filter(|_| !movie && !favourite) {
            if let Some(n) = e.episode {
                leaf["number"] = json!(n);
                leaf = json!({"episodes":[leaf]})
            }
            leaf["number"] = json!(season);
            json!({"seasons":[leaf]})
        } else {
            leaf
        };
        target["ids"] = ids;
        let mut body = if movie {
            json!({"movies":[target]})
        } else {
            json!({"shows":[target]})
        };
        if service == Wetrakr && !rating && !remove && !favourite {
            body["allow_rewatch"] = json!(true)
        }
        let suffix = if remove {
            if service == Wetrakr && !rating && !favourite {
                "/remove/all"
            } else {
                "/remove"
            }
        } else {
            ""
        };
        Ok(Some((format!("{path}{suffix}"), body)))
    }
}
