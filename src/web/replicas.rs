use super::*;
use crate::replica::{self, Change};
use std::sync::Weak;
use tokio::sync::Notify;

mod worker;

#[derive(Default)]
pub(crate) struct Runtime {
    pub(crate) wake: Arc<Notify>,
    gates: Mutex<HashMap<String, Weak<Mutex<()>>>>,
    #[cfg(test)]
    pub(super) origins: Mutex<HashMap<String, String>>,
}
impl Runtime {
    async fn gate(&self, binding: &str) -> Arc<Mutex<()>> {
        let mut gates = self.gates.lock().await;
        gates.retain(|_, g| g.strong_count() > 0);
        if let Some(lock) = gates.get(binding).and_then(Weak::upgrade) {
            return lock;
        }
        let lock = Arc::new(Mutex::new(()));
        gates.insert(binding.into(), Arc::downgrade(&lock));
        lock
    }
}

pub(super) fn start(w: &Arc<Web>) {
    worker::start(w)
}

pub(super) struct Status {
    pub label: String,
    pub configured: bool,
    pub since: String,
    pub rejected: usize,
    pub paused: bool,
    pub options: Vec<(&'static str, &'static str, bool, bool)>,
}

pub(super) fn status(db: &Connection, binding: &str, primary: Features) -> Result<Status> {
    let row = db.query_row(
        "SELECT features,paused,since,
         (SELECT count(*) FROM replica_items WHERE target=r.target AND payload IS NOT NULL AND due<9223372036854775807),
         (SELECT max(error) FROM replica_items WHERE target=r.target AND payload IS NOT NULL AND due<9223372036854775807),
         (SELECT count(*) FROM replica_items WHERE target=r.target AND payload IS NOT NULL AND due=9223372036854775807)
         FROM replicas r WHERE target=?",
        [binding],|r|Ok((r.get::<_,String>(0)?,r.get::<_,bool>(1)?,r.get::<_,i64>(2)?,r.get::<_,usize>(3)?,r.get::<_,Option<u16>>(4)?,r.get::<_,usize>(5)?))
    ).optional().map_err(|_|INTERNAL)?;
    let configured = row.is_some();
    let mut paused = false;
    let mut since = 0;
    let mut rejected = 0;
    let mut features = Features {
        history: true,
        favourites: true,
        ratings: true,
        progress: false,
    };
    let label = if let Some((raw, off, start, pending, error, blocked)) = row {
        features = serde_json::from_str(&raw).map_err(|_| INTERNAL)?;
        paused = off;
        since = start;
        rejected = blocked;
        let mut label = if off {
            "Réplica en pausa".to_string()
        } else {
            "Réplica".to_string()
        };
        if let Some(code) = error {
            label.push_str(&format!(" · HTTP {code}"));
        }
        if pending > 0 {
            label.push_str(&format!(" · {pending} pendientes"));
        }
        if rejected > 0 {
            label.push_str(&format!(" · {rejected} rechazados"));
        }
        if !paused && pending + rejected == 0 {
            label.push_str(" · Al día");
        }
        label
    } else {
        "Conectado".into()
    };
    Ok(Status {
        label,
        configured,
        since: if since > 0 {
            format_time(since)
        } else {
            String::new()
        },
        rejected,
        paused,
        options: vec![
            (
                "favourites",
                "Favoritos",
                features.favourites,
                primary.favourites,
            ),
            ("history", "Historial", features.history, primary.history),
            ("ratings", "Valoraciones", features.ratings, primary.ratings),
            (
                "progress",
                "Continuar viendo",
                features.progress,
                primary.progress,
            ),
        ],
    })
}

struct Pair {
    account: String,
    manifest: String,
    source: Config,
    target: Config,
}
fn pair(db: &Connection, user: &auth::User, service: &str) -> Result<Pair> {
    account::check_session(db, user)?;
    let (manifest,source,target):(String,String,String)=db.query_row(
            "SELECT u.manifest,s.config,t.config FROM users u JOIN active_trackers a USING(access)
        JOIN connections s ON s.access=u.access AND s.service=a.service
        JOIN connections t ON t.access=u.access AND t.service=? AND t.service<>a.service WHERE u.access=? AND json_extract(s.config,'$.token')=s.binding AND json_extract(t.config,'$.token')=t.binding AND json_extract(t.config,'$.service')=t.service",
            params![service,user.access],
            |r|Ok((r.get(0)?,r.get(1)?,r.get(2)?)))
        .optional()
        .map_err(|_|INTERNAL)?.ok_or(StatusCode::CONFLICT)?;
    Ok(Pair {
        account: digest(&manifest),
        manifest,
        source: serde_json::from_str(&source).map_err(|_| INTERNAL)?,
        target: serde_json::from_str(&target).map_err(|_| INTERNAL)?,
    })
}

