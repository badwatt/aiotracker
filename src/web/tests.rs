use super::*;
mod features;
mod replication;
use crate::provider::Service::*;
use axum::body::Bytes;
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use reqwest::Client;
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

async fn listen(router: Router) -> String {
    let sock = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", sock.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(sock, router).await.unwrap() });
    base
}

fn client() -> Client {
    Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap()
}

const ADMIN_EMAIL: &str = "admin@example.org";
const ADMIN_PASSWORD: &str = "correct horse battery staple";

async fn init_app(app: &Arc<App<Remote>>, base: &str, registration: bool) {
    let _ = router(
        app.clone(),
        ADMIN_EMAIL.into(),
        ADMIN_PASSWORD.into(),
        base.into(),
        registration,
    )
    .await
    .unwrap();
}

fn cookie_pair(response: &reqwest::Response) -> String {
    response.headers()["set-cookie"]
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_string()
}

async fn login(
    http: &Client,
    site: &str,
    origin: &str,
    email: &str,
    password: &str,
) -> reqwest::Response {
    http.post(format!("{site}/login"))
        .header("origin", origin)
        .form(&[("email", email), ("password", password)])
        .send()
        .await
        .unwrap()
}

async fn smtp_stub() -> (u16, Arc<Mutex<Vec<String>>>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let messages = Arc::new(Mutex::new(Vec::new()));
    let captured = messages.clone();
    tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                return;
            };
            let captured = captured.clone();
            tokio::spawn(async move {
                let (r, mut w) = stream.into_split();
                let mut reader = BufReader::new(r);
                let mut line = String::new();
                let mut data = String::new();
                let _ = w.write_all(b"220 localhost ESMTP\r\n").await;
                loop {
                    line.clear();
                    if reader.read_line(&mut line).await.unwrap_or(0) == 0 {
                        break;
                    }
                    let trimmed = line.trim_end_matches(['\r', '\n']);
                    if trimmed.starts_with("DATA") {
                        let _ = w.write_all(b"354 End data\r\n").await;
                        loop {
                            line.clear();
                            if reader.read_line(&mut line).await.unwrap_or(0) == 0 {
                                break;
                            }
                            if line == ".\r\n" || line == ".\n" {
                                break;
                            }
                            data.push_str(&line);
                        }
                        captured.lock().await.push(std::mem::take(&mut data));
                        let _ = w.write_all(b"250 OK\r\n").await;
                    } else if trimmed.starts_with("QUIT") {
                        let _ = w.write_all(b"221 Bye\r\n").await;
                        break;
                    } else if trimmed.starts_with("EHLO") {
                        let _ = w.write_all(b"250-localhost\r\n250 OK\r\n").await;
                    } else if trimmed.starts_with("HELO") {
                        let _ = w.write_all(b"250 localhost\r\n").await;
                    } else {
                        let _ = w.write_all(b"250 OK\r\n").await;
                    }
                }
            });
        }
    });
    (port, messages)
}

