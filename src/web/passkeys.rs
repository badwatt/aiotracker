use super::*;
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use ciborium::Value;
use p256::ecdsa::{Signature as P256Signature, VerifyingKey as P256Key};
use sha2::{Digest, Sha256};

type PResult<T> = std::result::Result<T, &'static str>;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct RegisterFinish {
    challenge_id: String,
    credential_id: String,
    #[serde(rename = "clientDataJSON")]
    client_data_json: String,
    attestation_object: String,
    #[serde(default)]
    name: String,
}

#[derive(Deserialize, Default)]
pub(super) struct LoginStart {
    #[serde(default)]
    email: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct LoginFinish {
    challenge_id: String,
    credential_id: String,
    #[serde(rename = "clientDataJSON")]
    client_data_json: String,
    authenticator_data: String,
    signature: String,
}

#[derive(Deserialize)]
pub(super) struct DeletePasskey {
    id: i64,
}

fn fail(status: StatusCode, message: &str) -> Response {
    (status, Json(json!({"error": message}))).into_response()
}

fn encode(value: &[u8]) -> String {
    URL_SAFE_NO_PAD.encode(value)
}

fn decode(value: &str) -> PResult<Vec<u8>> {
    URL_SAFE_NO_PAD
        .decode(value.trim_end_matches('='))
        .map_err(|_| "Datos de passkey no válidos.")
}

fn random_token() -> Result<String> {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).map_err(|_| INTERNAL)?;
    Ok(encode(&bytes))
}

fn rp_id(w: &Web) -> PResult<String> {
    reqwest::Url::parse(&w.base)
        .ok()
        .and_then(|url| url.host_str().map(str::to_ascii_lowercase))
        .ok_or("URL pública no válida.")
}

fn cbor_int(value: &Value) -> Option<i128> {
    match value {
        Value::Integer(integer) => Some(i128::from(*integer)),
        _ => None,
    }
}

fn cbor_get(map: &[(Value, Value)], key: i128) -> Option<&Value> {
    map.iter()
        .find(|(name, _)| cbor_int(name) == Some(key))
        .map(|(_, value)| value)
}

fn text_get<'a>(map: &'a [(Value, Value)], key: &str) -> Option<&'a Value> {
    map.iter()
        .find(|(name, _)| name.as_text() == Some(key))
        .map(|(_, value)| value)
}

fn bytes_value(value: Option<&Value>) -> Option<Vec<u8>> {
    match value {
        Some(Value::Bytes(bytes)) => Some(bytes.clone()),
        _ => None,
    }
}

fn rp_hash(rp_id: &str) -> Vec<u8> {
    Sha256::digest(rp_id.as_bytes()).to_vec()
}

fn parse_cose_key(bytes: &[u8]) -> PResult<(String, String)> {
    let value: Value =
        ciborium::from_reader(bytes).map_err(|_| "Clave pública de passkey no válida.")?;
    let map = value
        .as_map()
        .ok_or("Clave pública de passkey no válida.")?;
    let kty = cbor_get(map, 1)
        .and_then(cbor_int)
        .ok_or("Clave pública no válida.")?;
    let alg = cbor_get(map, 3)
        .and_then(cbor_int)
        .ok_or("Clave pública no válida.")?;
    if kty == 2 && alg == -7 {
        let x = bytes_value(cbor_get(map, -2)).ok_or("Clave pública no válida.")?;
        let y = bytes_value(cbor_get(map, -3)).ok_or("Clave pública no válida.")?;
        if x.len() != 32 || y.len() != 32 {
            return Err("Clave pública ES256 no válida.");
        }
        let mut sec1 = Vec::with_capacity(65);
        sec1.push(0x04);
        sec1.extend_from_slice(&x);
        sec1.extend_from_slice(&y);
        // Validate the point before storing it.
        P256Key::from_sec1_bytes(&sec1).map_err(|_| "Clave pública ES256 no válida.")?;
        return Ok(("ES256".into(), encode(&sec1)));
    }
    if kty == 1 && alg == -8 {
        let x = bytes_value(cbor_get(map, -2)).ok_or("Clave pública no válida.")?;
        if x.len() != 32 {
            return Err("Clave pública EdDSA no válida.");
        }
        let raw: [u8; 32] = x
            .as_slice()
            .try_into()
            .map_err(|_| "Clave pública no válida.")?;
        ed25519_dalek::VerifyingKey::from_bytes(&raw)
            .map_err(|_| "Clave pública EdDSA no válida.")?;
        return Ok(("EdDSA".into(), encode(&x)));
    }
    Err("Tipo de passkey no soportado (se admite ES256 y EdDSA).")
}

