mod account;
mod auth;
use super::*;
use crate::mail;
use crate::notify::NotificationSettings;
use axum::response::Redirect;
#[cfg(test)]
mod tests;
use crate::oauth::{ClientInfo, Grant, Session, Tokens};
use axum::{
    http::HeaderMap,
    response::{IntoResponse, Response},
};
use std::time::Instant;
struct Pending {
    access: String,
    features: Features,
    info: ClientInfo,
    verifier: String,
    browser: String,
    created: Instant,
}
use askama::Template;
use axum::{Form, response::Html};
use provider::{Config, Remote};
use rusqlite::OptionalExtension;
struct Web {
    app: Arc<App<Remote>>,
    admin: String,
    mail: Option<Arc<mail::Mailer>>,
    base: String,
    registration: bool,
    pending: Mutex<HashMap<String, Pending>>,
    http: reqwest::Client,
    clients: HashMap<String, ClientInfo>,
}

#[derive(Template, Default)]
#[template(path = "index.html")]
struct Page {
    view: &'static str,
    registration: bool,
    message: String,
    token: String,
    email: String,
    manifest: String,
    connected: String,
    providers: Vec<(String, String, bool, bool, bool)>,
    users: Vec<String>,
    legacy: Vec<String>,
    admin: bool,
    active_key: String,
    pending_email: String,
    smtp: bool,
    verified: bool,
    notify: NotificationSettings,
    fav: bool,
    hist: bool,
    prog: bool,
    rate: bool,
}
impl Page {
    fn html(self) -> Result<Response> {
        Ok(Html(self.render().map_err(|_| INTERNAL)?).into_response())
    }
}
impl Web {
    fn page(&self, view: &'static str) -> Page {
        Page {
            view,
            registration: self.registration,
            smtp: self.mail.is_some(),
            fav: true,
            hist: true,
            prog: true,
            rate: true,
            ..Default::default()
        }
    }
    fn notice(&self, view: &'static str, message: &str) -> Result<Response> {
        Page {
            message: message.into(),
            ..self.page(view)
        }
        .html()
    }
}
fn random() -> Result<String> {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).map_err(|_| INTERNAL)?;
    Ok(format!("{:x}", Sha256::digest(bytes)))
}
pub async fn router(
    app: Arc<App<Remote>>,
    email: String,
    initial: String,
    base: String,
    registration: bool,
) -> std::result::Result<Router, Box<dyn std::error::Error>> {
    let mail = mail::Mailer::from_env()?.map(Arc::new);
    app.set_notifier(Some(Arc::new(crate::notify::Notifier::new(mail.clone()))));
    let url = reqwest::Url::parse(&base)?;
    if !matches!(url.scheme(), "http" | "https")
        || url.query().is_some()
        || url.fragment().is_some()
        || url.host().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.path() != "/"
    {
        return Err("invalid PUBLIC_URL".into());
    }
    let base = url.origin().ascii_serialization();
    let mut clients = HashMap::new();
    for service in [
        provider::Service::Trakt,
        provider::Service::Wetrakr,
        provider::Service::Simkl,
        provider::Service::Mdblist,
    ] {
        let id = service.env("CLIENT_ID");
        if !id.is_empty() {
            clients.insert(
                service.key().into(),
                ClientInfo::new(
                    service,
                    id,
                    format!("{base}/oauth/callback/{}", service.key()),
                ),
            );
        }
    }
    if url.scheme() != "https"
        && !matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"))
    {
        return Err("Web login requires an HTTPS PUBLIC_URL except on localhost".into());
    }
    let saved = {
        let mut connection = app.db.lock().await;
        let db = connection.transaction()?;
        db.execute_batch("CREATE TABLE IF NOT EXISTS users(name TEXT PRIMARY KEY,access TEXT UNIQUE NOT NULL,manifest TEXT UNIQUE NOT NULL,config TEXT);
        CREATE TRIGGER IF NOT EXISTS remove_oauth AFTER DELETE ON users BEGIN DELETE FROM oauth WHERE owner=old.access; END;")?;
        let legacy: Vec<(String, String)> = {
            let mut stmt =
                db.prepare("SELECT access,config FROM users WHERE config IS NOT NULL")?;
            stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?
                .collect::<rusqlite::Result<Vec<_>>>()?
        };
        for (access, json) in legacy {
            if let Ok(cfg) = serde_json::from_str::<Config>(&json) {
                let inserted = db.execute(
                    "INSERT OR IGNORE INTO connections(access,service,config,binding) VALUES(?,?,?,?)",
                    params![access, cfg.service.key(), json, cfg.token],
                )?;
                if inserted == 0 {
                    // Preserve the original config if its binding conflicts.
                    continue;
                }
                db.execute(
                    "INSERT OR IGNORE INTO active_trackers(access,service) VALUES(?,?)",
                    params![access, cfg.service.key()],
                )?;
                db.execute("UPDATE users SET config=NULL WHERE access=?", [&access])?;
            }
        }
        db.commit()?;
        let mut stmt = connection.prepare(
            "SELECT u.manifest,c.config,o.tokens FROM users u
             JOIN active_trackers a ON a.access=u.access
             JOIN connections c ON c.access=u.access AND c.service=a.service
             LEFT JOIN oauth o ON o.binding=c.binding AND o.owner=u.access",
        )?;
        stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, Option<String>>(2)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?
    };
    let admin = auth::init(&app, &email, initial).await?;
    for (token, json, data) in saved {
        // Quarantine malformed per-account data without deleting credentials
        // or taking down every other manifest. Database errors still propagate.
        let Ok(cfg) = serde_json::from_str::<Config>(&json) else {
            eprintln!("skipping unreadable tracker configuration");
            continue;
        };
        let Ok(mut tracker) = Remote::new(cfg.clone()) else {
            eprintln!("skipping invalid tracker configuration");
            continue;
        };
        if let Some(data) = data {
            let Ok(tokens) = serde_json::from_str(&data) else {
                eprintln!("skipping unreadable OAuth session");
                continue;
            };
            let info = ClientInfo::new(
                cfg.service,
                cfg.client_id,
                format!("{base}/oauth/callback/{}", cfg.service.key()),
            );
            tracker.session = Some(Session {
                info,
                tokens: Arc::new(Mutex::new(tokens)),
                binding: cfg.token,
                app: Arc::downgrade(&app),
            });
        }
        app.install(&token, tracker).await;
    }
    let web = Arc::new(Web {
        app: app.clone(),
        admin,
        mail,
        base,
        clients,
        pending: Mutex::new(HashMap::new()),
        http: reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(12))
            .build()?,
        registration,
    });
    Ok(routes(web))
}

