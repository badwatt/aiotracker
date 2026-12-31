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
    pub rejected_summary: String,
    pub paused: bool,
    pub options: Vec<(&'static str, &'static str, bool, bool)>,
}

pub(super) fn duration_label(seconds: i64) -> String {
    let seconds = seconds.max(0);
    if seconds >= 3600 {
        format!("{} h {} min", seconds / 3600, (seconds % 3600) / 60)
    } else if seconds >= 60 {
        format!("{} min", seconds / 60)
    } else {
        format!("{seconds} s")
    }
}

pub(super) fn status(db: &Connection, binding: &str, primary: Features) -> Result<Status> {
    let row = db.query_row(
        "SELECT features,paused,since,
         (SELECT count(*) FROM replica_items WHERE target=r.target AND payload IS NOT NULL AND due<9223372036854775807),
         (SELECT max(error) FROM replica_items WHERE target=r.target AND payload IS NOT NULL AND due<9223372036854775807),
         (SELECT count(*) FROM replica_items WHERE target=r.target AND payload IS NOT NULL AND due=9223372036854775807),
         (SELECT count(DISTINCT CASE WHEN json_valid(payload) THEN coalesce(json_extract(payload,'$.event.metaId'),item) ELSE item END) FROM replica_items WHERE target=r.target AND payload IS NOT NULL AND due=9223372036854775807),
         r.cooldown,r.service
         FROM replicas r WHERE target=?",
        [binding],
        |r| Ok((
            r.get::<_, String>(0)?,
            r.get::<_, bool>(1)?,
            r.get::<_, i64>(2)?,
            r.get::<_, usize>(3)?,
            r.get::<_, Option<u16>>(4)?,
            r.get::<_, usize>(5)?,
            r.get::<_, usize>(6)?,
            r.get::<_, i64>(7)?,
            r.get::<_, String>(8)?,
        )),
    )
    .optional()
    .map_err(|_| INTERNAL)?;
    let configured = row.is_some();
    let mut paused = false;
    let mut since = 0;
    let mut rejected = 0;
    let mut rejected_titles = 0;
    let mut features = Features {
        history: true,
        favourites: true,
        ratings: true,
        progress: false,
    };
    let label =
        if let Some((raw, off, start, pending, error, blocked, titles, cooldown, service)) = row {
            features = serde_json::from_str(&raw).map_err(|_| INTERNAL)?;
            paused = off;
            since = start;
            rejected = blocked;
            rejected_titles = titles;
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs() as i64)
                .unwrap_or(0);
            let waiting = cooldown > now;
            let mut label = if off {
                "Réplica en pausa".to_string()
            } else if waiting {
                "Réplica en espera".to_string()
            } else {
                "Réplica".to_string()
            };
            if waiting {
                if error == Some(429) {
                    let provider_name = service
                        .parse::<provider::Service>()
                        .map(display_name)
                        .unwrap_or("proveedor");
                    label.push_str(&format!(
                        " · límite de {provider_name} · se reanuda en {}",
                        duration_label(cooldown - now)
                    ));
                } else if let Some(code) = error {
                    label.push_str(&format!(
                        " · HTTP {code} · reintento en {}",
                        duration_label(cooldown - now)
                    ));
                } else {
                    label.push_str(&format!(
                        " · reintento en {}",
                        duration_label(cooldown - now)
                    ));
                }
            }
            if let Some(code) = error
                && !waiting
            {
                label.push_str(&format!(" · HTTP {code}"));
            }
            if pending > 0 {
                label.push_str(&format!(" · {pending} pendientes"));
            }
            if rejected > 0 {
                if rejected_titles == 1 {
                    label.push_str(" · 1 título con rechazos");
                } else {
                    label.push_str(&format!(" · {rejected_titles} títulos con rechazos"));
                }
            }
            if !paused && !waiting && pending + rejected == 0 {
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
        rejected_summary: if rejected == 0 {
            String::new()
        } else if rejected_titles == 1 {
            format!("1 título afectado · {rejected} elementos rechazados")
        } else {
            format!("{rejected_titles} títulos afectados · {rejected} elementos rechazados")
        },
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
        "discard" => {
            tx.execute(
                "UPDATE replica_items SET payload=NULL,error=NULL,due=0,attempts=0 WHERE target=? AND payload IS NOT NULL AND due=9223372036854775807",
                [binding],
            )
            .map_err(|_| INTERNAL)?;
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
        "discard" => "Rechazos descartados",
        "pause" => "Envíos en pausa",
        "resume" => "Envíos reanudados",
        _ => "Réplica desactivada",
    };
    record_activity_row(&tx, &p.account, &f.service, "replica", detail);
    tx.commit().map_err(|_| INTERNAL)?;
    w.app.replication.wake.notify_one();
    Ok(Redirect::to("/").into_response())
}

#[derive(Default, Deserialize)]
pub(super) struct RemapQuery {
    service: Option<String>,
    source: Option<String>,
    kind: Option<String>,
    season: Option<i64>,
    q: Option<String>,
    saved: Option<String>,
    removed: Option<String>,
    discarded: Option<String>,
}

#[derive(Default)]
pub(super) struct RemapView {
    pub service: String,
    pub target_name: String,
    pub titles: Vec<RemapTitle>,
    pub total_groups: usize,
    pub total_items: usize,
    pub active_source: String,
    pub active_kind: String,
    pub active_season: i64,
    pub active_title: String,
    pub active_season_label: String,
    pub active_count_label: String,
    pub active_tone: u8,
    pub active_initials: String,
    pub active_poster: String,
    pub has_season: bool,
    pub query: String,
    pub candidates: Vec<RemapCandidate>,
    pub default_target_season: String,
    pub target_seasons: Vec<RemapTargetSeason>,
    pub has_target_seasons: bool,
    pub single_target_value: String,
    pub single_target_label: String,
    pub error: String,
    pub chosen_active: bool,
    pub chosen_meta: String,
    pub chosen_title: String,
    pub chosen_year: i64,
    pub chosen_year_label: String,
    pub chosen_tone: u8,
    pub chosen_initials: String,
    pub chosen_poster: String,
}

#[derive(Default)]
pub(super) struct RemapTitle {
    pub kind: String,
    pub title: String,
    pub year_label: String,
    pub tone: u8,
    pub initials: String,
    pub poster: String,
    pub seasons: Vec<RemapSeason>,
}

#[derive(Default)]
pub(super) struct RemapSeason {
    pub source: String,
    pub kind: String,
    pub season: i64,
    pub label: String,
    pub count_label: String,
    pub episode_label: String,
    pub mapped: String,
}

#[derive(Default)]
pub(super) struct RemapCandidate {
    pub title: String,
    pub year: i64,
    pub year_label: String,
    pub meta: String,
    pub trakt: i64,
    pub tone: u8,
    pub initials: String,
    pub poster: String,
}

#[derive(Default)]
pub(super) struct RemapTargetSeason {
    pub value: u32,
    pub label: String,
    pub selected: bool,
}

#[derive(Deserialize)]
pub(super) struct RemapForm {
    service: String,
    action: Option<String>,
    source: Option<String>,
    kind: Option<String>,
    season: Option<i64>,
    target_meta: Option<String>,
    target_trakt: Option<i64>,
    target_poster: Option<String>,
    target_season: Option<i64>,
    target_title: Option<String>,
    target_year: Option<i64>,
    q: Option<String>,
}

fn season_label(kind: &str, season: i64) -> String {
    if kind == "movie" {
        "Película".into()
    } else if season >= 0 {
        format!("Temporada {season}")
    } else {
        "Serie".into()
    }
}

fn year_label(year: i64) -> String {
    if year > 0 {
        year.to_string()
    } else {
        String::new()
    }
}

fn tone_for(key: &str) -> u8 {
    let mut hash = 0u32;
    for byte in key.bytes() {
        hash = hash.wrapping_mul(31).wrapping_add(u32::from(byte));
    }
    (hash % 5) as u8 + 1
}

fn initials_for(title: &str) -> String {
    let mut out = String::new();
    for word in title.split_whitespace() {
        if let Some(ch) = word.chars().find(|c| c.is_alphanumeric()) {
            out.extend(ch.to_uppercase());
            if out.chars().count() == 2 {
                break;
            }
        }
    }
    if out.is_empty() {
        out = title
            .chars()
            .filter(|c| c.is_alphanumeric())
            .take(2)
            .collect::<String>()
            .to_uppercase();
    }
    if out.is_empty() { "?".into() } else { out }
}

fn count_label(kind: &str, season: i64, count: usize) -> String {
    if kind != "movie" && season >= 0 {
        if count == 1 {
            "1 episodio rechazado".into()
        } else {
            format!("{count} episodios rechazados")
        }
    } else if count == 1 {
        "1 elemento rechazado".into()
    } else {
        format!("{count} elementos rechazados")
    }
}

fn episode_label(episodes: &std::collections::BTreeSet<u32>) -> String {
    match episodes.len() {
        0 => String::new(),
        1 => format!(
            "Episodio {}",
            episodes.iter().next().copied().unwrap_or_default()
        ),
        n if n <= 5 => format!(
            "Episodios {}",
            episodes
                .iter()
                .map(u32::to_string)
                .collect::<Vec<_>>()
                .join(", ")
        ),
        n => format!("{n} episodios distintos"),
    }
}

type RejectedEpisodes = std::collections::BTreeSet<u32>;
type RejectedGroups = std::collections::BTreeMap<(String, String, i64), (usize, RejectedEpisodes)>;

fn rejected_groups(db: &Connection, binding: &str) -> Result<RejectedGroups> {
    let mut query = db
        .prepare(
            "SELECT payload FROM replica_items WHERE target=? AND payload IS NOT NULL AND due=9223372036854775807 ORDER BY stamp,id",
        )
        .map_err(|_| INTERNAL)?;
    let rows = query
        .query_map([binding], |r| r.get::<_, String>(0))
        .map_err(|_| INTERNAL)?;
    let mut groups = std::collections::BTreeMap::new();
    for raw in rows {
        let raw = raw.map_err(|_| INTERNAL)?;
        let change: Change = serde_json::from_str(&raw).map_err(|_| INTERNAL)?;
        let season = change.event.season.map(i64::from).unwrap_or(-1);
        let entry = groups
            .entry((change.event.meta_id, change.kind, season))
            .or_insert_with(|| (0, std::collections::BTreeSet::new()));
        entry.0 += 1;
        if let Some(episode) = change.event.episode
            && season >= 0
        {
            entry.1.insert(episode);
        }
    }
    Ok(groups)
}

fn allowed_art_url(raw: &str) -> Option<reqwest::Url> {
    let url = reqwest::Url::parse(raw).ok()?;
    if url.scheme() != "https"
        || !url.username().is_empty()
        || url.password().is_some()
        || url.port().is_some()
    {
        return None;
    }
    matches!(url.host_str(), Some("image.tmdb.org" | "simkl.in")).then_some(url)
}

fn artwork_proxy(url: &str) -> Option<String> {
    allowed_art_url(url)?;
    let mut proxy = reqwest::Url::parse("https://aiotracker.local/art").ok()?;
    proxy.query_pairs_mut().append_pair("url", url);
    Some(format!("/art?{}", proxy.query()?))
}

fn poster_link(
    kind: &str,
    direct: Option<String>,
    tmdb: Option<u64>,
    mdblist_available: bool,
) -> String {
    if let Some(proxy) = direct.as_deref().and_then(artwork_proxy) {
        return proxy;
    }
    if mdblist_available
        && let Some(tmdb) = tmdb
        && tmdb > 0
    {
        return format!(
            "/poster?kind={}&tmdb={tmdb}",
            if kind == "movie" { "movie" } else { "series" }
        );
    }
    String::new()
}

async fn fallback_meta(
    w: &Web,
    access: &str,
    target_binding: &str,
    features: Features,
    kind: &str,
    source: &str,
) -> Option<provider::MetaInfo> {
    let bindings: Vec<String> = {
        let db = w.app.db.lock().await;
        let Ok(mut stmt) = db.prepare(
            "SELECT binding FROM connections WHERE access=? AND binding<>? ORDER BY CASE service WHEN 'trakt' THEN 1 WHEN 'mdblist' THEN 2 WHEN 'simkl' THEN 3 ELSE 4 END",
        ) else {
            return None;
        };
        let Ok(rows) = stmt.query_map(params![access, target_binding], |r| r.get::<_, String>(0))
        else {
            return None;
        };
        rows.filter_map(|row| row.ok()).collect()
    };
    for binding in bindings {
        let Ok(other) = remote(w, &binding, features).await else {
            continue;
        };
        if let Ok(Ok(Some(value))) =
            tokio::time::timeout(Duration::from_secs(6), other.match_meta(kind, source)).await
        {
            return Some(value);
        }
    }
    None
}

async fn remap_view(
    w: &Web,
    user: &auth::User,
    service: &str,
    query: &RemapQuery,
    search: bool,
) -> Result<RemapView> {
    let p = {
        let db = w.app.db.lock().await;
        pair(&db, user, service)?
    };
    let binding = p.target.token.clone();
    let (groups, mappings, configured, mdblist_available) = {
        let db = w.app.db.lock().await;
        let configured: bool = db
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM replicas WHERE target=? AND account=?)",
                params![binding, p.account],
                |r| r.get(0),
            )
            .map_err(|_| INTERNAL)?;
        let mdblist_available = p.target.service == provider::Service::Mdblist
            || db
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM connections WHERE access=? AND service='mdblist')",
                    [&user.access],
                    |r| r.get::<_, bool>(0),
                )
                .map_err(|_| INTERNAL)?;
        let groups = rejected_groups(&db, &binding)?;
        let mut q = db
            .prepare(
                "SELECT source_meta,kind,season,target_meta,target_season,target_title,target_year FROM replica_mappings WHERE target=?",
            )
            .map_err(|_| INTERNAL)?;
        let rows = q
            .query_map([&binding], |r| {
                Ok((
                    (
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, i64>(2)?,
                    ),
                    (
                        r.get::<_, String>(3)?,
                        r.get::<_, i64>(4)?,
                        r.get::<_, String>(5)?,
                        r.get::<_, i64>(6)?,
                    ),
                ))
            })
            .map_err(|_| INTERNAL)?;
        let mut mappings = HashMap::new();
        for row in rows {
            let (key, value) = row.map_err(|_| INTERNAL)?;
            mappings.insert(key, value);
        }
        (groups, mappings, configured, mdblist_available)
    };
    let mut view = RemapView {
        service: service.into(),
        target_name: display_name(p.target.service).into(),
        ..Default::default()
    };
    if !configured {
        view.error = "Esta conexión no tiene una réplica configurada.".into();
        return Ok(view);
    }
    let target = remote(w, &binding, p.target.features).await?;
    let mut titles_cache: HashMap<(String, String), (String, i64, String)> = HashMap::new();
    let mut keys: Vec<_> = groups.into_iter().collect();
    keys.sort_by(|a, b| a.0.cmp(&b.0));
    let mut title_map: std::collections::BTreeMap<(String, String), RemapTitle> =
        std::collections::BTreeMap::new();
    for ((source, kind, season), (count, episodes)) in keys {
        let title_key = (source.clone(), kind.clone());
        if !titles_cache.contains_key(&title_key) {
            let result =
                tokio::time::timeout(Duration::from_secs(10), target.match_meta(&kind, &source))
                    .await;
            let value = match result {
                Ok(Ok(Some(value))) => Some(value),
                Ok(Ok(None)) => {
                    fallback_meta(w, &user.access, &binding, p.target.features, &kind, &source)
                        .await
                }
                Ok(Err(_)) | Err(_) => {
                    let fallback =
                        fallback_meta(w, &user.access, &binding, p.target.features, &kind, &source)
                            .await;
                    if fallback.is_none() {
                        view.error = format!(
                            "No se pudieron consultar los títulos en {}.",
                            view.target_name
                        );
                    }
                    fallback
                }
            };
            let (title_plain, year, poster) = match value {
                Some(info) => (
                    info.title,
                    info.year,
                    poster_link(&kind, info.poster, info.tmdb, mdblist_available),
                ),
                None => ("Título no reconocido".to_string(), 0, String::new()),
            };
            titles_cache.insert(title_key.clone(), (title_plain, year, poster));
        }
        let Some((title_plain, year, poster)) = titles_cache.get(&title_key).cloned() else {
            return Err(INTERNAL);
        };
        let display = if year > 0 {
            format!("{title_plain} ({year})")
        } else {
            title_plain.clone()
        };
        let mapped = mappings
            .get(&(source.clone(), kind.clone(), season))
            .or_else(|| mappings.get(&(source.clone(), kind.clone(), -1)))
            .map(|(meta, target_season, title, year)| {
                let base = if title.is_empty() {
                    meta.clone()
                } else if *year > 0 {
                    format!("{title} ({year})")
                } else {
                    title.clone()
                };
                if season >= 0 && *target_season >= 0 {
                    format!("{base} · T{target_season}")
                } else {
                    base
                }
            })
            .unwrap_or_default();
        let s_label = season_label(&kind, season);
        let c_label = count_label(&kind, season, count);
        let entry = title_map
            .entry((source.clone(), kind.clone()))
            .or_insert_with(|| RemapTitle {
                kind: kind.clone(),
                title: display.clone(),
                year_label: year_label(year),
                tone: tone_for(&format!("{source}:{kind}")),
                initials: initials_for(&title_plain),
                poster: poster.clone(),
                seasons: Vec::new(),
            });
        entry.seasons.push(RemapSeason {
            source: source.clone(),
            kind: kind.clone(),
            season,
            label: s_label.clone(),
            count_label: c_label.clone(),
            episode_label: episode_label(&episodes),
            mapped,
        });
        view.total_groups += 1;
        view.total_items += count;
        if query.source.as_deref() == Some(source.as_str())
            && query.kind.as_deref() == Some(kind.as_str())
            && query.season.unwrap_or(-1) == season
        {
            view.active_source = source.clone();
            view.active_kind = kind.clone();
            view.active_season = season;
            view.active_title = display.clone();
            view.active_season_label = s_label;
            view.active_count_label = c_label;
            view.active_tone = entry.tone;
            view.active_initials = entry.initials.clone();
            view.active_poster = poster;
            view.has_season = season >= 0;
            view.default_target_season = if season >= 0 { "1".into() } else { "-1".into() };
            let typed = query.q.as_deref().unwrap_or_default().trim();
            let search_query = if typed.is_empty() {
                titles_cache
                    .get(&(source.clone(), kind.clone()))
                    .map(|(title, _, _)| title.clone())
                    .unwrap_or_default()
            } else {
                typed.to_string()
            };
            view.query = search_query.clone();
            if search && !search_query.is_empty() {
                match tokio::time::timeout(
                    Duration::from_secs(10),
                    target.match_search(&kind, &search_query),
                )
                .await
                {
                    Ok(Ok(candidates)) => {
                        view.candidates = candidates
                            .into_iter()
                            .map(|c| RemapCandidate {
                                year_label: year_label(c.year),
                                tone: tone_for(&format!("{}:{}", c.meta, c.title)),
                                initials: initials_for(&c.title),
                                title: c.title,
                                year: c.year,
                                meta: c.meta,
                                trakt: c.trakt,
                                poster: poster_link(&kind, c.poster, c.tmdb, mdblist_available),
                            })
                            .collect();
                    }
                    Ok(Err(_)) | Err(_) => {
                        view.error = format!(
                            "No se pudo buscar en {}. Inténtalo de nuevo.",
                            view.target_name
                        );
                    }
                }
            }
        }
    }
    view.titles = title_map.into_values().collect();
    if query.source.is_some() && view.active_source.is_empty() {
        view.error = "Ese rechazo ya no está pendiente.".into();
    }
    Ok(view)
}

