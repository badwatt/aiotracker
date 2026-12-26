use aiotracker::{
    App, Features,
    provider::{Config, Remote, Service},
};
use rusqlite::Connection;
use std::env;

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
fn headless() -> Result<(String, Remote), String> {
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
    let remote = Remote::new(Config {
        service,
        features,
        client_id: setting(&format!("{prefix}_CLIENT_ID")),
        token: if service == Service::Mdblist {
            setting("MDBLIST_API_KEY")
        } else {
            setting(&format!("{prefix}_ACCESS_TOKEN"))
        },
    })?;
    Ok((token, remote))
}
#[tokio::main(worker_threads = 2)]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let db =
        Connection::open(env::var("DATABASE_PATH").unwrap_or_else(|_| "aiotracker.sqlite".into()))?;
    let app = App::new(db)?;
    let router = if flag("WEB_UI_ENABLED", false)? {
        aiotracker::web::router(
            app,
            setting("ADMIN_TOKEN"),
            setting("PUBLIC_URL"),
            flag("REGISTRATION_ENABLED", false)?,
        )
        .await?
    } else {
        let (token, remote) = headless()?;
        app.install(&token, remote).await;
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
