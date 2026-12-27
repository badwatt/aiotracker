use super::*;
use data_encoding::BASE32_NOPAD;
use hmac::{Hmac, Mac};
use sha1::Sha1;

type HmacSha1 = Hmac<Sha1>;

fn now_step() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
        / 30
}

fn new_secret() -> Result<String> {
    let mut bytes = [0u8; 20];
    getrandom::fill(&mut bytes).map_err(|_| INTERNAL)?;
    Ok(BASE32_NOPAD.encode(&bytes))
}

fn hotp(secret: &str, step: u64) -> Result<String> {
    let key = BASE32_NOPAD
        .decode(secret.trim().to_ascii_uppercase().as_bytes())
        .map_err(|_| INTERNAL)?;
    let mut mac = HmacSha1::new_from_slice(&key).map_err(|_| INTERNAL)?;
    mac.update(&step.to_be_bytes());
    let hash = mac.finalize().into_bytes();
    let offset = usize::from(hash[19] & 0x0f);
    let binary = (u32::from(hash[offset] & 0x7f) << 24)
        | (u32::from(hash[offset + 1]) << 16)
        | (u32::from(hash[offset + 2]) << 8)
        | u32::from(hash[offset + 3]);
    Ok(format!("{:06}", binary % 1_000_000))
}

fn verify_code(secret: &str, code: &str, last_step: u64) -> Result<Option<u64>> {
    let code = code.trim();
    if code.len() != 6 || !code.bytes().all(|b| b.is_ascii_digit()) {
        return Ok(None);
    }
    let current = now_step();
    for step in current.saturating_sub(1)..=current.saturating_add(1) {
        if step > last_step && hotp(secret, step)? == code {
            return Ok(Some(step));
        }
    }
    Ok(None)
}

fn normalize_recovery(value: &str) -> String {
    value
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .flat_map(char::to_uppercase)
        .collect()
}

fn recovery_codes() -> Result<(Vec<String>, Vec<String>)> {
    let mut plain = Vec::with_capacity(8);
    let mut hashes = Vec::with_capacity(8);
    for _ in 0..8 {
        let mut bytes = [0u8; 5];
        getrandom::fill(&mut bytes).map_err(|_| INTERNAL)?;
        let value = BASE32_NOPAD.encode(&bytes);
        plain.push(format!("{}-{}", &value[..4], &value[4..]));
        hashes.push(digest(&normalize_recovery(&value)));
    }
    Ok((plain, hashes))
}

/// Validate and consume a TOTP or recovery code. The caller serializes access
/// to the connection, so a recovery code cannot be used twice concurrently.
fn consume_code(db: &Connection, access: &str, code: &str) -> Result<bool> {
    let row: Option<(String, String, u64)> = db
        .query_row(
            "SELECT secret,recovery,last_step FROM totp WHERE access=? AND enabled=1",
            [access],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()
        .map_err(|_| INTERNAL)?;
    let Some((secret, recovery, last_step)) = row else {
        return Ok(false);
    };
    if let Some(step) = verify_code(&secret, code, last_step)? {
        db.execute(
            "UPDATE totp SET last_step=? WHERE access=?",
            params![step as i64, access],
        )
        .map_err(|_| INTERNAL)?;
        return Ok(true);
    }
    let normalized = normalize_recovery(code);
    if normalized.is_empty() {
        return Ok(false);
    }
    let hash = digest(&normalized);
    let mut codes: Vec<String> = serde_json::from_str(&recovery).unwrap_or_default();
    let Some(index) = codes.iter().position(|value| value == &hash) else {
        return Ok(false);
    };
    codes.remove(index);
    db.execute(
        "UPDATE totp SET recovery=? WHERE access=?",
        params![serde_json::to_string(&codes).map_err(|_| INTERNAL)?, access],
    )
    .map_err(|_| INTERNAL)?;
    Ok(true)
}

fn otpauth_url(email: &str, secret: &str) -> String {
    let label = format!("AIOTracker:{email}");
    let encode = |value: &str| {
        value
            .bytes()
            .map(|b| {
                if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
                    (b as char).to_string()
                } else {
                    format!("%{b:02X}")
                }
            })
            .collect::<String>()
    };
    format!(
        "otpauth://totp/{}?secret={secret}&issuer=AIOTracker&algorithm=SHA1&digits=6&period=30",
        encode(&label)
    )
}

