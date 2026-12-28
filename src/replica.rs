//! One-way replication. Only confirmed primary events and primary reads enter this outbox.
use super::*;

pub(crate) const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS replicas(
    account TEXT NOT NULL, source TEXT NOT NULL, target TEXT PRIMARY KEY,
    service TEXT NOT NULL, features TEXT NOT NULL, paused INTEGER NOT NULL DEFAULT 0,
    cooldown INTEGER NOT NULL DEFAULT 0, CHECK(source<>target));
CREATE INDEX IF NOT EXISTS replica_account ON replicas(account);
CREATE TABLE IF NOT EXISTS replica_items(
    id INTEGER PRIMARY KEY AUTOINCREMENT, target TEXT NOT NULL, item TEXT NOT NULL,
    stamp INTEGER NOT NULL, value TEXT NOT NULL, payload TEXT, attempts INTEGER NOT NULL DEFAULT 0,
    due INTEGER NOT NULL DEFAULT 0, error INTEGER, UNIQUE(target,item));
CREATE INDEX IF NOT EXISTS replica_pending ON replica_items(target,due) WHERE payload IS NOT NULL;
CREATE TABLE IF NOT EXISTS replica_mappings(
    target TEXT NOT NULL, source_meta TEXT NOT NULL, kind TEXT NOT NULL,
    season INTEGER NOT NULL DEFAULT -1, target_meta TEXT NOT NULL,
    target_season INTEGER NOT NULL DEFAULT -1, target_title TEXT NOT NULL DEFAULT '',
    target_year INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY(target,source_meta,kind,season));
CREATE TRIGGER IF NOT EXISTS replica_cleanup AFTER DELETE ON replicas BEGIN
    DELETE FROM replica_items WHERE target=old.target;
END;
CREATE TRIGGER IF NOT EXISTS replica_mappings_cleanup AFTER DELETE ON replicas BEGIN
    DELETE FROM replica_mappings WHERE target=old.target;
END;
CREATE TRIGGER IF NOT EXISTS replica_unlink AFTER DELETE ON connections BEGIN
    DELETE FROM replicas WHERE source=old.binding OR target=old.binding;
END;
CREATE TRIGGER IF NOT EXISTS replica_relink AFTER UPDATE OF binding ON connections WHEN old.binding<>new.binding BEGIN
    DELETE FROM replicas WHERE source=old.binding OR target=old.binding;
END;
CREATE TRIGGER IF NOT EXISTS replica_switch AFTER UPDATE OF service ON active_trackers WHEN old.service<>new.service BEGIN
    DELETE FROM replicas WHERE source=(SELECT binding FROM connections WHERE access=old.access AND service=old.service);
END;";

#[derive(Serialize, Deserialize)]
pub(crate) struct Change {
    pub initial: bool,
    pub kind: String,
    pub event: Event,
}

impl Change {
    pub fn field(&self) -> &'static str {
        self.event.field()
    }
    pub fn key(&self) -> String {
        let (target, field) = self.event.ordering_key(&self.kind);
        format!("{field}:{target}")
    }
    pub fn value(&self) -> String {
        let e = &self.event;
        if e.event.starts_with("un") {
            return "removed".into();
        }
        match self.field() {
            "rating" => e.rating.unwrap_or_default().to_string(),
            "progress" => format!(
                "{:.1} %",
                e.position_ms.unwrap_or_default() as f64 * 100.0
                    / e.duration_ms.unwrap_or(1) as f64
            ),
            _ => "present".into(),
        }
    }
    fn enabled(&self, f: Features) -> bool {
        match self.field() {
            "rating" => f.ratings,
            "progress" => {
                f.progress
                    && self.event.duration_ms.is_some_and(|d| d > 0)
                    && self.event.position_ms.is_some()
            }
            "favourite" => f.favourites,
            _ => f.history,
        }
    }
    pub fn supported(&self, dest: &str, f: Features) -> bool {
        let e = &self.event;
        let unsafe_simkl = dest == "simkl"
            && ((self.field() == "rating" && e.season.is_some())
                || e.event == "unwatchlisted"
                || (self.kind == "movie" && e.event == "unplayed"));
        self.enabled(f) && !unsafe_simkl
    }
}

