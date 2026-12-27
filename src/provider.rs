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
pub struct Remote {
    cfg: Config,
    http: Client,
    base: String,
    cache: Mutex<Option<import::SimklCache>>,
    wetrakr_cache: Mutex<Option<import::WetrakrCache>>,
    wetrakr_cooldown: Mutex<Option<std::time::Instant>>,
    snapshot: Mutex<Option<(std::time::Instant, Snapshot)>>,
    refresh_interval: Duration,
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
            snapshot: Mutex::new(None),
            refresh_interval: refresh_interval(),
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
    async fn invalidate_snapshot(&self) {
        self.snapshot.lock().await.take();
        if self.cfg.service == Wetrakr
            && let Some(cache) = self.wetrakr_cache.lock().await.as_mut()
        {
            cache.mark_stale();
        }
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
        if self.cfg.service == Wetrakr && status == StatusCode::TOO_MANY_REQUESTS {
            let delay = wetrakr_retry_delay(&res);
            *self.wetrakr_cooldown.lock().await =
                Some(std::time::Instant::now() + Duration::from_secs(delay));
            eprintln!("provider wetrakr rate limited; retry after {delay}s");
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
fn refresh_interval() -> Duration {
    let configured = std::env::var("PROVIDER_REFRESH_SECONDS")
        .ok()
        .and_then(|value| value.trim().parse::<u64>().ok());
    #[cfg(test)]
    let default = 0;
    #[cfg(not(test))]
    let default = 7_200;
    let seconds = configured.unwrap_or(default);
    if seconds == 0 {
        Duration::ZERO
    } else {
        Duration::from_secs(seconds.clamp(120, 86_400))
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
fn identifiers(e: &Event) -> Result<Value> {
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
    if ids.as_object().is_none_or(|ids| ids.is_empty()) {
        return Err(BAD);
    }
    Ok(ids)
}
fn valid_imdb(s: &str) -> bool {
    s.strip_prefix("tt")
        .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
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
        if !self.refresh_interval.is_zero()
            && let Some((at, snapshot)) = self.snapshot.lock().await.as_ref()
            && at.elapsed() < self.refresh_interval
        {
            return Ok(snapshot.clone());
        }
        let snapshot = self.load().await?;
        if !self.refresh_interval.is_zero() {
            *self.snapshot.lock().await = Some((std::time::Instant::now(), snapshot.clone()));
        }
        Ok(snapshot)
    }
    async fn send(&self, kind: &str, e: &Event) -> Result<()> {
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
            if service == Trakt && progress < 1.0 {
                // Trakt discards scrobbles below 1% with HTTP 422; not a retryable failure.
                return Ok(());
            }
            let body = if movie {
                json!({"movie":{"ids":ids},"progress":progress})
            } else if service == Mdblist {
                json!({"show":{"ids":ids,"season":e.season,"episode":e.episode},"progress":progress})
            } else {
                json!({"show":{"ids":ids},"episode":{"season":e.season,"number":e.episode},"progress":progress})
            };
            return self
                .write(
                    if service == Mdblist {
                        "/scrobble/pause?min_progress=100"
                    } else {
                        "/scrobble/pause"
                    },
                    body,
                )
                .await;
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
            if !favourite && !remove {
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
        self.write(&format!("{path}{suffix}"), body).await?;
        // The next pull must query the provider again so the write is reflected.
        self.invalidate_snapshot().await;
        // Keep Simkl's watermark after writes: /activities signals the resulting delta.
        Ok(())
    }
}