async fn current_hash(w: &Web, access: &str) -> Result<String> {
    w.app
        .db
        .lock()
        .await
        .query_row(
            "SELECT password FROM logins WHERE access=?",
            [access],
            |r| r.get(0),
        )
        .map_err(|_| INTERNAL)
}

fn clear_totp_cookie(w: &Web, h: &HeaderMap) -> String {
    w.cookie_named("aio_totp", "", request_secure(h, &w.base), 0)
}

async fn cuenta(w: &Web, user: auth::User, message: &str) -> Result<Response> {
    dashboard_section(w, user, message, "cuenta").await
}

pub(super) async fn form(State(w): State<Arc<Web>>, h: HeaderMap) -> Result<Response> {
    let challenge = Web::cookie_value(&h, "aio_totp");
    let valid = match challenge {
        Some(token) => {
            let db = w.app.db.lock().await;
            db.query_row(
                "SELECT 1 FROM totp_challenges WHERE token=? AND expires>unixepoch()",
                [digest(&token)],
                |_| Ok(()),
            )
            .optional()
            .map_err(|_| INTERNAL)?
            .is_some()
        }
        None => false,
    };
    if !valid {
        return w.notice(
            "login",
            "La verificación ha caducado. Inicia sesión de nuevo.",
        );
    }
    Page {
        view: "totp",
        message:
            "Introduce el código de tu aplicación de autenticación o un código de recuperación."
                .into(),
        ..w.page("totp")
    }
    .html()
}

#[derive(Deserialize)]
pub(super) struct LoginTotp {
    code: String,
}