fn empty_artwork() -> Response {
    (
        [(header::CONTENT_TYPE, "image/svg+xml")],
        "<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"1\" height=\"1\"/>",
    )
        .into_response()
}

async fn image_response(w: &Web, url: reqwest::Url) -> Result<Response> {
    let res = w
        .http
        .get(url)
        .timeout(Duration::from_secs(10))
        .send()
        .await
        .map_err(|_| StatusCode::GATEWAY_TIMEOUT)?;
    if !res.status().is_success() {
        return Ok(empty_artwork());
    }
    let content_type = res
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_string();
    if !content_type.starts_with("image/")
        || res.content_length().is_some_and(|n| n > 5 * 1024 * 1024)
    {
        return Ok(empty_artwork());
    }
    let bytes = res.bytes().await.map_err(|_| StatusCode::GATEWAY_TIMEOUT)?;
    if bytes.len() > 5 * 1024 * 1024 {
        return Ok(empty_artwork());
    }
    Ok((
        [
            (header::CONTENT_TYPE, content_type),
            (header::CACHE_CONTROL, "private, max-age=86400".into()),
        ],
        bytes,
    )
        .into_response())
}

#[derive(Deserialize)]
pub(super) struct ArtQuery {
    url: String,
}

pub(super) async fn artwork(
    State(w): State<Arc<Web>>,
    h: HeaderMap,
    Query(query): Query<ArtQuery>,
) -> Result<Response> {
    w.user(&h).await?;
    let Some(url) = allowed_art_url(&query.url) else {
        return Err(BAD);
    };
    image_response(&w, url).await
}

