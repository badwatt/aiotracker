use crate::mail::Mailer;
use serde::{Deserialize, Serialize};
use std::sync::Arc;

fn valid_endpoint(value: &str) -> bool {
    if value.len() > 2048 {
        return false;
    }
    reqwest::Url::parse(value).is_ok_and(|url| {
        matches!(url.scheme(), "http" | "https")
            && url.host().is_some()
            && url.username().is_empty()
            && url.password().is_none()
    })
}

#[derive(Clone, Default, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct NotificationSettings {
    pub email: String,
    pub email_enabled: bool,
    pub ntfy_url: String,
    pub ntfy_token: String,
    pub ntfy_enabled: bool,
    pub webhook_url: String,
    pub webhook_enabled: bool,
}
impl NotificationSettings {
    pub fn validate(&self) -> Result<(), &'static str> {
        if self.email_enabled && self.email.parse::<lettre::Address>().is_err() {
            return Err("invalid notification email");
        }
        if self.ntfy_enabled && !valid_endpoint(&self.ntfy_url) {
            return Err("invalid ntfy URL");
        }
        if self.webhook_enabled && !valid_endpoint(&self.webhook_url) {
            return Err("invalid webhook URL");
        }
        Ok(())
    }
    pub fn enabled(&self) -> bool {
        self.email_enabled || self.ntfy_enabled || self.webhook_enabled
    }
}

pub struct Notifier {
    mailer: Option<Arc<Mailer>>,
    http: reqwest::Client,
}
impl Notifier {
    pub fn new(mailer: Option<Arc<Mailer>>) -> Self {
        Self {
            mailer,
            http: reqwest::Client::builder()
                .user_agent("AIOTracker/0.1.0")
                .redirect(reqwest::redirect::Policy::none())
                .timeout(std::time::Duration::from_secs(10))
                .build()
                .unwrap_or_default(),
        }
    }
    pub async fn send(&self, settings: &NotificationSettings, subject: &str, detail: &str) {
        if settings.email_enabled
            && let Some(mailer) = &self.mailer
            && let Err(error) = mailer.send_alert(&settings.email, subject, detail).await
        {
            eprintln!("notification email failed: {error}");
        }
        if settings.ntfy_enabled {
            let mut request = self
                .http
                .post(&settings.ntfy_url)
                .header("Title", subject)
                .header("Priority", "high")
                .header("Tags", "warning")
                .body(detail.to_owned());
            if !settings.ntfy_token.is_empty() {
                request = request.bearer_auth(&settings.ntfy_token);
            }
            match request.send().await {
                Ok(response) if response.status().is_success() => {}
                Ok(response) => eprintln!("notification ntfy failed: HTTP {}", response.status()),
                Err(_) => eprintln!("notification ntfy failed: network error"),
            }
        }
        if settings.webhook_enabled {
            match self
                .http
                .post(&settings.webhook_url)
                .json(
                    &serde_json::json!({"service":"AIOTracker","subject":subject,"detail":detail}),
                )
                .send()
                .await
            {
                Ok(response) if response.status().is_success() => {}
                Ok(response) => {
                    eprintln!("notification webhook failed: HTTP {}", response.status())
                }
                Err(_) => eprintln!("notification webhook failed: network error"),
            }
        }
    }
}
