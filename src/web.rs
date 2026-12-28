mod account;
mod auth;
mod passkeys;
pub(crate) mod replicas;
mod totp;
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

type ProviderRow = (
    String,
    String,
    bool,
    bool,
    bool,
    String,
    String,
    replicas::Status,
);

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
    providers: Vec<ProviderRow>,
    review: replicas::Review,
    remap: replicas::RemapView,
    users: Vec<String>,
    legacy: Vec<String>,
    admin: bool,
    active_key: String,
    pending_email: String,
    section: String,
    passkeys: Vec<(i64, String, String, String)>,
    sessions: Vec<(String, String, String, bool)>,
    activity: Vec<(String, String, String, String, bool)>,
    sync_status: Vec<(String, String)>,
    activity_filter: String,
    has_replicas: bool,
    totp_enabled: bool,
    totp_pending: bool,
    totp_secret: String,
    totp_uri: String,
    totp_recovery: Vec<String>,
    diagnostics: Vec<(String, String)>,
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
    replicas::start(&web);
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
        .route("/login/totp", get(totp::form).post(totp::verify_login))
        .route("/logout", post(auth::logout))
        .route("/verify", post(auth::verify))
        .route("/forgot", get(forgot_page).post(auth::forgot))
        .route("/reset", get(auth::reset_form).post(auth::reset))
        .route("/admin", post(manage))
        .route("/notifications", post(notifications))
        .route("/select", post(select_provider))
        .route("/replicas/preview", post(replicas::preview))
        .route(
            "/replicas/remap",
            get(replicas::remap_get).post(replicas::remap_post),
        )
        .route("/replicas", post(replicas::manage))
        .route("/unlink", post(account::unlink))
        .route("/account", post(account::change))
        .route("/sessions/revoke", post(account::revoke_sessions))
        .route("/sync-now", post(sync_now))
        .route("/totp", post(totp::manage))
        .route("/totp/qr", get(totp::qr))
        .route("/passkeys/register/start", post(passkeys::register_start))
        .route("/passkeys/register/finish", post(passkeys::register_finish))
        .route("/passkeys/login/start", post(passkeys::login_start))
        .route("/passkeys/login/finish", post(passkeys::login_finish))
        .route("/passkeys/delete", post(passkeys::delete))
        .route("/passkeys.js", get(passkeys_js))
        .route("/favicon.svg", get(favicon_svg))
        .route("/favicon.ico", get(favicon_ico))
        .route("/icons/{name}", get(provider_icon))
        .route("/art", get(replicas::artwork))
        .route("/poster", get(replicas::poster))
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
          (header::CONTENT_SECURITY_POLICY,"default-src 'none'; script-src 'self' 'sha256-ZgWQ3teDkC6/IaCw79cgtI5Er3EWmaexGgc4ecMilg8='; connect-src 'self'; img-src 'self'; style-src 'unsafe-inline'; form-action 'self' https://auth.trakt.tv https://api.wetrakr.com https://simkl.com https://mdblist.com; frame-ancestors 'none'; base-uri 'none'")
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
async fn passkeys_js() -> Response {
    (
        [
            (header::CONTENT_TYPE, "application/javascript"),
            (header::CACHE_CONTROL, "no-store"),
        ],
        include_bytes!("../templates/passkeys.js"),
    )
        .into_response()
}
async fn favicon_svg() -> Response {
    (
        [
            (header::CONTENT_TYPE, "image/svg+xml"),
            (header::CACHE_CONTROL, "no-store"),
        ],
        include_bytes!("../templates/favicon.svg"),
    )
        .into_response()
}
async fn favicon_ico() -> Response {
    (
        [
            (header::CONTENT_TYPE, "image/x-icon"),
            (header::CACHE_CONTROL, "no-store"),
        ],
        include_bytes!("../templates/favicon.ico"),
    )
        .into_response()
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

#[derive(Deserialize)]
struct ActivityQuery {
    provider: Option<String>,
}
async fn home(
    State(w): State<Arc<Web>>,
    h: HeaderMap,
    Query(query): Query<ActivityQuery>,
) -> Result<Response> {
    let user = match w.user(&h).await {
        Ok(u) => u,
        Err(StatusCode::UNAUTHORIZED) => return Ok(Redirect::to("/login").into_response()),
        Err(e) => return Err(e),
    };
    let message: Option<String> = w.app.db.lock().await.query_row(
        "DELETE FROM sync_results WHERE session=? RETURNING CASE WHEN expires>unixepoch() THEN message ELSE '' END",
        [&user.session], |row| row.get(0),
    ).optional().map_err(|_| INTERNAL)?;
    dashboard_page(
        &w,
        user,
        message.as_deref().unwrap_or_default(),
        "inicio",
        Vec::new(),
        query.provider.as_deref().unwrap_or_default(),
        replicas::RemapView::default(),
    )
    .await
}
async fn dashboard(w: &Web, user: auth::User, message: &str) -> Result<Response> {
    dashboard_page(
        w,
        user,
        message,
        "inicio",
        Vec::new(),
        "",
        replicas::RemapView::default(),
    )
    .await
}
async fn dashboard_section(
    w: &Web,
    user: auth::User,
    message: &str,
    section: &'static str,
) -> Result<Response> {
    dashboard_page(
        w,
        user,
        message,
        section,
        Vec::new(),
        "",
        replicas::RemapView::default(),
    )
    .await
}
async fn dashboard_codes(
    w: &Web,
    user: auth::User,
    message: &str,
    codes: Vec<String>,
) -> Result<Response> {
    dashboard_page(
        w,
        user,
        message,
        "cuenta",
        codes,
        "",
        replicas::RemapView::default(),
    )
    .await
}
async fn remap_page(
    w: &Web,
    user: auth::User,
    message: &str,
    remap: replicas::RemapView,
) -> Result<Response> {
    let mut page = w.page("remap");
    page.admin = user.email == w.admin;
    page.email = user.email.clone();
    page.verified = user.verified;
    page.message = message.into();
    page.section = "remap".into();
    page.remap = remap;
    page.html()
}
async fn dashboard_page(
    w: &Web,
    user: auth::User,
    message: &str,
    section: &str,
    codes: Vec<String>,
    filter: &str,
    remap: replicas::RemapView,
) -> Result<Response> {
    let mut page = w.page("dashboard");
    page.admin = user.email == w.admin;
    page.email = user.email.clone();
    page.verified = user.verified;
    page.message = message.into();
    page.totp_recovery = codes;
    page.section = section.to_owned();
    page.remap = remap;
    let db = w.app.db.lock().await;
    let manifest: String = db
        .query_row(
            "SELECT manifest FROM users WHERE access=?",
            [&user.access],
            |r| r.get(0),
        )
        .map_err(|_| INTERNAL)?;
    let key = digest(&manifest);
    page.pending_email = db
        .query_row(
            "SELECT email FROM email_changes WHERE session=? AND expires>unixepoch()",
            [&user.session],
            |r| r.get(0),
        )
        .optional()
        .map_err(|_| INTERNAL)?
        .unwrap_or_default();
    let (last_aio, aio_kind, last_pull, last_push, last_error_at, last_error_detail): (
        i64,
        String,
        i64,
        i64,
        i64,
        String,
    ) = db
        .query_row(
            "SELECT last_aio_request,last_aio_kind,last_pull,last_push,last_error_at,last_error_detail FROM sync_status WHERE account=?",
            [&key],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)),
        )
        .optional()
        .map_err(|_| INTERNAL)?
        .unwrap_or_default();
    let mut push_status = |label: &str, value: String| {
        page.sync_status.push((label.into(), value));
    };
    push_status(
        "Última petición de AIOStreams",
        if last_aio > 0 {
            format!(
                "{} UTC · {}",
                format_time(last_aio),
                if aio_kind.is_empty() {
                    "—"
                } else {
                    &aio_kind
                }
            )
        } else {
            "Sin peticiones".into()
        },
    );
    push_status(
        "Última lectura correcta",
        if last_pull > 0 {
            format!("{} UTC", format_time(last_pull))
        } else {
            "Nunca".into()
        },
    );
    push_status(
        "Último envío correcto",
        if last_push > 0 {
            format!("{} UTC", format_time(last_push))
        } else {
            "Nunca".into()
        },
    );
    push_status(
        "Último error",
        if last_error_at > 0 {
            format!("{} UTC · {}", format_time(last_error_at), last_error_detail)
        } else {
            "Ninguno".into()
        },
    );
    if let Ok(mut stmt) = db.prepare(
        "SELECT s.id,COALESCE(sm.user_agent,''),CASE WHEN sm.last_seen IS NOT NULL THEN datetime(sm.last_seen,'unixepoch') ELSE '' END
         FROM sessions s LEFT JOIN session_meta sm ON sm.id=s.id WHERE s.access=? AND s.expires>unixepoch()
         ORDER BY COALESCE(sm.last_seen,s.expires) DESC",
    ) && let Ok(rows) = stmt.query_map([&user.access], |r| {
        let id: String = r.get(0)?;
        let ua: String = r.get(1)?;
        let seen: String = r.get(2)?;
        Ok((id, device_label(&ua), seen))
    }) {
        for row in rows.flatten() {
            let current = row.0 == user.session;
            page.sessions.push((row.0, row.1, row.2, current));
        }
    }
    let (totp_enabled, totp_pending, _totp_secret) = totp::setup_data(&db, &user.access)?;
    page.totp_enabled = totp_enabled;
    page.totp_pending = !totp_pending.is_empty() && !totp_enabled;
    if page.totp_pending {
        page.totp_secret = totp_pending;
        page.totp_uri = totp::uri_for(&user.email, &page.totp_secret);
    }
    if let Ok(mut stmt) = db.prepare(
        "SELECT id,COALESCE(name,''),datetime(created,'unixepoch'),CASE WHEN last_used>0 THEN datetime(last_used,'unixepoch') ELSE 'Nunca' END FROM passkeys WHERE access=? ORDER BY id DESC",
    ) && let Ok(rows) = stmt.query_map([&user.access], |r| {
        Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
    }) {
        page.passkeys = rows.flatten().collect();
    }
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
    let mut health: HashMap<String, String> = HashMap::new();
    if let Ok(mut stmt) = db.prepare("SELECT service,state FROM connection_health WHERE access=?")
        && let Ok(rows) = stmt.query_map([&user.access], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })
    {
        for row in rows.flatten() {
            health.insert(row.0, row.1);
        }
    }
    let primary = active
        .as_ref()
        .and_then(|key| configs.get(key))
        .map(|cfg| cfg.features)
        .unwrap_or(Features {
            history: false,
            favourites: false,
            progress: false,
            ratings: false,
        });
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
        let health_label = match health.get(key).map(String::as_str) {
            Some("needs_reauth") => "Requiere reconexión".to_string(),
            Some("error") => "Error temporal".to_string(),
            _ => String::new(),
        };
        page.providers.push((
            key.into(),
            name.into(),
            w.clients.contains_key(key),
            is_active,
            connected,
            health_label,
            provider_limitations(key).into(),
            replicas::status(
                &db,
                configs
                    .get(key)
                    .map(|cfg| cfg.token.as_str())
                    .unwrap_or_default(),
                primary,
            )?,
        ));
    }
    page.has_replicas = page.providers.iter().any(|row| row.7.configured);
    if page.has_replicas
        && page
            .providers
            .iter()
            .any(|row| row.0 == filter && (row.3 || row.7.configured))
    {
        page.activity_filter = filter.to_owned();
    }
    if let Ok(mut stmt) = db.prepare(
        "SELECT kind,detail,datetime(created,'unixepoch'),provider FROM activity WHERE account=?1 AND (?2='' OR provider=?2) ORDER BY id DESC LIMIT 30",
    ) && let Ok(rows) = stmt.query_map(params![key,page.activity_filter], |r| {
        let kind: String = r.get(0)?;
        let detail: String = r.get(1)?;
        let when: String = r.get(2)?;
        let failed = detail.starts_with("Elementos rechazados:") || detail.contains("HTTP ")
            || detail.contains("devolvio")
            || detail.contains("supero")
            || detail.contains("rate limit");
        let label = match kind.as_str() {
            "pull" => "Lectura",
            "push" => "Envío",
            "auth" => "Conexión",
            "replica" => "Réplica",
            "sync" => "Sincronización",
            _ => "Actividad",
        };
        let service:String=r.get(3)?;
        let label=match service.parse::<provider::Service>() {
            Ok(s)=>format!("{} · {label}",replicas::display_name(s)),
            Err(_)=>label.to_string(),
        };
        Ok((kind, label, detail, when, failed))
    }) {
        page.activity = rows.filter_map(|row| row.ok()).collect();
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
        let sqlite_version: String = db
            .query_row("SELECT sqlite_version()", [], |r| r.get(0))
            .map_err(|_| INTERNAL)?;
        let integrity: String = db
            .query_row("PRAGMA quick_check(1)", [], |r| r.get(0))
            .map_err(|_| INTERNAL)?;
        let pages: i64 = db
            .query_row("PRAGMA page_count", [], |r| r.get(0))
            .unwrap_or(0);
        let page_size: i64 = db
            .query_row("PRAGMA page_size", [], |r| r.get(0))
            .unwrap_or(0);
        let count = |table: &str| -> i64 {
            db.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| r.get(0))
                .unwrap_or(0)
        };
        page.diagnostics = vec![
            ("Versión".into(), env!("CARGO_PKG_VERSION").into()),
            ("SQLite".into(), sqlite_version),
            ("Integridad de la base de datos".into(), integrity),
            (
                "Tamaño de la base de datos".into(),
                format!("{} KiB", pages.saturating_mul(page_size) / 1024),
            ),
            ("Cuentas".into(), count("users").to_string()),
            ("Sesiones activas".into(), count("sessions").to_string()),
            ("Conexiones".into(), count("connections").to_string()),
            (
                "Notificaciones configuradas".into(),
                count("alerts").to_string(),
            ),
            ("Eventos de actividad".into(), count("activity").to_string()),
        ];
    }
    drop(db);
    page.html()
}

