use aiotracker::{
    App, Features,
    notify::NotificationSettings,
    provider::{Config, Remote, Service},
};
use rusqlite::Connection;
use std::{env, sync::Arc};

fn setting(name: &str) -> String {
    env::var(name).unwrap_or_default()
}
fn flag(name: &str, default: bool) -> Result<bool, String> {
    match env::var(name) {
        Ok(s) => s
            .parse()
            .map_err(|_| format!("{name} must be true or false")),
        Err(env::VarError::NotPresent) => Ok(default),
        Err(_) => Err(format!("invalid {name}")),
    }
}
fn headless() -> Result<(String, Config), String> {
    let token = setting("MANIFEST_TOKEN");
    if token.len() < 32
        || !token
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_'))
    {
        return Err("MANIFEST_TOKEN requires at least 32 URL-safe characters".into());
    }
    let service: Service = setting("PRIMARY_TRACKER").parse()?;
    let prefix = service.key().to_uppercase();
    let features = Features {
        history: flag("SYNC_HISTORY", true)?,
        progress: flag("SYNC_PROGRESS", true)?,
        favourites: flag("SYNC_FAVOURITES", true)?,
        ratings: flag("SYNC_RATINGS", true)?,
    };
    let cfg = Config {
        service,
        features,
        client_id: setting(&format!("{prefix}_CLIENT_ID")),
        token: if service == Service::Mdblist && setting("MDBLIST_REFRESH_TOKEN").is_empty() {
            setting("MDBLIST_API_KEY")
        } else {
            setting(&format!("{prefix}_ACCESS_TOKEN"))
        },
    };
    Ok((token, cfg))
}
#[tokio::main(worker_threads = 2)]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let db =
        Connection::open(env::var("DATABASE_PATH").unwrap_or_else(|_| "aiotracker.sqlite".into()))?;
    let app = App::new(db)?;
    let router = if flag("WEB_UI_ENABLED", false)? {
        aiotracker::web::router(
            app,
            setting("ADMIN_EMAIL"),
            setting("ADMIN_PASSWORD"),
            setting("PUBLIC_URL"),
            flag("REGISTRATION_ENABLED", false)?,
        )
        .await?
    } else {
        let (token, cfg) = headless()?;
        let mailer = aiotracker::mail::Mailer::from_env()?.map(Arc::new);
        app.set_notifier(Some(Arc::new(aiotracker::notify::Notifier::new(
            mailer.clone(),
        ))));
        let notify_email = setting("NOTIFY_EMAIL").trim().to_string();
        let mut ntfy_url = setting("NTFY_URL").trim().to_string();
        let ntfy_topic = setting("NTFY_TOPIC").trim().to_string();
        let notify_webhook = setting("NOTIFY_WEBHOOK").trim().to_string();
        let interval = match setting("NOTIFY_MIN_INTERVAL_SECS").trim() {
            "" => 300,
            value => value
                .parse::<u64>()
                .map_err(|_| "NOTIFY_MIN_INTERVAL_SECS must be a number")?,
        };
        let notify_pull = flag("NOTIFY_PULL", true)?;
        let notify_push = flag("NOTIFY_PUSH", true)?;
        let notify_auth = flag("NOTIFY_AUTH", true)?;
        if !ntfy_topic.is_empty() && ntfy_url.is_empty() {
            ntfy_url = "https://ntfy.sh".into();
        }
        if !notify_email.is_empty()
            || !ntfy_url.is_empty()
            || !ntfy_topic.is_empty()
            || !notify_webhook.is_empty()
        {
            if !notify_email.is_empty() && mailer.is_none() {
                return Err("NOTIFY_EMAIL requires SMTP_HOST and SMTP_FROM".into());
            }
            let settings = NotificationSettings {
                email: notify_email.clone(),
                email_enabled: !notify_email.is_empty(),
                ntfy_url: ntfy_url.clone(),
                ntfy_topic: ntfy_topic.clone(),
                ntfy_token: setting("NTFY_TOKEN").trim().to_string(),
                ntfy_enabled: !ntfy_url.is_empty() || !ntfy_topic.is_empty(),
                webhook_url: notify_webhook.clone(),
                webhook_enabled: !notify_webhook.is_empty(),
                notify_pull,
                notify_push,
                notify_auth,
                min_interval_secs: interval,
            };
            settings.validate().map_err(|e| e.to_string())?;
            app.set_alert_settings(&token, &settings).await?;
        } else {
            // Environment configuration is authoritative across restarts.
            app.clear_alert_settings(&token).await?;
        }
        let refresh = setting(&format!(
            "{}_REFRESH_TOKEN",
            cfg.service.key().to_uppercase()
        ));
        if refresh.is_empty() {
            app.install(&token, Remote::new(cfg)?).await;
        } else {
            app.install_refreshable(&token, cfg, refresh, setting("OAUTH_REDIRECT_URI"))
                .await?;
        }
        app.router()
    };
    let listener = tokio::net::TcpListener::bind(
        env::var("LISTEN_ADDR").unwrap_or_else(|_| "127.0.0.1:8080".into()),
    )
    .await?;
    println!("AIOTracker listening on {}", listener.local_addr()?);
    #[cfg(unix)]
    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    axum::serve(listener, router)
        .with_graceful_shutdown(async move {
            #[cfg(unix)]
            tokio::select! { _ = term.recv() => (), _ = tokio::signal::ctrl_c() => () }
            #[cfg(not(unix))]
            let _ = tokio::signal::ctrl_c().await;
        })
        .await?;
    Ok(())
}
