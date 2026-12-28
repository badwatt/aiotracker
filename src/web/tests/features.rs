use super::super::totp;
use super::*;

fn cookie_named(response: &reqwest::Response, name: &str) -> String {
    response
        .headers()
        .get_all("set-cookie")
        .iter()
        .filter_map(|value| value.to_str().ok())
        .filter_map(|value| value.split(';').next())
        .find(|pair| pair.starts_with(&format!("{name}=")))
        .unwrap_or("")
        .to_string()
}

fn recovery_values(html: &str) -> Vec<String> {
    let start = html.find("<div class=\"recovery-codes\">").unwrap();
    let rest = &html[start..];
    let end = rest.find("</div>").unwrap_or(rest.len());
    rest[..end]
        .split("<li>")
        .skip(1)
        .filter_map(|part| part.split("</li>").next())
        .map(|value| value.trim().to_string())
        .collect()
}

async fn insert_user(app: &Arc<App<Remote>>, access: &str, email: &str, password: &str) {
    let hash = auth::password(password.into(), None).await.unwrap();
    let db = app.db.lock().await;
    db.execute(
        "INSERT INTO users(name,access,manifest) VALUES(?,?,?)",
        params![email, access, format!("{access}-manifest")],
    )
    .unwrap();
    db.execute(
        "INSERT INTO logins(access,email,password,verified) VALUES(?,?,?,1)",
        params![access, email, hash],
    )
    .unwrap();
}