#[derive(Deserialize)]
pub(super) struct PosterQuery {
    kind: String,
    tmdb: u64,
}

pub(super) async fn poster(
    State(w): State<Arc<Web>>,
    h: HeaderMap,
    Query(query): Query<PosterQuery>,
) -> Result<Response> {
    let user = w.user(&h).await?;
    if !matches!(query.kind.as_str(), "series" | "movie")
        || query.tmdb == 0
        || query.tmdb > 1_000_000_000
    {
        return Err(BAD);
    }
    let binding: Option<String> = {
        let db = w.app.db.lock().await;
        db.query_row(
            "SELECT binding FROM connections WHERE access=? AND service='mdblist' LIMIT 1",
            [&user.access],
            |r| r.get(0),
        )
        .optional()
        .map_err(|_| INTERNAL)?
    };
    let Some(binding) = binding else {
        return Ok(empty_artwork());
    };
    let Ok(mdblist) = remote(
        &w,
        &binding,
        Features {
            history: true,
            progress: false,
            favourites: false,
            ratings: false,
        },
    )
    .await
    else {
        return Ok(empty_artwork());
    };
    let result = tokio::time::timeout(
        Duration::from_secs(8),
        mdblist.match_poster(&query.kind, Some(query.tmdb)),
    )
    .await;
    let Some(url) = result.ok().and_then(|r| r.ok()).flatten() else {
        return Ok(empty_artwork());
    };
    let Some(url) = allowed_art_url(&url) else {
        return Ok(empty_artwork());
    };
    image_response(&w, url).await
}

