use super::*;
use std::time::{Duration, Instant};

const MIN_REFRESH: Duration = Duration::from_secs(120);

#[derive(Clone, Default)]
pub(crate) struct WetrakrCache {
    signatures: [Option<Value>; 4],
    playback: Option<Vec<Value>>,
    history_watched: Option<Value>,
    history_items: Option<Vec<Value>>,
    watchlist: Option<Vec<Value>>,
    ratings: Option<Vec<Value>>,
    last_checked: Option<Instant>,
}
impl WetrakrCache {
    fn build(&self, f: Features) -> Option<Snapshot> {
        let mut items = Vec::new();
        let watched = if f.history {
            let watched = self.history_watched.clone()?;
            items.extend(self.history_items.clone()?);
            Some(watched)
        } else {
            None
        };
        if f.progress {
            items.extend(self.playback.clone()?);
        }
        let watchlist = if f.favourites {
            Some(self.watchlist.clone()?)
        } else {
            None
        };
        let ratings = if f.ratings {
            Some(self.ratings.clone()?)
        } else {
            None
        };
        Some(Snapshot {
            watched,
            watchlist,
            ratings,
            items,
        })
    }

    #[cfg(test)]
    pub(crate) fn mark_stale(&mut self) {
        self.last_checked = None;
    }
}

fn field_or_section(section: Option<&Value>, field: &str) -> Value {
    section
        .and_then(|value| value.get(field).cloned())
        .or_else(|| section.cloned())
        .unwrap_or(Value::Null)
}
fn signature(activities: &Value, index: usize) -> Value {
    let movies = activities.get("movies");
    let shows = activities.get("shows");
    let episodes = activities.get("episodes");
    match index {
        0 => json!([
            field_or_section(movies, "last_playback_at"),
            field_or_section(episodes, "last_playback_at")
        ]),
        1 => json!([
            movies.cloned().unwrap_or(Value::Null),
            shows.cloned().unwrap_or(Value::Null),
            episodes.cloned().unwrap_or(Value::Null)
        ]),
        2 => json!([
            activities.get("favorites").cloned().unwrap_or(Value::Null),
            field_or_section(movies, "last_tracking_planning_at"),
            field_or_section(movies, "last_tracking_removed_at"),
            field_or_section(shows, "last_tracking_planning_at"),
            field_or_section(shows, "last_tracking_removed_at")
        ]),
        _ => activities.get("ratings").cloned().unwrap_or(Value::Null),
    }
}

impl Remote {
    async fn wetrakr_playback(&self) -> Result<Vec<Value>> {
        let mut part = Snapshot::default();
        for target in ["movies", "episodes"] {
            self.pages(
                &mut part,
                Playback,
                target,
                &format!("/sync/tracking/playing/{target}"),
            )
            .await?;
        }
        Ok(part.items)
    }
    async fn wetrakr_history(&self) -> Result<(Value, Vec<Value>)> {
        let mut part = Snapshot {
            watched: Some(json!({"movies":[],"episodes":[]})),
            ..Default::default()
        };
        for target in ["movies", "episodes"] {
            self.pages(
                &mut part,
                History,
                target,
                &format!("/sync/tracking/watched/{target}"),
            )
            .await?;
        }
        Ok((
            part.watched
                .unwrap_or_else(|| json!({"movies":[],"episodes":[]})),
            part.items,
        ))
    }
    async fn wetrakr_watchlist(&self) -> Result<Vec<Value>> {
        let mut part = Snapshot {
            watchlist: Some(Vec::new()),
            ..Default::default()
        };
        for target in ["movies", "shows"] {
            self.pages(
                &mut part,
                Watchlist,
                target,
                &format!("/sync/tracking/planning/{target}"),
            )
            .await?;
        }
        Ok(part.watchlist.unwrap_or_default())
    }
    async fn wetrakr_ratings(&self) -> Result<Vec<Value>> {
        let mut part = Snapshot {
            ratings: Some(Vec::new()),
            ..Default::default()
        };
        for target in ["movies", "shows", "seasons", "episodes"] {
            self.pages(
                &mut part,
                Rating,
                target,
                &format!("/sync/ratings/{target}"),
            )
            .await?;
        }
        Ok(part.ratings.unwrap_or_default())
    }

    pub(super) async fn load_wetrakr(&self) -> Result<Snapshot> {
        let features = self.features();
        let old = self.wetrakr_cache.lock().await.clone();
        if let Some(cache) = &old {
            if self.wetrakr_rate_limited().await
                && let Some(snapshot) = cache.build(features)
            {
                eprintln!("provider wetrakr serving cached snapshot during rate limit");
                return Ok(snapshot);
            }
            if cache
                .last_checked
                .is_some_and(|at| at.elapsed() < MIN_REFRESH)
                && let Some(snapshot) = cache.build(features)
            {
                return Ok(snapshot);
            }
        }
        let fallback = |error: StatusCode| {
            old.as_ref()
                .and_then(|cache| cache.build(features))
                .map(Ok)
                .unwrap_or(Err(error))
        };
        let activities = match self
            .execute(self.request("/sync/last_activities", None))
            .await
        {
            Ok(response) => match response.json::<Value>().await {
                Ok(value) if value.is_object() => value,
                _ => return fallback(UP),
            },
            Err(error) => return fallback(error),
        };
        let mut next = old.clone().unwrap_or_default();
        let result = async {
            if features.progress
                && (next.playback.is_none()
                    || next.signatures[0].as_ref() != Some(&signature(&activities, 0)))
            {
                next.playback = Some(self.wetrakr_playback().await?);
                next.signatures[0] = Some(signature(&activities, 0));
            }
            if features.history
                && (next.history_watched.is_none()
                    || next.signatures[1].as_ref() != Some(&signature(&activities, 1)))
            {
                let (watched, items) = self.wetrakr_history().await?;
                next.history_watched = Some(watched);
                next.history_items = Some(items);
                next.signatures[1] = Some(signature(&activities, 1));
            }
            if features.favourites
                && (next.watchlist.is_none()
                    || next.signatures[2].as_ref() != Some(&signature(&activities, 2)))
            {
                next.watchlist = Some(self.wetrakr_watchlist().await?);
                next.signatures[2] = Some(signature(&activities, 2));
            }
            if features.ratings
                && (next.ratings.is_none()
                    || next.signatures[3].as_ref() != Some(&signature(&activities, 3)))
            {
                next.ratings = Some(self.wetrakr_ratings().await?);
                next.signatures[3] = Some(signature(&activities, 3));
            }
            Ok::<(), StatusCode>(())
        }
        .await;
        if let Err(error) = result {
            return fallback(error);
        }
        next.last_checked = Some(Instant::now());
        let snapshot = next.build(features).ok_or(UP)?;
        *self.wetrakr_cache.lock().await = Some(next);
        Ok(snapshot)
    }
}
