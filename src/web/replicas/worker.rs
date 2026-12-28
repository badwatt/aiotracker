use super::*;

#[cfg(test)]
mod tests;

pub(super) fn start(w: &Arc<Web>) {
    let wake = w.app.replication.wake.clone();
    let weak = Arc::downgrade(w);
    tokio::spawn(async move {
        loop {
            let Some(w) = weak.upgrade() else { break };
            let ready = due(&*w.app.db.lock().await);
            if let Ok(targets) = ready {
                for (binding, features) in targets {
                    let gate = w.app.replication.gate(&binding).await;
                    let Ok(guard) = gate.try_lock_owned() else {
                        continue;
                    };
                    let w = w.clone();
                    tokio::spawn(async move {
                        let _guard = guard;
                        if drain(&w, &binding, features).await.is_err() {
                            eprintln!("replica queue unavailable");
                        }
                    });
                }
            }
            drop(w);
            tokio::select! { _=wake.notified()=>{}, _=tokio::time::sleep(Duration::from_secs(5))=>{} }
        }
    });
}

fn due(db: &Connection) -> rusqlite::Result<Vec<(String, Features)>> {
    let mut q = db.prepare_cached(
        "SELECT r.target,r.features FROM replicas r
         JOIN connections c ON c.binding=r.source
         JOIN active_trackers a ON a.access=c.access AND a.service=c.service
         JOIN connections t ON t.binding=r.target AND t.access=c.access AND t.service=r.service
         WHERE r.paused=0 AND r.cooldown<=unixepoch()
         AND EXISTS(SELECT 1 FROM replica_items WHERE target=r.target AND payload IS NOT NULL AND due<=unixepoch())",
    )?;
    let rows = q.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
    let mut ready = Vec::new();
    for row in rows {
        let (target, raw) = row?;
        if let Ok(f) = serde_json::from_str(&raw) {
            ready.push((target, f))
        }
    }
    Ok(ready)
}

struct Job {
    id: i64,
    change: Change,
    attempts: u32,
}
struct Mapping {
    source_meta: String,
    kind: String,
    season: i64,
    target_meta: String,
    target_season: i64,
}
fn apply_mapping(change: &mut Change, mappings: &[Mapping]) {
    let season = change.event.season.map(i64::from).unwrap_or(-1);
    let mapping = mappings
        .iter()
        .find(|m| {
            m.source_meta == change.event.meta_id && m.kind == change.kind && m.season == season
        })
        .or_else(|| {
            mappings.iter().find(|m| {
                m.source_meta == change.event.meta_id && m.kind == change.kind && m.season == -1
            })
        });
    let Some(mapping) = mapping else {
        return;
    };
    change.event.meta_id = mapping.target_meta.clone();
    change.event.ids = None;
    change.event.video_id = None;
    if change.event.season.is_some() && mapping.target_season >= 0 {
        change.event.season = u32::try_from(mapping.target_season).ok();
    }
}
fn jobs(db: &Connection, target: &str) -> Result<Vec<Job>> {
    let mappings = {
        let mut query = db
            .prepare("SELECT source_meta,kind,season,target_meta,target_season FROM replica_mappings WHERE target=?")
            .map_err(|_| INTERNAL)?;
        let rows = query
            .query_map([target], |r| {
                Ok(Mapping {
                    source_meta: r.get(0)?,
                    kind: r.get(1)?,
                    season: r.get(2)?,
                    target_meta: r.get(3)?,
                    target_season: r.get(4)?,
                })
            })
            .map_err(|_| INTERNAL)?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(|_| INTERNAL)?
    };
    let mut query=db.prepare(
          "SELECT id,payload,attempts FROM replica_items WHERE target=? AND payload IS NOT NULL AND due<=unixepoch() ORDER BY stamp,id")
        .map_err(|_|INTERNAL)?;
    let mut result = Vec::new();
    let rows = query
        .query_map([target], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, u32>(2)?,
            ))
        })
        .map_err(|_| INTERNAL)?;
    for row in rows {
        let (id, raw, attempts) = row.map_err(|_| INTERNAL)?;
        let mut change: Change = serde_json::from_str(&raw).map_err(|_| INTERNAL)?;
        apply_mapping(&mut change, &mappings);
        result.push(Job {
            id,
            change,
            attempts,
        });
    }
    Ok(result)
}

fn complete(db: &Connection, id: i64) -> Result<()> {
    // Replacing an item assigns a new id. A late acknowledgement can therefore
    // never discard a newer edit, even if they have the same timestamp.
    db.execute(
        "UPDATE replica_items SET payload=NULL,error=NULL WHERE id=?",
        [id],
    )
    .map_err(|_| INTERNAL)?;
    Ok(())
}