fn parse_attestation(
    bytes: &[u8],
    expected_rp_hash: &[u8],
) -> PResult<(Vec<u8>, String, String, u32)> {
    let value: Value =
        ciborium::from_reader(bytes).map_err(|_| "Respuesta de registro no válida.")?;
    let map = value.as_map().ok_or("Respuesta de registro no válida.")?;
    let fmt = text_get(map, "fmt")
        .and_then(Value::as_text)
        .ok_or("Respuesta de registro no válida.")?;
    if fmt != "none" {
        return Err("Formato de attestation no soportado.");
    }
    if let Some(statement) = text_get(map, "attStmt")
        && statement.as_map().is_none_or(|m| !m.is_empty())
    {
        return Err("Attestation inesperada.");
    }
    let auth = bytes_value(text_get(map, "authData")).ok_or("Respuesta de registro no válida.")?;
    if auth.len() < 55 {
        return Err("Datos de autenticación incompletos.");
    }
    if auth[..32] != *expected_rp_hash {
        return Err("El dominio del passkey no coincide.");
    }
    let flags = auth[32];
    if flags & 0x01 == 0 || flags & 0x40 == 0 {
        return Err("El autenticador no completó el registro.");
    }
    let sign_count = u32::from_be_bytes(auth[33..37].try_into().map_err(|_| "Datos no válidos.")?);
    let length = usize::from(u16::from_be_bytes(
        auth[53..55].try_into().map_err(|_| "Datos no válidos.")?,
    ));
    if length == 0 || length > 1023 || auth.len() < 55 + length {
        return Err("Credencial de passkey no válida.");
    }
    let credential_id = auth[55..55 + length].to_vec();
    let (algorithm, public_key) = parse_cose_key(&auth[55 + length..])?;
    Ok((credential_id, public_key, algorithm, sign_count))
}

fn verify_client_data(
    raw: &[u8],
    expected_type: &str,
    expected_challenge: &str,
    expected_origin: &str,
) -> PResult<Vec<u8>> {
    let text = std::str::from_utf8(raw).map_err(|_| "clientDataJSON no válido.")?;
    #[derive(Deserialize)]
    struct ClientData {
        #[serde(rename = "type")]
        kind: String,
        challenge: String,
        origin: String,
        #[serde(default, rename = "crossOrigin")]
        cross_origin: Option<bool>,
    }
    let parsed: ClientData = serde_json::from_str(text).map_err(|_| "clientDataJSON no válido.")?;
    if parsed.kind != expected_type
        || parsed.challenge != expected_challenge
        || parsed.origin != expected_origin
        || parsed.cross_origin == Some(true)
    {
        return Err("La verificación WebAuthn no coincide con la solicitud.");
    }
    Ok(Sha256::digest(raw).to_vec())
}

fn verify_signature(
    algorithm: &str,
    public_key: &str,
    signed: &[u8],
    signature: &[u8],
) -> PResult<()> {
    let key = decode(public_key)?;
    match algorithm {
        "ES256" => {
            use p256::ecdsa::signature::Verifier;
            let verifying = P256Key::from_sec1_bytes(&key).map_err(|_| "Clave ES256 no válida.")?;
            let sig =
                P256Signature::from_der(signature).map_err(|_| "Firma de passkey no válida.")?;
            verifying
                .verify(signed, &sig)
                .map_err(|_| "Firma de passkey no válida.")
        }
        "EdDSA" => {
            use ed25519_dalek::{Signature, Verifier, VerifyingKey};
            let bytes: [u8; 32] = key
                .as_slice()
                .try_into()
                .map_err(|_| "Clave EdDSA no válida.")?;
            let verifying =
                VerifyingKey::from_bytes(&bytes).map_err(|_| "Clave EdDSA no válida.")?;
            let sig =
                Signature::from_slice(signature).map_err(|_| "Firma de passkey no válida.")?;
            verifying
                .verify(signed, &sig)
                .map_err(|_| "Firma de passkey no válida.")
        }
        _ => Err("Tipo de passkey no soportado."),
    }
}