#[tokio::test]
async fn totp_setup_login_recovery_and_disable_flow() {
    let app = App::new(Connection::open_in_memory().unwrap()).unwrap();
    let base = "https://tracker.example";
    init_app(&app, base, false).await;
    let site = listen(routes(Arc::new(Web {
        app: app.clone(),
        admin: ADMIN_EMAIL.into(),
        mail: None,
        base: base.into(),
        registration: false,
        clients: HashMap::new(),
        pending: Default::default(),
        http: Client::new(),
    })))
    .await;
    let http = client();
    let email = "totp@example.org";
    let password = "a sufficiently long password";
    insert_user(&app, "totp-access", email, password).await;
    let cookie = cookie_pair(&login(&http, &site, base, email, password).await);
    let post = |path: &'static str, cookie: String, form: Vec<(&'static str, String)>| {
        let http = http.clone();
        let site = site.clone();
        async move {
            http.post(format!("{site}{path}"))
                .header("origin", base)
                .header("cookie", cookie)
                .form(&form)
                .send()
                .await
                .unwrap()
        }
    };
    let setup = post(
        "/totp",
        cookie.clone(),
        vec![("action", "setup".into()), ("current", password.into())],
    )
    .await
    .text()
    .await
    .unwrap();
    assert!(setup.contains("Clave manual"));
    assert!(setup.contains("/totp/qr"));
    assert!(setup.contains("id=\"cuenta-totp\" open"));
    assert!(setup.contains("data-section=\"cuenta\""));
    let secret: String = app
        .db
        .lock()
        .await
        .query_row(
            "SELECT pending_secret FROM totp WHERE access='totp-access'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    let qr = http
        .get(format!("{site}/totp/qr"))
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(qr.status(), 200);
    assert!(
        qr.headers()["content-type"]
            .to_str()
            .unwrap()
            .starts_with("image/svg+xml")
    );
    assert!(qr.text().await.unwrap().contains("<svg"));
    let confirm = post(
        "/totp",
        cookie.clone(),
        vec![
            ("action", "confirm".into()),
            ("code", totp::test_code(&secret).unwrap()),
        ],
    )
    .await
    .text()
    .await
    .unwrap();
    let codes = recovery_values(&confirm);
    assert_eq!(codes.len(), 8);
    assert!(confirm.contains("data-section=\"cuenta\""));
    let (enabled, recovery): (bool, String) = app
        .db
        .lock()
        .await
        .query_row(
            "SELECT enabled,recovery FROM totp WHERE access='totp-access'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert!(enabled);
    assert_eq!(
        serde_json::from_str::<Vec<String>>(&recovery)
            .unwrap()
            .len(),
        8
    );

    let challenge = login(&http, &site, base, email, password).await;
    assert_eq!(challenge.status(), 200);
    let totp_cookie = cookie_named(&challenge, "aio_totp");
    assert!(
        challenge
            .text()
            .await
            .unwrap()
            .contains("Verificación en dos pasos")
    );
    assert!(!totp_cookie.is_empty());
    let wrong = post(
        "/login/totp",
        totp_cookie.clone(),
        vec![("code", "abcdef".into())],
    )
    .await;
    assert_eq!(wrong.status(), 200);
    assert!(wrong.text().await.unwrap().contains("Código incorrecto"));
    let verified = post(
        "/login/totp",
        totp_cookie.clone(),
        vec![("code", totp::test_code(&secret).unwrap())],
    )
    .await;
    assert_eq!(verified.status(), 303);
    let session = cookie_named(&verified, "aio_session");
    assert!(!session.is_empty());
    assert_eq!(
        http.get(format!("{site}/"))
            .header("cookie", &session)
            .send()
            .await
            .unwrap()
            .status(),
        200
    );
    let _ = http
        .post(format!("{site}/logout"))
        .header("origin", base)
        .header("cookie", &session)
        .send()
        .await
        .unwrap();
    // A recovery code logs in and is consumed.
    let challenge = login(&http, &site, base, email, password).await;
    let totp_cookie = cookie_named(&challenge, "aio_totp");
    let recovered = post(
        "/login/totp",
        totp_cookie.clone(),
        vec![("code", codes[0].clone())],
    )
    .await;
    assert_eq!(recovered.status(), 303);
    let session = cookie_named(&recovered, "aio_session");
    let remaining: usize = serde_json::from_str::<Vec<String>>(
        &app.db
            .lock()
            .await
            .query_row(
                "SELECT recovery FROM totp WHERE access='totp-access'",
                [],
                |r| r.get::<_, String>(0),
            )
            .unwrap(),
    )
    .unwrap()
    .len();
    assert_eq!(remaining, 7);
    let _ = http
        .post(format!("{site}/logout"))
        .header("origin", base)
        .header("cookie", &session)
        .send()
        .await
        .unwrap();
    let challenge = login(&http, &site, base, email, password).await;
    let totp_cookie = cookie_named(&challenge, "aio_totp");
    let reused = post(
        "/login/totp",
        totp_cookie.clone(),
        vec![("code", codes[0].clone())],
    )
    .await;
    assert_eq!(reused.status(), 200);
    assert!(reused.text().await.unwrap().contains("Código incorrecto"));
    let challenge = login(&http, &site, base, email, password).await;
    let totp_cookie = cookie_named(&challenge, "aio_totp");
    let second = post("/login/totp", totp_cookie, vec![("code", codes[1].clone())]).await;
    assert_eq!(second.status(), 303);
    let session = cookie_named(&second, "aio_session");
    let disabled = post(
        "/totp",
        session,
        vec![
            ("action", "disable".into()),
            ("current", password.into()),
            ("code", codes[2].clone()),
        ],
    )
    .await
    .text()
    .await
    .unwrap();
    assert!(disabled.contains("desactivada"));
    assert_eq!(
        app.db
            .lock()
            .await
            .query_row(
                "SELECT COUNT(*) FROM totp WHERE access='totp-access'",
                [],
                |r| r.get::<_, i64>(0)
            )
            .unwrap(),
        0
    );
    assert_eq!(
        login(&http, &site, base, email, password).await.status(),
        303
    );
}

#[tokio::test]
async fn active_sessions_can_be_revoked_without_closing_current() {
    let app = App::new(Connection::open_in_memory().unwrap()).unwrap();
    let base = "https://tracker.example";
    init_app(&app, base, false).await;
    let site = listen(routes(Arc::new(Web {
        app: app.clone(),
        admin: ADMIN_EMAIL.into(),
        mail: None,
        base: base.into(),
        registration: false,
        clients: HashMap::new(),
        pending: Default::default(),
        http: Client::new(),
    })))
    .await;
    let http = client();
    let sign_in = |ua: &'static str| {
        let http = http.clone();
        let site = site.clone();
        async move {
            http.post(format!("{site}/login"))
                .header("origin", base)
                .header("user-agent", ua)
                .form(&[("email", ADMIN_EMAIL), ("password", ADMIN_PASSWORD)])
                .send()
                .await
                .unwrap()
        }
    };
    let first = sign_in("Mozilla/5.0 Firefox/120 Windows NT 10.0").await;
    let first_cookie = cookie_pair(&first);
    let second = sign_in("Mozilla/5.0 Chrome/120 Linux").await;
    let second_cookie = cookie_pair(&second);
    let html = http
        .get(&site)
        .header("cookie", &first_cookie)
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(html.contains("Firefox · Windows"));
    assert!(html.contains("Chrome · Linux"));
    assert!(html.contains("Esta sesión"));
    assert!(html.contains("Cerrar las demás sesiones"));
    let second_token = second_cookie.split_once('=').unwrap().1;
    let second_id = digest(second_token);
    let closed = http
        .post(format!("{site}/sessions/revoke"))
        .header("origin", base)
        .header("cookie", &first_cookie)
        .form(&[("target", second_id.as_str())])
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(closed.contains("Sesión cerrada."));
    assert_eq!(
        http.get(&site)
            .header("cookie", &second_cookie)
            .send()
            .await
            .unwrap()
            .status(),
        303
    );
    let current_token = first_cookie.split_once('=').unwrap().1;
    let current_id = digest(current_token);
    let protected = http
        .post(format!("{site}/sessions/revoke"))
        .header("origin", base)
        .header("cookie", &first_cookie)
        .form(&[("target", current_id.as_str())])
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(protected.contains("No se puede cerrar esa sesión"));
    let third = sign_in("Mozilla/5.0 Safari/120 Mac OS X").await;
    let third_cookie = cookie_pair(&third);
    let others = http
        .post(format!("{site}/sessions/revoke"))
        .header("origin", base)
        .header("cookie", &first_cookie)
        .form(&[("target", "others")])
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(others.contains("Se han cerrado las demás sesiones."));
    assert_eq!(
        http.get(&site)
            .header("cookie", &third_cookie)
            .send()
            .await
            .unwrap()
            .status(),
        303
    );
    assert_eq!(
        http.get(&site)
            .header("cookie", &first_cookie)
            .send()
            .await
            .unwrap()
            .status(),
        200
    );
    assert_eq!(
        app.db
            .lock()
            .await
            .query_row("SELECT COUNT(*) FROM session_meta", [], |r| r
                .get::<_, i64>(0))
            .unwrap(),
        1
    );
}

