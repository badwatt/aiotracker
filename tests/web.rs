use aiotracker::{App, web};
use reqwest::Client;
#[tokio::test]
async fn registration_admin_and_revocation() {
    let admin = "x".repeat(48);
    let client = Client::new();
    for open in [false, true] {
        let app = App::new(rusqlite::Connection::open_in_memory().unwrap()).unwrap();
        let sock = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", sock.local_addr().unwrap());
        let router = web::router(app, admin.clone(), base.clone(), open)
            .await
            .unwrap();
        let task = tokio::spawn(async move { axum::serve(sock, router).await.unwrap() });
        let page = client
            .get(&base)
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        assert_eq!(page.contains("/register"), open);
        let result = client
            .post(format!("{base}/register"))
            .form(&[("name", "new")])
            .send()
            .await
            .unwrap();
        assert_eq!(result.status(), if open { 200 } else { 404 });
        let manage = |key: &str, action: &str| {
            client
                .post(format!("{base}/admin"))
                .form(&[("name", "test"), ("key", key), ("action", action)])
                .send()
        };
        assert_eq!(manage("bad", "create").await.unwrap().status(), 403);
        let created = manage(&admin, "create")
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        let key = created
            .split("<code>")
            .nth(1)
            .unwrap()
            .split('<')
            .next()
            .unwrap();
        assert_eq!(key.len(), 64);
        assert_eq!(manage(key, "list").await.unwrap().status(), 403);
        let configure = |key: &str| {
            client
                .post(format!("{base}/configure"))
                .form(&[
                    ("key", key),
                    ("service", "mdblist"),
                    ("token", "provider-secret"),
                    ("history", "on"),
                ])
                .send()
        };
        assert_eq!(configure("bad").await.unwrap().status(), 403);
        let configured = configure(key).await.unwrap().text().await.unwrap();
        assert!(!configured.contains("provider-secret"));
        let url = configured
            .split("<code>")
            .nth(1)
            .unwrap()
            .split('<')
            .next()
            .unwrap();
        let manifest = client
            .get(url)
            .send()
            .await
            .unwrap()
            .json::<serde_json::Value>()
            .await
            .unwrap();
        assert_eq!(manifest["watchState"]["pull"]["watched"], true);
        assert_eq!(manifest["watchState"]["pull"]["watchlist"], false);
        assert_eq!(manage(key, "revoke").await.unwrap().status(), 403);
        assert_eq!(manage(&admin, "revoke").await.unwrap().status(), 200);
        assert_eq!(client.get(url).send().await.unwrap().status(), 404);
        task.abort();
    }
}