async fn create_challenge(
    w: &Web,
    purpose: &str,
    access: Option<&str>,
    session: Option<&str>,
) -> Result<(String, String)> {
    let id = random_token()?;
    let challenge = random_token()?;
    let db = w.app.db.lock().await;
    db.execute(
        "DELETE FROM passkey_challenges WHERE expires<=unixepoch()",
        [],
    )
    .map_err(|_| INTERNAL)?;
    db.execute(
        "INSERT INTO passkey_challenges(id,challenge,purpose,access,session,expires) VALUES(?,?,?,?,?,unixepoch()+300)",
        params![digest(&id), challenge, purpose, access, session],
    )
    .map_err(|_| INTERNAL)?;
    Ok((id, challenge))
}

async fn take_challenge(
    w: &Web,
    purpose: &str,
    id: &str,
    session: Option<&str>,
) -> Result<Option<(String, Option<String>)>> {
    let hash = digest(id);
    let db = w.app.db.lock().await;
    let row: Option<(String, Option<String>, Option<String>)> = db
        .query_row(
            "SELECT challenge,access,session FROM passkey_challenges WHERE id=? AND purpose=? AND expires>unixepoch()",
            params![hash, purpose],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()
        .map_err(|_| INTERNAL)?;
    let Some((challenge, access, stored_session)) = row else {
        return Ok(None);
    };
    db.execute("DELETE FROM passkey_challenges WHERE id=?", [&hash])
        .map_err(|_| INTERNAL)?;
    if let Some(expected) = session
        && stored_session.as_deref() != Some(expected)
    {
        return Ok(None);
    }
    Ok(Some((challenge, access)))
}

pub(super) async fn register_start(
    State(w): State<Arc<Web>>,
    headers: HeaderMap,
) -> Result<Response> {
    let user = match w.user(&headers).await {
        Ok(user) => user,
        Err(StatusCode::UNAUTHORIZED) => {
            return Ok(fail(StatusCode::UNAUTHORIZED, "Inicia sesión de nuevo."));
        }
        Err(error) => return Err(error),
    };
    let rp_id = match rp_id(&w) {
        Ok(id) => id,
        Err(message) => return Ok(fail(BAD, message)),
    };
    let (challenge_id, challenge) =
        create_challenge(&w, "register", Some(&user.access), Some(&user.session)).await?;
    let db = w.app.db.lock().await;
    let mut existing = Vec::new();
    if let Ok(mut stmt) = db.prepare("SELECT credential_id FROM passkeys WHERE access=?")
        && let Ok(rows) = stmt.query_map([&user.access], |r| r.get::<_, String>(0))
    {
        existing = rows.flatten().collect();
    }
    let exclude: Vec<serde_json::Value> = existing
        .iter()
        .map(|id| json!({"type":"public-key","id":id}))
        .collect();
    Ok(Json(json!({
        "challengeId": challenge_id,
        "options": {
            "challenge": challenge,
            "rp": {"name": "AIOTracker", "id": rp_id},
            "user": {"id": encode(user.access.as_bytes()), "name": user.email, "displayName": user.email},
            "pubKeyCredParams": [{"type": "public-key", "alg": -7}, {"type": "public-key", "alg": -8}],
            "timeout": 60000,
            "attestation": "none",
            "excludeCredentials": exclude,
            "authenticatorSelection": {"residentKey": "preferred", "userVerification": "preferred"}
        }
    }))
    .into_response())
}

pub(super) async fn register_finish(
    State(w): State<Arc<Web>>,
    headers: HeaderMap,
    Json(f): Json<RegisterFinish>,
) -> Result<Response> {
    let user = match w.user(&headers).await {
        Ok(user) => user,
        Err(StatusCode::UNAUTHORIZED) => {
            return Ok(fail(StatusCode::UNAUTHORIZED, "Inicia sesión de nuevo."));
        }
        Err(error) => return Err(error),
    };
    let Some((challenge, access)) =
        take_challenge(&w, "register", &f.challenge_id, Some(&user.session)).await?
    else {
        return Ok(fail(
            BAD,
            "La solicitud de passkey ha caducado. Inténtalo de nuevo.",
        ));
    };
    if access.as_deref() != Some(user.access.as_str()) {
        return Ok(fail(
            BAD,
            "La solicitud de passkey no pertenece a esta cuenta.",
        ));
    }
    let client = match decode(&f.client_data_json) {
        Ok(value) => value,
        Err(message) => return Ok(fail(BAD, message)),
    };
    let attestation = match decode(&f.attestation_object) {
        Ok(value) => value,
        Err(message) => return Ok(fail(BAD, message)),
    };
    let rp_id = match rp_id(&w) {
        Ok(id) => id,
        Err(message) => return Ok(fail(BAD, message)),
    };
    if let Err(message) = verify_client_data(&client, "webauthn.create", &challenge, &w.base) {
        return Ok(fail(BAD, message));
    }
    let parsed = match parse_attestation(&attestation, &rp_hash(&rp_id)) {
        Ok(value) => value,
        Err(message) => return Ok(fail(BAD, message)),
    };
    let (credential_id, public_key, algorithm, sign_count) = parsed;
    if encode(&credential_id) != f.credential_id {
        return Ok(fail(BAD, "La credencial de passkey no coincide."));
    }
    let name: String = f
        .name
        .trim()
        .chars()
        .filter(|c| !c.is_control())
        .take(60)
        .collect();
    let name = if name.is_empty() {
        "Passkey".to_string()
    } else {
        name
    };
    let db = w.app.db.lock().await;
    let inserted = db.execute(
        "INSERT INTO passkeys(access,credential_id,public_key,algorithm,name,sign_count) VALUES(?,?,?,?,?,?)",
        params![
            user.access,
            encode(&credential_id),
            public_key,
            algorithm,
            name,
            i64::from(sign_count)
        ],
    );
    match inserted {
        Ok(_) => Ok(Json(json!({"ok": true})).into_response()),
        Err(rusqlite::Error::SqliteFailure(error, _))
            if error.code == rusqlite::ErrorCode::ConstraintViolation =>
        {
            Ok(fail(
                StatusCode::CONFLICT,
                "Esta passkey ya está registrada.",
            ))
        }
        Err(_) => Err(INTERNAL),
    }
}

pub(super) async fn login_start(
    State(w): State<Arc<Web>>,
    Json(f): Json<LoginStart>,
) -> Result<Response> {
    if w.limit("passkey-login-start", 120, 600).await.is_err() {
        return Ok(fail(
            StatusCode::TOO_MANY_REQUESTS,
            "Demasiados intentos. Espera unos minutos.",
        ));
    }
    let rp_id = match rp_id(&w) {
        Ok(id) => id,
        Err(message) => return Ok(fail(BAD, message)),
    };
    let mut allow = Vec::new();
    let email = auth::normalize(&f.email).ok();
    if let Some(email) = email {
        let db = w.app.db.lock().await;
        if let Ok(mut stmt) = db.prepare(
            "SELECT p.credential_id FROM passkeys p JOIN logins l ON l.access=p.access WHERE l.email=? AND l.password IS NOT NULL",
        ) && let Ok(rows) = stmt.query_map([email], |r| r.get::<_, String>(0)) {
            allow = rows.flatten().map(|id| json!({"type":"public-key","id":id})).collect();
        }
    }
    let (challenge_id, challenge) = create_challenge(&w, "login", None, None).await?;
    Ok(Json(json!({
        "challengeId": challenge_id,
        "options": {
            "challenge": challenge,
            "rpId": rp_id,
            "timeout": 60000,
            "userVerification": "preferred",
            "allowCredentials": allow
        }
    }))
    .into_response())
}

pub(super) async fn login_finish(
    State(w): State<Arc<Web>>,
    headers: HeaderMap,
    Json(f): Json<LoginFinish>,
) -> Result<Response> {
    if w.limit("passkey-login-finish", 60, 600).await.is_err() {
        return Ok(fail(
            StatusCode::TOO_MANY_REQUESTS,
            "Demasiados intentos. Espera unos minutos.",
        ));
    }
    let Some((challenge, _)) = take_challenge(&w, "login", &f.challenge_id, None).await? else {
        return Ok(fail(
            BAD,
            "La solicitud de passkey ha caducado. Inténtalo de nuevo.",
        ));
    };
    let client = match decode(&f.client_data_json) {
        Ok(value) => value,
        Err(message) => return Ok(fail(BAD, message)),
    };
    let auth_data = match decode(&f.authenticator_data) {
        Ok(value) => value,
        Err(message) => return Ok(fail(BAD, message)),
    };
    let signature = match decode(&f.signature) {
        Ok(value) => value,
        Err(message) => return Ok(fail(BAD, message)),
    };
    let rp_id = match rp_id(&w) {
        Ok(id) => id,
        Err(message) => return Ok(fail(BAD, message)),
    };
    let client_hash = match verify_client_data(&client, "webauthn.get", &challenge, &w.base) {
        Ok(value) => value,
        Err(message) => return Ok(fail(BAD, message)),
    };
    if auth_data.len() < 37 || auth_data[..32] != *rp_hash(&rp_id) || auth_data[32] & 0x01 == 0 {
        return Ok(fail(BAD, "Respuesta de passkey no válida."));
    }
    let sign_count = u32::from_be_bytes(auth_data[33..37].try_into().map_err(|_| INTERNAL)?);
    let credential_id = match decode(&f.credential_id) {
        Ok(value) => encode(&value),
        Err(message) => return Ok(fail(BAD, message)),
    };
    let row: Option<(i64, String, String, String, i64)> = w
        .app
        .db
        .lock()
        .await
        .query_row(
            "SELECT p.id,p.access,p.public_key,p.algorithm,p.sign_count FROM passkeys p JOIN logins l ON l.access=p.access WHERE p.credential_id=? AND l.password IS NOT NULL",
            [&credential_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        )
        .optional()
        .map_err(|_| INTERNAL)?;
    let Some((id, access, public_key, algorithm, stored_count)) = row else {
        return Ok(fail(StatusCode::UNAUTHORIZED, "Passkey no reconocida."));
    };
    if stored_count > 0 && sign_count > 0 && i64::from(sign_count) <= stored_count {
        return Ok(fail(StatusCode::UNAUTHORIZED, "Passkey no válida."));
    }
    let mut signed = auth_data.clone();
    signed.extend_from_slice(&client_hash);
    if let Err(message) = verify_signature(&algorithm, &public_key, &signed, &signature) {
        return Ok(fail(StatusCode::UNAUTHORIZED, message));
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
    let updated = w
        .app
        .db
        .lock()
        .await
        .execute(
            "UPDATE passkeys SET sign_count=CASE WHEN ?>sign_count THEN ? ELSE sign_count END,last_used=unixepoch() WHERE id=?",
            params![i64::from(sign_count), i64::from(sign_count), id],
        )
        .map_err(|_| INTERNAL)?;
    if updated != 1 {
        return Err(INTERNAL);
    }
    let token = auth::create_session_passkey(&w, &access, &email, &headers).await?;
    let secure = request_secure(&headers, &w.base);
    let mut response = Json(json!({"ok": true})).into_response();
    response.headers_mut().insert(
        header::SET_COOKIE,
        header::HeaderValue::from_str(&w.cookie_named("aio_session", &token, secure, 604800))
            .map_err(|_| INTERNAL)?,
    );
    Ok(response)
}

pub(super) async fn delete(
    State(w): State<Arc<Web>>,
    headers: HeaderMap,
    Form(f): Form<DeletePasskey>,
) -> Result<Response> {
    let user = w.user(&headers).await?;
    let changed = w
        .app
        .db
        .lock()
        .await
        .execute(
            "DELETE FROM passkeys WHERE id=? AND access=?",
            params![f.id, user.access],
        )
        .map_err(|_| INTERNAL)?;
    let message = if changed == 1 {
        "Passkey eliminada."
    } else {
        "No se encontró esa passkey."
    };
    dashboard_section(&w, user, message, "cuenta").await
}

#[cfg(test)]
mod tests {
    use super::*;
    use ed25519_dalek::SigningKey as EdSigningKey;
    use p256::ecdsa::{SigningKey, signature::Signer};

    #[test]
    fn es256_and_eddsa_signatures_are_verified_and_tampering_rejected() {
        let mut seed = [0u8; 32];
        getrandom::fill(&mut seed).unwrap();
        let signing = SigningKey::from_slice(&seed).unwrap();
        let verifying = signing.verifying_key();
        let sec1 = verifying.to_encoded_point(false);
        let message = b"authenticatorData || clientDataHash";
        let signature: P256Signature = signing.sign(message);
        let der = signature.to_der();
        assert!(
            verify_signature("ES256", &encode(sec1.as_bytes()), message, der.as_bytes()).is_ok()
        );
        assert!(
            verify_signature(
                "ES256",
                &encode(sec1.as_bytes()),
                b"changed",
                der.as_bytes()
            )
            .is_err()
        );

        let ed = EdSigningKey::from_bytes(&seed);
        let ed_public = ed.verifying_key();
        let ed_signature: ed25519_dalek::Signature = ed.sign(message);
        assert!(
            verify_signature(
                "EdDSA",
                &encode(ed_public.as_bytes()),
                message,
                &ed_signature.to_bytes()
            )
            .is_ok()
        );
        assert!(
            verify_signature(
                "EdDSA",
                &encode(ed_public.as_bytes()),
                b"changed",
                &ed_signature.to_bytes()
            )
            .is_err()
        );
    }

    #[test]
    fn client_data_must_match_type_challenge_origin_and_not_cross_origin() {
        let raw =
            br#"{"type":"webauthn.get","challenge":"abc","origin":"https://tracker.example"}"#;
        assert!(verify_client_data(raw, "webauthn.get", "abc", "https://tracker.example").is_ok());
        assert!(
            verify_client_data(raw, "webauthn.create", "abc", "https://tracker.example").is_err()
        );
        assert!(
            verify_client_data(raw, "webauthn.get", "wrong", "https://tracker.example").is_err()
        );
        assert!(verify_client_data(raw, "webauthn.get", "abc", "https://other.example").is_err());
        let cross = br#"{"type":"webauthn.get","challenge":"abc","origin":"https://tracker.example","crossOrigin":true}"#;
        assert!(
            verify_client_data(cross, "webauthn.get", "abc", "https://tracker.example").is_err()
        );
    }

    #[test]
    fn attestation_extracts_es256_credential_and_rp_binding() {
        let mut seed = [0u8; 32];
        getrandom::fill(&mut seed).unwrap();
        let signing = SigningKey::from_slice(&seed).unwrap();
        let verifying = signing.verifying_key();
        let point = verifying.to_encoded_point(false);
        let raw = point.as_bytes();
        let cose = Value::Map(vec![
            (Value::Integer(1i64.into()), Value::Integer(2i64.into())),
            (Value::Integer(3i64.into()), Value::Integer((-7i64).into())),
            (Value::Integer((-1i64).into()), Value::Integer(1i64.into())),
            (
                Value::Integer((-2i64).into()),
                Value::Bytes(raw[1..33].to_vec()),
            ),
            (
                Value::Integer((-3i64).into()),
                Value::Bytes(raw[33..65].to_vec()),
            ),
        ]);
        let mut cose_bytes = Vec::new();
        ciborium::into_writer(&cose, &mut cose_bytes).unwrap();
        let rp = rp_hash("tracker.example");
        let credential = b"credential-123";
        let mut auth = rp.clone();
        auth.push(0x41);
        auth.extend_from_slice(&7u32.to_be_bytes());
        auth.extend_from_slice(&[0u8; 16]);
        auth.extend_from_slice(&(credential.len() as u16).to_be_bytes());
        auth.extend_from_slice(credential);
        auth.extend_from_slice(&cose_bytes);
        let attestation = Value::Map(vec![
            (Value::Text("fmt".into()), Value::Text("none".into())),
            (Value::Text("attStmt".into()), Value::Map(vec![])),
            (Value::Text("authData".into()), Value::Bytes(auth)),
        ]);
        let mut bytes = Vec::new();
        ciborium::into_writer(&attestation, &mut bytes).unwrap();
        let (id, key, algorithm, count) = parse_attestation(&bytes, &rp).unwrap();
        assert_eq!(id, credential);
        assert_eq!(algorithm, "ES256");
        assert_eq!(key, encode(raw));
        assert_eq!(count, 7);
        let wrong = rp_hash("other.example");
        assert!(parse_attestation(&bytes, &wrong).is_err());
    }
}