fn header_first<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers
        .get(name)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split(',').next())
        .map(str::trim)
        .filter(|v| !v.is_empty())
}
fn forwarded_param<'a>(value: &'a str, key: &str) -> Option<&'a str> {
    value
        .split(',')
        .next()
        .and_then(|entry| {
            entry.split(';').find_map(|part| {
                let (name, value) = part.trim().split_once('=')?;
                name.eq_ignore_ascii_case(key)
                    .then(|| value.trim_matches('"'))
            })
        })
        .filter(|v| !v.is_empty())
}
fn request_secure(h: &HeaderMap, base: &str) -> bool {
    if let Some(proto) = header_first(h, "x-forwarded-proto") {
        return proto.eq_ignore_ascii_case("https");
    }
    if let Some(forwarded) = header_first(h, "forwarded")
        && let Some(proto) = forwarded_param(forwarded, "proto")
    {
        return proto.eq_ignore_ascii_case("https");
    }
    if let Some(origin) = header_first(h, "origin")
        && let Ok(url) = reqwest::Url::parse(origin)
    {
        return url.scheme() == "https";
    }
    let host = header_first(h, "x-forwarded-host").or_else(|| header_first(h, "host"));
    if let Some(host) = host
        && let Ok(authority) = host.parse::<axum::http::uri::Authority>()
        && matches!(authority.host(), "localhost" | "127.0.0.1" | "[::1]")
    {
        return false;
    }
    base.starts_with("https://")
}

