use super::*;
use axum::{Router, http::StatusCode, routing::post};

#[test]
fn invalid_endpoints_are_rejected_and_legacy_settings_round_trip() {
    let mut cfg: NotificationSettings =
        serde_json::from_str(r#"{"ntfy_enabled":true,"ntfy_url":"https://ntfy.sh/existing"}"#)
            .unwrap();
    cfg.validate().unwrap();
    assert_eq!(cfg.ntfy_endpoint(), "https://ntfy.sh/existing");
    cfg.ntfy_topic = "alerts_1".into();
    cfg.ntfy_url.clear();
    cfg.validate().unwrap();
    assert_eq!(cfg.ntfy_endpoint(), "https://ntfy.sh/alerts_1");
    for url in [
        "file:///tmp/file",
        "https://login:password@example.org",
        "https://example.org?x=1",
        "https://example.org#fragment",
        "not a URL",
        &format!("https://example.org/{}", "z".repeat(2048)),
    ] {
        cfg.ntfy_url = url.into();
        assert_eq!(cfg.validate(), Err("invalid ntfy URL"));
    }
    cfg.ntfy_enabled = false;
    cfg.email_enabled = true;
    assert_eq!(cfg.validate(), Err("invalid notification email"));
    cfg.email_enabled = false;
    cfg.webhook_enabled = true;
    assert_eq!(cfg.validate(), Err("invalid webhook URL"));
    let default = NotificationSettings::default();
    assert!(default.validate().is_ok());
    assert!(default.accepts("pull") && default.accepts("push") && default.accepts("auth"));
    assert_eq!(default.min_interval_secs, 300);
    let mut bad_interval = default;
    bad_interval.min_interval_secs = 29;
    assert_eq!(
        bad_interval.validate(),
        Err("invalid notification interval")
    );
    bad_interval.min_interval_secs = 86401;
    assert_eq!(
        bad_interval.validate(),
        Err("invalid notification interval")
    );
}

#[tokio::test]
async fn failing_channels_are_independent_and_report_no_urls_or_credentials() {
    let socket = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", socket.local_addr().unwrap());
    let router = Router::new()
        .route("/topic", post(|| async { StatusCode::UNAUTHORIZED }))
        .route("/hook", post(|| async { StatusCode::SERVICE_UNAVAILABLE }));
    let server = tokio::spawn(async move { axum::serve(socket, router).await.unwrap() });
    let cfg = NotificationSettings {
        email_enabled: true,
        email: "alerts@example.org".into(),
        ntfy_enabled: true,
        ntfy_url: base.clone(),
        ntfy_topic: "topic".into(),
        ntfy_token: "private".into(),
        webhook_enabled: true,
        webhook_url: format!("{base}/hook?secret=private"),
        ..Default::default()
    };
    let notifier = Notifier::new(None);
    let report = notifier.send(&cfg, "Test", "Message").await;
    assert_eq!(report.len(), 3);
    assert_eq!(report[0].1, Err("SMTP no configurado".into()));
    assert!(report[1].1.as_ref().unwrap_err().starts_with("HTTP 401"));
    assert!(report[2].1.as_ref().unwrap_err().starts_with("HTTP 503"));
    assert!(!format!("{report:?}").contains("private"));
    server.abort();
    let _ = server.await;
    let report = notifier.send(&cfg, "Test", "Message").await;
    assert!(
        report[1..]
            .iter()
            .all(|(_, result)| *result == Err("error de red".into()))
    );
}
