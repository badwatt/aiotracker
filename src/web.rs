use super::*;
use askama::Template;
use axum::{Form, response::Html};
use provider::{Config, Remote};
use rusqlite::OptionalExtension;
struct Web {
    app: Arc<App<Remote>>,
    admin: String,
    base: String,
    registration: bool,
}
#[derive(Template, Default)]
#[template(path = "index.html")]
struct Page {
    registration: bool,
    message: String,
    secret: String,
    manifest: String,
    users: Vec<String>,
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
    {
        return Err("invalid PUBLIC_URL".into());
    }
    let saved = {
        let db = app.db.lock().await;
        db.execute_batch("CREATE TABLE IF NOT EXISTS users(name TEXT PRIMARY KEY,access TEXT UNIQUE NOT NULL,manifest TEXT UNIQUE NOT NULL,config TEXT);")?;
        let mut stmt = db.prepare("SELECT manifest,config FROM users WHERE config IS NOT NULL")?;
        stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?
    };
    for (token, json) in saved {
        app.install(&token, Remote::new(serde_json::from_str(&json)?)?)
            .await;
    }
    let web = Arc::new(Web {
        app: app.clone(),
        admin: digest(&admin),
        base: base.trim_end_matches('/').into(),
        registration,
    });
    let mut routes = Router::new()
        .route("/", get(home))
        .route("/admin", post(manage))
        .route("/configure", post(configure));
    if registration {
        routes = routes.route("/register", post(register))
    }
    Ok(routes.with_state(web).layer(DefaultBodyLimit::max(16384)).layer(middleware::map_response(|mut res:axum::response::Response|async move{
 for (key,value) in [(header::CACHE_CONTROL,"no-store"),(header::REFERRER_POLICY,"no-referrer"),(header::CONTENT_SECURITY_POLICY,"default-src 'none'; style-src 'unsafe-inline'; form-action 'self'; frame-ancestors 'none'; base-uri 'none'")]{res.headers_mut().insert(key,header::HeaderValue::from_static(value));}res})).merge(app.router()))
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
    token: String,
    history: Option<String>,
    progress: Option<String>,
    favourites: Option<String>,
    ratings: Option<String>,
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
    let mut accounts = w.app.accounts.write().await;
    let db = w.app.db.lock().await;
    let access = digest(&f.key);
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
    let tracker = Remote::new(cfg).map_err(|_| BAD)?;
    db.execute(
        "UPDATE users SET config=? WHERE access=?",
        params![json, access],
    )
    .map_err(|_| INTERNAL)?;
    accounts.insert(
        digest(&token),
        Arc::new(Account {
            tracker,
            write_lock: Mutex::new(()),
        }),
    );
    Page{message:"Configuración guardada. Añade esta URL privada a AIOStreams. Las credenciales se comprueban al sincronizar.".into(),manifest:format!("{}/{token}/manifest.json",w.base),..w.page()}.html()
}