pub(super) async fn verify_login(
    State(w): State<Arc<Web>>,
    h: HeaderMap,
    Form(f): Form<LoginTotp>,
) -> Result<Response> {
    let Some(token) = Web::cookie_value(&h, "aio_totp") else {
        return w.notice(
            "login",
            "La verificación ha caducado. Inicia sesión de nuevo.",
        );
    };
    let challenge_hash = digest(&token);
    let row: Option<(String, String, i64)> = w
        .app
        .db
        .lock()
        .await
        .query_row(
            "SELECT c.access,c.pw,c.attempts FROM totp_challenges c JOIN logins l ON l.access=c.access AND l.password=c.pw WHERE c.token=? AND c.expires>unixepoch()",
            [&challenge_hash],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()
        .map_err(|_| INTERNAL)?;
    let Some((access, pw, attempts)) = row else {
        return w.notice(
            "login",
            "La verificación ha caducado. Inicia sesión de nuevo.",
        );
    };
    if attempts >= 5 {
        let db = w.app.db.lock().await;
        let _ = db.execute(
            "DELETE FROM totp_challenges WHERE token=?",
            [&challenge_hash],
        );
        drop(db);
        let mut response = w.notice("login", "Demasiados intentos. Inicia sesión de nuevo.")?;
        response.headers_mut().insert(
            header::SET_COOKIE,
            header::HeaderValue::from_str(&clear_totp_cookie(&w, &h)).map_err(|_| INTERNAL)?,
        );
        return Ok(response);
    }
    let valid = {
        let db = w.app.db.lock().await;
        if consume_code(&db, &access, &f.code)? {
            let _ = db.execute(
                "DELETE FROM totp_challenges WHERE token=?",
                [&challenge_hash],
            );
            true
        } else {
            let _ = db.execute(
                "UPDATE totp_challenges SET attempts=attempts+1 WHERE token=?",
                [&challenge_hash],
            );
            false
        }
    };
    if !valid {
        return Page {
            view: "totp",
            message: "Código incorrecto. Inténtalo de nuevo.".into(),
            ..w.page("totp")
        }
        .html();
    }
    let email: String = w
        .app
        .db
        .lock()
        .await
        .query_row("SELECT email FROM logins WHERE access=?", [&access], |r| {
            r.get(0)
        })
        .map_err(|_| INTERNAL)?;
    let session = auth::create_session(&w, &access, &email, &pw, &h).await?;
    let secure = request_secure(&h, &w.base);
    let mut response = Redirect::to("/").into_response();
    response.headers_mut().append(
        header::SET_COOKIE,
        header::HeaderValue::from_str(&w.cookie_named("aio_session", &session, secure, 604800))
            .map_err(|_| INTERNAL)?,
    );
    response.headers_mut().append(
        header::SET_COOKIE,
        header::HeaderValue::from_str(&clear_totp_cookie(&w, &h)).map_err(|_| INTERNAL)?,
    );
    Ok(response)
}

#[derive(Deserialize)]
pub(super) struct TotpForm {
    action: String,
    #[serde(default)]
    current: String,
    #[serde(default)]
    code: String,
}

pub(super) async fn manage(
    State(w): State<Arc<Web>>,
    h: HeaderMap,
    Form(f): Form<TotpForm>,
) -> Result<Response> {
    let user = w.user(&h).await?;
    w.limit(&format!("totp:{}", user.access), 20, 600).await?;
    if f.action != "confirm" {
        let hash = current_hash(&w, &user.access).await?;
        match auth::password(f.current, Some(hash)).await {
            Err(StatusCode::UNAUTHORIZED) => {
                return cuenta(&w, user, "La contraseña actual no es correcta.").await;
            }
            result => {
                result?;
            }
        }
    }
    match f.action.as_str() {
        "setup" => {
            let db = w.app.db.lock().await;
            let enabled: bool = db
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM totp WHERE access=? AND enabled=1)",
                    [&user.access],
                    |r| r.get(0),
                )
                .map_err(|_| INTERNAL)?;
            if enabled {
                drop(db);
                return cuenta(&w, user, "La autenticación en dos pasos ya está activada.").await;
            }
            let secret = new_secret()?;
            db.execute(
                "INSERT INTO totp(access,secret,pending_secret,enabled,recovery,last_step) VALUES(?,'',?,0,'[]',0) ON CONFLICT(access) DO UPDATE SET pending_secret=excluded.pending_secret,enabled=0",
                params![user.access, secret],
            )
            .map_err(|_| INTERNAL)?;
            drop(db);
            cuenta(&w, user, "Escanea el código QR o introduce la clave en tu aplicación de autenticación y confirma con un código de 6 dígitos.").await
        }
        "confirm" => {
            let db = w.app.db.lock().await;
            let pending: Option<String> = db
                .query_row(
                    "SELECT pending_secret FROM totp WHERE access=? AND enabled=0",
                    [&user.access],
                    |r| r.get(0),
                )
                .optional()
                .map_err(|_| INTERNAL)?
                .flatten();
            let Some(secret) = pending.filter(|s| !s.is_empty()) else {
                drop(db);
                return cuenta(&w, user, "No hay una configuración pendiente.").await;
            };
            let Some(_step) = verify_code(&secret, &f.code, 0)? else {
                drop(db);
                return cuenta(
                    &w,
                    user,
                    "Código incorrecto. Comprueba la hora de tu dispositivo e inténtalo de nuevo.",
                )
                .await;
            };
            let (plain, hashes) = recovery_codes()?;
            db.execute(
                "UPDATE totp SET secret=pending_secret,pending_secret=NULL,enabled=1,recovery=?,last_step=0 WHERE access=?",
                params![
                    serde_json::to_string(&hashes).map_err(|_| INTERNAL)?,
                    user.access
                ],
            )
            .map_err(|_| INTERNAL)?;
            drop(db);
            dashboard_codes(
                &w,
                user,
                "Autenticación en dos pasos activada. Guarda estos códigos de recuperación en un lugar seguro; no se mostrarán de nuevo.",
                plain,
            )
            .await
        }
        "disable" => {
            let db = w.app.db.lock().await;
            let enabled: bool = db
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM totp WHERE access=? AND enabled=1)",
                    [&user.access],
                    |r| r.get(0),
                )
                .map_err(|_| INTERNAL)?;
            if !enabled {
                drop(db);
                return cuenta(&w, user, "La autenticación en dos pasos no está activada.").await;
            }
            if !consume_code(&db, &user.access, &f.code)? {
                drop(db);
                return cuenta(&w, user, "Código incorrecto o ya utilizado.").await;
            }
            db.execute("DELETE FROM totp WHERE access=?", [&user.access])
                .map_err(|_| INTERNAL)?;
            drop(db);
            cuenta(&w, user, "Autenticación en dos pasos desactivada.").await
        }
        "recovery" => {
            let (plain, hashes) = recovery_codes()?;
            let db = w.app.db.lock().await;
            let changed = db
                .execute(
                    "UPDATE totp SET recovery=? WHERE access=? AND enabled=1",
                    params![
                        serde_json::to_string(&hashes).map_err(|_| INTERNAL)?,
                        user.access
                    ],
                )
                .map_err(|_| INTERNAL)?;
            drop(db);
            if changed != 1 {
                return cuenta(&w, user, "La autenticación en dos pasos no está activada.").await;
            }
            dashboard_codes(
                &w,
                user,
                "Códigos de recuperación regenerados. Los anteriores ya no funcionan.",
                plain,
            )
            .await
        }
        _ => Err(BAD),
    }
}