async fn remote(w: &Web, binding: &str, features: Features) -> Result<Remote> {
    let (json,tokens):(String,String)=w.app.db.lock().await.query_row(
            "SELECT c.config,o.tokens FROM connections c JOIN oauth o ON o.owner=c.access AND o.binding=c.binding WHERE c.binding=?",
            [binding],
            |row|Ok((row.get(0)?,row.get(1)?)))
        .optional()
        .map_err(|_|INTERNAL)?.ok_or(StatusCode::CONFLICT)?;
    let mut cfg: Config = serde_json::from_str(&json).map_err(|_| INTERNAL)?;
    if cfg.token != binding {
        return Err(INTERNAL);
    }
    cfg.features = features;
    let info = ClientInfo::new(
        cfg.service,
        cfg.client_id.clone(),
        format!("{}/oauth/callback/{}", w.base, cfg.service.key()),
    );
    let mut remote = Remote::new(cfg).map_err(|_| BAD)?;
    #[cfg(test)]
    if let Some(base) = w.app.replication.origins.lock().await.get(binding) {
        remote.test_origin(base);
    }
    remote.session = Some(Session {
        info,
        tokens: Arc::new(Mutex::new(
            serde_json::from_str(&tokens).map_err(|_| INTERNAL)?,
        )),
        binding: binding.into(),
        app: Arc::downgrade(&w.app),
    });
    Ok(remote)
}

#[derive(Default)]
pub(super) struct Review {
    pub source: String,
    pub target: String,
    pub service: String,
    pub switch: bool,
    pub new_only: bool,
    pub counts: [usize; 4],
    pub conflicts: Vec<String>,
    pub skipped: usize,
    pub categories: String,
    pub exclusive: usize,
}
#[derive(Serialize, Deserialize)]
struct Plan {
    features: Features,
    new_only: bool,
    entries: Vec<(Change, bool)>,
}
impl Review {
    fn compare(&mut self, source: &Snapshot, target: &Snapshot, features: Features) -> Plan {
        let mut existing = replica::library(target);
        let mut entries = Vec::new();
        for (key, mut change) in replica::library(source) {
            change.initial = true;
            if !change.supported(&self.service, features) {
                continue;
            }
            let missing = match existing.remove(&key) {
                None => true,
                Some(other) => {
                    if change.value() != other.value() {
                        let label = if change.field() == "rating" {
                            "Valoración"
                        } else {
                            "Progreso"
                        };
                        let e = &change.event;
                        let mut title = e.meta_id.clone();
                        if let Some(s) = e.season {
                            title.push_str(&format!(" · T{s}"));
                        }
                        if let Some(n) = e.episode {
                            title.push_str(&format!(" E{n}"));
                        }
                        self.conflicts.push(format!(
                            "{title} · {label}: {} → {}",
                            change.value(),
                            other.value()
                        ));
                    }
                    false
                }
            };
            if missing {
                self.counts[match change.field() {
                    "favourite" => 0,
                    "history" => 1,
                    "rating" => 2,
                    _ => 3,
                }] += 1;
            }
            entries.push((change, missing));
        }
        self.exclusive = existing
            .values()
            .filter(|v| v.supported(&self.service, features))
            .count();
        self.conflicts.sort();
        Plan {
            features,
            entries,
            new_only: false,
        }
    }
}

pub(super) fn display_name(service: provider::Service) -> &'static str {
    match service {
        provider::Service::Trakt => "Trakt",
        provider::Service::Wetrakr => "WeTrakr",
        provider::Service::Mdblist => "MDBList",
        provider::Service::Simkl => "Simkl",
    }
}