#[tokio::test]
async fn manual_sync_redirects_to_home_and_shows_result_once_per_session() {
    let app = App::new(Connection::open_in_memory().unwrap()).unwrap();
    let base = "https://tracker.example";
    let site = listen(
        router(
            app,
            ADMIN_EMAIL.into(),
            ADMIN_PASSWORD.into(),
            base.into(),
            false,
        )
        .await
        .unwrap(),
    )
    .await;
    let http = client();
    let cookie = cookie_pair(&login(&http, &site, base, ADMIN_EMAIL, ADMIN_PASSWORD).await);
    let other = cookie_pair(&login(&http, &site, base, ADMIN_EMAIL, ADMIN_PASSWORD).await);
    let response = http
        .post(format!("{site}/sync-now"))
        .header("origin", base)
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(response.headers()["location"], "/");
    for (session, show_result) in [(&other, false), (&cookie, true), (&cookie, false)] {
        let html = http
            .get(&site)
            .header("cookie", session)
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .text()
            .await
            .unwrap();
        assert_eq!(
            html.contains("No se pudo actualizar el proveedor"),
            show_result
        );
    }
}

#[tokio::test]
async fn dashboard_shows_sync_status_activity_capabilities_and_admin_diagnostics() {
    let app = App::new(Connection::open_in_memory().unwrap()).unwrap();
    let base = "https://tracker.example";
    init_app(&app, base, false).await;
    let site = listen(routes(Arc::new(Web {
        app: app.clone(),
        admin: ADMIN_EMAIL.into(),
        mail: None,
        base: base.into(),
        registration: false,
        clients: HashMap::new(),
        pending: Default::default(),
        http: Client::new(),
    })))
    .await;
    let http = client();
    let cookie = cookie_pair(&login(&http, &site, base, ADMIN_EMAIL, ADMIN_PASSWORD).await);
    let manifest: String = app
        .db
        .lock()
        .await
        .query_row("SELECT manifest FROM users LIMIT 1", [], |r| r.get(0))
        .unwrap();
    app.mark_token_health(&manifest, "trakt", "needs_reauth", "HTTP 401")
        .await;
    let html = http
        .get(&site)
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    let (home, activity) = html.split_once("id=\"actividad\"").unwrap();
    assert!(!home.contains("Última petición de AIOStreams"));
    assert!(!home.contains("Actividad reciente"));
    let (status, _) = activity.split_once("<ol class=\"activity-feed\">").unwrap();
    assert!(status.contains("Última petición de AIOStreams"));
    assert!(html.contains("Conexión"));
    assert!(html.contains("Incidencia"));
    assert!(html.contains("Capacidades y límites"));
    assert!(html.contains("No se envían retiradas de favoritos"));
    assert!(html.contains("Requiere reconexión"));
    assert!(html.contains("Diagnóstico del servidor"));
    assert!(html.contains("Integridad de la base de datos"));
    assert!(html.contains(env!("CARGO_PKG_VERSION")));
    assert!(!html.contains(&manifest));
}