fn same_origin(req: &axum::extract::Request, base: &str) -> bool {
    if req.method() != axum::http::Method::POST {
        return true;
    }
    // Modern browsers mark same-origin form posts even when a proxy rewrites Host/Origin.
    if header_first(req.headers(), "sec-fetch-site") == Some("same-origin") {
        return true;
    }
    let Some(origin) = header_first(req.headers(), "origin") else {
        return false;
    };
    let Ok(origin_url) = reqwest::Url::parse(origin) else {
        return false;
    };
    if !matches!(origin_url.scheme(), "http" | "https")
        || !origin_url.username().is_empty()
        || origin_url.password().is_some()
        || origin_url.query().is_some()
        || origin_url.fragment().is_some()
        || origin_url.path() != "/"
    {
        return false;
    }
    let normalized = origin_url.origin().ascii_serialization();
    if normalized == base {
        return true;
    }
    let forwarded = header_first(req.headers(), "forwarded");
    let forward = |key: &str| forwarded.and_then(|value| forwarded_param(value, key));
    let Some(host) = header_first(req.headers(), "x-forwarded-host")
        .or_else(|| forward("host"))
        .or_else(|| header_first(req.headers(), "host"))
    else {
        return false;
    };
    if host.contains(['/', '@', '?', '#']) || host.chars().any(char::is_whitespace) {
        return false;
    }
    let Ok(base_url) = reqwest::Url::parse(base) else {
        return false;
    };
    let matches = |scheme: &str| {
        reqwest::Url::parse(&format!("{scheme}://{host}"))
            .ok()
            .is_some_and(|url| url.origin().ascii_serialization() == normalized)
    };
    if let Some(proto) =
        header_first(req.headers(), "x-forwarded-proto").or_else(|| forward("proto"))
    {
        return matches!(proto, "http" | "https") && matches(proto);
    }
    // The configured public host keeps its configured scheme; direct local/IP access uses http.
    if reqwest::Url::parse(&format!("{}://{host}", base_url.scheme()))
        .ok()
        .is_some_and(|u| u.origin().ascii_serialization() == base)
    {
        return false;
    }
    matches("http")
}

fn routes(web: Arc<Web>) -> Router {
    let app = web.app.clone();
    let mut routes = Router::new()
        .route("/", get(home))
        .route("/login", get(login_page).post(auth::login))
        .route("/logout", post(auth::logout))
        .route("/verify", post(auth::verify))
        .route("/forgot", get(forgot_page).post(auth::forgot))
        .route("/reset", get(auth::reset_form).post(auth::reset))
        .route("/admin", post(manage))
        .route("/notifications", post(notifications))
        .route("/select", post(select_provider))
        .route("/unlink", post(account::unlink))
        .route("/account", post(account::change))
        .route("/icons/{name}", get(provider_icon))
        .route("/sync", post(save_sync))
        .route("/oauth/start", post(start))
        .route("/oauth/callback/{service}", get(callback));
    if web.registration {
        routes = routes.route("/register", get(register_page).post(auth::register));
    }
    let origin = web.base.clone();
    let secure = web.base.starts_with("https://");
    routes.with_state(web).layer(DefaultBodyLimit::max(16384))
    .layer(middleware::from_fn(move|req:axum::extract::Request,next:middleware::Next|{
        let valid=same_origin(&req,&origin);
        async move{
            if valid { next.run(req).await } else {
                (
                    StatusCode::FORBIDDEN,
                    Html("<!doctype html><meta charset=utf-8><title>AIOTracker · Origen no válido</title><h1>No se pudo validar el origen</h1><p>Abre AIOTracker desde la misma URL pública configurada en PUBLIC_URL, o conserva Host / X-Forwarded-Host / X-Forwarded-Proto en el proxy. No se modificó tu sesión.</p>"),
                ).into_response()
            }
        }
    }))
    .layer(middleware::map_response(move |mut res:Response|async move{
        for (key,value) in [
          (header::CACHE_CONTROL,"no-store"),
          (header::REFERRER_POLICY,"no-referrer"),
          (header::X_CONTENT_TYPE_OPTIONS,"nosniff"),
          (header::X_FRAME_OPTIONS,"DENY"),
          (header::HeaderName::from_static("permissions-policy"),"camera=(), microphone=(), geolocation=()"),
          (header::CONTENT_SECURITY_POLICY,"default-src 'none'; script-src 'sha256-r2rD6DuVOaW9sVlSeeJEmZf27IYaZuHbQhHt6PTGBNE='; img-src 'self'; style-src 'unsafe-inline'; form-action 'self' https://auth.trakt.tv https://api.wetrakr.com https://simkl.com https://mdblist.com; frame-ancestors 'none'; base-uri 'none'")
        ] {res.headers_mut().insert(key,header::HeaderValue::from_static(value));}
        if secure {res.headers_mut().insert(header::STRICT_TRANSPORT_SECURITY,header::HeaderValue::from_static("max-age=31536000"));}
        res
    })).merge(app.router())
}
async fn login_page(State(w): State<Arc<Web>>) -> Result<Response> {
    w.page("login").html()
}
async fn forgot_page(State(w): State<Arc<Web>>) -> Result<Response> {
    w.page("forgot").html()
}
async fn register_page(State(w): State<Arc<Web>>) -> Result<Response> {
    w.page("register").html()
}
async fn provider_icon(Path(name): Path<String>) -> Result<Response> {
    let bytes: &'static [u8] = match name.as_str() {
        "trakt.png" => include_bytes!("../templates/icons/trakt.png"),
        "wetrakr.png" => include_bytes!("../templates/icons/wetrakr.png"),
        "simkl.png" => include_bytes!("../templates/icons/simkl.png"),
        "mdblist.png" => include_bytes!("../templates/icons/mdblist.png"),
        _ => return Err(StatusCode::NOT_FOUND),
    };
    Ok(([(header::CONTENT_TYPE, "image/png")], bytes).into_response())
}