pub(super) async fn review(
    w: &Web,
    user: auth::User,
    service: &str,
    options: Option<(Features, bool)>,
) -> Result<Response> {
    let p = pair(&*w.app.db.lock().await, &user, service)?;
    let mut page = w.page("review");
    let mut review = Review {
        source: display_name(p.source.service).into(),
        target: display_name(p.target.service).into(),
        service: service.into(),
        switch: options.is_none(),
        ..Default::default()
    };
    let nonce = random()?;
    let gate = w.app.replication.gate(&p.target.token).await;
    let Ok(_guard) = gate.try_lock() else {
        return dashboard(
            w,
            user,
            "La réplica está procesando cambios. Páusala antes de editarla.",
        )
        .await;
    };
    {
        let db = w.app.db.lock().await;
        db.execute(
            "DELETE FROM replica_previews WHERE expires<=unixepoch()",
            [],
        )
        .map_err(|_| INTERNAL)?;
        db.execute("INSERT OR REPLACE INTO replica_previews(session,nonce,account,source,target,expires) VALUES(?,?,?,?,?,unixepoch()+600)",
            params![user.session,nonce,p.account,p.source.token,p.target.token]).map_err(|_|INTERNAL)?;
    }
    let plan = if let Some((f, new_only)) = options {
        let allowed = p.source.features;
        if f.events().is_empty()
            || f.history && !allowed.history
            || f.favourites && !allowed.favourites
            || f.ratings && !allowed.ratings
            || f.progress && !allowed.progress
        {
            return dashboard(
                w,
                user,
                "Selecciona al menos una categoría activa en el principal.",
            )
            .await;
        }
        review.new_only = new_only;
        let plan = if new_only {
            Plan {
                features: f,
                entries: Vec::new(),
                new_only: true,
            }
        } else {
            let primary = w.app.account(&p.manifest).await?;
            let secondary = remote(w, &p.target.token, f).await?;
            let read = tokio::time::timeout(Duration::from_secs(60), async {
                tokio::try_join!(primary.tracker.read(), secondary.read())
            })
            .await
            .unwrap_or(Err(StatusCode::GATEWAY_TIMEOUT));
            let (source, target) = match read {
            Ok(data) => data,
            Err(status) => return dashboard(
                w,
                user,
                &format!(
                    "No se pudieron comparar las bibliotecas (HTTP {}). No se ha cambiado nada.",
                    status.as_u16()
                ),
            )
            .await,
        };
            review.compare(&source, &target, f)
        };
        serde_json::to_string(&plan).map_err(|_| INTERNAL)?
    } else {
        let f = p.target.features;
        review.categories = [
            (f.favourites, "Favoritos"),
            (f.history, "Historial"),
            (f.ratings, "Valoraciones"),
            (f.progress, "Continuar viendo"),
        ]
        .into_iter()
        .filter_map(|(on, name)| on.then_some(name))
        .collect::<Vec<_>>()
        .join(", ");
        review.skipped = w
            .app
            .db
            .lock()
            .await
            .query_row(
                "SELECT count(*) FROM replicas WHERE account=?",
                [&p.account],
                |r| r.get(0),
            )
            .map_err(|_| INTERNAL)?;
        String::new()
    };
    let db = w.app.db.lock().await;
    let current = pair(&db, &user, service)?;
    if current.source.token != p.source.token || current.target.token != p.target.token {
        return Err(StatusCode::CONFLICT);
    }
    if db
        .execute(
            "UPDATE replica_previews SET plan=? WHERE session=? AND nonce=?",
            params![plan, user.session, nonce],
        )
        .map_err(|_| INTERNAL)?
        != 1
    {
        drop(db);
        return dashboard(
            w,
            user,
            "Los datos han cambiado durante la comparación. Revisa de nuevo la vista previa.",
        )
        .await;
    }
    drop(db);
    page.token = nonce;
    page.review = review;
    page.html()
}

pub(super) async fn reserve(
    w: &Web,
    user: &auth::User,
    service: &str,
) -> Result<tokio::sync::OwnedMutexGuard<()>> {
    let target = pair(&*w.app.db.lock().await, user, service)?.target;
    w.app
        .replication
        .gate(&target.token)
        .await
        .try_lock_owned()
        .map_err(|_| StatusCode::CONFLICT)
}

pub(super) fn consume(
    db: &Connection,
    user: &auth::User,
    service: &str,
    nonce: &str,
    switch: bool,
) -> Result<String> {
    let p = pair(db, user, service)?;
    db.query_row(
            "DELETE FROM replica_previews WHERE session=? AND nonce=? AND source=? AND target=? AND (plan='')=? AND expires>unixepoch() RETURNING plan",
            params![user.session,nonce,p.source.token,p.target.token,switch],
            |r|r.get(0))
        .optional()
        .map_err(|_|INTERNAL)?.ok_or(StatusCode::CONFLICT)
}

#[derive(Deserialize)]
pub(super) struct Action {
    service: String,
    action: String,
    nonce: Option<String>,
}