fn format_time(ts: i64) -> String {
    chrono::DateTime::from_timestamp(ts, 0)
        .map(|value| value.format("%d/%m/%Y %H:%M").to_string())
        .unwrap_or_else(|| "—".into())
}

fn device_label(ua: &str) -> String {
    if ua.is_empty() {
        return "Sesión anterior".into();
    }
    let browser = if ua.contains("Edg/") {
        "Edge"
    } else if ua.contains("Firefox/") {
        "Firefox"
    } else if ua.contains("Chrome/") {
        "Chrome"
    } else if ua.contains("Safari/") {
        "Safari"
    } else {
        "Navegador"
    };
    let os = if ua.contains("Android") {
        "Android"
    } else if ua.contains("iPhone") || ua.contains("iPad") {
        "iOS"
    } else if ua.contains("Windows") {
        "Windows"
    } else if ua.contains("Mac OS X") {
        "macOS"
    } else if ua.contains("Linux") {
        "Linux"
    } else {
        ""
    };
    if os.is_empty() {
        browser.into()
    } else {
        format!("{browser} · {os}")
    }
}

fn provider_limitations(key: &str) -> &'static str {
    match key {
        "trakt" => {
            "Favoritos, historial, continuar viendo y valoraciones. Los scrobbles por debajo del 1 % se ignoran."
        }
        "wetrakr" => {
            "Favoritos, historial, continuar viendo y valoraciones. Los borrados de historial eliminan la entrada completa."
        }
        "simkl" => {
            "Favoritos, historial y valoraciones de títulos. No se envían retiradas de favoritos ni se desmarca una película vista; gestiónalo en Simkl."
        }
        "mdblist" => {
            "Watchlist personal, historial, continuar viendo y valoraciones 1–10 con medios puntos."
        }
        _ => "",
    }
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
#[derive(Clone)]
struct AioStreamsConfig {
    base: String,
    username: String,
    password: String,
}