pub(crate) type Library = HashMap<String, Change>;

// Snapshot.items is limited to 500 by the protocol response. Normalize before
// that step, including watched entries for which the provider has no date.
pub(crate) fn library(snapshot: &Snapshot) -> Library {
    let mut result = Library::new();
    let mut add = |kind: &str, id: &str, name: &str, row: &Value, season, episode| {
        let mut event = Event {
            id: String::new(),
            event: name.into(),
            at: row["at"].as_i64().unwrap_or(0),
            meta_id: id.into(),
            video_id: None,
            season,
            episode,
            rating: row["rating"].as_f64(),
            ids: None,
            position_ms: row["positionMs"].as_u64(),
            duration_ms: row["durationMs"].as_u64(),
            played: name == "played",
        };
        if name == "pause"
            && event.duration_ms.is_none()
            && let Some(percent) = row["progressPercent"].as_f64()
        {
            // Scrobble APIs consume only the ratio, not the actual runtime.
            event.duration_ms = Some(10000);
            event.position_ms = Some((percent * 100.0).round() as u64);
        }
        let change = Change {
            initial: false,
            kind: kind.into(),
            event,
        };
        let key = change.key();
        if result
            .get(&key)
            .is_none_or(|old| old.event.at < change.event.at)
        {
            result.insert(key, change);
        }
    };
    for (name, rows) in [
        (
            "watchlisted",
            snapshot.watchlist.as_deref().unwrap_or_default(),
        ),
        ("rated", snapshot.ratings.as_deref().unwrap_or_default()),
        ("pause", snapshot.items.as_slice()),
    ] {
        for row in rows {
            let (Some(kind), Some(id)) = (row["type"].as_str(), row["metaId"].as_str()) else {
                continue;
            };
            let name = if name == "pause" && row["played"] == true {
                "played"
            } else {
                name
            };
            let number = |k: &str| row[k].as_u64().and_then(|v| u32::try_from(v).ok());
            add(kind, id, name, row, number("season"), number("episode"));
        }
    }
    if let Some(watched) = &snapshot.watched {
        for movie in watched["movies"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
        {
            add("movie", movie, "played", &Value::Null, None, None);
        }
        for video in watched["episodes"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
        {
            let mut parts = video.rsplitn(3, ':');
            if let (Some(ep), Some(season), Some(id)) = (parts.next(), parts.next(), parts.next())
                && let (Ok(s), Ok(n)) = (season.parse(), ep.parse())
            {
                add("series", id, "played", &Value::Null, Some(s), Some(n));
            }
        }
    }
    let stale: Vec<_> = result
        .iter()
        .filter_map(|(key, change)| {
            let id = key.strip_prefix("progress:")?;
            let finished = result.get(&format!("history:{id}"));
            (change.event.position_ms.is_none()
                || finished.is_some_and(|h| h.event.at > change.event.at))
            .then(|| key.clone())
        })
        .collect();
    for key in stale {
        result.remove(&key);
    }
    result
}

pub(crate) fn store(
    db: &Connection,
    target: &str,
    change: &Change,
    pending: bool,
) -> rusqlite::Result<()> {
    let payload = pending
        .then(|| {
            serde_json::to_string(change)
                .map_err(|e| rusqlite::Error::ToSqlConversionFailure(Box::new(e)))
        })
        .transpose()?;
    db.prepare_cached(
        "INSERT OR REPLACE INTO replica_items(target,item,stamp,value,payload) VALUES(?,?,?,?,?)",
    )?
    .execute(params![
        target,
        change.key(),
        change.event.at,
        change.value(),
        payload
    ])?;
    if change.field() == "history" && change.event.at > 0 && !change.initial {
        let key = format!("progress:{}", change.event.ordering_key(&change.kind).0);
        db.execute(
            "UPDATE replica_items SET payload=NULL,error=NULL WHERE target=? AND item=? AND stamp<=?",
            params![target,key,change.event.at])?;
    }
    Ok(())
}

struct Destination {
    target: String,
    service: String,
    features: Features,
    since: i64,
}

fn destinations(
    db: &Connection,
    account: &str,
    source: &str,
) -> rusqlite::Result<Vec<Destination>> {
    let mut stmt = db.prepare_cached(
        "SELECT r.target,r.service,r.features,r.since FROM replicas r
         JOIN connections c ON c.binding=r.source
         JOIN connections t ON t.binding=r.target AND t.access=c.access AND t.service=r.service
         WHERE r.account=? AND c.service=?",
    )?;
    let rows = stmt.query_map(params![account, source], |row| {
        Ok((
            row.get(0)?,
            row.get(1)?,
            row.get::<_, String>(2)?,
            row.get(3)?,
        ))
    })?;
    let mut targets = Vec::new();
    for row in rows {
        let (target, service, raw, since) = row?;
        // Never repeat an accepted primary write because one replica is corrupt.
        if let Ok(features) = serde_json::from_str(&raw) {
            targets.push(Destination {
                target,
                service,
                features,
                since,
            });
        }
    }
    Ok(targets)
}

pub(crate) fn push(
    db: &Connection,
    account: &str,
    source: &str,
    kind: &str,
    event: &Event,
) -> rusqlite::Result<()> {
    let targets = destinations(db, account, source)?;
    if targets.is_empty() {
        return Ok(());
    }
    let mut change = Change {
        initial: false,
        kind: kind.into(),
        event: event.clone(),
    };
    change.event.id.clear();
    change.event.video_id = None;
    change.event.ids = provider::identifiers(event).ok();
    for Destination {
        target,
        service,
        features,
        since,
    } in targets
    {
        if since > 0 && event.at < since {
            continue;
        }
        let supported = change.supported(&service, features);
        if !change.enabled(features) || (!supported && !event.event.starts_with("un")) {
            continue;
        }
        let newer: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM replica_items WHERE target=? AND item=? AND stamp>?)",
            params![target, change.key(), event.at],
            |r| r.get(0),
        )?;
        if !newer {
            // An unsupported removal still cancels an older queued addition.
            store(db, &target, &change, supported)?;
        }
    }
    Ok(())
}