pub(super) async fn preview(
    State(w): State<Arc<Web>>,
    h: HeaderMap,
    Form(f): Form<Settings>,
) -> Result<Response> {
    let new_only = match f.scope.as_deref() {
        None | Some("all") => false,
        Some("new") => true,
        _ => return Err(BAD),
    };
    review(
        &w,
        w.user(&h).await?,
        &f.service,
        Some((f.features(), new_only)),
    )
    .await
}

pub(super) async fn manage(
    State(w): State<Arc<Web>>,
    h: HeaderMap,
    Form(f): Form<Action>,
) -> Result<Response> {
    let user = w.user(&h).await?;
    let _guard = if f.action == "confirm" {
        Some(reserve(&w, &user, &f.service).await?)
    } else {
        None
    };
    // Capture the baseline at confirmation, not when the preview was opened.
    // The preview is invalidated if a primary push races the read.
    let baseline = if f.action == "confirm" {
        let manifest:Option<String>=w.app.db.lock().await.query_row(
            "SELECT u.manifest FROM replica_previews p JOIN users u ON u.access=?
             WHERE p.session=? AND p.nonce=? AND p.expires>unixepoch() AND json_extract(NULLIF(p.plan,''),'$.new_only')=1",
            params![user.access,user.session,f.nonce],|r|r.get(0)).optional().map_err(|_|INTERNAL)?;
        if let Some(token) = manifest {
            let primary = w.app.account(&token).await?;
            match tokio::time::timeout(Duration::from_secs(60), primary.tracker.read()).await {
                Ok(Ok(snapshot)) => Some(replica::library(&snapshot)),
                _ => {
                    return redirect_home(
                        &w,
                        &user,
                        "No se pudo leer el principal. No se ha modificado la réplica.",
                    )
                    .await;
                }
            }
        } else {
            None
        }
    } else {
        None
    };
    let mut db = w.app.db.lock().await;
    let tx = db.transaction().map_err(|_| INTERNAL)?;
    let p = pair(&tx, &user, &f.service)?;
    let binding = &p.target.token;
    let baseline_new = baseline.is_some();
    match f.action.as_str() {
        "confirm" => {
            let encoded = consume(
                &tx,
                &user,
                &f.service,
                f.nonce.as_deref().ok_or(BAD)?,
                false,
            )?;
            let plan: Plan = serde_json::from_str(&encoded).map_err(|_| INTERNAL)?;
            if plan.new_only != baseline.is_some() {
                return Err(StatusCode::CONFLICT);
            }
            tx.execute("DELETE FROM replicas WHERE target=?", [binding])
                .map_err(|_| INTERNAL)?;
            tx.execute(
                "INSERT INTO replicas(account,source,target,service,features,since) VALUES(?,?,?,?,?,CASE WHEN ? THEN unixepoch() ELSE 0 END)",
                params![
                    p.account,
                    p.source.token,
                    binding,
                    f.service,
                    serde_json::to_string(&plan.features).map_err(|_| INTERNAL)?,plan.new_only
                ],
            )
            .map_err(|_| INTERNAL)?;
            if let Some(current) = baseline {
                for change in current
                    .values()
                    .filter(|c| c.supported(&f.service, plan.features))
                {
                    replica::store(&tx, binding, change, false).map_err(|_| INTERNAL)?;
                }
            }
            for (change, pending) in plan.entries {
                replica::store(&tx, binding, &change, pending).map_err(|_| INTERNAL)?;
            }
        }
        "retry" => {
            tx.execute("UPDATE replica_items SET due=0,error=NULL WHERE target=? AND payload IS NOT NULL AND due=9223372036854775807",[binding]).map_err(|_|INTERNAL)?;
        }
        "pause" | "resume" => {
            tx.execute(
                "UPDATE replicas SET paused=? WHERE target=?",
                params![f.action == "pause", binding],
            )
            .map_err(|_| INTERNAL)?;
        }
        "stop" => {
            tx.execute("DELETE FROM replicas WHERE target=?", [binding])
                .map_err(|_| INTERNAL)?;
        }
        _ => return Err(BAD),
    }
    let detail = match f.action.as_str() {
        "confirm" if baseline_new => "Réplica activada · Solo cambios nuevos",
        "confirm" => "Réplica activada · Biblioteca completa",
        "retry" => "Reintento solicitado para los elementos rechazados",
        "pause" => "Envíos en pausa",
        "resume" => "Envíos reanudados",
        _ => "Réplica desactivada",
    };
    record_activity_row(&tx, &p.account, &f.service, "replica", detail);
    tx.commit().map_err(|_| INTERNAL)?;
    w.app.replication.wake.notify_one();
    Ok(Redirect::to("/").into_response())
}