fn aiostreams_config() -> Option<AioStreamsConfig> {
    let base = std::env::var("AIOSTREAMS_URL")
        .ok()?
        .trim()
        .trim_end_matches('/')
        .to_string();
    if base.is_empty() {
        return None;
    }
    if let (Ok(username), Ok(password)) = (
        std::env::var("AIOSTREAMS_USERNAME"),
        std::env::var("AIOSTREAMS_PASSWORD"),
    ) && !username.trim().is_empty()
        && !password.is_empty()
    {
        return Some(AioStreamsConfig {
            base,
            username: username.trim().to_string(),
            password,
        });
    }
    let auth = std::env::var("AIOSTREAMS_AUTH").ok()?;
    let first = auth.split(',').next()?.trim();
    let (username, password) = first.split_once(':')?;
    if username.is_empty() || password.is_empty() {
        return None;
    }
    Some(AioStreamsConfig {
        base,
        username: username.to_string(),
        password: password.to_string(),
    })
}

async fn run_aiostreams_sync(
    http: &reqwest::Client,
    config: &AioStreamsConfig,
) -> std::result::Result<(), String> {
    let login = http
        .post(format!("{}/api/v1/auth/login", config.base))
        .json(&json!({"username": config.username, "password": config.password}))
        .send()
        .await
        .map_err(|_| "sin conexión con AIOStreams".to_string())?;
    if !login.status().is_success() {
        return Err(format!(
            "AIOStreams rechazó el acceso (HTTP {})",
            login.status().as_u16()
        ));
    }
    let cookies: Vec<String> = login
        .headers()
        .get_all("set-cookie")
        .iter()
        .filter_map(|value| value.to_str().ok())
        .filter_map(|value| value.split(';').next())
        .map(str::to_owned)
        .collect();
    if cookies.is_empty() {
        return Err("AIOStreams no devolvió sesión".into());
    }
    let cookie = cookies.join("; ");
    for task in ["playback-handoff-delivery", "watch-state-pull"] {
        let response = http
            .post(format!("{}/api/v1/dashboard/tasks/{task}/run", config.base))
            .header("Cookie", &cookie)
            .json(&json!({}))
            .send()
            .await
            .map_err(|_| "sin conexión con AIOStreams".to_string())?;
        if response.status() == StatusCode::CONFLICT {
            continue;
        }
        if !response.status().is_success() {
            return Err(format!(
                "tarea {task} devolvió HTTP {}",
                response.status().as_u16()
            ));
        }
    }
    Ok(())
}