async fn home(State(w): State<Arc<Web>>, h: HeaderMap) -> Result<Response> {
    let user = match w.user(&h).await {
        Ok(u) => u,
        Err(StatusCode::UNAUTHORIZED) => return Ok(Redirect::to("/login").into_response()),
        Err(e) => return Err(e),
    };
    dashboard(&w, user, "").await
}
async fn dashboard(w: &Web, user: auth::User, message: &str) -> Result<Response> {
    let mut page = w.page("dashboard");
    page.admin = user.email == w.admin;
    page.email = user.email.clone();
    page.verified = user.verified;
    page.message = message.into();
    let db = w.app.db.lock().await;
    let manifest: String = db
        .query_row(
            "SELECT manifest FROM users WHERE access=?",
            [&user.access],
            |r| r.get(0),
        )
        .map_err(|_| INTERNAL)?;
    page.pending_email = db
        .query_row(
            "SELECT email FROM email_changes WHERE session=? AND expires>unixepoch()",
            [&user.session],
            |r| r.get(0),
        )
        .optional()
        .map_err(|_| INTERNAL)?
        .unwrap_or_default();
    let notify_raw: Option<String> = db
        .query_row(
            "SELECT config FROM alerts WHERE account=?",
            [digest(&manifest)],
            |r| r.get(0),
        )
        .optional()
        .map_err(|_| INTERNAL)?;
    page.notify = notify_raw
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .unwrap_or_else(|| NotificationSettings {
            email: user.email.clone(),
            ..Default::default()
        });
    let active: Option<String> = db
        .query_row(
            "SELECT service FROM active_trackers WHERE access=?",
            [&user.access],
            |r| r.get(0),
        )
        .optional()
        .map_err(|_| INTERNAL)?;
    let mut configs: HashMap<String, Config> = HashMap::new();
    {
        let mut stmt = db
            .prepare("SELECT service,config FROM connections WHERE access=?")
            .map_err(|_| INTERNAL)?;
        for row in stmt
            .query_map([&user.access], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            })
            .map_err(|_| INTERNAL)?
        {
            let (service, json) = row.map_err(|_| INTERNAL)?;
            if let Ok(cfg) = serde_json::from_str::<Config>(&json) {
                configs.insert(service, cfg);
            }
        }
    }
    let names = [
        ("trakt", "Trakt"),
        ("wetrakr", "WeTrakr"),
        ("simkl", "Simkl"),
        ("mdblist", "MDBList"),
    ];
    for (key, name) in names {
        let connected = configs.contains_key(key);
        let is_active = active.as_deref() == Some(key) && connected;
        if is_active {
            let cfg = &configs[key];
            page.connected = name.into();
            page.manifest = format!("{}/{manifest}/manifest.json", w.base);
            page.active_key = key.into();
            page.fav = cfg.features.favourites;
            page.hist = cfg.features.history;
            page.prog = cfg.features.progress;
            page.rate = cfg.features.ratings;
        }
        page.providers.push((
            key.into(),
            name.into(),
            w.clients.contains_key(key),
            is_active,
            connected,
        ));
    }
    if page.admin {
        let mut stmt=db.prepare("SELECT name,email FROM users LEFT JOIN logins USING(access) WHERE admin IS NULL OR admin=0 ORDER BY name").map_err(|_|INTERNAL)?;
        for row in stmt
            .query_map([], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?))
            })
            .map_err(|_| INTERNAL)?
        {
            let (name, email) = row.map_err(|_| INTERNAL)?;
            if let Some(email) = email {
                page.users.push(email)
            } else {
                page.legacy.push(name)
            }
        }
    }
    page.html()
}
#[derive(Deserialize)]
struct Admin {
    action: String,
    email: String,
    #[serde(default)]
    legacy: String,
}
async fn manage(State(w): State<Arc<Web>>, h: HeaderMap, Form(f): Form<Admin>) -> Result<Response> {
    let user = w.user(&h).await?;
    if user.email != w.admin {
        return Err(StatusCode::FORBIDDEN);
    }
    let email = auth::normalize(&f.email)?;
    if email == w.admin {
        return Err(BAD);
    }
    let message = match f.action.as_str() {
        "invite" => {
            let mut exists = false;
            {
                let mut db = w.app.db.lock().await;
                let tx = db.transaction().map_err(|_| INTERNAL)?;
                let existing: Option<(String, Option<String>, i64)> = tx
                    .query_row(
                        "SELECT access,password,admin FROM logins WHERE email=?",
                        [&email],
                        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                    )
                    .optional()
                    .map_err(|_| INTERNAL)?;
                if let Some((_, password, admin)) = existing {
                    if admin != 0 || password.is_some() {
                        exists = true;
                    }
                } else {
                    let access = if f.legacy.is_empty() {
                        let access = random()?;
                        tx.execute(
                            "INSERT INTO users(name,access,manifest) VALUES(?,?,?)",
                            params![email, access, random()?],
                        )
                        .map_err(|_| StatusCode::CONFLICT)?;
                        access
                    } else {
                        tx.query_row("SELECT access FROM users WHERE name=? AND access NOT IN (SELECT access FROM logins)",[&f.legacy],|r|r.get(0)).optional().map_err(|_|INTERNAL)?.ok_or(BAD)?
                    };
                    tx.execute(
                        "INSERT INTO logins(email,access) VALUES(?,?)",
                        params![email, access],
                    )
                    .map_err(|_| StatusCode::CONFLICT)?;
                }
                tx.commit().map_err(|_| INTERNAL)?;
            }
            if exists {
                return dashboard(&w, user, "Ese correo ya tiene una cuenta.").await;
            }
            if w.mail.is_none() {
                let link = w.link(&email, "offline").await?;
                return dashboard(
                    &w,
                    user,
                    &format!("Entrega este enlace privado en menos de 20 minutos: {link}"),
                )
                .await;
            }
            w.issue(&email, "invite").await?;
            "Invitación en curso. El enlace caduca en 20 minutos."
        }
        "revoke" => {
            account::remove(&w, &user, &email).await?;
            "Cuenta y acceso eliminados."
        }
        _ => return Err(BAD),
    };
    dashboard(&w, user, message).await
}
#[derive(Deserialize, Default)]
#[serde(default)]
struct NotificationForm {
    action: Option<String>,
    email: String,
    email_enabled: Option<String>,
    ntfy_url: String,
    ntfy_topic: String,
    ntfy_token: String,
    ntfy_enabled: Option<String>,
    webhook_url: String,
    webhook_enabled: Option<String>,
}
async fn notifications(
    State(w): State<Arc<Web>>,
    headers: HeaderMap,
    Form(f): Form<NotificationForm>,
) -> Result<Response> {
    let user = w.user(&headers).await?;
    let email_enabled = enabled(&f.email_enabled);
    if email_enabled && w.mail.is_none() {
        return dashboard(
            &w,
            user,
            "SMTP no está configurado en el servidor; no se guardaron las notificaciones por correo.",
        )
        .await;
    }
    let email = if f.email.trim().is_empty() {
        user.email.clone()
    } else {
        auth::normalize(&f.email).map_err(|_| BAD)?
    };
    let manifest: String = w
        .app
        .db
        .lock()
        .await
        .query_row(
            "SELECT manifest FROM users WHERE access=?",
            [&user.access],
            |r| r.get(0),
        )
        .map_err(|_| INTERNAL)?;
    let existing = w
        .app
        .alert_settings(&manifest)
        .await
        .map_err(|_| INTERNAL)?;
    let ntfy_enabled = enabled(&f.ntfy_enabled);
    let ntfy_topic = f.ntfy_topic.trim().to_string();
    let mut ntfy_url = f.ntfy_url.trim().to_string();
    if ntfy_enabled && !ntfy_topic.is_empty() && ntfy_url.is_empty() {
        ntfy_url = "https://ntfy.sh".into();
    }
    let ntfy_token = if !f.ntfy_token.trim().is_empty() {
        f.ntfy_token.trim().to_string()
    } else if ntfy_enabled {
        // A saved bearer token belongs to one server, not to the form.
        existing
            .filter(|s| {
                reqwest::Url::parse(&s.ntfy_endpoint())
                    .and_then(|old| {
                        reqwest::Url::parse(&ntfy_url).map(|new| old.origin() == new.origin())
                    })
                    .unwrap_or(false)
            })
            .map(|s| s.ntfy_token)
            .unwrap_or_default()
    } else {
        String::new()
    };
    let settings = NotificationSettings {
        email,
        email_enabled,
        ntfy_url,
        ntfy_topic,
        ntfy_token,
        ntfy_enabled,
        webhook_url: f.webhook_url.trim().into(),
        webhook_enabled: enabled(&f.webhook_enabled),
    };
    if let Err(error) = settings.validate() {
        let reason = match error {
            "invalid notification email" => "correo no válido",
            "invalid ntfy URL" => "URL de ntfy no válida",
            "invalid ntfy topic" => "topic de ntfy no válido (solo letras, números, _ y -)",
            "invalid webhook URL" => "URL de webhook no válida",
            _ => error,
        };
        return dashboard(
            &w,
            user,
            &format!("No se guardaron las notificaciones: {reason}."),
        )
        .await;
    }
    w.app
        .set_alert_settings(&manifest, &settings)
        .await
        .map_err(|_| INTERNAL)?;
    if f.action.as_deref() == Some("test") {
        if !settings.enabled() {
            return dashboard(
                &w,
                user,
                "Notificaciones guardadas. Activa al menos un canal para enviar una prueba.",
            )
            .await;
        }
        let Some(notifier) = w.app.notifier() else {
            return dashboard(
                &w,
                user,
                "Notificaciones guardadas, pero el envío de pruebas no está disponible.",
            )
            .await;
        };
        let report = notifier
            .send(
                &settings,
                "AIOTracker: notificacion de prueba",
                "Notificacion de prueba de AIOTracker. Los avisos de error llegaran a este canal.",
            )
            .await;
        let sent: Vec<&str> = report
            .iter()
            .filter(|(_, result)| result.is_ok())
            .map(|(channel, _)| *channel)
            .collect();
        let failed: Vec<String> = report
            .iter()
            .filter_map(|(channel, result)| {
                result
                    .as_ref()
                    .err()
                    .map(|error| format!("{channel}: {error}"))
            })
            .collect();
        let message = if failed.is_empty() {
            format!(
                "Notificaciones guardadas. Prueba enviada por {}.",
                sent.join(", ")
            )
        } else if sent.is_empty() {
            format!(
                "Notificaciones guardadas. La prueba falló: {}.",
                failed.join("; ")
            )
        } else {
            format!(
                "Notificaciones guardadas. Prueba enviada por {}; falló: {}.",
                sent.join(", "),
                failed.join("; ")
            )
        };
        return dashboard(&w, user, &message).await;
    }
    dashboard(&w, user, "Notificaciones guardadas.").await
}
#[derive(Deserialize)]
struct Settings {
    service: String,
    history: Option<String>,
    progress: Option<String>,
    favourites: Option<String>,
    ratings: Option<String>,
}
fn enabled(value: &Option<String>) -> bool {
    value.as_deref().is_some_and(|v| v != "off")
}
impl Settings {
    fn features(&self) -> Features {
        Features {
            history: enabled(&self.history),
            progress: enabled(&self.progress),
            favourites: enabled(&self.favourites),
            ratings: enabled(&self.ratings),
        }
    }
}
async fn start(
    State(w): State<Arc<Web>>,
    headers: HeaderMap,
    Form(f): Form<Settings>,
) -> Result<Response> {
    let user = w.user(&headers).await?;
    let access = user.access.clone();
    let Some(info) = w.clients.get(&f.service).cloned() else {
        return dashboard(
            &w,
            user,
            "Ese proveedor no está habilitado en el servidor. El administrador debe configurar su CLIENT_ID una sola vez en el entorno.",
        )
        .await;
    };
    let features = f.features();
    if features.events().is_empty() {
        return dashboard(
            &w,
            user,
            "Selecciona al menos una opción de sincronización.",
        )
        .await;
    }
    let state = random()?;
    let verifier = random()?;

    let authorization = info.authorization(&state, &verifier)?;
    let mut pending = w.pending.lock().await;
    pending.retain(|_, p| p.created.elapsed().as_secs() < 600);
    pending.insert(
        state,
        Pending {
            access,
            info,
            features,
            verifier,
            browser: user.session,
            created: Instant::now(),
        },
    );

    Ok(Redirect::to(&authorization).into_response())
}
#[derive(Deserialize)]
struct Callback {
    state: String,
    code: Option<String>,
}
async fn callback(
    State(w): State<Arc<Web>>,
    Path(service): Path<String>,
    headers: HeaderMap,
    Query(q): Query<Callback>,
) -> Result<Response> {
    let user = match w.user(&headers).await {
        Ok(user) => user,
        Err(StatusCode::UNAUTHORIZED) => return Ok(Redirect::to("/login").into_response()),
        Err(error) => return Err(error),
    };
    let pending = {
        let mut entries = w.pending.lock().await;
        let valid = entries.get(&q.state).is_some_and(|p| {
            p.browser == user.session
                && p.access == user.access
                && p.info.service.key() == service
                && p.created.elapsed().as_secs() < 600
        });
        if valid {
            entries.remove(&q.state)
        } else {
            None
        }
    };
    let Some(pending) = pending else {
        return dashboard(
            &w,
            user,
            "La autorización OAuth ha caducado o no corresponde a esta sesión. Vuelve a pulsar el botón Conectar.",
        )
        .await;
    };

    let Some(code) = q.code.filter(|s| !s.is_empty()) else {
        return dashboard(
            &w,
            user,
            "Autorización cancelada. Tu cuenta no ha cambiado.",
        )
        .await;
    };
    let tokens = match pending
        .info
        .exchange(&w.http, Grant::Code(&code, &pending.verifier))
        .await
    {
        Ok(tokens) => tokens,
        Err(error) => {
            return dashboard(
                &w,
                user,
                &format!(
                    "No se pudo completar la autorización ({}): {}. Vuelve a conectar el servicio.",
                    error.status.as_u16(),
                    error.detail
                ),
            )
            .await;
        }
    };
    let cfg = Config {
        service: pending.info.service,
        client_id: pending.info.id.clone(),
        features: pending.features,
        token: random()?,
    };
    if save(&w, &user, cfg, pending.info, tokens).await.is_err() {
        return dashboard(
            &w,
            user,
            "No se pudo guardar la conexión porque la sesión cambió. Inicia sesión de nuevo y pulsa Conectar.",
        )
        .await;
    }
    Ok(Redirect::to("/").into_response())
}
async fn save(
    w: &Web,
    user: &auth::User,
    cfg: Config,
    info: ClientInfo,
    tokens: Tokens,
) -> Result<()> {
    let access = user.access.clone();
    let service = cfg.service;
    let binding = cfg.token.clone();
    let json = serde_json::to_string(&cfg).map_err(|_| INTERNAL)?;
    let mut tracker = Remote::new(cfg).map_err(|_| BAD)?;
    tracker.session = Some(Session {
        info,
        tokens: Arc::new(Mutex::new(tokens.clone())),
        binding: binding.clone(),
        app: Arc::downgrade(&w.app),
    });
    let mut accounts = w.app.accounts.write().await;
    let mut connection = w.app.db.lock().await;
    let db = connection.transaction().map_err(|_| INTERNAL)?;
    let (token, active): (String, Option<String>) = db
        .query_row(
            "SELECT manifest, active_trackers.service FROM users JOIN sessions USING(access)
             LEFT JOIN active_trackers USING(access) WHERE access=? AND id=? AND expires>unixepoch()",
            params![access, user.session],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()
        .map_err(|_| INTERNAL)?
        .ok_or(StatusCode::FORBIDDEN)?;
    let previous: Option<String> = db
        .query_row(
            "SELECT binding FROM connections WHERE access=? AND service=?",
            params![access, service.key()],
            |r| r.get(0),
        )
        .optional()
        .map_err(|_| INTERNAL)?;
    db.execute(
        "INSERT INTO oauth(binding,owner,tokens) VALUES(?,?,?) ON CONFLICT(binding) DO UPDATE SET owner=excluded.owner,tokens=excluded.tokens",
        params![
            binding,
            access,
            serde_json::to_string(&tokens).map_err(|_| INTERNAL)?
        ],
    )
    .map_err(|_| INTERNAL)?;
    db.execute(
        "INSERT INTO connections(access,service,config,binding) VALUES(?,?,?,?) ON CONFLICT(access,service) DO UPDATE SET config=excluded.config,binding=excluded.binding",
        params![access, service.key(), json, binding],
    )
    .map_err(|_| INTERNAL)?;
    if let Some(previous) = previous.filter(|b| b != &binding) {
        db.execute(
            "DELETE FROM oauth WHERE binding=? AND owner=?",
            params![previous, access],
        )
        .map_err(|_| INTERNAL)?;
    }
    if active.is_none() {
        db.execute(
            "INSERT INTO active_trackers(access,service) VALUES(?,?)",
            params![access, service.key()],
        )
        .map_err(|_| INTERNAL)?;
    }
    db.commit().map_err(|_| INTERNAL)?;
    // Refresh credentials on reconnect, but only /select may switch providers.
    if active.as_deref().is_none_or(|key| key == service.key()) {
        replace_tracker(&mut accounts, digest(&token), tracker);
    }

    Ok(())
}

#[derive(Deserialize)]
struct Selection {
    service: String,
}
async fn select_provider(
    State(w): State<Arc<Web>>,
    headers: HeaderMap,
    Form(f): Form<Selection>,
) -> Result<Response> {
    let user = w.user(&headers).await?;
    activate(&w, user, &f.service, None).await
}
async fn save_sync(
    State(w): State<Arc<Web>>,
    headers: HeaderMap,
    Form(f): Form<Settings>,
) -> Result<Response> {
    let user = w.user(&headers).await?;
    let features = f.features();
    if features.events().is_empty() {
        return dashboard(
            &w,
            user,
            "Selecciona al menos una opción de sincronización.",
        )
        .await;
    }
    activate(&w, user, &f.service, Some(features)).await
}
async fn activate(
    w: &Web,
    user: auth::User,
    key: &str,
    changes: Option<Features>,
) -> Result<Response> {
    let service: provider::Service = key.parse().map_err(|_| BAD)?;
    let access = user.access.clone();
    let name = service.key();
    {
        let mut accounts = w.app.accounts.write().await;
        let mut connection = w.app.db.lock().await;
        let tx = connection.transaction().map_err(|_| INTERNAL)?;
        let manifest: String = tx
            .query_row(
                "SELECT manifest FROM users JOIN sessions USING(access) WHERE access=? AND id=? AND expires>unixepoch()",
                params![access, user.session],
                |r| r.get(0),
            )
            .optional()
            .map_err(|_| INTERNAL)?
            .ok_or(StatusCode::FORBIDDEN)?;
        let (json, raw_tokens): (String, String) = tx
            .query_row(
                "SELECT c.config,o.tokens FROM connections c JOIN oauth o ON o.binding=c.binding AND o.owner=c.access WHERE c.access=? AND c.service=?",
                params![access, name],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()
            .map_err(|_| INTERNAL)?
            .ok_or(BAD)?;
        let mut cfg: Config = serde_json::from_str(&json).map_err(|_| INTERNAL)?;
        if let Some(features) = changes {
            cfg.features = features;
            let updated = tx.execute(
                "UPDATE connections SET config=? WHERE access=? AND service=? AND EXISTS
                 (SELECT 1 FROM active_trackers a WHERE a.access=connections.access AND a.service=connections.service)",
                params![serde_json::to_string(&cfg).map_err(|_| INTERNAL)?, access, name],
            ).map_err(|_| INTERNAL)?;
            if updated == 0 {
                return Err(StatusCode::CONFLICT);
            }
        }
        let tokens: Tokens = serde_json::from_str(&raw_tokens).map_err(|_| INTERNAL)?;
        let binding = cfg.token.clone();
        let info = ClientInfo::new(
            cfg.service,
            cfg.client_id.clone(),
            format!("{}/oauth/callback/{}", w.base, cfg.service.key()),
        );
        let mut tracker = Remote::new(cfg).map_err(|_| BAD)?;
        // Editing sync preferences must not fork a concurrent OAuth rotation.
        let current = accounts
            .get(&digest(&manifest))
            .and_then(|account| account.tracker.session.as_ref())
            .filter(|session| session.binding == binding);
        tracker.session = Some(current.cloned().unwrap_or_else(|| Session {
            info,
            tokens: Arc::new(Mutex::new(tokens)),
            binding,
            app: Arc::downgrade(&w.app),
        }));
        tx.execute(
            "INSERT INTO active_trackers(access,service) VALUES(?,?) ON CONFLICT(access) DO UPDATE SET service=excluded.service",
            params![access, name],
        )
        .map_err(|_| INTERNAL)?;
        tx.commit().map_err(|_| INTERNAL)?;
        replace_tracker(&mut accounts, digest(&manifest), tracker);
    }
    if changes.is_some() {
        dashboard(w, user, "Sincronización guardada. Actualiza el manifest en AIOStreams para aplicar los cambios.").await
    } else {
        dashboard(
            w,
            user,
            "Tracker activo actualizado. Actualiza el manifest en AIOStreams.",
        )
        .await
    }
}