#[tokio::test]
async fn passkey_routes_favicons_and_management_work() {
    let app = App::new(Connection::open_in_memory().unwrap()).unwrap();
    let base = "https://tracker.example";
    init_app(&app, base, false).await;
    let site = listen(routes(Arc::new(Web {
        app: app.clone(),
        admin: ADMIN_EMAIL.into(),
        mail: None,
        base: base.into(),
        registration: false,
        clients: HashMap::new(),
        pending: Default::default(),
        http: Client::new(),
    })))
    .await;
    let http = client();
    let login_page = http.get(format!("{site}/login")).send().await.unwrap();
    assert_eq!(login_page.status(), 200);
    let login_html = login_page.text().await.unwrap();
    assert!(login_html.contains("rel=\"icon\""));
    assert!(login_html.contains("passkey-login"));
    assert!(login_html.contains("/passkeys.js"));
    for (path, content) in [
        ("/favicon.svg", "image/svg+xml"),
        ("/favicon.ico", "image/x-icon"),
        ("/passkeys.js", "application/javascript"),
    ] {
        let response = http.get(format!("{site}{path}")).send().await.unwrap();
        assert_eq!(response.status(), 200, "{path}");
        assert!(
            response.headers()["content-type"]
                .to_str()
                .unwrap()
                .starts_with(content)
        );
    }
    assert_eq!(
        http.post(format!("{site}/passkeys/register/start"))
            .header("origin", base)
            .send()
            .await
            .unwrap()
            .status(),
        401
    );
    let cookie = cookie_pair(&login(&http, &site, base, ADMIN_EMAIL, ADMIN_PASSWORD).await);
    let start = http
        .post(format!("{site}/passkeys/register/start"))
        .header("origin", base)
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(start.status(), 200);
    let start: serde_json::Value = start.json().await.unwrap();
    assert!(start["challengeId"].as_str().is_some());
    assert_eq!(start["options"]["rp"]["id"], "tracker.example");
    assert_eq!(start["options"]["rp"]["name"], "AIOTracker");
    let invalid_finish = http
        .post(format!("{site}/passkeys/register/finish"))
        .header("origin", base)
        .header("cookie", &cookie)
        .json(&json!({
            "challengeId": "not-a-challenge",
            "credentialId": "x",
            "clientDataJSON": "e30",
            "attestationObject": "e30"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(invalid_finish.status(), 400);
    let login_start = http
        .post(format!("{site}/passkeys/login/start"))
        .header("origin", base)
        .json(&json!({"email": ADMIN_EMAIL}))
        .send()
        .await
        .unwrap();
    assert_eq!(login_start.status(), 200);
    let login_start: serde_json::Value = login_start.json().await.unwrap();
    assert_eq!(login_start["options"]["rpId"], "tracker.example");
    assert!(login_start["options"]["challenge"].as_str().is_some());
    let access: String = app
        .db
        .lock()
        .await
        .query_row("SELECT access FROM logins WHERE admin=1", [], |r| r.get(0))
        .unwrap();
    app.db
        .lock()
        .await
        .execute(
            "INSERT INTO passkeys(access,credential_id,public_key,algorithm,name,sign_count) VALUES(?,?,?,?,?,0)",
            params![access, "cred-1", "pk", "ES256", "Mi móvil"],
        )
        .unwrap();
    let dashboard = http
        .get(&site)
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(dashboard.contains("Mi móvil"));
    assert!(dashboard.contains("Añadir passkey"));
    let deleted = http
        .post(format!("{site}/passkeys/delete"))
        .header("origin", base)
        .header("cookie", &cookie)
        .form(&[("id", "1")])
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(deleted.contains("Passkey eliminada."));
    assert!(deleted.contains("data-section=\"cuenta\""));
    assert_eq!(
        app.db
            .lock()
            .await
            .query_row("SELECT COUNT(*) FROM passkeys", [], |r| r.get::<_, i64>(0))
            .unwrap(),
        0
    );
}