async fn sync_now(State(w): State<Arc<Web>>, h: HeaderMap) -> Result<Response> {
    let user = w.user(&h).await?;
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
    let tracker = w.app.account(&manifest).await.ok();
    let name = tracker
        .as_ref()
        .map(|account| account.tracker.name())
        .unwrap_or("manual");
    let provider = w.app.refresh(&manifest).await;
    match &provider {
        Ok(_) => {
            w.app
                .record_sync_success(
                    &manifest,
                    "pull",
                    name,
                    "Sincronización manual: proveedor actualizado",
                )
                .await;
        }
        Err(error) => {
            w.app
                .record_sync_error(
                    &manifest,
                    "sync",
                    name,
                    &format!("Sincronización manual: HTTP {}", error.as_u16()),
                )
                .await;
        }
    }
    w.app.replication.wake.notify_one();
    let sync_message = match aiostreams_config() {
        _ if matches!(provider, Err(StatusCode::NOT_FOUND)) => {
            "Conecta un tracker antes de sincronizar.".to_string()
        }
        None => "AIOStreams no está configurado en el servidor (AIOSTREAMS_URL y AIOSTREAMS_AUTH)."
            .to_string(),
        Some(config) => match tokio::time::timeout(
            Duration::from_secs(25),
            run_aiostreams_sync(&w.http, &config),
        )
        .await
        {
            Ok(Ok(())) => "AIOStreams ha iniciado la sincronización.".to_string(),
            Ok(Err(error)) => format!("No se pudo sincronizar AIOStreams: {error}."),
            Err(_) => "AIOStreams tardó demasiado en responder.".to_string(),
        },
    };
    let message = match provider {
        Ok(_) => format!("Proveedor actualizado. {sync_message}"),
        Err(error) => format!(
            "No se pudo actualizar el proveedor (HTTP {}). {sync_message}",
            error.as_u16()
        ),
    };
    redirect_home(&w, &user, &message).await
}