pub(super) async fn qr(State(w): State<Arc<Web>>, h: HeaderMap) -> Result<Response> {
    let user = w.user(&h).await?;
    let secret: Option<String> = w
        .app
        .db
        .lock()
        .await
        .query_row(
            "SELECT pending_secret FROM totp WHERE access=? AND enabled=0 AND pending_secret IS NOT NULL AND pending_secret<>''",
            [&user.access],
            |r| r.get(0),
        )
        .optional()
        .map_err(|_| INTERNAL)?;
    let Some(secret) = secret else {
        return Err(StatusCode::NOT_FOUND);
    };
    let url = otpauth_url(&user.email, &secret);
    let code = qrcode::QrCode::new(url.as_bytes()).map_err(|_| INTERNAL)?;
    let svg = code
        .render::<qrcode::render::svg::Color>()
        .min_dimensions(200, 200)
        .build();
    Ok((
        [
            (header::CONTENT_TYPE, "image/svg+xml"),
            (header::CACHE_CONTROL, "no-store"),
        ],
        svg,
    )
        .into_response())
}

pub(super) fn setup_data(db: &Connection, access: &str) -> Result<(bool, String, String)> {
    let row: Option<(bool, Option<String>, String)> = db
        .query_row(
            "SELECT enabled,pending_secret,secret FROM totp WHERE access=?",
            [access],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()
        .map_err(|_| INTERNAL)?;
    let Some((enabled, pending, secret)) = row else {
        return Ok((false, String::new(), String::new()));
    };
    let pending = pending.unwrap_or_default();
    let secret = if secret.is_empty() && !pending.is_empty() {
        pending.clone()
    } else {
        secret
    };
    Ok((enabled, pending, secret))
}

pub(super) fn uri_for(email: &str, secret: &str) -> String {
    if secret.is_empty() {
        String::new()
    } else {
        otpauth_url(email, secret)
    }
}

#[cfg(test)]
pub(super) fn test_code(secret: &str) -> Result<String> {
    hotp(secret, now_step())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rfc_totp_vector_and_replay_protection() {
        // RFC 6238 SHA-1 test secret (base32 of "12345678901234567890").
        let secret = "GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ";
        assert_eq!(hotp(secret, 1).unwrap(), "287082");
        let now = now_step();
        let code = hotp(secret, now).unwrap();
        assert_eq!(verify_code(secret, &code, 0).unwrap(), Some(now));
        assert_eq!(verify_code(secret, &code, now).unwrap(), None);
        assert_eq!(verify_code(secret, "abcdef", 0).unwrap(), None);
        assert_eq!(verify_code(secret, "000000", 0).unwrap(), None);
    }

    #[test]
    fn recovery_codes_are_not_blank_and_are_distinct() {
        let (plain, hashes) = recovery_codes().unwrap();
        assert_eq!(plain.len(), 8);
        assert_eq!(hashes.len(), 8);
        assert!(plain.iter().all(|c| c.len() == 9 && c.contains('-')));
        let mut unique = hashes.clone();
        unique.sort();
        unique.dedup();
        assert_eq!(unique.len(), 8);
    }
}
