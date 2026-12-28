use super::*;
use argon2::{Argon2, PasswordHash, PasswordHasher, PasswordVerifier, password_hash::SaltString};
use std::sync::OnceLock;
use tokio::sync::Semaphore;

// Keep password hashing off HTTP workers and bound peak memory use.
static HASH_SLOTS: Semaphore = Semaphore::const_new(2);

pub(super) fn policy() -> &'static str {
    "Elige una contraseña de 15 a 128 caracteres y repítela en ambos campos."
}
pub(super) fn valid_password(value: &str) -> bool {
    let count = value.chars().count();
    (15..=128).contains(&count)
        && value.trim().chars().count() >= 8
        && !value.chars().all(|c| value.starts_with(c))
}

fn dummy_hash() -> &'static str {
    static HASH: OnceLock<String> = OnceLock::new();
    HASH.get_or_init(|| {
        let salt = SaltString::encode_b64(b"fixed-dummy-salt").expect("static salt length");
        Argon2::default()
            .hash_password(b"not-a-user-password", &salt)
            .expect("argon2 hash")
            .to_string()
    })
}

pub(super) async fn password(value: String, existing: Option<String>) -> Result<String> {
    let permit = tokio::time::timeout(Duration::from_secs(5), HASH_SLOTS.acquire())
        .await
        .map_err(|_| StatusCode::TOO_MANY_REQUESTS)?
        .map_err(|_| INTERNAL)?;
    let result = tokio::task::spawn_blocking(move || {
        let argon = Argon2::default();
        if let Some(hash) = existing {
            let parsed = PasswordHash::new(&hash).map_err(|_| INTERNAL)?;
            argon
                .verify_password(value.as_bytes(), &parsed)
                .map_err(|_| StatusCode::UNAUTHORIZED)?;
            return Ok(hash);
        }
        let mut bytes = [0u8; 16];
        getrandom::fill(&mut bytes).map_err(|_| INTERNAL)?;
        let salt = SaltString::encode_b64(&bytes).map_err(|_| INTERNAL)?;
        Ok(argon
            .hash_password(value.as_bytes(), &salt)
            .map_err(|_| INTERNAL)?
            .to_string())
    })
    .await;
    drop(permit);
    result.map_err(|_| INTERNAL)?
}

pub(super) fn normalize(value: &str) -> Result<String> {
    let email = value.trim().to_ascii_lowercase();
    if email.len() > 254 || !email.is_ascii() || email.parse::<lettre::Address>().is_err() {
        return Err(BAD);
    }
    Ok(email)
}

