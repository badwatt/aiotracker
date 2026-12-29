use super::*;
mod simkl;
#[cfg(test)]
mod simkl_test;
mod wetrakr;
pub(crate) use simkl::SimklCache;
pub(crate) use wetrakr::WetrakrCache;

pub(crate) struct ActivityCache {
    activities: Value,
    snapshot: Snapshot,
    pub(super) progress_dirty: bool,
}

// Only skip library requests when the entire remaining activity document
// matches. Unknown fields and changes to `all` alone force a full refresh.
fn only_playback_changed(old: &Value, new: &Value) -> bool {
    fn without_playback(mut value: Value) -> Value {
        if let Some(fields) = value.as_object_mut() {
            fields.remove("all");
            fields.remove("paused_at");
            for key in ["movies", "episodes"] {
                if let Some(section) = fields.get_mut(key).and_then(Value::as_object_mut) {
                    section.remove("paused_at");
                }
            }
        }
        value
    }
    ["/paused_at", "/movies/paused_at", "/episodes/paused_at"]
        .iter()
        .any(|path| old.pointer(path) != new.pointer(path))
        && without_playback(old.clone()) == without_playback(new.clone())
}

fn timestamp(v: &Value) -> Option<i64> {
    v.as_i64().or_else(|| {
        DateTime::parse_from_rfc3339(v.as_str()?)
            .ok()
            .map(|d| d.timestamp())
    })
}
fn media_id(v: &Value) -> Option<String> {
    let ids = &v["ids"];
    if let Some(id) = ids["imdb"]
        .as_str()
        .or(v["imdb_id"].as_str())
        .filter(|s| valid_imdb(s))
    {
        return Some(id.into());
    }
    for key in ["tmdb", "tvdb"] {
        if let Some(id) = ids[key]
            .as_u64()
            .or_else(|| ids[key].as_str()?.parse().ok())
            .filter(|n| *n > 0)
        {
            return Some(format!("{key}:{id}"));
        }
    }
    None
}
fn array(v: &Value) -> Result<&[Value]> {
    v.as_array().map(Vec::as_slice).ok_or(UP)
}
fn first<'a>(values: &[&'a Value]) -> &'a Value {
    values
        .iter()
        .copied()
        .find(|v| !v.is_null())
        .unwrap_or(&Value::Null)
}
#[derive(PartialEq, Clone, Copy)]
enum List {
    History,
    Watchlist,
    Rating,
    Playback,
    Library,
}
use List::*;
impl Snapshot {
    fn row(&mut self, mut list: List, target: &str, r: &Value) -> Result<()> {
        let episode = first(&[&r["episode"], r]);
        let movie = target == "movies" || !r["movie"].is_null() || r["type"] == "movie";
        let title = if movie {
            first(&[&r["movie"], r])
        } else {
            first(&[
                &r["show"],
                &r["anime"],
                &episode["show"],
                &r["season"]["show"],
                r,
            ])
        };
        let Some(id) = media_id(title) else {
            if title["ids"].is_object() {
                return Ok(());
            }
            return Err(UP);
        };
        let mut item = json!({"type":if movie{"movie"}else{"series"},"metaId":id});
        if list == Library {
            if r["status"] == "plantowatch" && self.watchlist.is_some() {
                self.row(Watchlist, target, r)?;
            }
            if r["user_rating"].is_number() && self.ratings.is_some() {
                self.row(Rating, target, r)?;
            }
            if self.watched.is_none()
                || (movie && r["status"] != "completed" && r["last_watched_at"].is_null())
            {
                return Ok(());
            }
            list = History;
        }
        if list == History && !movie && matches!(target, "shows" | "anime") {
            let Some(seasons) = r["seasons"].as_array() else {
                return Ok(());
            };
            for season in seasons {
                let s = season["number"].as_u64().ok_or(UP)?;
                let Some(episodes) = season["episodes"].as_array() else {
                    continue;
                };
                for ep in episodes {
                    if ep["watched"] == false || ep["plays"].as_u64() == Some(0) {
                        continue;
                    }
                    let n = ep["number"].as_u64().ok_or(UP)?;
                    self.record(item.clone(), format!("{id}:{s}:{n}"), Some((s, n)), ep)?;
                }
            }
            return Ok(());
        }
        let mut video = id.clone();
        let mut numbers = None;
        if !movie && (target == "episodes" || list == Playback || r["type"] == "episode") {
            let s = first(&[&episode["season"], &episode["season_number"]])
                .as_u64()
                .ok_or(UP)?;
            let n = episode["number"].as_u64().ok_or(UP)?;
            numbers = Some((s, n));
            video = format!("{id}:{s}:{n}");
            item["videoId"] = json!(video);
            item["season"] = json!(s);
            item["episode"] = json!(n);
        } else if target == "seasons" {
            item["season"] = json!(
                first(&[&r["season"]["number"], &r["season_number"], &r["number"]])
                    .as_u64()
                    .ok_or(UP)?
            )
        }
        match list {
            History => self.record(item, video, numbers, r)?,
            Watchlist => {
                if let Some(at) = [
                    "listed_at",
                    "added_to_watchlist_at",
                    "added_at",
                    "tracked_at",
                    "date_added",
                ]
                .iter()
                .find_map(|k| timestamp(&r[k]))
                {
                    item["at"] = json!(at)
                }
                self.watchlist.as_mut().ok_or(UP)?.push(item)
            }
            Rating => {
                let user = &r["interactions"]["user"]["rating"];
                let rating = first(&[
                    &r["rating_precise"],
                    &r["rating"],
                    &r["user_rating"],
                    &user["rating"],
                ]);
                if !rating.is_number() {
                    return Err(UP);
                }
                item["rating"] = rating.clone();
                if let Some(at) = timestamp(first(&[
                    &r["rated_at"],
                    &r["user_rated_at"],
                    &user["rated_at"],
                ])) {
                    item["at"] = json!(at)
                }
                self.ratings.as_mut().ok_or(UP)?.push(item)
            }
            Playback => {
                let p = &r["playback"];
                let raw_progress = first(&[&r["progress"], &p["progress_percent"]]);
                let progress = raw_progress
                    .as_f64()
                    .or_else(|| raw_progress.as_str()?.trim().parse::<f64>().ok())
                    .ok_or(UP)?;
                item["progressPercent"] = json!(progress);
                // AIOStreams needs a runtime for percentage-only imports on a fresh profile.
                let minutes = [&r["episode"]["runtime"], &r["runtime"], &title["runtime"]]
                    .into_iter()
                    .filter_map(Value::as_f64)
                    .find(|n| *n > 0.0);
                if let Some(seconds) = p["runtime_seconds"]
                    .as_f64()
                    .filter(|n| *n > 0.0)
                    .or_else(|| minutes.map(|m| m * 60.0))
                {
                    item["durationMs"] = json!((seconds * 1000.0).round() as u64);
                    item["positionMs"] = json!((seconds * 10.0 * progress).round() as u64);
                }
                item["videoId"] = json!(video);
                item["played"] = json!(false);
                if let Some(at) = timestamp(first(&[
                    &r["paused_at"],
                    &r["updated_at"],
                    &p["tracked_at"],
                ])) {
                    item["at"] = json!(at)
                }
                self.items.push(item)
            }
            Library => return Err(UP),
        }
        Ok(())
    }
    fn record(
        &mut self,
        mut item: Value,
        video: String,
        numbers: Option<(u64, u64)>,
        r: &Value,
    ) -> Result<()> {
        let key = if numbers.is_some() {
            "episodes"
        } else {
            "movies"
        };
        self.watched.as_mut().ok_or(UP)?[key]
            .as_array_mut()
            .ok_or(UP)?
            .push(json!(video));
        if let Some(at) = timestamp(first(&[&r["last_watched_at"], &r["watched_at"]])) {
            item["videoId"] = json!(video);
            item["played"] = json!(true);
            item["at"] = json!(at);
            if let Some((s, n)) = numbers {
                item["season"] = json!(s);
                item["episode"] = json!(n)
            }
            self.items.push(item)
        }
        Ok(())
    }
}
impl Remote {
    async fn pages(&self, out: &mut Snapshot, list: List, target: &str, path: &str) -> Result<()> {
        let svc = self.cfg.service;
        const MAX_PAGES: u32 = 1000;
        let mut cursor = String::new();
        let mut cursors = std::collections::HashSet::new();
        let mut page_count = None;
        for page in 1..=MAX_PAGES {
            let mut req = self.request(path, None);
            if svc == Mdblist && list != Playback {
                req = req.query(&[("limit", "1000")]);
                if !cursor.is_empty() {
                    req = req.query(&[("cursor", &cursor)])
                }
            }
            if svc == Wetrakr || svc == Trakt {
                req = req.query(&[("page", page), ("limit", 100)])
            }
            let response = self.execute(req).await?;
            let header_cursor = response.headers().get("x-next-cursor").cloned();
            if matches!(svc, Trakt | Wetrakr) {
                let count = response
                    .headers()
                    .get("x-pagination-page-count")
                    .map(|v| v.to_str().map_err(|_| UP)?.parse::<u32>().map_err(|_| UP))
                    .transpose()?;
                if page == 1 {
                    page_count = count;
                } else if count != page_count {
                    // A partial snapshot could be interpreted as mass deletions.
                    return Err(UP);
                }
                if count.is_some_and(|n| n > MAX_PAGES) {
                    return Err(UP);
                }
            }
            let mut v = response.json::<Value>().await.map_err(|_| UP)?;
            if svc == Mdblist && list != Playback {
                let mut found = false;
                for k in ["movies", "shows", "anime", "seasons", "episodes"] {
                    if v.get(k).is_none() {
                        continue;
                    }
                    let rows = array(&v[k])?;
                    found = true;
                    if list == History && !matches!(k, "movies" | "episodes") {
                        continue;
                    }
                    for r in rows {
                        out.row(list, k, r)?;
                    }
                }
                if !found {
                    return Err(UP);
                }
                if let Some(next) = first(&[&v["pagination"]["next_cursor"], &v["next_cursor"]])
                    .as_str()
                    .or(header_cursor
                        .as_ref()
                        .map(|v| v.to_str().map_err(|_| UP))
                        .transpose()?)
                    .filter(|s| !s.is_empty())
                {
                    if !cursors.insert(next.to_owned()) {
                        return Err(UP);
                    }
                    cursor = next.into();
                    continue;
                }
            } else {
                for row in v.as_array_mut().ok_or(UP)? {
                    if svc == Simkl && list == Playback {
                        self.simkl_runtime(row).await;
                    }
                    out.row(list, target, row)?;
                }
                if page_count.is_some_and(|count| page < count) {
                    continue;
                }
            }
            return Ok(());
        }
        Err(UP)
    }
    pub(super) async fn load(&self) -> Result<Snapshot> {
        match self.cfg.service {
            Wetrakr => self.load_wetrakr().await,
            Trakt | Mdblist => self.load_with_activities().await,
            Simkl => self.load_full().await,
        }
    }
    async fn load_with_activities(&self) -> Result<Snapshot> {
        let response = match self
            .execute(self.request("/sync/last_activities", None))
            .await
        {
            Ok(response) => response,
            Err(error) => {
                if error == StatusCode::TOO_MANY_REQUESTS
                    && let Some(cache) = self.activity_cache.lock().await.as_ref()
                    && !cache.progress_dirty
                {
                    return Ok(cache.snapshot.clone());
                }
                return Err(error);
            }
        };
        let activities: Value = response.json().await.map_err(|_| UP)?;
        if !activities.is_object() {
            return Err(UP);
        }
        let mut cache = self.activity_cache.lock().await;
        if let Some(current) = cache.as_mut() {
            let unchanged = current.activities == activities;
            if unchanged && !current.progress_dirty {
                return Ok(current.snapshot.clone());
            }
            if unchanged || only_playback_changed(&current.activities, &activities) {
                if self.features().progress {
                    let mut playback = Snapshot::default();
                    let path = if self.cfg.service == Trakt {
                        "/sync/playback?extended=full"
                    } else {
                        "/sync/playback"
                    };
                    self.pages(&mut playback, Playback, "", path).await?;
                    // Playback precedes history so equal timestamps prefer resume points.
                    playback.items.extend(
                        current
                            .snapshot
                            .items
                            .drain(..)
                            .filter(|item| item["played"] == true),
                    );
                    current.snapshot.items = playback.items;
                }
                current.activities = activities;
                current.progress_dirty = false;
                return Ok(current.snapshot.clone());
            }
        }
        let snapshot = self.load_full().await?;
        *cache = Some(ActivityCache {
            activities,
            progress_dirty: false,
            snapshot: snapshot.clone(),
        });
        Ok(snapshot)
    }
    async fn load_full(&self) -> Result<Snapshot> {
        let f = self.features();
        let svc = self.cfg.service;
        let mut out = Snapshot {
            watched: f.history.then(|| json!({"movies":[],"episodes":[]})),
            watchlist: f.favourites.then(Vec::new),
            ratings: f.ratings.then(Vec::new),
            items: vec![],
        };
        if svc == Simkl && (f.history || f.favourites || f.ratings) {
            self.simkl_library(&mut out).await?;
        }
        for (enabled, list) in [
            (f.progress, Playback),
            (f.history, History),
            (f.favourites, Watchlist),
            (f.ratings, Rating),
        ] {
            if !enabled {
                continue;
            }
            let (path, targets): (&str, &[&str]) = match (svc, list) {
                (Wetrakr, Playback) => ("/sync/tracking/playing", &["movies", "episodes"]),
                (Trakt, Playback) => ("/sync/playback?extended=full", &[""]),
                (_, Playback) => ("/sync/playback", &[""]),
                (Simkl, _) => continue,
                (Trakt, History) => ("/sync/watched", &["movies", "shows"]),
                (Trakt, Watchlist) => ("/sync/watchlist", &["movies", "shows"]),
                (Wetrakr, History) => ("/sync/tracking/watched", &["movies", "episodes"]),
                (Wetrakr, Watchlist) => ("/sync/tracking/planning", &["movies", "shows"]),
                (Mdblist, History) => ("/sync/watched", &[""]),
                (Mdblist, Watchlist) => ("/watchlist/items", &[""]),
                (Mdblist, Rating) => ("/sync/ratings", &[""]),
                (_, Rating) => ("/sync/ratings", &["movies", "shows", "seasons", "episodes"]),
                _ => return Err(UP),
            };
            for target in targets {
                let route = match (svc, list, *target) {
                    (Trakt, Watchlist, "movies") => {
                        "/sync/watchlist/movies/rank/asc?extended=full".into()
                    }
                    (Trakt, Watchlist, "shows") => {
                        "/sync/watchlist/shows/rank/asc?extended=full".into()
                    }
                    (Trakt, History, "shows") => "/sync/watched/shows?extended=progress".into(),
                    _ if target.is_empty() => path.into(),
                    _ => format!("{path}/{target}"),
                };
                self.pages(&mut out, list, target, &route).await?;
            }
        }
        Ok(out)
    }
}
