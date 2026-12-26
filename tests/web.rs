use aiotracker::{App, web};
use reqwest::Client;

const ADMIN_EMAIL: &str = "admin@example.org";
const ADMIN_PASSWORD: &str = "correct horse battery staple";

#[tokio::test]
async fn public_login_registration_and_admin_flow() {
    let client = Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();
    for open in [false, true] {
        let app = App::new(rusqlite::Connection::open_in_memory().unwrap()).unwrap();
        let sock = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", sock.local_addr().unwrap());
        let router = web::router(
            app,
            ADMIN_EMAIL.into(),
            ADMIN_PASSWORD.into(),
            base.clone(),
            open,
        )
        .await
        .unwrap();
        let task = tokio::spawn(async move { axum::serve(sock, router).await.unwrap() });
        let home = client.get(&base).send().await.unwrap();
        assert_eq!(home.status(), 303);
        assert_eq!(home.headers()["location"], "/login");

        let register = client.get(format!("{base}/register")).send().await.unwrap();
        assert_eq!(register.status(), if open { 200 } else { 404 });
        let signup = client
            .post(format!("{base}/register"))
            .header("origin", &base)
            .form(&[
                ("email", "new@example.org"),
                ("password", "new password is long"),
                ("confirm", "new password is long"),
            ])
            .send()
            .await
            .unwrap();
        assert_eq!(signup.status(), if open { 200 } else { 404 });

        let no_origin = client
            .post(format!("{base}/login"))
            .form(&[("email", ADMIN_EMAIL), ("password", ADMIN_PASSWORD)])
            .send()
            .await
            .unwrap();
        assert_eq!(no_origin.status(), 403);
        let wrong = client
            .post(format!("{base}/login"))
            .header("origin", &base)
            .form(&[("email", ADMIN_EMAIL), ("password", "wrong password")])
            .send()
            .await
            .unwrap();
        assert_eq!(wrong.status(), 200);
        let login = client
            .post(format!("{base}/login"))
            .header("origin", &base)
            .form(&[("email", ADMIN_EMAIL), ("password", ADMIN_PASSWORD)])
            .send()
            .await
            .unwrap();
        assert_eq!(login.status(), 303);
        let cookie = login.headers()["set-cookie"]
            .to_str()
            .unwrap()
            .split(';')
            .next()
            .unwrap()
            .to_string();
        assert!(
            login.headers()["set-cookie"]
                .to_str()
                .unwrap()
                .contains("HttpOnly")
        );
        let dashboard = client
            .get(&base)
            .header("cookie", &cookie)
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        assert!(dashboard.contains("Email verificado"));
        assert!(dashboard.contains("Administrar usuarios"));
        assert!(!dashboard.contains("ADMIN_TOKEN"));

        let invite = client
            .post(format!("{base}/admin"))
            .header("origin", &base)
            .header("cookie", &cookie)
            .form(&[("action", "invite"), ("email", "alice@example.org")])
            .send()
            .await
            .unwrap();
        assert_eq!(invite.status(), 200);
        let html = invite.text().await.unwrap();
        assert!(html.contains("/reset?token="));
        let link_start = html.find(&base).unwrap();
        let link_end = html[link_start..]
            .find(|c: char| c == '<' || c == '"' || c.is_whitespace())
            .map(|n| link_start + n)
            .unwrap_or(html.len());
        let invite_url = html[link_start..link_end].to_string();
        let token = invite_url.split("token=").nth(1).unwrap();
        let reset = client
            .post(format!("{base}/reset"))
            .header("origin", &base)
            .form(&[
                ("token", token),
                ("password", "alice password is long"),
                ("confirm", "alice password is long"),
            ])
            .send()
            .await
            .unwrap();
        assert_eq!(reset.status(), 200);
        let alice = client
            .post(format!("{base}/login"))
            .header("origin", &base)
            .form(&[
                ("email", "alice@example.org"),
                ("password", "alice password is long"),
            ])
            .send()
            .await
            .unwrap();
        assert_eq!(alice.status(), 303);
        let alice_cookie = alice.headers()["set-cookie"]
            .to_str()
            .unwrap()
            .split(';')
            .next()
            .unwrap()
            .to_string();
        assert_eq!(
            client
                .post(format!("{base}/admin"))
                .header("origin", &base)
                .header("cookie", &alice_cookie)
                .form(&[("action", "revoke"), ("email", ADMIN_EMAIL)])
                .send()
                .await
                .unwrap()
                .status(),
            403
        );
        let revoke = client
            .post(format!("{base}/admin"))
            .header("origin", &base)
            .header("cookie", &cookie)
            .form(&[("action", "revoke"), ("email", "alice@example.org")])
            .send()
            .await
            .unwrap();
        assert_eq!(revoke.status(), 200);
        assert_eq!(
            client
                .get(&base)
                .header("cookie", &alice_cookie)
                .send()
                .await
                .unwrap()
                .status(),
            303
        );
        task.abort();
    }
}