pub(super) async fn init(
    app: &App<Remote>,
    email: &str,
    initial: String,
) -> std::result::Result<String, Box<dyn std::error::Error>> {
    let admin = normalize(email).map_err(|_| "Set ADMIN_EMAIL to a valid email address")?;
    {
        let db = app.db.lock().await;
        db.execute_batch("CREATE TABLE IF NOT EXISTS logins(access TEXT PRIMARY KEY,email TEXT NOT NULL UNIQUE,password TEXT,verified INTEGER NOT NULL DEFAULT 0,admin INTEGER NOT NULL DEFAULT 0);
        CREATE TABLE IF NOT EXISTS sessions(id TEXT PRIMARY KEY,access TEXT NOT NULL,expires INTEGER NOT NULL);
        CREATE TEMP TABLE IF NOT EXISTS replica_previews(session TEXT PRIMARY KEY,nonce TEXT NOT NULL,account TEXT NOT NULL,source TEXT NOT NULL,target TEXT NOT NULL,plan TEXT,expires INTEGER NOT NULL);
        CREATE TEMP TRIGGER IF NOT EXISTS clear_replica_preview AFTER DELETE ON main.sessions BEGIN
          DELETE FROM replica_previews WHERE session=old.id;
        END;
        CREATE TEMP TRIGGER IF NOT EXISTS stale_replica_preview AFTER INSERT ON main.delivered BEGIN
          DELETE FROM replica_previews WHERE account=new.account AND (plan IS NULL OR plan<>'');
        END;
        CREATE TEMP TRIGGER IF NOT EXISTS stale_connection_preview AFTER UPDATE ON main.connections BEGIN
          DELETE FROM replica_previews WHERE source=old.binding OR target=old.binding;
        END;
        CREATE TEMP TRIGGER IF NOT EXISTS stale_replica_role AFTER DELETE ON main.replicas BEGIN
          DELETE FROM replica_previews WHERE source=old.source;
        END;
        CREATE TEMP TABLE IF NOT EXISTS sync_results(session TEXT PRIMARY KEY,message TEXT NOT NULL,expires INTEGER NOT NULL);
        CREATE TABLE IF NOT EXISTS links(email TEXT PRIMARY KEY,token TEXT NOT NULL UNIQUE,expires INTEGER NOT NULL,purpose TEXT NOT NULL);
        CREATE TABLE IF NOT EXISTS attempts(id TEXT PRIMARY KEY,count INTEGER NOT NULL,expires INTEGER NOT NULL);
        CREATE TABLE IF NOT EXISTS email_changes(session TEXT PRIMARY KEY,email TEXT NOT NULL,code TEXT NOT NULL,expires INTEGER NOT NULL);
        CREATE TRIGGER IF NOT EXISTS remove_email_changes AFTER DELETE ON sessions BEGIN
          DELETE FROM email_changes WHERE session=old.id;
        END;
        CREATE TABLE IF NOT EXISTS session_meta(id TEXT PRIMARY KEY,created INTEGER NOT NULL DEFAULT(unixepoch()),last_seen INTEGER NOT NULL DEFAULT(unixepoch()),user_agent TEXT NOT NULL DEFAULT '');
        CREATE TRIGGER IF NOT EXISTS remove_session_meta AFTER DELETE ON sessions BEGIN
          DELETE FROM session_meta WHERE id=old.id;
        END;
        CREATE TABLE IF NOT EXISTS totp(access TEXT PRIMARY KEY,secret TEXT NOT NULL DEFAULT '',pending_secret TEXT,enabled INTEGER NOT NULL DEFAULT 0,recovery TEXT NOT NULL DEFAULT '[]',last_step INTEGER NOT NULL DEFAULT 0);
        CREATE TABLE IF NOT EXISTS totp_challenges(token TEXT PRIMARY KEY,access TEXT NOT NULL,expires INTEGER NOT NULL,attempts INTEGER NOT NULL DEFAULT 0,pw TEXT NOT NULL DEFAULT '');
        CREATE TABLE IF NOT EXISTS passkeys(id INTEGER PRIMARY KEY AUTOINCREMENT,access TEXT NOT NULL,credential_id TEXT NOT NULL UNIQUE,public_key TEXT NOT NULL,algorithm TEXT NOT NULL DEFAULT 'ES256',name TEXT NOT NULL DEFAULT '',sign_count INTEGER NOT NULL DEFAULT 0,created INTEGER NOT NULL DEFAULT(unixepoch()),last_used INTEGER NOT NULL DEFAULT 0);
        CREATE TABLE IF NOT EXISTS passkey_challenges(id TEXT PRIMARY KEY,challenge TEXT NOT NULL,purpose TEXT NOT NULL,access TEXT,session TEXT,expires INTEGER NOT NULL);
        CREATE TRIGGER IF NOT EXISTS remove_totp AFTER DELETE ON users BEGIN
          DELETE FROM totp WHERE access=old.access;
          DELETE FROM totp_challenges WHERE access=old.access;
          DELETE FROM passkeys WHERE access=old.access;
          DELETE FROM passkey_challenges WHERE access=old.access;
        END;
        CREATE TRIGGER IF NOT EXISTS remove_login AFTER DELETE ON users BEGIN
          DELETE FROM sessions WHERE access=old.access;
          DELETE FROM links WHERE email=(SELECT email FROM logins WHERE access=old.access);
          DELETE FROM logins WHERE access=old.access;
        END;")?;
        if let Some(saved) = db
            .query_row("SELECT email FROM logins WHERE admin=1", [], |r| {
                r.get::<_, String>(0)
            })
            .optional()?
        {
            if saved != admin {
                return Err("ADMIN_EMAIL must match the existing administrator".into());
            }
            return Ok(admin);
        }
    }
    if !valid_password(&initial) {
        return Err("First start: set ADMIN_PASSWORD to a password of 15–128 characters".into());
    }
    let hash = password(initial, None)
        .await
        .map_err(|_| "Administrator password hashing failed")?;
    let mut db = app.db.lock().await;
    let tx = db.transaction()?;
    let access = random().map_err(|_| "randomness unavailable")?;
    tx.execute(
        "INSERT INTO users(name,access,manifest) VALUES(?,?,?)",
        params![
            admin,
            access,
            random().map_err(|_| "randomness unavailable")?
        ],
    )?;
    tx.execute(
        "INSERT INTO logins(access,email,password,verified,admin) VALUES(?,?,?,1,1)",
        params![access, admin, hash],
    )?;
    tx.commit()?;
    Ok(admin)
}

pub(super) struct User {
    pub access: String,
    pub email: String,
    pub session: String,
    pub verified: bool,
}

impl Web {
    pub async fn user(&self, h: &HeaderMap) -> Result<User> {
        let session = self.cookie_id(h).ok_or(StatusCode::UNAUTHORIZED)?;
        let db = self.app.db.lock().await;
        let user = db
            .query_row(
                "SELECT access,email,verified FROM sessions JOIN logins USING(access) WHERE id=? AND expires>unixepoch()",
                [&session],
                |r| {
                    Ok(User {
                        access: r.get(0)?,
                        email: r.get(1)?,
                        session: session.clone(),
                        verified: r.get(2)?,
                    })
                },
            )
            .optional()
            .map_err(|_| INTERNAL)?
            .ok_or(StatusCode::UNAUTHORIZED)?;
        let _ = db.execute(
            "UPDATE session_meta SET last_seen=unixepoch() WHERE id=? AND last_seen<unixepoch()-60",
            [&session],
        );
        Ok(user)
    }

    pub(super) fn cookie_named(&self, name: &str, token: &str, secure: bool, age: u64) -> String {
        let secure = if secure { "; Secure" } else { "" };
        format!("{name}={token}; Path=/; HttpOnly; SameSite=Lax; Max-Age={age}{secure}")
    }
    fn cookie(&self, token: &str, secure: bool) -> String {
        let age = if token.is_empty() { 0 } else { 604800 };
        self.cookie_named("aio_session", token, secure, age)
    }
    pub(super) fn cookie_value(h: &HeaderMap, name: &str) -> Option<String> {
        let raw = h
            .get(header::COOKIE)?
            .to_str()
            .ok()?
            .split(';')
            .find_map(|part| part.trim().strip_prefix(&format!("{name}=")))?;
        if raw.is_empty() || raw.len() > 512 {
            return None;
        }
        Some(raw.to_owned())
    }
    pub fn cookie_id(&self, h: &HeaderMap) -> Option<String> {
        Self::cookie_value(h, "aio_session").map(|raw| digest(&raw))
    }

    pub(super) async fn limit(&self, id: &str, max: i64, seconds: i64) -> Result<()> {
        let db = self.app.db.lock().await;
        db.execute("DELETE FROM attempts WHERE expires<=unixepoch()", [])
            .map_err(|_| INTERNAL)?;
        let n: i64 = db
            .query_row(
                "INSERT INTO attempts VALUES(?,1,unixepoch()+?) ON CONFLICT(id) DO UPDATE SET count=count+1 RETURNING count",
                params![digest(id), seconds],
                |r| r.get(0),
            )
            .map_err(|_| INTERNAL)?;
        if n > max {
            return Err(StatusCode::TOO_MANY_REQUESTS);
        }
        Ok(())
    }
}

#[derive(Deserialize)]
pub(super) struct Login {
    email: String,
    password: String,
}

pub(super) async fn login(
    State(w): State<Arc<Web>>,
    h: HeaderMap,
    Form(f): Form<Login>,
) -> Result<Response> {
    if w.limit("login-global", 120, 60).await.is_err() {
        return w.notice("login", "Demasiados intentos. Espera unos minutos.");
    }
    let email = normalize(&f.email)
        .map_err(|_| StatusCode::BAD_REQUEST)
        .unwrap_or_default();
    if email.is_empty() {
        return w.notice("login", "El correo o la contraseña no son correctos.");
    }
    if w.limit(&format!("login:{email}"), 10, 600).await.is_err() {
        return w.notice("login", "Demasiados intentos. Espera diez minutos.");
    }
    let saved = w
        .app
        .db
        .lock()
        .await
        .query_row(
            "SELECT access,password FROM logins WHERE email=? AND password IS NOT NULL",
            [&email],
            |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
        )
        .optional()
        .map_err(|_| INTERNAL)?;
    let target_hash = saved
        .as_ref()
        .map(|(_, hash)| hash.clone())
        .unwrap_or_else(|| dummy_hash().to_owned());
    let verified = password(f.password, Some(target_hash)).await;
    if verified.is_err() || saved.is_none() {
        return w.notice("login", "El correo o la contraseña no son correctos.");
    }
    let (access, hash) = saved.ok_or(crate::INTERNAL)?;
    let totp_enabled: bool = {
        let db = w.app.db.lock().await;
        db.execute("DELETE FROM totp_challenges WHERE expires<=unixepoch()", [])
            .map_err(|_| INTERNAL)?;
        db.query_row(
            "SELECT EXISTS(SELECT 1 FROM totp WHERE access=? AND enabled=1 AND secret<>'')",
            [&access],
            |r| r.get(0),
        )
        .map_err(|_| INTERNAL)?
    };
    if totp_enabled {
        let challenge = random()?;
        let db = w.app.db.lock().await;
        db.execute(
            "INSERT INTO totp_challenges(token,access,expires,attempts,pw) VALUES(?,?,unixepoch()+300,0,?)",
            params![digest(&challenge), access, hash],
        )
        .map_err(|_| INTERNAL)?;
        drop(db);
        let mut response = Page {
            view: "totp",
            message:
                "Introduce el código de tu aplicación de autenticación o un código de recuperación."
                    .into(),
            ..w.page("totp")
        }
        .html()?;
        response.headers_mut().insert(
            header::SET_COOKIE,
            header::HeaderValue::from_str(&w.cookie_named(
                "aio_totp",
                &challenge,
                request_secure(&h, &w.base),
                300,
            ))
            .map_err(|_| INTERNAL)?,
        );
        return Ok(response);
    }
    let token = create_session(&w, &access, &email, &hash, &h).await?;
    Ok((
        [(
            header::SET_COOKIE,
            w.cookie(&token, request_secure(&h, &w.base)),
        )],
        Redirect::to("/"),
    )
        .into_response())
}

pub(super) async fn create_session(
    w: &Web,
    access: &str,
    email: &str,
    hash: &str,
    h: &HeaderMap,
) -> Result<String> {
    let token = random()?;
    let ua: String = h
        .get(header::USER_AGENT)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("")
        .chars()
        .filter(|c| !c.is_control())
        .take(200)
        .collect();
    let db = w.app.db.lock().await;
    db.execute(
        "DELETE FROM sessions WHERE id=? OR expires<=unixepoch()",
        [w.cookie_id(h)],
    )
    .map_err(|_| INTERNAL)?;
    db.execute(
        "DELETE FROM session_meta WHERE id NOT IN (SELECT id FROM sessions)",
        [],
    )
    .map_err(|_| INTERNAL)?;
    let inserted = db
        .execute(
            "INSERT INTO sessions(id,access,expires) SELECT ?,access,unixepoch()+604800 FROM logins WHERE access=? AND password=?",
            params![digest(&token), access, hash],
        )
        .map_err(|_| INTERNAL)?;
    if inserted != 1 {
        return Err(StatusCode::UNAUTHORIZED);
    }
    db.execute(
        "INSERT OR REPLACE INTO session_meta(id,created,last_seen,user_agent) VALUES(?,unixepoch(),unixepoch(),?)",
        params![digest(&token), ua],
    )
    .map_err(|_| INTERNAL)?;
    db.execute(
        "DELETE FROM attempts WHERE id=?",
        [digest(&format!("login:{email}"))],
    )
    .map_err(|_| INTERNAL)?;
    drop(db);
    Ok(token)
}

pub(super) async fn create_session_passkey(
    w: &Web,
    access: &str,
    email: &str,
    h: &HeaderMap,
) -> Result<String> {
    let token = random()?;
    let ua: String = h
        .get(header::USER_AGENT)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("")
        .chars()
        .filter(|c| !c.is_control())
        .take(200)
        .collect();
    let db = w.app.db.lock().await;
    db.execute(
        "DELETE FROM sessions WHERE id=? OR expires<=unixepoch()",
        [w.cookie_id(h)],
    )
    .map_err(|_| INTERNAL)?;
    db.execute(
        "DELETE FROM session_meta WHERE id NOT IN (SELECT id FROM sessions)",
        [],
    )
    .map_err(|_| INTERNAL)?;
    let inserted = db
        .execute(
            "INSERT INTO sessions(id,access,expires) SELECT ?,access,unixepoch()+604800 FROM logins WHERE access=? AND password IS NOT NULL",
            params![digest(&token), access],
        )
        .map_err(|_| INTERNAL)?;
    if inserted != 1 {
        return Err(StatusCode::UNAUTHORIZED);
    }
    db.execute(
        "INSERT OR REPLACE INTO session_meta(id,created,last_seen,user_agent) VALUES(?,unixepoch(),unixepoch(),?)",
        params![digest(&token), ua],
    )
    .map_err(|_| INTERNAL)?;
    db.execute(
        "DELETE FROM attempts WHERE id=?",
        [digest(&format!("login:{email}"))],
    )
    .map_err(|_| INTERNAL)?;
    drop(db);
    Ok(token)
}

pub(super) async fn logout(State(w): State<Arc<Web>>, h: HeaderMap) -> Result<Response> {
    if let Some(id) = w.cookie_id(&h) {
        let db = w.app.db.lock().await;
        db.execute("DELETE FROM sessions WHERE id=?", [&id])
            .map_err(|_| INTERNAL)?;
        db.execute("DELETE FROM session_meta WHERE id=?", [id])
            .map_err(|_| INTERNAL)?;
    }
    Ok((
        [(
            header::SET_COOKIE,
            w.cookie("", request_secure(&h, &w.base)),
        )],
        Redirect::to("/login"),
    )
        .into_response())
}

#[derive(Deserialize)]
pub(super) struct Email {
    email: String,
    #[serde(default)]
    password: String,
    #[serde(default)]
    confirm: String,
}

pub(super) async fn register(State(w): State<Arc<Web>>, Form(f): Form<Email>) -> Result<Response> {
    if w.mail.is_some() {
        return request_link(w, f.email, true).await;
    }
    let email = normalize(&f.email)?;
    if !valid_password(&f.password) || f.password != f.confirm {
        return w.notice("register", policy());
    }
    if w.limit("signup", 30, 600).await.is_err() {
        return w.notice("register", "Demasiados intentos. Espera unos minutos.");
    }
    let hash = password(f.password, None).await?;
    let mut db = w.app.db.lock().await;
    let tx = db.transaction().map_err(|_| INTERNAL)?;
    create(&tx, &email, &hash, false)?;
    tx.commit().map_err(|_| INTERNAL)?;
    w.notice(
        "login",
        "Si la dirección estaba disponible, ya puedes iniciar sesión.",
    )
}

fn create(tx: &Connection, email: &str, hash: &str, verified: bool) -> Result<bool> {
    let access = random()?;
    let n = tx
        .execute(
            "INSERT INTO users(name,access,manifest) SELECT ?,?,? WHERE NOT EXISTS(SELECT 1 FROM logins WHERE email=?)",
            params![email, access, random()?, email],
        )
        .map_err(|_| INTERNAL)?;
    if n == 1 {
        tx.execute(
            "INSERT INTO logins(access,email,password,verified) VALUES(?,?,?,?)",
            params![access, email, hash, verified],
        )
        .map_err(|_| INTERNAL)?;
        tx.execute("DELETE FROM links WHERE email=?", [email])
            .map_err(|_| INTERNAL)?;
        tx.execute(
            "DELETE FROM attempts WHERE id IN (?,?)",
            params![
                digest(&format!("mail:{email}")),
                digest(&format!("login:{email}"))
            ],
        )
        .map_err(|_| INTERNAL)?;
    }
    Ok(n == 1)
}

pub(super) async fn forgot(State(w): State<Arc<Web>>, Form(f): Form<Email>) -> Result<Response> {
    request_link(w, f.email, false).await
}

async fn request_link(w: Arc<Web>, value: String, signup: bool) -> Result<Response> {
    if w.mail.is_none() {
        return w.notice(
            "forgot",
            "No hay correo configurado. Contacta con el administrador.",
        );
    }
    let email = normalize(&value)?;
    if w.limit("mail-global", 60, 600).await.is_err() {
        return w.notice("login", "Demasiados envíos. Espera unos minutos.");
    }
    let allowed = w.limit(&format!("mail:{email}"), 1, 60).await.is_ok();
    let status = w
        .app
        .db
        .lock()
        .await
        .query_row("SELECT verified FROM logins WHERE email=?", [&email], |r| {
            r.get::<_, bool>(0)
        })
        .optional()
        .map_err(|_| INTERNAL)?;
    if allowed {
        if signup && status.is_none() {
            w.issue(&email, "signup").await?;
        } else if !signup && status == Some(true) {
            w.issue(&email, "reset").await?;
        }
    }
    w.notice(
        "login",
        "Si el correo es válido para esta solicitud, recibirás un enlace en unos minutos. Revisa también la carpeta de spam.",
    )
}

pub(super) async fn verify(State(w): State<Arc<Web>>, headers: HeaderMap) -> Result<Response> {
    let user = w.user(&headers).await?;
    if user.verified || w.mail.is_none() {
        return Err(BAD);
    }
    if w.limit(&format!("mail:{}", user.email), 1, 60)
        .await
        .is_err()
    {
        return dashboard(&w, user, "Espera un minuto antes de pedir otro correo.").await;
    }
    w.issue(&user.email, "verify").await?;
    dashboard(
        &w,
        user,
        "Te hemos enviado un enlace. Ábrelo desde este navegador para verificar tu correo.",
    )
    .await
}

impl Web {
    pub async fn link(&self, email: &str, purpose: &str) -> Result<String> {
        let token = random()?;
        let db = self.app.db.lock().await;
        db.execute("DELETE FROM links WHERE expires<=unixepoch()", [])
            .map_err(|_| INTERNAL)?;
        db.execute(
            "INSERT OR REPLACE INTO links(email,token,expires,purpose) VALUES(?,?,unixepoch()+1200,?)",
            params![email, digest(&token), purpose],
        )
        .map_err(|_| INTERNAL)?;
        Ok(format!("{}/reset?token={token}", self.base))
    }

    pub async fn issue(&self, email: &str, purpose: &str) -> Result<()> {
        let mail = self.mail.clone().ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
        let url = self.link(email, purpose).await?;
        let email = email.to_owned();
        let reset = purpose == "reset";
        tokio::spawn(async move {
            if let Err(error) = mail.send(&email, &url, reset).await {
                eprintln!("SMTP delivery failed: {error}")
            }
        });
        Ok(())
    }
}

#[derive(Deserialize)]
pub(super) struct Link {
    token: String,
}

async fn lookup(w: &Web, token: &str) -> Result<Option<(String, String)>> {
    w.app
        .db
        .lock()
        .await
        .query_row(
            "SELECT email,purpose FROM links WHERE token=? AND expires>unixepoch() AND (purpose!='signup' OR ?)",
            params![digest(token), w.registration],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()
        .map_err(|_| INTERNAL)
}

pub(super) async fn reset_form(
    State(w): State<Arc<Web>>,
    Query(f): Query<Link>,
) -> Result<Response> {
    let Some((_, purpose)) = lookup(&w, &f.token).await? else {
        return w.notice("forgot", "El enlace no es válido o ha caducado.");
    };
    Page {
        token: f.token,
        ..w.page(if purpose == "verify" {
            "verify"
        } else {
            "reset"
        })
    }
    .html()
}

#[derive(Deserialize)]
pub(super) struct Reset {
    token: String,
    #[serde(default)]
    password: String,
    #[serde(default)]
    confirm: String,
}

pub(super) async fn reset(
    State(w): State<Arc<Web>>,
    headers: HeaderMap,
    Form(f): Form<Reset>,
) -> Result<Response> {
    let Some((email, purpose)) = lookup(&w, &f.token).await? else {
        return w.notice("forgot", "El enlace no es válido o ha caducado.");
    };
    if purpose == "verify" {
        let user = w.user(&headers).await?;
        if user.email != email {
            return Err(StatusCode::FORBIDDEN);
        }
        let mut db = w.app.db.lock().await;
        let tx = db.transaction().map_err(|_| INTERNAL)?;
        consume(&tx, &f.token)?;
        tx.execute("UPDATE logins SET verified=1 WHERE access=?", [user.access])
            .map_err(|_| INTERNAL)?;
        tx.commit().map_err(|_| INTERNAL)?;
        return Ok(Redirect::to("/").into_response());
    }
    if !valid_password(&f.password) || f.password != f.confirm {
        return Page {
            token: f.token,
            message: policy().into(),
            ..w.page("reset")
        }
        .html();
    }
    let hash = password(f.password, None).await?;
    let mut db = w.app.db.lock().await;
    let tx = db.transaction().map_err(|_| INTERNAL)?;
    consume(&tx, &f.token)?;
    if purpose == "signup" {
        if !w.registration || !create(&tx, &email, &hash, true)? {
            return Err(BAD);
        }
    } else {
        let verified = purpose == "reset" || purpose == "invite";
        let changed = if purpose == "reset" {
            tx.execute(
                "UPDATE logins SET password=?,verified=1 WHERE email=? AND verified=1",
                params![hash, email],
            )
        } else {
            tx.execute(
                "UPDATE logins SET password=?,verified=? WHERE email=? AND password IS NULL",
                params![hash, verified, email],
            )
        }
        .map_err(|_| INTERNAL)?;
        if changed != 1 {
            return Err(BAD);
        }
        tx.execute(
            "DELETE FROM sessions WHERE access=(SELECT access FROM logins WHERE email=?)",
            [&email],
        )
        .map_err(|_| INTERNAL)?;
    }
    tx.execute(
        "DELETE FROM attempts WHERE id=?",
        [digest(&format!("login:{email}"))],
    )
    .map_err(|_| INTERNAL)?;
    tx.commit().map_err(|_| INTERNAL)?;
    w.notice("login", "Contraseña guardada. Ya puedes iniciar sesión.")
}

fn consume(tx: &Connection, token: &str) -> Result<()> {
    let n = tx
        .execute(
            "DELETE FROM links WHERE token=? AND expires>unixepoch()",
            [digest(token)],
        )
        .map_err(|_| INTERNAL)?;
    if n != 1 {
        return Err(BAD);
    }
    Ok(())
}
