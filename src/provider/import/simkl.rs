use super::*;
use std::collections::BTreeMap;

type Rows = BTreeMap<(&'static str, u64), Arc<Value>>;
#[derive(Default, Clone)]
pub(crate) struct SimklCache {
    signal: Value,
    rows: Rows,
}

fn rows(mut data: Value) -> Result<Rows> {
    let mut result = Rows::new();
    if data.is_null() {
        return Ok(result);
    }
    let object = data.as_object_mut().ok_or(UP)?;
    if !object.is_empty()
        && !["movies", "shows", "anime"]
            .iter()
            .any(|k| object.contains_key(*k))
    {
        return Err(UP);
    }
    for kind in ["movies", "shows", "anime"] {
        let Some(group) = object.remove(kind) else {
            continue;
        };
        let Value::Array(entries) = group else {
            return Err(UP);
        };
        for entry in entries {
            let title = first(&[&entry["movie"], &entry["show"], &entry["anime"]]);
            let id = title["ids"]["simkl"].as_u64().ok_or(UP)?;
            result.insert((kind, id), Arc::new(entry));
        }
    }
    Ok(result)
}
impl Remote {
    pub(super) async fn simkl_runtime(&self, session: &mut Value) {
        let (kind, field, path) = if session["movie"].is_object() {
            ("movies", "movie", "movies")
        } else if session["anime"].is_object() {
            ("anime", "anime", "anime")
        } else {
            ("shows", "show", "tv")
        };
        let Some(id) = session[field]["ids"]["simkl"].as_u64() else {
            return;
        };
        let title = if field == "movie" { "movie" } else { "show" };
        let cached = self
            .cache
            .lock()
            .await
            .as_ref()
            .and_then(|c| c.rows.get(&(kind, id)))
            .and_then(|r| r[title]["runtime"].as_u64())
            .filter(|n| *n > 0);
        if let Some(minutes) = cached {
            session["runtime"] = json!(minutes);
            return;
        }
        // A paused movie need not be in the library. Keep its percentage if details are unavailable.
        let request = self.request(&format!("/{path}/{id}?extended=full"), None);
        if let Ok(response) = self.execute(request).await
            && let Ok(detail) = response.json::<Value>().await
        {
            session["runtime"] = detail["runtime"].clone();
        }
    }

    async fn simkl_rows(&self, path: &str, since: Option<&str>) -> Result<Rows> {
        let mut req = self.request(path, None);
        if let Some(date) = since {
            req = req.query(&[("date_from", date)])
        }
        rows(self.execute(req).await?.json().await.map_err(|_| UP)?)
    }
    pub(super) async fn simkl_library(&self, out: &mut Snapshot) -> Result<()> {
        let mut cache = self.cache.lock().await;
        // Read the watermark first: changes during a pull must be fetched next time.
        let signal = self
            .execute(self.request("/sync/activities", None))
            .await?
            .json::<Value>()
            .await
            .map_err(|_| UP)?;
        let all = signal["all"].as_str().ok_or(UP)?;
        let mut next = cache.as_ref().cloned().unwrap_or_default();
        let since = next.signal["all"].as_str();
        if since != Some(all) {
            let moved = |field: &str| {
                ["movies", "tv_shows", "anime"]
                    .iter()
                    .any(|k| next.signal[k][field] != signal[k][field])
            };
            next.rows.extend(
                self.simkl_rows(
                    "/sync/all-items?extended=full&episode_watched_at=yes&include_all_episodes=yes",
                    since,
                )
                .await?,
            );
            if since.is_some() && self.features().ratings && moved("rated_at") {
                for (key, update) in self.simkl_rows("/sync/ratings", since).await? {
                    // A ratings response has no episode details. Never replace the whole series.
                    let old = Arc::make_mut(next.rows.get_mut(&key).ok_or(UP)?);
                    old["user_rating"] = update.get("user_rating").ok_or(UP)?.clone();
                    old["user_rated_at"] = update["user_rated_at"].clone();
                }
            }
            if since.is_some() && moved("removed_from_list") {
                let ids = self
                    .simkl_rows("/sync/all-items?extended=simkl_ids_only", None)
                    .await?;
                next.rows.retain(|key, _| ids.contains_key(key));
            }
            next.signal = signal;
        }
        for ((kind, _), row) in &next.rows {
            out.row(Library, kind, row)?;
        }
        // Publish only after every delta, removal reconciliation and conversion succeeds.
        *cache = Some(next);
        Ok(())
    }
}