fn decode_qp(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'=' {
            if bytes.get(i + 1) == Some(&b'\r') && bytes.get(i + 2) == Some(&b'\n') {
                i += 3;
                continue;
            }
            if bytes.get(i + 1) == Some(&b'\n') {
                i += 2;
                continue;
            }
            if let (Some(a), Some(b)) = (bytes.get(i + 1), bytes.get(i + 2))
                && let Ok(value) = u8::from_str_radix(&format!("{}{}", *a as char, *b as char), 16)
            {
                out.push(value);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

async fn wait_link(messages: &Arc<Mutex<Vec<String>>>, base: &str, fragment: &str) -> String {
    for _ in 0..100 {
        let mut copy = messages.lock().await;
        if let Some(index) = copy
            .iter()
            .position(|body| decode_qp(body).contains(fragment))
        {
            let body = decode_qp(&copy.remove(index));
            let pos = body.find(fragment).unwrap();
            let start = body[..pos].rfind("http").unwrap_or(pos);
            let rest = &body[start..];
            let url = rest.split_whitespace().next().unwrap_or("");
            if url.starts_with(base) {
                return url.to_string();
            }
        }
        drop(copy);
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!(
        "email with {fragment} was not sent: {:?}",
        *messages.lock().await
    );
}

#[tokio::test]
async fn pkce_callback_rotation_and_revocation() {
    for service in [Trakt, Wetrakr, Simkl, Mdblist] {
        let app = App::new(Connection::open_in_memory().unwrap()).unwrap();
        let base = "https://tracker.example";
        init_app(&app, base, false).await;
        let requests = Arc::new(Mutex::new(Vec::new()));
        let log = requests.clone();
        let endpoint = post(move |h: HeaderMap, b: Bytes| {
            let log = log.clone();
            async move {
                let fields: Value = if matches!(service, Simkl | Mdblist) {
                    assert!(
                        h["content-type"]
                            .to_str()
                            .unwrap()
                            .starts_with("application/x-www-form-urlencoded")
                    );
                    let query = std::str::from_utf8(&b).unwrap();
                    let url = reqwest::Url::parse(&format!("https://stub.test/?{query}")).unwrap();
                    serde_json::to_value(url.query_pairs().into_owned().collect::<HashMap<_, _>>())
                        .unwrap()
                } else {
                    serde_json::from_slice(&b).unwrap()
                };
                let mut log = log.lock().await;
                log.push(fields);
                let n = log.len();
                Json(
                    json!({"access_token":format!("access{n}"),"refresh_token":format!("refresh{n}"),"expires_in":if n==1{5}else{3600}}),
                )
            }
        });
        let exchange = listen(Router::new().route("/token", endpoint)).await;
        let mut info = ClientInfo::new(
            service,
            "client".into(),
            format!("{base}/oauth/callback/{}", service.key()),
        );
        info.test_url = Some(format!("{exchange}/token"));
        let web = Arc::new(Web {
            app: app.clone(),
            admin: ADMIN_EMAIL.into(),
            mail: None,
            base: base.into(),
            registration: false,
            clients: HashMap::from([(service.key().to_string(), info)]),
            pending: Default::default(),
            http: Client::new(),
        });
        let site = listen(routes(web)).await;
        let http = client();
        let login_response = login(&http, &site, base, ADMIN_EMAIL, ADMIN_PASSWORD).await;
        assert_eq!(login_response.status(), 303);
        let admin_cookie = cookie_pair(&login_response);
        assert!(
            login_response.headers()["set-cookie"]
                .to_str()
                .unwrap()
                .contains("HttpOnly")
        );
        assert_eq!(login_response.headers()["x-frame-options"], "DENY");
        assert_eq!(login_response.headers()["referrer-policy"], "no-referrer");
        assert_eq!(
            login_response.headers()["strict-transport-security"],
            "max-age=31536000"
        );
        let start = http
            .post(format!("{site}/oauth/start"))
            .header("origin", base)
            .header("cookie", &admin_cookie)
            .form(&[("service", service.key()), ("history", "on")])
            .send()
            .await
            .unwrap();
        assert_eq!(start.status(), 303);
        let location = reqwest::Url::parse(start.headers()["location"].to_str().unwrap()).unwrap();
        let query = location
            .query_pairs()
            .into_owned()
            .collect::<HashMap<_, _>>();
        assert_eq!(query["code_challenge_method"], "S256");
        assert_eq!(
            query["redirect_uri"],
            format!("{base}/oauth/callback/{}", service.key())
        );
        let callback = |cookie: &str| {
            http.get(format!("{site}/oauth/callback/{}", service.key()))
                .query(&[("state", query["state"].as_str()), ("code", "one-time")])
                .header("cookie", cookie)
                .send()
        };
        let unauth = callback("aio_session=wrong").await.unwrap();
        assert_eq!(unauth.status(), 303);
        assert_eq!(unauth.headers()["location"], "/login");
        let done = callback(&admin_cookie).await.unwrap();
        assert_eq!(done.status(), 303);
        let html = http
            .get(format!("{site}/"))
            .header("cookie", &admin_cookie)
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        assert!(!html.contains("access1"));
        assert!(html.contains("manifest.json</code>"));
        assert!(html.contains("aria-label=\"Copiar enlace privado\""));
        assert!(!html.contains("Ver URL"));
        assert!(!html.contains("PRIMEROS PASOS"));
        let nav = html.split_once("</nav>").unwrap().0;
        assert_eq!(nav.matches("href=\"#actividad\"").count(), 1);
        let token = html
            .split("/")
            .find(|part| part.len() == 64)
            .unwrap()
            .to_string();
        let account = app.account(&token).await.unwrap();
        let session = account.tracker.session.as_ref().unwrap();
        let (a, b) = tokio::join!(session.bearer(&http, None), session.bearer(&http, None));
        assert_eq!(a.unwrap(), "access2");
        assert_eq!(b.unwrap(), "access2");
        let log = requests.lock().await;
        assert_eq!(log.len(), 2);
        assert_eq!(
            query["code_challenge"],
            URL_SAFE_NO_PAD.encode(Sha256::digest(log[0]["code_verifier"].as_str().unwrap()))
        );
        assert_eq!(log[1]["refresh_token"], "refresh1");
        drop(log);
        init_app(&app, base, false).await;
        let restored = app.account(&token).await.unwrap();
        assert_eq!(
            restored
                .tracker
                .session
                .as_ref()
                .unwrap()
                .tokens
                .lock()
                .await
                .refresh,
            "refresh2"
        );
        let revoke = http
            .post(format!("{site}/admin"))
            .header("origin", base)
            .header("cookie", &admin_cookie)
            .form(&[("action", "revoke"), ("email", "nobody@example.org")])
            .send()
            .await
            .unwrap();
        assert_eq!(revoke.status(), 404);
    }
}

#[tokio::test]
async fn login_registration_policy_and_csrf() {
    let app = App::new(Connection::open_in_memory().unwrap()).unwrap();
    let base = "https://tracker.example";
    init_app(&app, base, true).await;
    let web = Arc::new(Web {
        app: app.clone(),
        admin: ADMIN_EMAIL.into(),
        mail: None,
        base: base.into(),
        registration: true,
        clients: HashMap::new(),
        pending: Default::default(),
        http: Client::new(),
    });
    let site = listen(routes(web)).await;
    let http = client();
    assert_eq!(
        http.get(format!("{site}/")).send().await.unwrap().status(),
        303
    );
    assert_eq!(
        http.post(format!("{site}/login"))
            .form(&[("email", ADMIN_EMAIL), ("password", ADMIN_PASSWORD)])
            .send()
            .await
            .unwrap()
            .status(),
        403
    );
    assert_eq!(
        login(&http, &site, base, ADMIN_EMAIL, "wrong password")
            .await
            .status(),
        200
    );
    assert_eq!(
        login(&http, &site, &site, ADMIN_EMAIL, ADMIN_PASSWORD)
            .await
            .status(),
        303
    );
    let proxy = http
        .post(format!("{site}/login"))
        .header("origin", "https://public.example.org")
        .header("x-forwarded-proto", "https")
        .header("x-forwarded-host", "public.example.org")
        .form(&[("email", ADMIN_EMAIL), ("password", ADMIN_PASSWORD)])
        .send()
        .await
        .unwrap();
    assert_eq!(proxy.status(), 303);
    let evil = http
        .post(format!("{site}/login"))
        .header("origin", "https://evil.example.org")
        .form(&[("email", ADMIN_EMAIL), ("password", ADMIN_PASSWORD)])
        .send()
        .await
        .unwrap();
    assert_eq!(evil.status(), 403);
    let rewritten_proxy = http
        .post(format!("{site}/login"))
        .header("origin", "https://public.example.org")
        .header("sec-fetch-site", "same-origin")
        .form(&[("email", ADMIN_EMAIL), ("password", ADMIN_PASSWORD)])
        .send()
        .await
        .unwrap();
    assert_eq!(rewritten_proxy.status(), 303);
    let missing = login(&http, &site, base, "nobody@example.org", "wrong password").await;
    assert_eq!(missing.status(), 200);
    assert!(
        missing
            .text()
            .await
            .unwrap()
            .contains("El correo o la contraseña no son correctos.")
    );
    let short = http
        .post(format!("{site}/register"))
        .header("origin", base)
        .form(&[
            ("email", "new@example.org"),
            ("password", "short"),
            ("confirm", "short"),
        ])
        .send()
        .await
        .unwrap();
    assert_eq!(short.status(), 200);
    let created = http
        .post(format!("{site}/register"))
        .header("origin", base)
        .form(&[
            ("email", "New@Example.org"),
            ("password", "another long password"),
            ("confirm", "another long password"),
        ])
        .send()
        .await
        .unwrap();
    assert_eq!(created.status(), 200);
    let row: (String, Option<String>, bool) = app
        .db
        .lock()
        .await
        .query_row(
            "SELECT email,password,verified FROM logins WHERE email='new@example.org'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    assert_eq!(row.0, "new@example.org");
    assert!(!row.2);
    let hash = row.1.unwrap();
    assert!(hash.starts_with("$argon2") && !hash.contains("another long password"));
    let duplicate = http
        .post(format!("{site}/register"))
        .header("origin", base)
        .form(&[
            ("email", "new@example.org"),
            ("password", "yet another long password"),
            ("confirm", "yet another long password"),
        ])
        .send()
        .await
        .unwrap();
    assert_eq!(duplicate.status(), 200);
    assert_eq!(
        duplicate
            .text()
            .await
            .unwrap()
            .matches("contraseña no son correctos")
            .count(),
        0
    );
    let ok = login(
        &http,
        &site,
        base,
        "new@example.org",
        "another long password",
    )
    .await;
    assert_eq!(ok.status(), 303);
    let cookie = cookie_pair(&ok);
    let full_cookie = ok.headers()["set-cookie"].to_str().unwrap();
    assert!(
        full_cookie.contains("HttpOnly")
            && full_cookie.contains("SameSite=Lax")
            && full_cookie.contains("Secure")
    );
    let page = http
        .get(format!("{site}/"))
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(page.contains("Email no verificado"));
    assert!(!page.contains("Verificar email"));
    let forgot = http
        .post(format!("{site}/forgot"))
        .header("origin", base)
        .form(&[("email", "new@example.org")])
        .send()
        .await
        .unwrap();
    assert!(
        forgot
            .text()
            .await
            .unwrap()
            .contains("No hay correo configurado")
    );
    let logout = http
        .post(format!("{site}/logout"))
        .header("origin", base)
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(logout.status(), 303);
    assert_eq!(
        http.get(format!("{site}/"))
            .header("cookie", &cookie)
            .send()
            .await
            .unwrap()
            .status(),
        303
    );
    // Repeated wrong passwords are throttled without revealing account existence.
    let mut last = None;
    for _ in 0..11 {
        last = Some(
            login(&http, &site, base, "new@example.org", "incorrect password")
                .await
                .text()
                .await
                .unwrap(),
        );
    }
    let text = last.unwrap();
    assert!(text.contains("Demasiados intentos"));
}

#[tokio::test]
async fn oauth_provider_error_keeps_safe_detail() {
    let site = listen(Router::new().route(
        "/token",
        post(|| async {
            (
                StatusCode::BAD_REQUEST,
                Json(json!({"error":"invalid_grant","error_description":"redirect_uri mismatch"})),
            )
        }),
    ))
    .await;
    let mut info = ClientInfo::new(
        Trakt,
        "client".into(),
        "https://tracker.example/oauth/callback/trakt".into(),
    );
    info.test_url = Some(format!("{site}/token"));
    let error = info
        .exchange(&Client::new(), Grant::Code("one-time", "verifier"))
        .await
        .err()
        .unwrap();
    assert_eq!(error.status, StatusCode::UNAUTHORIZED);
    assert_eq!(error.detail, "invalid_grant: redirect_uri mismatch");
}

#[tokio::test]
async fn offline_invite_and_revocation_cleanup() {
    let app = App::new(Connection::open_in_memory().unwrap()).unwrap();
    let base = "https://tracker.example";
    init_app(&app, base, false).await;
    let web = Arc::new(Web {
        app: app.clone(),
        admin: ADMIN_EMAIL.into(),
        mail: None,
        base: base.into(),
        registration: false,
        clients: HashMap::new(),
        pending: Default::default(),
        http: Client::new(),
    });
    let site = listen(routes(web)).await;
    let http = client();
    let admin = login(&http, &site, base, ADMIN_EMAIL, ADMIN_PASSWORD).await;
    let admin_cookie = cookie_pair(&admin);
    let invite = http
        .post(format!("{site}/admin"))
        .header("origin", base)
        .header("cookie", &admin_cookie)
        .form(&[("action", "invite"), ("email", "alice@example.org")])
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    let marker = format!("{base}/reset?token=");
    let start = invite.find(&marker).unwrap();
    let url = invite[start..]
        .split('<')
        .next()
        .unwrap()
        .split('"')
        .next()
        .unwrap();
    let token = url.split("token=").nth(1).unwrap();
    let reset = http
        .post(format!("{site}/reset"))
        .header("origin", base)
        .form(&[
            ("token", token),
            ("password", "alice password is long"),
            ("confirm", "alice password is long"),
        ])
        .send()
        .await
        .unwrap();
    assert_eq!(reset.status(), 200);
    let alice = login(
        &http,
        &site,
        base,
        "alice@example.org",
        "alice password is long",
    )
    .await;
    assert_eq!(alice.status(), 303);
    let alice_cookie = cookie_pair(&alice);
    let page = http
        .get(format!("{site}/"))
        .header("cookie", &alice_cookie)
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(page.contains("Email no verificado"));
    let manifest: String = app
        .db
        .lock()
        .await
        .query_row(
            "SELECT manifest FROM users JOIN logins USING(access) WHERE email='alice@example.org'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    let tracker = Remote::new(Config {
        service: Mdblist,
        client_id: String::new(),
        token: "fake".into(),
        features: Features {
            history: true,
            progress: true,
            favourites: true,
            ratings: true,
        },
    })
    .unwrap();
    app.install(&manifest, tracker).await;
    assert!(app.account(&manifest).await.is_ok());
    let revoke = http
        .post(format!("{site}/admin"))
        .header("origin", base)
        .header("cookie", &admin_cookie)
        .form(&[("action", "revoke"), ("email", "alice@example.org")])
        .send()
        .await
        .unwrap();
    assert_eq!(revoke.status(), 200);
    assert_eq!(
        app.account(&manifest).await.err(),
        Some(StatusCode::NOT_FOUND)
    );
    assert_eq!(
        login(
            &http,
            &site,
            base,
            "alice@example.org",
            "alice password is long"
        )
        .await
        .status(),
        200
    );
    assert_eq!(
        http.get(format!("{site}/"))
            .header("cookie", &alice_cookie)
            .send()
            .await
            .unwrap()
            .status(),
        303
    );
    let db = app.db.lock().await;
    assert_eq!(
        db.query_row(
            "SELECT count(*) FROM logins WHERE email='alice@example.org'",
            [],
            |r| r.get::<_, i64>(0)
        )
        .unwrap(),
        0
    );
    assert_eq!(
        db.query_row(
            "SELECT count(*) FROM sessions WHERE access NOT IN (SELECT access FROM logins)",
            [],
            |r| r.get::<_, i64>(0)
        )
        .unwrap(),
        0
    );
}

#[tokio::test]
async fn smtp_signup_verify_reset_and_invite() {
    let app = App::new(Connection::open_in_memory().unwrap()).unwrap();
    let (port, messages) = smtp_stub().await;
    let base = "https://tracker.example";
    init_app(&app, base, true).await;
    let web = Arc::new(Web {
        app: app.clone(),
        admin: ADMIN_EMAIL.into(),
        mail: Some(Arc::new(mail::Mailer::local(port))),
        base: base.into(),
        registration: true,
        clients: HashMap::new(),
        pending: Default::default(),
        http: Client::new(),
    });
    let site = listen(routes(web.clone())).await;
    let http = client();
    let signup = http
        .post(format!("{site}/register"))
        .header("origin", base)
        .form(&[("email", "mail@example.org")])
        .send()
        .await
        .unwrap();
    assert_eq!(signup.status(), 200);
    let url = wait_link(&messages, base, "/reset?token=").await;
    let token = url.split("token=").nth(1).unwrap();
    let local_url = format!("{site}/reset?token={token}");
    let form = http
        .get(&local_url)
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(form.contains("Nueva contraseña"));
    let reset = http
        .post(format!("{site}/reset"))
        .header("origin", base)
        .form(&[
            ("token", token),
            ("password", "new password is long"),
            ("confirm", "new password is long"),
        ])
        .send()
        .await
        .unwrap();
    assert_eq!(reset.status(), 200);
    assert!(
        http.get(&local_url)
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap()
            .contains("no es válido")
    );
    let ok = login(
        &http,
        &site,
        base,
        "mail@example.org",
        "new password is long",
    )
    .await;
    assert_eq!(ok.status(), 303);
    let cookie = cookie_pair(&ok);
    let page = http
        .get(format!("{site}/"))
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(page.contains("Email verificado"));
    app.db
        .lock()
        .await
        .execute("DELETE FROM attempts", [])
        .unwrap();
    let forgot = http
        .post(format!("{site}/forgot"))
        .header("origin", base)
        .form(&[("email", "mail@example.org")])
        .send()
        .await
        .unwrap();
    assert_eq!(forgot.status(), 200);
    // Wait for the reset email and use it to replace the password.
    let reset_url = wait_link(&messages, base, "/reset?token=").await;
    assert_ne!(reset_url, url);
    let reset_token = reset_url.split("token=").nth(1).unwrap();
    let changed = http
        .post(format!("{site}/reset"))
        .header("origin", base)
        .form(&[
            ("token", reset_token),
            ("password", "changed password is long"),
            ("confirm", "changed password is long"),
        ])
        .send()
        .await
        .unwrap();
    assert_eq!(changed.status(), 200);
    assert_eq!(
        login(
            &http,
            &site,
            base,
            "mail@example.org",
            "new password is long"
        )
        .await
        .status(),
        200
    );
    assert_eq!(
        http.get(format!("{site}/"))
            .header("cookie", &cookie)
            .send()
            .await
            .unwrap()
            .status(),
        303
    );
    assert_eq!(
        login(
            &http,
            &site,
            base,
            "mail@example.org",
            "changed password is long"
        )
        .await
        .status(),
        303
    );
    // Admin can invite a new user; the emailed link sets a password and verifies it.
    let admin = login(&http, &site, base, ADMIN_EMAIL, ADMIN_PASSWORD).await;
    let admin_cookie = cookie_pair(&admin);
    app.db
        .lock()
        .await
        .execute("DELETE FROM attempts", [])
        .unwrap();
    let invite = http
        .post(format!("{site}/admin"))
        .header("origin", base)
        .header("cookie", &admin_cookie)
        .form(&[("action", "invite"), ("email", "invitee@example.org")])
        .send()
        .await
        .unwrap();
    assert_eq!(invite.status(), 200);
    let invite_url = wait_link(&messages, base, "/reset?token=").await;
    let invite_token = invite_url.split("token=").nth(1).unwrap();
    let accepted = http
        .post(format!("{site}/reset"))
        .header("origin", base)
        .form(&[
            ("token", invite_token),
            ("password", "invited password is long"),
            ("confirm", "invited password is long"),
        ])
        .send()
        .await
        .unwrap();
    assert_eq!(accepted.status(), 200);
    let invited = login(
        &http,
        &site,
        base,
        "invitee@example.org",
        "invited password is long",
    )
    .await;
    assert_eq!(invited.status(), 303);
    let invited_cookie = cookie_pair(&invited);
    let invited_page = http
        .get(format!("{site}/"))
        .header("cookie", &invited_cookie)
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(invited_page.contains("Email verificado"));
    // Non-admin cannot manage users.
    let denied = http
        .post(format!("{site}/admin"))
        .header("origin", base)
        .header("cookie", &invited_cookie)
        .form(&[("action", "revoke"), ("email", "mail@example.org")])
        .send()
        .await
        .unwrap();
    assert_eq!(denied.status(), 403);
}

#[tokio::test]
async fn unverified_user_can_verify_once_smtp_is_configured() {
    let app = App::new(Connection::open_in_memory().unwrap()).unwrap();
    let base = "https://tracker.example";
    init_app(&app, base, true).await;
    let no_mail = Arc::new(Web {
        app: app.clone(),
        admin: ADMIN_EMAIL.into(),
        mail: None,
        base: base.into(),
        registration: true,
        clients: HashMap::new(),
        pending: Default::default(),
        http: Client::new(),
    });
    let site = listen(routes(no_mail)).await;
    let http = client();
    let register = http
        .post(format!("{site}/register"))
        .header("origin", base)
        .form(&[
            ("email", "pending@example.org"),
            ("password", "pending password is long"),
            ("confirm", "pending password is long"),
        ])
        .send()
        .await
        .unwrap();
    assert_eq!(register.status(), 200);
    let ok = login(
        &http,
        &site,
        base,
        "pending@example.org",
        "pending password is long",
    )
    .await;
    let cookie = cookie_pair(&ok);
    let page = http
        .get(format!("{site}/"))
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(page.contains("Email no verificado") && !page.contains("Verificar email"));
    let (port, messages) = smtp_stub().await;
    let with_mail = Arc::new(Web {
        app: app.clone(),
        admin: ADMIN_EMAIL.into(),
        mail: Some(Arc::new(mail::Mailer::local(port))),
        base: base.into(),
        registration: true,
        clients: HashMap::new(),
        pending: Default::default(),
        http: Client::new(),
    });
    let site = listen(routes(with_mail)).await;
    let page = http
        .get(format!("{site}/"))
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(page.contains("Email no verificado") && page.contains("Verificar email"));
    let verify = http
        .post(format!("{site}/verify"))
        .header("origin", base)
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(verify.status(), 200);
    let verify_url = wait_link(&messages, base, "/reset?token=").await;
    let token = verify_url.split("token=").nth(1).unwrap();
    let local_verify = format!("{site}/reset?token={token}");
    let form = http
        .get(&local_verify)
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(form.contains("Verificar mi correo"));
    let done = http
        .post(format!("{site}/reset"))
        .header("origin", base)
        .header("cookie", &cookie)
        .form(&[("token", token)])
        .send()
        .await
        .unwrap();
    assert_eq!(done.status(), 303);
    let page = http
        .get(format!("{site}/"))
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(page.contains("Email verificado") && !page.contains("Verificar email"));
    assert_eq!(
        http.post(format!("{site}/reset"))
            .header("origin", base)
            .header("cookie", &cookie)
            .form(&[("token", token)])
            .send()
            .await
            .unwrap()
            .status(),
        200
    );
}

#[tokio::test]
async fn headless_retries_once_on_401_and_persists_rotation() {
    let calls = Arc::new(AtomicUsize::new(0));
    let count = calls.clone();
    let base = listen(
        Router::new()
            .route(
                "/oauth",
                post(|Json(body): Json<Value>| async move {
                    assert_eq!(body["refresh_token"], "r1");
                    Json(json!({"access_token":"fresh","refresh_token":"r2","expires_in":3600}))
                }),
            )
            .route(
                "/sync/last_activities",
                get(|| async { Json(json!({"all":"v1"})) }),
            )
            .route(
                "/sync/playback",
                get(move |headers: HeaderMap| {
                    let count = count.clone();
                    async move {
                        count.fetch_add(1, Ordering::SeqCst);
                        if headers["authorization"] == "Bearer fresh" {
                            Ok(Json(json!([])))
                        } else {
                            Err(StatusCode::UNAUTHORIZED)
                        }
                    }
                }),
            ),
    )
    .await;
    let app = App::new(Connection::open_in_memory().unwrap()).unwrap();
    let cfg = Config {
        service: Trakt,
        client_id: "test".into(),
        token: "old".into(),
        features: Features {
            history: false,
            progress: true,
            favourites: false,
            ratings: false,
        },
    };
    app.install_refreshable(
        "manifest",
        cfg.clone(),
        "r1".into(),
        "https://site/cb".into(),
    )
    .await
    .unwrap();
    {
        let mut accounts = app.accounts.write().await;
        let r = &mut Arc::get_mut(accounts.get_mut(&digest("manifest")).unwrap())
            .unwrap()
            .tracker;
        r.test_origin(&base);
        r.session.as_mut().unwrap().info.test_url = Some(format!("{base}/oauth"));
    }
    app.account("manifest")
        .await
        .unwrap()
        .tracker
        .read()
        .await
        .unwrap();
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    app.install_refreshable("manifest", cfg, "r1".into(), "https://site/cb".into())
        .await
        .unwrap();
    let account = app.account("manifest").await.unwrap();
    let tokens = account
        .tracker
        .session
        .as_ref()
        .unwrap()
        .tokens
        .lock()
        .await;
    assert_eq!(tokens.refresh, "r2");
    assert_eq!(tokens.access, "fresh");
}

#[tokio::test]
async fn oauth_rejection_and_cancellation_leave_the_account_unmodified() {
    let app = App::new(Connection::open_in_memory().unwrap()).unwrap();
    let base = "https://tracker.example";
    init_app(&app, base, false).await;
    let exchange =
        listen(Router::new().route("/token", post(|| async { StatusCode::SERVICE_UNAVAILABLE })))
            .await;
    let mut info = ClientInfo::new(Trakt, "test".into(), format!("{base}/oauth/callback/trakt"));
    info.test_url = Some(format!("{exchange}/token"));
    let web = Arc::new(Web {
        app: app.clone(),
        admin: ADMIN_EMAIL.into(),
        mail: None,
        base: base.into(),
        registration: false,
        clients: HashMap::from([("trakt".into(), info)]),
        pending: Default::default(),
        http: Client::new(),
    });
    let site = listen(routes(web.clone())).await;
    let http = client();
    let cookie = cookie_pair(&login(&http, &site, base, ADMIN_EMAIL, ADMIN_PASSWORD).await);
    let submit = |path: &str, form: &[(&str, &str)]| {
        http.post(format!("{site}/{path}"))
            .header("origin", base)
            .header("cookie", &cookie)
            .form(form)
            .send()
    };
    for (service, history) in [("trakt", "off"), ("other", "on")] {
        assert_eq!(
            submit("oauth/start", &[("service", service), ("history", history)])
                .await
                .unwrap()
                .status(),
            200
        );
        assert!(web.pending.lock().await.is_empty());
    }
    for code in ["", "rejected"] {
        let start = submit("oauth/start", &[("service", "trakt"), ("history", "on")])
            .await
            .unwrap();
        assert_eq!(start.status(), 303);
        let location = reqwest::Url::parse(start.headers()["location"].to_str().unwrap()).unwrap();
        let state = location
            .query_pairs()
            .find(|(k, _)| k == "state")
            .unwrap()
            .1
            .into_owned();
        let callback = || {
            http.get(format!("{site}/oauth/callback/trakt"))
                .query(&[("state", state.as_str()), ("code", code)])
        };
        assert_eq!(callback().send().await.unwrap().status(), 303);
        let result = callback()
            .header("cookie", &cookie)
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        assert!(result.contains(if code.is_empty() {
            "Autorización cancelada"
        } else {
            "No se pudo completar"
        }));
        assert!(web.pending.lock().await.is_empty());
        assert!(
            callback()
                .header("cookie", &cookie)
                .send()
                .await
                .unwrap()
                .text()
                .await
                .unwrap()
                .contains("ha caducado")
        );
    }
    let email = submit("notifications", &[("email_enabled", "on")])
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(email.contains("SMTP no está configurado"));
    let db = app.db.lock().await;
    assert_eq!(
        db.query_row("SELECT COUNT(*) FROM connections", [], |row| row
            .get::<_, usize>(0))
            .unwrap(),
        0
    );
    assert_eq!(
        db.query_row("SELECT COUNT(*) FROM alerts", [], |row| row
            .get::<_, usize>(0))
            .unwrap(),
        0
    );
}

#[tokio::test]
async fn web_boot_rejects_non_local_plaintext_and_malformed_public_urls() {
    for base in [
        "ftp://invalid.example",
        "https://tracker.example/path",
        "https://user@tracker.example",
        "http://tracker.example",
    ] {
        let app = App::new(Connection::open_in_memory().unwrap()).unwrap();
        assert!(
            router(
                app,
                ADMIN_EMAIL.into(),
                ADMIN_PASSWORD.into(),
                base.into(),
                false
            )
            .await
            .is_err()
        );
    }
}

#[tokio::test]
async fn token_exchange_sends_a_user_agent() {
    let seen = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
    let capture = seen.clone();
    let endpoint = axum::routing::post(move |headers: axum::http::HeaderMap| {
        let capture = capture.clone();
        async move {
            *capture.lock().unwrap() = headers
                .get("user-agent")
                .and_then(|v| v.to_str().ok())
                .unwrap_or_default()
                .to_string();
            Json(json!({
                "access_token": "access",
                "refresh_token": "refresh",
                "expires_in": 3600
            }))
        }
    });
    let exchange = listen(Router::new().route("/token", endpoint)).await;
    let mut info = ClientInfo::new(
        Trakt,
        "client".into(),
        "https://tracker.example/oauth/callback/trakt".into(),
    );
    info.test_url = Some(format!("{exchange}/token"));
    if let Err(error) = info
        .exchange(&Client::new(), Grant::Code("code", "verifier"))
        .await
    {
        panic!("token exchange failed: {} ({})", error.detail, error.status);
    }
    let ua = seen.lock().unwrap().clone();
    assert!(!ua.is_empty(), "the token exchange must send a User-Agent");
}

#[tokio::test]
async fn connect_multiple_trackers_and_select_active() {
    let app = App::new(Connection::open_in_memory().unwrap()).unwrap();
    let base = "https://tracker.example";
    init_app(&app, base, false).await;
    let exchange = listen(Router::new().route(
        "/token",
        post(|| async {
            Json(json!({"access_token":"access","refresh_token":"refresh","expires_in":3600}))
        }),
    ))
    .await;
    let mut clients = HashMap::new();
    for service in [Trakt, Wetrakr] {
        let mut info = ClientInfo::new(
            service,
            "client".into(),
            format!("{base}/oauth/callback/{}", service.key()),
        );
        info.test_url = Some(format!("{exchange}/token"));
        clients.insert(service.key().to_string(), info);
    }
    let web = Arc::new(Web {
        app: app.clone(),
        admin: ADMIN_EMAIL.into(),
        mail: None,
        base: base.into(),
        registration: false,
        clients,
        pending: Default::default(),
        http: Client::new(),
    });
    let site = listen(routes(web)).await;
    let http = client();
    let login_response = login(&http, &site, base, ADMIN_EMAIL, ADMIN_PASSWORD).await;
    assert_eq!(login_response.status(), 303);
    let cookie = cookie_pair(&login_response);
    let manifest: String = app
        .db
        .lock()
        .await
        .query_row(
            "SELECT manifest FROM users JOIN logins USING(access) WHERE email=?",
            [ADMIN_EMAIL],
            |r| r.get(0),
        )
        .unwrap();
    // Only the first link activates a tracker. Neither linking nor renewing
    // another provider should change the selection before an explicit /select.
    for service in ["wetrakr", "wetrakr", "trakt", "trakt"] {
        let start = http
            .post(format!("{site}/oauth/start"))
            .header("origin", base)
            .header("cookie", &cookie)
            .form(&[("service", service), ("history", "on")])
            .send()
            .await
            .unwrap();
        assert_eq!(start.status(), 303);
        let location = reqwest::Url::parse(start.headers()["location"].to_str().unwrap()).unwrap();
        let state = location
            .query_pairs()
            .into_owned()
            .find_map(|(k, v)| (k == "state").then_some(v))
            .unwrap();
        let callback = http
            .get(format!("{site}/oauth/callback/{service}"))
            .query(&[("state", state.as_str()), ("code", "one-time")])
            .header("cookie", &cookie)
            .send()
            .await
            .unwrap();
        assert_eq!(callback.status(), 303);
        let account = app.account(&manifest).await.unwrap();
        assert_eq!(account.tracker.name(), "wetrakr");
        let db = app.db.lock().await;
        let (active, binding): (String, String) = db.query_row(
            "SELECT service, binding FROM active_trackers JOIN connections USING(access,service)",
            [], |r| Ok((r.get(0)?, r.get(1)?)),
        ).unwrap();
        assert_eq!(active, "wetrakr");
        assert_eq!(account.tracker.session.as_ref().unwrap().binding, binding);
    }
    assert_eq!(
        app.db
            .lock()
            .await
            .query_row("SELECT COUNT(*) FROM connections", [], |r| r
                .get::<_, i64>(0))
            .unwrap(),
        2
    );
    let select = http
        .post(format!("{site}/select"))
        .header("origin", base)
        .header("cookie", &cookie)
        .form(&[("service", "trakt")])
        .send()
        .await
        .unwrap();
    assert_eq!(select.status(), 200);
    let review = select.text().await.unwrap();
    assert!(review.contains("Confirmar cambio de principal"));
    assert_eq!(
        app.account(&manifest).await.unwrap().tracker.name(),
        "wetrakr"
    );
    let nonce = review
        .split_once("name=\"nonce\" value=\"")
        .unwrap()
        .1
        .split('"')
        .next()
        .unwrap();
    let select = http
        .post(format!("{site}/select"))
        .header("origin", base)
        .header("cookie", &cookie)
        .form(&[("service", "trakt"), ("nonce", nonce)])
        .send()
        .await
        .unwrap();
    assert_eq!(select.status(), 303);
    let select = http
        .get(&site)
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(
        app.account(&manifest).await.unwrap().tracker.name(),
        "trakt"
    );
    let csp = select.headers()["content-security-policy"]
        .to_str()
        .unwrap()
        .to_owned();
    let html = select.text().await.unwrap();
    let script = html
        .split_once("<script>")
        .unwrap()
        .1
        .split_once("</script>")
        .unwrap()
        .0;
    let hash = base64::engine::general_purpose::STANDARD.encode(Sha256::digest(script));
    assert!(csp.contains(&format!("'sha256-{hash}'")));
    assert!(!html.contains("type=\"checkbox\""));
    assert!(html.contains("/icons/trakt.png"));

    let save = |service, history| {
        http.post(format!("{site}/sync"))
            .header("origin", base)
            .header("cookie", &cookie)
            .form(&[
                ("service", service),
                ("history", history),
                ("ratings", "off"),
            ])
            .send()
    };
    assert_eq!(save("wetrakr", "on").await.unwrap().status(), 409);
    assert!(
        save("trakt", "off")
            .await
            .unwrap()
            .text()
            .await
            .unwrap()
            .contains("Selecciona al menos una opción")
    );
    assert!(
        save("trakt", "on")
            .await
            .unwrap()
            .text()
            .await
            .unwrap()
            .contains("Sincronización guardada.")
    );
    let features = app.account(&manifest).await.unwrap().tracker.features();
    assert!(features.history && !features.ratings && !features.progress && !features.favourites);
    let db = app.db.lock().await;
    let persisted: String = db
        .query_row(
            "SELECT config FROM connections WHERE service='trakt'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    let cfg: Config = serde_json::from_str(&persisted).unwrap();
    assert!(cfg.features.history && !cfg.features.ratings);
    assert_eq!(
        db.query_row("SELECT service FROM active_trackers", [], |r| r
            .get::<_, String>(0))
            .unwrap(),
        "trakt"
    );
    assert_eq!(
        db.query_row("SELECT COUNT(*) FROM oauth", [], |r| r.get::<_, i64>(0))
            .unwrap(),
        2
    );
    drop(db);
    let unlink = |service, confirm| {
        http.post(format!("{site}/unlink"))
            .header("origin", base)
            .header("cookie", &cookie)
            .form(&[("service", service), ("confirm", confirm)])
            .send()
    };
    let blocked = unlink("trakt", "last").await.unwrap();
    assert!(blocked.text().await.unwrap().contains("Usar"));
    assert_eq!(
        app.account(&manifest).await.unwrap().tracker.name(),
        "trakt"
    );
    assert_eq!(unlink("wetrakr", "inactive").await.unwrap().status(), 200);
    assert_eq!(
        app.account(&manifest).await.unwrap().tracker.name(),
        "trakt"
    );
    assert_eq!(
        app.db
            .lock()
            .await
            .query_row("SELECT count(*) FROM oauth", [], |r| r.get::<_, usize>(0))
            .unwrap(),
        1
    );
    // Stale confirmations must not turn into removal of the last active service.
    assert_eq!(unlink("trakt", "inactive").await.unwrap().status(), 409);
    assert_eq!(unlink("trakt", "last").await.unwrap().status(), 200);
    assert!(app.account(&manifest).await.is_err());
    let db = app.db.lock().await;
    for table in ["oauth", "active_trackers", "connections"] {
        assert_eq!(
            db.query_row(&format!("SELECT count(*) FROM {table}"), [], |r| r
                .get::<_, usize>(0))
                .unwrap(),
            0
        );
    }
}

#[tokio::test]
async fn one_damaged_connection_does_not_prevent_other_accounts_from_starting() {
    let app = App::new(Connection::open_in_memory().unwrap()).unwrap();
    {
        let db = app.db.lock().await;
        for key in ["healthy", "bad-config", "bad-credentials"] {
            let config = json!({"service":"trakt","client_id":"test","token":key,
                "features":{"history":true,"progress":true,"favourites":true,"ratings":true}});
            let tokens = json!({"access":"access","refresh":"refresh","expires":9999999999u64});
            db.execute(
                "INSERT INTO users(name,access,manifest) VALUES(?1,?1,?1)",
                [key],
            )
            .unwrap();
            db.execute(
                "INSERT INTO connections VALUES(?1,'trakt',?2,?1)",
                params![
                    key,
                    if key == "bad-config" {
                        "{".into()
                    } else {
                        config.to_string()
                    }
                ],
            )
            .unwrap();
            db.execute(
                "INSERT INTO oauth VALUES(?1,?2,?1)",
                params![
                    key,
                    if key == "bad-credentials" {
                        "{".into()
                    } else {
                        tokens.to_string()
                    }
                ],
            )
            .unwrap();
            db.execute("INSERT INTO active_trackers VALUES(?,'trakt')", [key])
                .unwrap();
        }
    }
    init_app(&app, "https://tracker.example", false).await;
    assert!(app.account("healthy").await.is_ok());
    assert!(app.account("bad-config").await.is_err());
    assert!(app.account("bad-credentials").await.is_err());
    assert_eq!(
        app.db
            .lock()
            .await
            .query_row("SELECT COUNT(*) FROM connections", [], |row| row
                .get::<_, usize>(0))
            .unwrap(),
        3
    );
}

#[test]
fn proxy_headers_preserve_origin_and_cookie_policy() {
    use axum::{body::Body, http::Request};
    let base = "https://tracker.example";
    let mut request = Request::post("/login")
        .header(
            "forwarded",
            r#"for=127.0.0.1;host="local.example";proto="https", host=ignored"#,
        )
        .header("origin", "https://local.example")
        .body(Body::empty())
        .unwrap();
    assert!(request_secure(request.headers(), base));
    assert!(same_origin(&request, base));
    for origin in [
        "null",
        "ftp://local.example",
        "https://user@local.example",
        "https://local.example/path",
        "https://local.example?x=3",
        "https://local.example#fragment",
        "http://local.example",
    ] {
        request
            .headers_mut()
            .insert("origin", origin.parse().unwrap());
        assert!(!same_origin(&request, base), "{origin}");
    }
    request.headers_mut().remove("forwarded");
    assert!(!same_origin(&request, base));
    for host in ["localhost:8080", "127.0.0.1:8080", "[::1]:8080"] {
        let mut headers = HeaderMap::new();
        headers.insert("host", host.parse().unwrap());
        assert!(!request_secure(&headers, base), "{host}");
    }
    assert!(request_secure(&HeaderMap::new(), base));
}

#[tokio::test]
async fn legacy_single_tracker_migrates_to_connections() {
    let db = Connection::open_in_memory().unwrap();
    db.execute_batch(
        "CREATE TABLE users(name TEXT PRIMARY KEY,access TEXT UNIQUE NOT NULL,manifest TEXT UNIQUE NOT NULL,config TEXT);
        CREATE TABLE oauth(binding TEXT PRIMARY KEY,tokens TEXT NOT NULL,owner TEXT UNIQUE NOT NULL);
        CREATE TRIGGER remove_oauth AFTER DELETE ON users BEGIN DELETE FROM oauth WHERE owner=old.access; END;",
    )
    .unwrap();
    let cfg = json!({
        "service":"mdblist","client_id":"client","token":"binding",
        "features":{"history":true,"progress":true,"favourites":true,"ratings":true}
    });
    let tokens = json!({"access":"access","refresh":"refresh","expires":9999999999u64});
    db.execute(
        "INSERT INTO users VALUES('legacy','access','legacy-manifest',?)",
        [cfg.to_string()],
    )
    .unwrap();
    db.execute(
        "INSERT INTO oauth VALUES('binding',?,'access')",
        [tokens.to_string()],
    )
    .unwrap();
    let app = App::new(db).unwrap();
    init_app(&app, "https://tracker.example", false).await;
    assert_eq!(
        app.account("legacy-manifest").await.unwrap().tracker.name(),
        "mdblist"
    );
    let db = app.db.lock().await;
    assert_eq!(
        db.query_row(
            "SELECT service FROM active_trackers WHERE access='access'",
            [],
            |r| r.get::<_, String>(0)
        )
        .unwrap(),
        "mdblist"
    );
    assert_eq!(
        db.query_row(
            "SELECT COUNT(*) FROM connections WHERE access='access'",
            [],
            |r| r.get::<_, i64>(0)
        )
        .unwrap(),
        1
    );
    assert!(
        db.query_row("SELECT config FROM users WHERE access='access'", [], |r| {
            r.get::<_, Option<String>>(0)
        })
        .unwrap()
        .is_none()
    );
}

#[tokio::test]
async fn notification_validation_preserves_existing_settings_without_forwarding_tokens() {
    let app = App::new(Connection::open_in_memory().unwrap()).unwrap();
    let base = "https://tracker.example";
    let site = listen(
        router(
            app.clone(),
            ADMIN_EMAIL.into(),
            ADMIN_PASSWORD.into(),
            base.into(),
            false,
        )
        .await
        .unwrap(),
    )
    .await;
    let manifest: String = app
        .db
        .lock()
        .await
        .query_row("SELECT manifest FROM users", [], |r| r.get(0))
        .unwrap();
    let http = client();
    let cookie = cookie_pair(&login(&http, &site, base, ADMIN_EMAIL, ADMIN_PASSWORD).await);
    let submit = |form: &[(&str, &str)]| {
        http.post(format!("{site}/notifications"))
            .header("origin", base)
            .header("cookie", &cookie)
            .form(form)
            .send()
    };
    let empty = submit(&[("action", "test")])
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(empty.contains("Activa al menos un canal"));
    submit(&[
        ("ntfy_enabled", "on"),
        ("ntfy_topic", "topic"),
        ("ntfy_token", "local-test-token"),
    ])
    .await
    .unwrap();
    for invalid in [
        [("ntfy_enabled", "on"), ("ntfy_topic", "not/a/topic")],
        [("ntfy_enabled", "on"), ("ntfy_url", "not a URL")],
        [("webhook_enabled", "on"), ("webhook_url", "file:///tmp")],
    ] {
        let response = submit(&invalid).await.unwrap().text().await.unwrap();
        assert!(response.contains("No se guardaron"));
        assert!(!response.contains("local-test-token"));
    }
    let stored = app.alert_settings(&manifest).await.unwrap().unwrap();
    assert_eq!(stored.ntfy_url, "https://ntfy.sh");
    assert_eq!(stored.ntfy_token, "local-test-token");
    submit(&[
        ("ntfy_enabled", "on"),
        ("ntfy_url", "https://other.example/topic"),
    ])
    .await
    .unwrap();
    assert!(
        app.alert_settings(&manifest)
            .await
            .unwrap()
            .unwrap()
            .ntfy_token
            .is_empty()
    );
}

#[tokio::test]
async fn email_change_without_smtp_is_immediate_and_unique() {
    let app = App::new(Connection::open_in_memory().unwrap()).unwrap();
    let base = "https://tracker.example";
    init_app(&app, base, false).await;
    let web = Arc::new(Web {
        app: app.clone(),
        admin: ADMIN_EMAIL.into(),
        mail: None,
        base: base.into(),
        registration: false,
        clients: HashMap::new(),
        pending: Default::default(),
        http: Client::new(),
    });
    let site = listen(routes(web)).await;
    let http = client();
    let old_email = "direct@example.org";
    let password = "a sufficiently long password";
    let hash = auth::password(password.into(), None).await.unwrap();
    {
        let db = app.db.lock().await;
        db.execute(
            "INSERT INTO users VALUES(?, 'direct-access', 'direct-manifest', NULL)",
            [old_email],
        )
        .unwrap();
        db.execute(
            "INSERT INTO logins(access,email,password,verified) VALUES('direct-access',?,?,1)",
            params![old_email, hash],
        )
        .unwrap();
    }
    let cookie = cookie_pair(&login(&http, &site, base, old_email, password).await);
    let post = |email: &'static str| {
        let cookie = cookie.clone();
        let http = http.clone();
        let site = site.clone();
        async move {
            http.post(format!("{site}/account"))
                .header("origin", base)
                .header("cookie", cookie)
                .form(&[("action", "email"), ("current", password), ("email", email)])
                .send()
                .await
                .unwrap()
                .text()
                .await
                .unwrap()
        }
    };
    assert!(
        post(ADMIN_EMAIL)
            .await
            .contains("Ese correo no está disponible.")
    );
    let changed = post("direct-new@example.org").await;
    assert!(changed.contains("Correo actualizado"));
    assert!(changed.contains("Email no verificado"));
    assert_eq!(
        login(&http, &site, base, old_email, password)
            .await
            .status(),
        200
    );
    let new_cookie =
        cookie_pair(&login(&http, &site, base, "direct-new@example.org", password).await);
    assert_eq!(
        http.get(format!("{site}/"))
            .header("cookie", new_cookie)
            .send()
            .await
            .unwrap()
            .status(),
        200
    );
    let db = app.db.lock().await;
    let (email, verified): (String, bool) = db
        .query_row(
            "SELECT email,verified FROM logins WHERE access='direct-access'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(email, "direct-new@example.org");
    assert!(!verified);
}

#[tokio::test]
async fn account_password_email_change_and_self_delete() {
    let app = App::new(Connection::open_in_memory().unwrap()).unwrap();
    let base = "https://tracker.example";
    init_app(&app, base, false).await;
    let (smtp_port, messages) = smtp_stub().await;
    let mailer = Arc::new(mail::Mailer::local(smtp_port));
    let web = Arc::new(Web {
        app: app.clone(),
        admin: ADMIN_EMAIL.into(),
        mail: Some(mailer),
        base: base.into(),
        registration: false,
        clients: HashMap::new(),
        pending: Default::default(),
        http: Client::new(),
    });
    let site = listen(routes(web)).await;
    let http = client();
    let old_email = "user@example.org";
    let new_email = "new@example.org";
    let old_password = "a sufficiently long password";
    let new_password = "another sufficiently long password";
    let hash = auth::password(old_password.into(), None).await.unwrap();
    let (access, manifest): (String, String) = {
        let db = app.db.lock().await;
        let access = "user-access";
        let manifest = "user-manifest";
        db.execute(
            "INSERT INTO users(name,access,manifest) VALUES(?,?,?)",
            params![old_email, access, manifest],
        )
        .unwrap();
        db.execute(
            "INSERT INTO logins(access,email,password,verified) VALUES(?,?,?,1)",
            params![access, old_email, hash],
        )
        .unwrap();
        (access.into(), manifest.into())
    };
    let cookie = cookie_pair(&login(&http, &site, base, old_email, old_password).await);
    let post_account = |form: Vec<(&'static str, String)>| {
        let cookie = cookie.clone();
        let http = http.clone();
        let site = site.clone();
        async move {
            http.post(format!("{site}/account"))
                .header("origin", base)
                .header("cookie", cookie)
                .form(&form)
                .send()
                .await
                .unwrap()
        }
    };
    let wrong = post_account(vec![
        ("action", "email".into()),
        ("current", "wrong password".into()),
        ("email", new_email.into()),
    ])
    .await
    .text()
    .await
    .unwrap();
    assert!(wrong.contains("La contraseña actual no es correcta."));

    let pending = post_account(vec![
        ("action", "email".into()),
        ("current", old_password.into()),
        ("email", new_email.into()),
    ])
    .await
    .text()
    .await
    .unwrap();
    assert!(pending.contains("Introduce el código enviado"));
    assert!(pending.contains("Pendiente de confirmar"));
    assert!(pending.contains(new_email));
    let code = {
        let mut mails = messages.lock().await;
        let body = decode_qp(&mails.pop().expect("confirmation mail"));
        let marker = "AIOTracker: ";
        let start = body.rfind(marker).expect("code in mail") + marker.len();
        body[start..].split_whitespace().next().unwrap().to_owned()
    };
    let bad_code = post_account(vec![
        ("action", "confirm".into()),
        ("code", "wrong-code".into()),
    ])
    .await
    .text()
    .await
    .unwrap();
    assert!(bad_code.contains("Código incorrecto"));
    let confirmed = post_account(vec![("action", "confirm".into()), ("code", code)])
        .await
        .text()
        .await
        .unwrap();
    assert!(confirmed.contains("Correo actualizado"));
    {
        let db = app.db.lock().await;
        let (email, verified): (String, bool) = db
            .query_row(
                "SELECT email,verified FROM logins WHERE access=?",
                [&access],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(email, new_email);
        assert!(verified);
    }
    assert_eq!(
        login(&http, &site, base, old_email, old_password)
            .await
            .status(),
        200
    );
    let new_cookie = cookie_pair(&login(&http, &site, base, new_email, old_password).await);
    let mismatch = http
        .post(format!("{site}/account"))
        .header("origin", base)
        .header("cookie", &new_cookie)
        .form(&[
            ("action", "password"),
            ("current", old_password),
            ("password", new_password),
            ("confirm", "different password value"),
        ])
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(mismatch.contains("Elige una contraseña"));
    let changed = http
        .post(format!("{site}/account"))
        .header("origin", base)
        .header("cookie", &new_cookie)
        .form(&[
            ("action", "password"),
            ("current", old_password),
            ("password", new_password),
            ("confirm", new_password),
        ])
        .send()
        .await
        .unwrap();
    assert_eq!(changed.status(), 303);
    assert_eq!(
        login(&http, &site, base, new_email, old_password)
            .await
            .status(),
        200
    );
    let final_cookie = cookie_pair(&login(&http, &site, base, new_email, new_password).await);
    assert_eq!(
        http.get(format!("{site}/"))
            .header("cookie", &cookie)
            .send()
            .await
            .unwrap()
            .status(),
        303
    );
    // The administrator account cannot change its configured email or self-delete.
    let admin_cookie = cookie_pair(&login(&http, &site, base, ADMIN_EMAIL, ADMIN_PASSWORD).await);
    for action in [
        vec![
            ("action", "email".to_string()),
            ("current", ADMIN_PASSWORD.to_string()),
            ("email", "other@example.org".to_string()),
        ],
        vec![
            ("action", "delete".to_string()),
            ("current", ADMIN_PASSWORD.to_string()),
        ],
    ] {
        let response = http
            .post(format!("{site}/account"))
            .header("origin", base)
            .header("cookie", &admin_cookie)
            .form(&action)
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        assert!(response.contains("se gestionan en el servidor"));
    }
    // Link data and a notification destination must be removed with the account.
    let cfg = Config {
        service: Mdblist,
        client_id: String::new(),
        token: "binding".into(),
        features: Features {
            history: true,
            progress: false,
            favourites: false,
            ratings: false,
        },
    };
    let cfg_json = serde_json::to_string(&cfg).unwrap();
    {
        let db = app.db.lock().await;
        db.execute(
            "INSERT INTO connections VALUES(?,?,?,?)",
            params![access, "mdblist", cfg_json, "binding"],
        )
        .unwrap();
        db.execute(
            "INSERT INTO oauth VALUES('binding',?1,?2)",
            params![
                "{\"access\":\"a\",\"refresh\":\"r\",\"expires\":9999999999}",
                access
            ],
        )
        .unwrap();
        db.execute(
            "INSERT INTO active_trackers VALUES(?, 'mdblist')",
            [&access],
        )
        .unwrap();
        db.execute(
            "INSERT INTO delivered VALUES(?, 'event', 1)",
            [digest(&manifest)],
        )
        .unwrap();
    }
    app.set_alert_settings(
        &manifest,
        &NotificationSettings {
            email: new_email.into(),
            email_enabled: true,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    app.install(&manifest, Remote::new(cfg).unwrap()).await;
    let wrong_delete = http
        .post(format!("{site}/account"))
        .header("origin", base)
        .header("cookie", &final_cookie)
        .form(&[("action", "delete"), ("current", "wrong password")])
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(wrong_delete.contains("La contraseña actual no es correcta."));
    assert_eq!(
        app.db
            .lock()
            .await
            .query_row(
                "SELECT count(*) FROM users WHERE access=?",
                [&access],
                |r| r.get::<_, usize>(0)
            )
            .unwrap(),
        1
    );
    let deleted = http
        .post(format!("{site}/account"))
        .header("origin", base)
        .header("cookie", &final_cookie)
        .form(&[("action", "delete"), ("current", new_password)])
        .send()
        .await
        .unwrap();
    assert_eq!(deleted.status(), 303);
    assert!(app.account(&manifest).await.is_err());
    let db = app.db.lock().await;
    for table in [
        "connections",
        "oauth",
        "active_trackers",
        "alerts",
        "delivered",
    ] {
        assert_eq!(
            db.query_row(&format!("SELECT count(*) FROM {table}"), [], |r| r
                .get::<_, usize>(0))
                .unwrap(),
            0,
            "{table}"
        );
    }
    assert_eq!(
        db.query_row(
            "SELECT count(*) FROM users WHERE access=?",
            [&access],
            |r| r.get::<_, usize>(0)
        )
        .unwrap(),
        0
    );
    assert_eq!(
        db.query_row(
            "SELECT count(*) FROM logins WHERE access=?",
            [&access],
            |r| r.get::<_, usize>(0)
        )
        .unwrap(),
        0
    );
}

#[tokio::test]
async fn account_and_unlink_routes_require_origin_and_session() {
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
    for path in ["/account", "/unlink"] {
        assert_eq!(
            http.post(format!("{site}{path}"))
                .form(&[("action", "delete"), ("current", "x")])
                .send()
                .await
                .unwrap()
                .status(),
            403
        );
        let valid = if path == "/account" {
            vec![("action", "delete"), ("current", "x")]
        } else {
            vec![("service", "trakt"), ("confirm", "inactive")]
        };
        assert_eq!(
            http.post(format!("{site}{path}"))
                .header("origin", base)
                .form(&valid)
                .send()
                .await
                .unwrap()
                .status(),
            401
        );
    }
    for icon in ["trakt.png", "wetrakr.png", "simkl.png", "mdblist.png"] {
        assert_eq!(
            http.get(format!("{site}/icons/{icon}"))
                .send()
                .await
                .unwrap()
                .status(),
            200
        );
    }
    assert_eq!(
        http.get(format!("{site}/icons/missing.png"))
            .send()
            .await
            .unwrap()
            .status(),
        404
    );
}

#[tokio::test]
async fn notification_settings_and_error_alerts() {
    let app = App::new(Connection::open_in_memory().unwrap()).unwrap();
    let base = "https://tracker.example";
    init_app(&app, base, false).await;
    let manifest: String = app
        .db
        .lock()
        .await
        .query_row("SELECT manifest FROM users LIMIT 1", [], |r| r.get(0))
        .unwrap();
    let (smtp_port, messages) = smtp_stub().await;
    let ntfy_hits = Arc::new(Mutex::new(Vec::<(HeaderMap, String)>::new()));
    let ntfy_log = ntfy_hits.clone();
    let webhook_hits = Arc::new(Mutex::new(Vec::<String>::new()));
    let webhook_log = webhook_hits.clone();
    let hooks = listen(
        Router::new()
            .route(
                "/ntfy",
                post(move |headers: HeaderMap, body: String| {
                    let log = ntfy_log.clone();
                    async move {
                        log.lock().await.push((headers, body));
                        StatusCode::OK
                    }
                }),
            )
            .route(
                "/webhook",
                post(move |body: String| {
                    let log = webhook_log.clone();
                    async move {
                        log.lock().await.push(body);
                        StatusCode::OK
                    }
                }),
            ),
    )
    .await;
    let mailer = Arc::new(mail::Mailer::local(smtp_port));
    app.set_notifier(Some(Arc::new(crate::notify::Notifier::new(Some(
        mailer.clone(),
    )))));
    let web = Arc::new(Web {
        app: app.clone(),
        admin: ADMIN_EMAIL.into(),
        mail: Some(mailer),
        base: base.into(),
        registration: false,
        clients: HashMap::new(),
        pending: Default::default(),
        http: Client::new(),
    });
    let site = listen(routes(web)).await;
    let http = client();
    let response = login(&http, &site, base, ADMIN_EMAIL, ADMIN_PASSWORD).await;
    assert_eq!(response.status(), 303);
    let cookie = cookie_pair(&response);
    let form = vec![
        ("email", "alerts@example.org".to_string()),
        ("email_enabled", "on".to_string()),
        ("ntfy_url", hooks.clone()),
        ("ntfy_topic", "ntfy".to_string()),
        ("ntfy_token", "secret-token".to_string()),
        ("ntfy_enabled", "on".to_string()),
        ("webhook_url", format!("{hooks}/webhook")),
        ("webhook_enabled", "on".to_string()),
    ];
    let saved = http
        .post(format!("{site}/notifications"))
        .header("origin", base)
        .header("cookie", &cookie)
        .form(&form)
        .send()
        .await
        .unwrap();
    assert_eq!(saved.status(), 200);
    assert!(
        saved
            .text()
            .await
            .unwrap()
            .contains("Notificaciones guardadas.")
    );
    let settings = app.alert_settings(&manifest).await.unwrap().unwrap();
    assert_eq!(settings.email, "alerts@example.org");
    assert!(settings.email_enabled && settings.ntfy_enabled && settings.webhook_enabled);
    assert_eq!(settings.ntfy_topic, "ntfy");
    assert_eq!(settings.ntfy_endpoint(), format!("{hooks}/ntfy"));
    assert_eq!(settings.ntfy_token, "secret-token");

    let mut keep_token = form.clone();
    keep_token[4].1.clear();
    let response = http
        .post(format!("{site}/notifications"))
        .header("origin", base)
        .header("cookie", &cookie)
        .form(&keep_token)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(
        app.alert_settings(&manifest)
            .await
            .unwrap()
            .unwrap()
            .ntfy_token,
        "secret-token"
    );

    let mut test_form = form.clone();
    test_form.push(("action", "test".to_string()));
    let tested = http
        .post(format!("{site}/notifications"))
        .header("origin", base)
        .header("cookie", &cookie)
        .form(&test_form)
        .send()
        .await
        .unwrap();
    assert_eq!(tested.status(), 200);
    assert!(
        tested
            .text()
            .await
            .unwrap()
            .contains("Prueba enviada por email, ntfy, webhook.")
    );
    for _ in 0..100 {
        if !ntfy_hits.lock().await.is_empty()
            && !webhook_hits.lock().await.is_empty()
            && !messages.lock().await.is_empty()
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    {
        let ntfy = ntfy_hits.lock().await;
        let (headers, body) = ntfy.first().expect("ntfy test");
        assert_eq!(
            headers.get("title").unwrap().to_str().unwrap(),
            "AIOTracker: notificacion de prueba"
        );
        assert_eq!(
            headers.get("authorization").unwrap().to_str().unwrap(),
            "Bearer secret-token"
        );
        assert!(body.contains("Notificacion de prueba"));
        let webhook = webhook_hits.lock().await;
        let payload: serde_json::Value =
            serde_json::from_str(webhook.first().expect("webhook test")).unwrap();
        assert!(
            payload["detail"]
                .as_str()
                .unwrap()
                .contains("Notificacion de prueba")
        );
        let mails = messages.lock().await;
        assert!(
            mails
                .iter()
                .any(|body| decode_qp(body).contains("Notificacion de prueba")),
            "expected test email, got {mails:?}"
        );
        drop(ntfy);
        drop(webhook);
        drop(mails);
        ntfy_hits.lock().await.clear();
        webhook_hits.lock().await.clear();
        messages.lock().await.clear();
    }
    for action in ["test_email", "test_ntfy", "test_webhook"] {
        let mut specific = form.clone();
        specific.push(("action", action.to_string()));
        let response = http
            .post(format!("{site}/notifications"))
            .header("origin", base)
            .header("cookie", &cookie)
            .form(&specific)
            .send()
            .await
            .unwrap();
        let body = response.text().await.unwrap();
        assert!(body.contains("Prueba enviada por"), "{action}: {body}");
        for _ in 0..100 {
            let hit = match action {
                "test_email" => !messages.lock().await.is_empty(),
                "test_ntfy" => !ntfy_hits.lock().await.is_empty(),
                _ => !webhook_hits.lock().await.is_empty(),
            };
            if hit {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        match action {
            "test_email" => {
                assert!(!messages.lock().await.is_empty(), "email test");
                assert!(ntfy_hits.lock().await.is_empty(), "ntfy leaked");
                assert!(webhook_hits.lock().await.is_empty(), "webhook leaked");
                messages.lock().await.clear();
            }
            "test_ntfy" => {
                assert!(!ntfy_hits.lock().await.is_empty(), "ntfy test");
                assert!(messages.lock().await.is_empty(), "email leaked");
                assert!(webhook_hits.lock().await.is_empty(), "webhook leaked");
                ntfy_hits.lock().await.clear();
            }
            _ => {
                assert!(!webhook_hits.lock().await.is_empty(), "webhook test");
                assert!(messages.lock().await.is_empty(), "email leaked");
                assert!(ntfy_hits.lock().await.is_empty(), "ntfy leaked");
                webhook_hits.lock().await.clear();
            }
        }
    }

    let upstream =
        listen(Router::new().fallback(|| async { StatusCode::SERVICE_UNAVAILABLE })).await;
    let mut remote = Remote::new(Config {
        service: Trakt,
        client_id: "client".into(),
        token: "token".into(),
        features: Features {
            history: true,
            progress: true,
            favourites: true,
            ratings: true,
        },
    })
    .unwrap();
    remote.test_origin(&upstream);
    app.install(&manifest, remote).await;
    let response = http
        .get(format!("{site}/{manifest}/watch_state/pull.json"))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 502);

    for _ in 0..100 {
        if !ntfy_hits.lock().await.is_empty()
            && !webhook_hits.lock().await.is_empty()
            && !messages.lock().await.is_empty()
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let ntfy = ntfy_hits.lock().await;
    let (headers, body) = ntfy.first().expect("ntfy alert");
    assert_eq!(
        headers.get("authorization").unwrap().to_str().unwrap(),
        "Bearer secret-token"
    );
    assert!(body.contains("trakt devolvio HTTP 502"));
    let webhook = webhook_hits.lock().await;
    let payload: serde_json::Value =
        serde_json::from_str(webhook.first().expect("webhook alert")).unwrap();
    assert_eq!(payload["service"], "AIOTracker");
    assert!(
        payload["detail"]
            .as_str()
            .unwrap()
            .contains("trakt devolvio HTTP 502")
    );
    let mails = messages.lock().await;
    assert!(
        mails
            .iter()
            .any(|body| decode_qp(body).contains("trakt devolvio HTTP 502")),
        "expected email alert, got {mails:?}"
    );
    drop(mails);
    let mut typed = form.clone();
    typed.extend([
        ("notify_pull", "off".to_string()),
        ("notify_push", "on".to_string()),
        ("notify_auth", "off".to_string()),
        ("min_interval_secs", "60".to_string()),
    ]);
    let response = http
        .post(format!("{site}/notifications"))
        .header("origin", base)
        .header("cookie", &cookie)
        .form(&typed)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let saved = app.alert_settings(&manifest).await.unwrap().unwrap();
    assert!(!saved.notify_pull && saved.notify_push && !saved.notify_auth);
    assert_eq!(saved.min_interval_secs, 60);
}
