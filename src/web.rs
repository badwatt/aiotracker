use super::*;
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
    base: String,
    registration: bool,
    pending: Mutex<HashMap<String, Pending>>,
    http: reqwest::Client,
    clients: HashMap<String, ClientInfo>,
}
#[derive(Template, Default)]
#[template(path = "index.html")]
struct Page {
    registration: bool,
    message: String,
    secret: String,
    manifest: String,
    users: Vec<String>,
    authorization: String,
    providers: Vec<String>,
}
impl Page {
    fn html(self) -> Result<Html<String>> {
        self.render().map(Html).map_err(|_| INTERNAL)
    }
}
impl Web {
    fn page(&self) -> Page {
        Page {
            registration: self.registration,
            providers: {
                let mut names = self.clients.keys().cloned().collect::<Vec<_>>();
                names.sort();
                names
            },
            ..Default::default()
        }
    }
    fn admin(&self, key: &str) -> Result<()> {
        if digest(key) == self.admin {
            Ok(())
        } else {
            Err(StatusCode::FORBIDDEN)
        }
    }
    async fn create(&self, name: &str) -> Result<Html<String>> {
        if name.is_empty()
            || name.len() > 40
            || !name
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_'))
        {
            return Err(BAD);
        }
        let key = random()?;
        let rows = self
            .app
            .db
            .lock()
            .await
            .execute(
                "INSERT OR IGNORE INTO users(name,access,manifest) VALUES(?,?,?)",
                params![name, digest(&key), random()?],
            )
            .map_err(|_| INTERNAL)?;
        if rows == 0 {
            return Err(StatusCode::CONFLICT);
        }
        Page {
            message: format!(
                "Cuenta de {name} creada. Guarda la clave personal ahora; no se volverá a mostrar."
            ),
            secret: key,
            ..self.page()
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
    admin: String,
    base: String,
    registration: bool,
) -> std::result::Result<Router, Box<dyn std::error::Error>> {
    if admin.len() < 32 {
        return Err("ADMIN_TOKEN must be at least 32 characters".into());
    }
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
    let base = base.trim_end_matches('/').to_string();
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
    if !clients.is_empty()
        && url.scheme() != "https"
        && !matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"))
    {
        return Err("OAuth requires an HTTPS PUBLIC_URL except on localhost".into());
    }
    let saved = {
        let db = app.db.lock().await;
        db.execute_batch("CREATE TABLE IF NOT EXISTS users(name TEXT PRIMARY KEY,access TEXT UNIQUE NOT NULL,manifest TEXT UNIQUE NOT NULL,config TEXT);
        CREATE TRIGGER IF NOT EXISTS remove_oauth AFTER DELETE ON users BEGIN DELETE FROM oauth WHERE owner=old.access; END;")?;
        let mut stmt = db.prepare("SELECT manifest,config,tokens FROM users LEFT JOIN oauth ON owner=access WHERE config IS NOT NULL")?;
        stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, Option<String>>(2)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?
    };
    for (token, json, data) in saved {
        let cfg: Config = serde_json::from_str(&json)?;
        let mut tracker = Remote::new(cfg.clone())?;
        if let Some(data) = data {
            let info = ClientInfo::new(
                cfg.service,
                cfg.client_id,
                format!("{base}/oauth/callback/{}", cfg.service.key()),
            );
            tracker.session = Some(Session {
                info,
                tokens: Mutex::new(serde_json::from_str(&data)?),
                binding: cfg.token,
                app: Arc::downgrade(&app),
            });
        }
        app.install(&token, tracker).await;
    }
    let web = Arc::new(Web {
        app: app.clone(),
        admin: digest(&admin),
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
fn routes(web: Arc<Web>) -> Router {
    let app = web.app.clone();
    let mut routes = Router::new()
        .route("/", get(home))
        .route("/admin", post(manage))
        .route("/configure", post(configure))
        .route("/oauth/start", post(start))
        .route("/oauth/callback/{service}", get(callback));
    if web.registration {
        routes = routes.route("/register", post(register))
    }
    routes.with_state(web).layer(DefaultBodyLimit::max(16384)).layer(middleware::map_response(|mut res:axum::response::Response|async move{
        for (key,value) in [
          (header::CACHE_CONTROL,"no-store"),
          (header::REFERRER_POLICY,"no-referrer"),
          (header::CONTENT_SECURITY_POLICY,"default-src 'none'; style-src 'unsafe-inline'; form-action 'self'; frame-ancestors 'none'; base-uri 'none'" )
        ] {res.headers_mut().insert(key,header::HeaderValue::from_static(value));}
        res
    })).merge(app.router())
}
async fn home(State(w): State<Arc<Web>>) -> Result<Html<String>> {
    w.page().html()
}
#[derive(Deserialize)]
struct Name {
    name: String,
}
async fn register(State(w): State<Arc<Web>>, Form(form): Form<Name>) -> Result<Html<String>> {
    w.create(&form.name).await
}
#[derive(Deserialize)]
struct Admin {
    key: String,
    action: String,
    #[serde(default)]
    name: String,
}
async fn manage(State(w): State<Arc<Web>>, Form(f): Form<Admin>) -> Result<Html<String>> {
    w.admin(&f.key)?;
    let mut page = w.page();
    match f.action.as_str() {
        "create" => return w.create(&f.name).await,
        "revoke" => {
            let mut accounts = w.app.accounts.write().await;
            let token: String = w
                .app
                .db
                .lock()
                .await
                .query_row(
                    "DELETE FROM users WHERE name=? RETURNING manifest",
                    [&f.name],
                    |r| r.get(0),
                )
                .optional()
                .map_err(|_| INTERNAL)?
                .ok_or(StatusCode::NOT_FOUND)?;
            accounts.remove(&digest(&token));
            page.message = format!("Cuenta de {} eliminada y acceso revocado.", f.name);
        }
        "list" => {
            let db = w.app.db.lock().await;
            let mut stmt = db
                .prepare("SELECT name FROM users ORDER BY name")
                .map_err(|_| INTERNAL)?;
            page.users = stmt
                .query_map([], |r| r.get(0))
                .map_err(|_| INTERNAL)?
                .collect::<rusqlite::Result<_>>()
                .map_err(|_| INTERNAL)?;
            page.message = format!("Cuentas: {}", page.users.len());
        }
        _ => return Err(BAD),
    }
    page.html()
}
#[derive(Deserialize)]
struct Settings {
    key: String,
    service: String,
    #[serde(default)]
    client_id: String,
    #[serde(default)]
    token: String,
    history: Option<String>,
    progress: Option<String>,
    favourites: Option<String>,
    ratings: Option<String>,
}
async fn start(
    State(w): State<Arc<Web>>,
    headers: HeaderMap,
    Form(f): Form<Settings>,
) -> Result<Response> {
    let origin = reqwest::Url::parse(&w.base)
        .map_err(|_| INTERNAL)?
        .origin()
        .ascii_serialization();
    if headers.get(header::ORIGIN).and_then(|v| v.to_str().ok()) != Some(origin.as_str()) {
        return Err(StatusCode::FORBIDDEN);
    }
    let info = w.clients.get(&f.service).ok_or(BAD)?.clone();
    let access = digest(&f.key);
    let exists: bool = w
        .app
        .db
        .lock()
        .await
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM users WHERE access=?)",
            [&access],
            |r| r.get(0),
        )
        .map_err(|_| INTERNAL)?;
    if !exists {
        return Err(StatusCode::FORBIDDEN);
    }
    let features = Features {
        history: f.history.is_some(),
        progress: f.progress.is_some(),
        favourites: f.favourites.is_some(),
        ratings: f.ratings.is_some(),
    };
    if features.events().is_empty() {
        return Err(BAD);
    }
    let state = random()?;
    let verifier = random()?;
    let browser = random()?;
    let authorization = info.authorization(&state, &verifier)?;
    let mut pending = w.pending.lock().await;
    pending.retain(|_, p| p.created.elapsed().as_secs() < 600 && p.access != access);
    pending.insert(
        state,
        Pending {
            access,
            info,
            features,
            verifier,
            browser: digest(&browser),
            created: Instant::now(),
        },
    );
    let secure = if w.base.starts_with("https://") {
        "; Secure"
    } else {
        ""
    };
    let cookie = format!(
        "aio_oauth={browser}; Path=/oauth/callback/; HttpOnly; SameSite=Lax; Max-Age=600{secure}"
    );
    let html = Page {
        authorization,
        ..w.page()
    }
    .html()?;
    Ok(([(header::SET_COOKIE, cookie)], html).into_response())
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
    let cookie = headers
        .get(header::COOKIE)
        .and_then(|h| h.to_str().ok())
        .and_then(|s| {
            s.split(';')
                .find_map(|s| s.trim().strip_prefix("aio_oauth="))
        })
        .ok_or(StatusCode::FORBIDDEN)?;
    let pending = {
        let mut entries = w.pending.lock().await;
        let p = entries.get(&q.state).ok_or(BAD)?;
        if p.browser != digest(cookie)
            || p.info.service.key() != service
            || p.created.elapsed().as_secs() >= 600
        {
            return Err(StatusCode::FORBIDDEN);
        }
        entries.remove(&q.state).ok_or(BAD)?
    };
    let Some(code) = q.code.filter(|s| !s.is_empty()) else {
        return Ok(Page {
            message: "Autorización cancelada. No se modificó la cuenta.".into(),
            ..w.page()
        }
        .html()?
        .into_response());
    };
    let tokens = pending
        .info
        .exchange(&w.http, Grant::Code(&code, &pending.verifier))
        .await?;
    let cfg = Config {
        service: pending.info.service,
        client_id: pending.info.id.clone(),
        features: pending.features,
        token: random()?,
    };
    let html = save(&w, pending.access, cfg, Some((pending.info, tokens))).await?;
    Ok((
        [(
            header::SET_COOKIE,
            "aio_oauth=; Path=/oauth/callback/; HttpOnly; SameSite=Lax; Max-Age=0",
        )],
        html,
    )
        .into_response())
}
async fn configure(State(w): State<Arc<Web>>, Form(f): Form<Settings>) -> Result<Html<String>> {
    let cfg = Config {
        service: f.service.parse().map_err(|_| BAD)?,
        token: f.token,
        client_id: f.client_id,
        features: Features {
            history: f.history.is_some(),
            progress: f.progress.is_some(),
            favourites: f.favourites.is_some(),
            ratings: f.ratings.is_some(),
        },
    };
    save(&w, digest(&f.key), cfg, None).await
}
async fn save(
    w: &Web,
    access: String,
    cfg: Config,
    auth: Option<(ClientInfo, Tokens)>,
) -> Result<Html<String>> {
    let mut accounts = w.app.accounts.write().await;
    let mut connection = w.app.db.lock().await;
    let db = connection.transaction().map_err(|_| INTERNAL)?;
    let token: String = db
        .query_row(
            "SELECT manifest FROM users WHERE access=?",
            [&access],
            |r| r.get(0),
        )
        .optional()
        .map_err(|_| INTERNAL)?
        .ok_or(StatusCode::FORBIDDEN)?;
    let json = serde_json::to_string(&cfg).map_err(|_| INTERNAL)?;
    let binding = cfg.token.clone();
    let mut tracker = Remote::new(cfg).map_err(|_| BAD)?;
    db.execute("DELETE FROM oauth WHERE owner=?", [&access])
        .map_err(|_| INTERNAL)?;
    if let Some((info, tokens)) = auth {
        db.execute(
            "INSERT INTO oauth(binding,owner,tokens) VALUES(?,?,?)",
            params![
                binding,
                access,
                serde_json::to_string(&tokens).map_err(|_| INTERNAL)?
            ],
        )
        .map_err(|_| INTERNAL)?;
        tracker.session = Some(Session {
            info,
            tokens: Mutex::new(tokens),
            binding,
            app: Arc::downgrade(&w.app),
        });
    }
    db.execute(
        "UPDATE users SET config=? WHERE access=?",
        params![json, access],
    )
    .map_err(|_| INTERNAL)?;
    db.commit().map_err(|_| INTERNAL)?;
    accounts.insert(
        digest(&token),
        Arc::new(Account {
            tracker,
            write_lock: Mutex::new(()),
        }),
    );
    Page{message:"Configuración guardada. Añade esta URL privada a AIOStreams. Las credenciales se comprueban al sincronizar.".into(),manifest:format!("{}/{token}/manifest.json",w.base),..w.page()}.html()
}