pub(crate) async fn observe<T: Tracker>(
    app: &App<T>,
    token: &str,
    account: &Arc<Account<T>>,
    snapshot: &Snapshot,
) -> Result<()> {
    let key = digest(token);
    let source = account.tracker.name();
    let targets = destinations(&*app.db.lock().await, &key, source).map_err(|_| INTERNAL)?;
    if targets.is_empty() {
        return Ok(());
    }
    let current = library(snapshot);
    let accounts = app.accounts.read().await;
    if !accounts.get(&key).is_some_and(|a| Arc::ptr_eq(a, account)) {
        return Ok(());
    }
    let mut db = app.db.lock().await;
    let tx = db.transaction().map_err(|_| INTERNAL)?;
    for Destination {
        target,
        service,
        features,
        since,
    } in destinations(&tx, &key, source).map_err(|_| INTERNAL)?
    {
        let mut query = tx
            .prepare("SELECT item,stamp,value FROM replica_items WHERE target=?")
            .map_err(|_| INTERNAL)?;
        let seen = query
            .query_map([&target], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    (r.get::<_, i64>(1)?, r.get::<_, String>(2)?),
                ))
            })
            .map_err(|_| INTERNAL)?
            .collect::<rusqlite::Result<HashMap<_, _>>>()
            .map_err(|_| INTERNAL)?;
        for (item, change) in &current {
            if (change.event.at > 0 && change.event.at < since)
                || !change.supported(&service, features)
            {
                continue;
            }
            if let Some((at, value)) = seen.get(item)
                && (*value == change.value()
                    || (change.event.at > 0 && change.event.at <= *at)
                    || (value == "removed" && change.event.at == 0))
            {
                continue;
            }
            // Missing entries never imply removal. Only explicit pushes remove.
            store(&tx, &target, change, true).map_err(|_| INTERNAL)?;
        }
    }
    tx.commit().map_err(|_| INTERNAL)
}