async fn redirect_home(w: &Web, user: &auth::User, message: &str) -> Result<Response> {
    let db = w.app.db.lock().await;
    db.execute("DELETE FROM sync_results WHERE expires<=unixepoch()", [])
        .map_err(|_| INTERNAL)?;
    db.execute(
        "INSERT OR REPLACE INTO sync_results(session,message,expires) VALUES(?,?,unixepoch()+60)",
        params![user.session, message],
    )
    .map_err(|_| INTERNAL)?;
    Ok(Redirect::to("/").into_response())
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
    notify_pull: Option<String>,
    notify_push: Option<String>,
    notify_auth: Option<String>,
    min_interval_secs: String,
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
            .as_ref()
            .filter(|s| {
                reqwest::Url::parse(&s.ntfy_endpoint())
                    .and_then(|old| {
                        reqwest::Url::parse(&ntfy_url).map(|new| old.origin() == new.origin())
                    })
                    .unwrap_or(false)
            })
            .map(|s| s.ntfy_token.clone())
            .unwrap_or_default()
    } else {
        String::new()
    };
    let min_interval_secs = if f.min_interval_secs.trim().is_empty() {
        existing
            .as_ref()
            .map(|s| s.min_interval_secs)
            .unwrap_or(300)
    } else {
        match f.min_interval_secs.trim().parse::<u64>() {
            Ok(value) => value,
            Err(_) => {
                return dashboard(
                    &w,
                    user,
                    "No se guardaron las notificaciones: el intervalo debe ser un número de segundos (30–86400).",
                )
                .await;
            }
        }
    };
    let type_enabled = |value: &Option<String>| value.as_deref().is_none_or(|v| v != "off");
    let settings = NotificationSettings {
        email,
        email_enabled,
        ntfy_url,
        ntfy_topic,
        ntfy_token,
        ntfy_enabled,
        webhook_url: f.webhook_url.trim().into(),
        webhook_enabled: enabled(&f.webhook_enabled),
        notify_pull: type_enabled(&f.notify_pull),
        notify_push: type_enabled(&f.notify_push),
        notify_auth: type_enabled(&f.notify_auth),
        min_interval_secs,
    };
    if let Err(error) = settings.validate() {
        let reason = match error {
            "invalid notification email" => "correo no válido",
            "invalid ntfy URL" => "URL de ntfy no válida",
            "invalid ntfy topic" => "topic de ntfy no válido (solo letras, números, _ y -)",
            "invalid webhook URL" => "URL de webhook no válida",
            "invalid notification interval" => "el intervalo debe estar entre 30 y 86400 segundos",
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
    let action = f.action.as_deref();
    if matches!(
        action,
        Some("test" | "test_email" | "test_ntfy" | "test_webhook")
    ) {
        let target = match action {
            Some("test_email") => Some("email"),
            Some("test_ntfy") => Some("ntfy"),
            Some("test_webhook") => Some("webhook"),
            _ => None,
        };
        let mut test_settings = settings.clone();
        if let Some(channel) = target {
            let active = match channel {
                "email" => settings.email_enabled,
                "ntfy" => settings.ntfy_enabled,
                _ => settings.webhook_enabled,
            };
            if !active {
                return dashboard(
                    &w,
                    user,
                    &format!(
                        "Notificaciones guardadas. Activa el canal {channel} antes de probarlo."
                    ),
                )
                .await;
            }
            test_settings.email_enabled = channel == "email";
            test_settings.ntfy_enabled = channel == "ntfy";
            test_settings.webhook_enabled = channel == "webhook";
        } else if !settings.enabled() {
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
                &test_settings,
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
    scope: Option<String>,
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
    nonce: Option<String>,
}
async fn select_provider(
    State(w): State<Arc<Web>>,
    headers: HeaderMap,
    Form(f): Form<Selection>,
) -> Result<Response> {
    let user = w.user(&headers).await?;
    let Some(nonce) = f.nonce else {
        return replicas::review(&w, user, &f.service, None).await;
    };
    let _guard = replicas::reserve(&w, &user, &f.service).await?;
    activate(&w, user, &f.service, None, &nonce).await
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
    activate(&w, user, &f.service, Some(features), "").await
}
async fn activate(
    w: &Web,
    user: auth::User,
    key: &str,
    changes: Option<Features>,
    nonce: &str,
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
        if changes.is_none() {
            replicas::consume(&tx, &user, key, nonce, true)?;
        }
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
        redirect_home(
            w,
            &user,
            "Tracker activo actualizado. Actualiza el manifest en AIOStreams.",
        )
        .await
    }
}