fn retry(
    db: &Connection,
    target: &str,
    batch: &[&Job],
    status: StatusCode,
    delay: u64,
    reading: bool,
) -> Result<()> {
    let permanent = !reading
        && matches!(
            status,
            StatusCode::UNPROCESSABLE_ENTITY | StatusCode::BAD_REQUEST
        );
    let seconds = if permanent && batch.len() == 1 {
        i64::MAX
    } else if permanent {
        1
    } else {
        delay.max(5u64 << batch[0].attempts.min(9)) as i64
    };
    for job in batch {
        db.execute(
            "UPDATE replica_items SET error=?,attempts=attempts+1,due=CASE WHEN ?2=9223372036854775807 THEN ?2 ELSE unixepoch()+?2 END WHERE id=?3",
            params![status.as_u16(),seconds,job.id])
        .map_err(|_|INTERNAL)?;
    }
    if !permanent {
        let reason = if reading {
            "No se pudo leer el destino"
        } else {
            "Envío aplazado"
        };
        let detail = if status == StatusCode::TOO_MANY_REQUESTS {
            format!(
                "{reason} · límite del proveedor · reintento en {}",
                duration_label(seconds)
            )
        } else {
            format!("{reason} (HTTP {})", status.as_u16())
        };
        log(db, target, &detail);
        db.execute(
            "UPDATE replicas SET cooldown=unixepoch()+? WHERE target=?",
            params![seconds, target],
        )
        .map_err(|_| INTERNAL)?;
    }
    Ok(())
}

fn log(db: &Connection, binding: &str, detail: &str) {
    if let Ok((account, service)) = db.query_row(
        "SELECT account,service FROM replicas WHERE target=?",
        [binding],
        |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
    ) {
        record_activity_row(db, &account, &service, "replica", detail);
    }
}

fn reconciled(change: &Change, remote: Option<&Change>) -> bool {
    match remote {
        None => change.event.event.starts_with("un"),
        Some(existing) => {
            change.initial
                || existing.value() == change.value()
                || (existing.event.at > change.event.at && change.event.at > 0)
        }
    }
}

async fn drain(w: &Web, binding: &str, features: Features) -> Result<()> {
    let queue = jobs(&*w.app.db.lock().await, binding)?;
    let Some(first) = queue.first() else {
        return Ok(());
    };
    let needs = |field: &str| queue.iter().any(|job| job.change.field() == field);
    let requested = Features {
        history: features.history && needs("history"),
        progress: features.progress && needs("progress"),
        favourites: features.favourites && needs("favourite"),
        ratings: features.ratings && needs("rating"),
    };
    let remote = remote(w, binding, requested).await?;
    let simkl = remote.name() == "simkl";
    let batch_limit = if simkl { 50 } else { 25 };
    // One comparison per drain, not per title. Also reconciles a previous write
    // whose HTTP response or local acknowledgement was lost during a restart.
    let snapshot = tokio::time::timeout(Duration::from_secs(60), remote.read())
        .await
        .unwrap_or(Err(StatusCode::GATEWAY_TIMEOUT));
    let library = match snapshot {
        Ok(data) => replica::library(&data),
        Err(status) => {
            let delay = remote.retry_delay().await;
            return retry(
                &*w.app.db.lock().await,
                binding,
                &[first],
                status,
                delay,
                true,
            );
        }
    };
    let mut cursor = 0;
    let (mut sent, mut skipped) = (0, 0);
    let (mut rejected, mut split) = (0, 0);
    while cursor < queue.len() {
        let mut batch: Vec<&Job> = Vec::new();
        {
            let db = w.app.db.lock().await;
            while let Some(job) = queue.get(cursor) {
                let c = &job.change;
                if let Some(first) = batch.first()
                    && (batch.len() >= batch_limit
                        || job.attempts > 0
                        || first.attempts > 0
                        || c.field() == "progress"
                        || first.change.field() == "progress"
                        || c.kind != first.change.kind
                        || c.event.event != first.change.event.event)
                {
                    break;
                }
                cursor += 1;
                let current:bool=db.query_row(
            "SELECT EXISTS(SELECT 1 FROM replica_items i JOIN replicas r USING(target) WHERE i.id=? AND r.paused=0 AND i.payload IS NOT NULL)",
            [job.id],
            |r|r.get(0))
        .map_err(|_|INTERNAL)?;
                if !current {
                    continue;
                }
                if reconciled(c, library.get(&c.key())) {
                    complete(&db, job.id)?;
                    skipped += 1;
                    continue;
                }
                batch.push(job);
            }
        }
        if batch.is_empty() {
            continue;
        }
        let changes: Vec<_> = batch.iter().map(|j| &j.change).collect();
        let result = remote.send_batch(&changes).await;
        let delay = if result == Err(StatusCode::TOO_MANY_REQUESTS) {
            remote.retry_delay().await
        } else {
            0
        };
        {
            let db = w.app.db.lock().await;
            match result {
                Ok(()) => {
                    sent += batch.len();
                    for job in &batch {
                        complete(&db, job.id)?;
                    }
                }
                Err(status) => {
                    retry(&db, binding, &batch, status, delay, false)?;
                    if !matches!(
                        status,
                        StatusCode::BAD_REQUEST | StatusCode::UNPROCESSABLE_ENTITY
                    ) {
                        break;
                    }
                    if batch.len() == 1 {
                        rejected += 1;
                    } else {
                        split += 1;
                    }
                }
            }
        }
        // Bound sustained writes even on a large initial import. Simkl allows one POST per second.
        if cursor < queue.len() || simkl {
            tokio::time::sleep(Duration::from_millis(1100)).await;
        }
    }
    if rejected + split > 0 {
        log(
            &*w.app.db.lock().await,
            binding,
            &format!("Elementos rechazados: {rejected} · Lotes para revisión individual: {split}"),
        );
    }
    if sent + skipped > 0 {
        log(
            &*w.app.db.lock().await,
            binding,
            &format!("Cambios enviados: {sent} · Sin cambios en destino: {skipped}"),
        );
    }
    Ok(())
}