pub(super) async fn remap_get(
    State(w): State<Arc<Web>>,
    h: HeaderMap,
    Query(query): Query<RemapQuery>,
) -> Result<Response> {
    let user = w.user(&h).await?;
    let service = query.service.clone().ok_or(BAD)?;
    let remap = remap_view(&w, &user, &service, &query, true).await?;
    let message = if query.saved.as_deref() == Some("1") {
        "Correspondencia guardada. Reintento programado."
    } else if query.removed.as_deref() == Some("1") {
        "Correspondencia eliminada."
    } else if query.discarded.as_deref() == Some("1") {
        "Grupo descartado. No se volverá a enviar."
    } else {
        ""
    };
    remap_page(&w, user, message, remap).await
}

pub(super) async fn remap_post(
    State(w): State<Arc<Web>>,
    h: HeaderMap,
    Form(f): Form<RemapForm>,
) -> Result<Response> {
    let user = w.user(&h).await?;
    let p = {
        let db = w.app.db.lock().await;
        pair(&db, &user, &f.service)?
    };
    let binding = p.target.token.clone();
    let action = f.action.as_deref().unwrap_or("save");
    if !matches!(action, "choose" | "save" | "remove" | "discard") {
        return Err(BAD);
    }
    let source = f.source.unwrap_or_default();
    let kind = f.kind.unwrap_or_default();
    let season = f.season.unwrap_or(-1);
    if !matches!(kind.as_str(), "series" | "movie")
        || source.is_empty()
        || source.len() > 200
        || !(-1..=500).contains(&season)
    {
        return Err(BAD);
    }
    if action == "choose" {
        let target_meta = f.target_meta.unwrap_or_default();
        if !provider::valid_meta(&target_meta) {
            return Err(BAD);
        }
        let target_trakt = f.target_trakt.unwrap_or(0);
        if !(0..=1_000_000_000_000).contains(&target_trakt) {
            return Err(BAD);
        }
        let title: String = f
            .target_title
            .unwrap_or_default()
            .trim()
            .chars()
            .take(200)
            .collect();
        if title.is_empty() {
            return Err(BAD);
        }
        let year = f.target_year.unwrap_or(0).clamp(0, 9999);
        let query = RemapQuery {
            service: Some(f.service.clone()),
            source: Some(source.clone()),
            kind: Some(kind.clone()),
            season: Some(season),
            q: f.q.clone(),
            saved: None,
            removed: None,
            discarded: None,
        };
        let mut remap = remap_view(&w, &user, &f.service, &query, false).await?;
        if !remap.active_source.is_empty() {
            remap.chosen_active = true;
            remap.chosen_meta = target_meta.clone();
            remap.chosen_title = title.clone();
            remap.chosen_year = year;
            remap.chosen_year_label = year_label(year);
            remap.chosen_tone = tone_for(&format!("{target_meta}:{title}"));
            remap.chosen_initials = initials_for(&title);
            let poster = f.target_poster.unwrap_or_default();
            if (poster.starts_with("/poster?") || poster.starts_with("/art?"))
                && poster.len() <= 4096
            {
                remap.chosen_poster = poster;
            }
            if season >= 0 {
                let target = remote(&w, &p.target.token, p.target.features).await?;
                match tokio::time::timeout(
                    Duration::from_secs(10),
                    target.match_seasons(target_trakt, &target_meta),
                )
                .await
                {
                    Ok(Ok(seasons)) if !seasons.is_empty() => {
                        let preferred = if seasons
                            .iter()
                            .any(|(number, _)| i64::from(*number) == season)
                        {
                            season as u32
                        } else if seasons.iter().any(|(number, _)| *number == 1) {
                            1
                        } else {
                            seasons[0].0
                        };
                        remap.target_seasons = seasons
                            .into_iter()
                            .map(|(number, count)| RemapTargetSeason {
                                value: number,
                                label: format!(
                                    "Temporada {number} · {count} {}",
                                    if count == 1 { "episodio" } else { "episodios" }
                                ),
                                selected: number == preferred,
                            })
                            .collect();
                        remap.has_target_seasons = true;
                        remap.default_target_season = preferred.to_string();
                        if remap.target_seasons.len() == 1 {
                            remap.single_target_value = remap.target_seasons[0].value.to_string();
                            remap.single_target_label = remap.target_seasons[0].label.clone();
                        }
                    }
                    Ok(Ok(_)) => {}
                    Ok(Err(_)) | Err(_) => {
                        remap.error =
                            "No se pudieron consultar las temporadas de la ficha de destino."
                                .into();
                    }
                }
            }
        }
        return remap_page(&w, user, "", remap).await;
    }
    let (target_meta, target_season, title, year) = if action == "save" {
        let target_meta = f.target_meta.unwrap_or_default();
        if !provider::valid_meta(&target_meta) {
            return Err(BAD);
        }
        let target_season = if season >= 0 {
            let value = f.target_season.ok_or(BAD)?;
            if !(0..=500).contains(&value) {
                return Err(BAD);
            }
            value
        } else {
            -1
        };
        let title: String = f
            .target_title
            .unwrap_or_default()
            .trim()
            .chars()
            .take(200)
            .collect();
        let year = f.target_year.unwrap_or(0).clamp(0, 9999);
        (target_meta, target_season, title, year)
    } else {
        (String::new(), -1, String::new(), 0)
    };
    let pending = {
        let db = w.app.db.lock().await;
        let configured: bool = db
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM replicas WHERE target=? AND account=?)",
                params![binding, p.account],
                |r| r.get(0),
            )
            .map_err(|_| INTERNAL)?;
        if !configured {
            return Err(StatusCode::CONFLICT);
        }
        if action == "save" {
            db.query_row(
                "SELECT EXISTS(SELECT 1 FROM replica_items WHERE target=? AND payload IS NOT NULL AND due=9223372036854775807 AND json_valid(payload) AND json_extract(payload,'$.kind')=? AND json_extract(payload,'$.event.metaId')=? AND coalesce(json_extract(payload,'$.event.season'),-1)=?)",
                params![binding, kind, source, season],
                |r| r.get(0),
            )
            .map_err(|_| INTERNAL)?
        } else {
            true
        }
    };
    if !pending {
        return remap_page(
            &w,
            user,
            "",
            RemapView {
                service: f.service.clone(),
                error: "Ese rechazo ya no está pendiente.".into(),
                target_name: display_name(p.target.service).into(),
                ..Default::default()
            },
        )
        .await;
    }
    let mut db = w.app.db.lock().await;
    let tx = db.transaction().map_err(|_| INTERNAL)?;
    let redirect = if action == "remove" {
        tx.execute(
            "DELETE FROM replica_mappings WHERE target=? AND source_meta=? AND kind=? AND season=?",
            params![binding, source, kind, season],
        )
        .map_err(|_| INTERNAL)?;
        record_activity_row(
            &tx,
            &p.account,
            &f.service,
            "replica",
            "Correspondencia eliminada",
        );
        format!("/replicas/remap?service={}&removed=1", f.service)
    } else if action == "discard" {
        tx.execute(
            "UPDATE replica_items SET payload=NULL,error=NULL,due=0,attempts=0 WHERE target=? AND payload IS NOT NULL AND due=9223372036854775807 AND json_valid(payload) AND json_extract(payload,'$.kind')=? AND json_extract(payload,'$.event.metaId')=? AND coalesce(json_extract(payload,'$.event.season'),-1)=?",
            params![binding, kind, source, season],
        )
        .map_err(|_| INTERNAL)?;
        record_activity_row(
            &tx,
            &p.account,
            &f.service,
            "replica",
            "Grupo de rechazos descartado",
        );
        format!("/replicas/remap?service={}&discarded=1", f.service)
    } else {
        tx.execute(
            "INSERT INTO replica_mappings(target,source_meta,kind,season,target_meta,target_season,target_title,target_year) VALUES(?,?,?,?,?,?,?,?)
             ON CONFLICT(target,source_meta,kind,season) DO UPDATE SET target_meta=excluded.target_meta,target_season=excluded.target_season,target_title=excluded.target_title,target_year=excluded.target_year",
            params![binding, source, kind, season, target_meta, target_season, title, year],
        )
        .map_err(|_| INTERNAL)?;
        tx.execute(
            "UPDATE replica_items SET due=0,error=NULL WHERE target=? AND payload IS NOT NULL AND due=9223372036854775807 AND json_valid(payload) AND json_extract(payload,'$.kind')=? AND json_extract(payload,'$.event.metaId')=? AND coalesce(json_extract(payload,'$.event.season'),-1)=?",
            params![binding, kind, source, season],
        )
        .map_err(|_| INTERNAL)?;
        record_activity_row(
            &tx,
            &p.account,
            &f.service,
            "replica",
            "Correspondencia guardada · reintento programado",
        );
        format!("/replicas/remap?service={}&saved=1", f.service)
    };
    tx.commit().map_err(|_| INTERNAL)?;
    drop(db);
    w.app.replication.wake.notify_one();
    Ok(Redirect::to(&redirect).into_response())
}
