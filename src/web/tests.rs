use super::*;
use crate::provider::Service::*;
use axum::body::Bytes;
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use reqwest::Client;
use std::sync::atomic::{AtomicUsize, Ordering};

async fn listen(router: Router) -> String {
    let sock = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", sock.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(sock, router).await.unwrap() });
    base
}
#[tokio::test]
async fn pkce_callback_rotation_and_revocation() {
    for service in [Trakt, Wetrakr, Simkl, Mdblist] {
        let app = App::new(Connection::open_in_memory().unwrap()).unwrap();
        let admin = "z".repeat(48);
        let base = "https://tracker.example";
        let _ = router(app.clone(), admin.clone(), base.into(), false)
            .await
            .unwrap();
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
            admin: digest(&admin),
            base: base.into(),
            registration: false,
            clients: HashMap::from([(service.key().to_string(), info)]),
            pending: Default::default(),
            http: Client::new(),
        });
        let site = listen(routes(web)).await;
        let http = Client::new();
        let manage = |action: &str| {
            http.post(format!("{site}/admin"))
                .form(&[("action", action), ("name", "alice"), ("key", &admin)])
                .send()
        };
        let html = manage("create").await.unwrap().text().await.unwrap();
        let key = html
            .split("<code>")
            .nth(1)
            .unwrap()
            .split('<')
            .next()
            .unwrap();
        let start = |origin: &str| {
            http.post(format!("{site}/oauth/start"))
                .header("origin", origin)
                .form(&[("key", key), ("service", service.key()), ("history", "on")])
                .send()
        };
        assert_eq!(start("https://other.example").await.unwrap().status(), 403);
        let res = start(base).await.unwrap();
        assert_eq!(res.status(), 200);
        let cookie = res.headers()["set-cookie"].to_str().unwrap().to_string();
        assert!(cookie.contains("HttpOnly") && cookie.contains("Secure"));
        let html = res.text().await.unwrap();
        let url = html
            .split("href=\"")
            .nth(1)
            .unwrap()
            .split('"')
            .next()
            .unwrap()
            .replace("&#38;", "&")
            .replace("&amp;", "&")
            .replace("&#x26;", "&");
        let auth = reqwest::Url::parse(&url).unwrap();
        let query = auth.query_pairs().into_owned().collect::<HashMap<_, _>>();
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
        assert_eq!(callback("aio_oauth=wrong").await.unwrap().status(), 403);
        let valid = cookie.split(';').next().unwrap();
        let html = callback(valid).await.unwrap().text().await.unwrap();
        assert!(!html.contains("access1"));
        assert!(html.contains("manifest.json"));
        assert_eq!(callback(valid).await.unwrap().status(), 400);
        let token = html
            .split("<code>")
            .nth(1)
            .unwrap()
            .split('/')
            .nth(3)
            .unwrap();
        let account = app.account(token).await.unwrap();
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
        let _ = router(app.clone(), admin.clone(), base.into(), false)
            .await
            .unwrap();
        let restored = app.account(token).await.unwrap();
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
        assert_eq!(manage("revoke").await.unwrap().status(), 200);
        assert!(app.account(token).await.is_err());
        assert_eq!(
            app.db
                .lock()
                .await
                .query_row("SELECT count(*) FROM oauth", [], |r| r.get::<_, usize>(0))
                .unwrap(),
            0
        );
    }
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
