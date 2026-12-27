use crate::mail::Mailer;
use serde::{Deserialize, Serialize};
use std::sync::Arc;
#[cfg(test)]
mod tests;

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

fn valid_topic(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 64
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct NotificationSettings {
    pub email: String,
    pub email_enabled: bool,
    pub ntfy_url: String,
    pub ntfy_topic: String,
    pub ntfy_token: String,
    pub ntfy_enabled: bool,
    pub webhook_url: String,
    pub webhook_enabled: bool,
    pub notify_pull: bool,
    pub notify_push: bool,
    pub notify_auth: bool,
    pub min_interval_secs: u64,
}
impl Default for NotificationSettings {
    fn default() -> Self {
        Self {
            email: String::new(),
            email_enabled: false,
            ntfy_url: String::new(),
            ntfy_topic: String::new(),
            ntfy_token: String::new(),
            ntfy_enabled: false,
            webhook_url: String::new(),
            webhook_enabled: false,
            notify_pull: true,
            notify_push: true,
            notify_auth: true,
            min_interval_secs: 300,
        }
    }
}
impl NotificationSettings {
    pub fn accepts(&self, kind: &str) -> bool {
        match kind {
            "pull" => self.notify_pull,
            "push" => self.notify_push,
            "auth" => self.notify_auth,
            _ => true,
        }
    }

    pub fn ntfy_endpoint(&self) -> String {
        if self.ntfy_topic.is_empty() {
            return self.ntfy_url.clone();
        }
        let base = self.ntfy_url.trim_end_matches('/');
        let base = if self.ntfy_url.is_empty() {
            "https://ntfy.sh"
        } else {
            base
        };
        format!("{base}/{}", self.ntfy_topic)
    }
    pub fn validate(&self) -> Result<(), &'static str> {
        if self.email_enabled && self.email.parse::<lettre::Address>().is_err() {
            return Err("invalid notification email");
        }
        if self.ntfy_enabled {
            if !self.ntfy_topic.is_empty() && !valid_topic(&self.ntfy_topic) {
                return Err("invalid ntfy topic");
            }
            if (!self.ntfy_topic.is_empty() && self.ntfy_url.contains(['?', '#']))
                || !valid_endpoint(&self.ntfy_endpoint())
            {
                return Err("invalid ntfy URL");
            }
        }
        if self.webhook_enabled && !valid_endpoint(&self.webhook_url) {
            return Err("invalid webhook URL");
        }
        if !(30..=86400).contains(&self.min_interval_secs) {
            return Err("invalid notification interval");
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
    pub async fn send(
        &self,
        settings: &NotificationSettings,
        subject: &str,
        detail: &str,
    ) -> Vec<(&'static str, Result<(), String>)> {
        let email = async {
            if !settings.email_enabled {
                return None;
            }
            let result = match &self.mailer {
                Some(mailer) => mailer
                    .send_alert(&settings.email, subject, detail)
                    .await
                    .map_err(|_| "error SMTP".to_string()),
                None => Err("SMTP no configurado".into()),
            };
            Some(("email", result))
        };
        let ntfy = async {
            if !settings.ntfy_enabled {
                return None;
            }
            let title: String = subject
                .chars()
                .map(|c| {
                    if c.is_ascii_graphic() || c == ' ' {
                        c
                    } else {
                        '?'
                    }
                })
                .collect();
            let mut request = self
                .http
                .post(settings.ntfy_endpoint())
                .header("Title", title)
                .header("Priority", "high")
                .header("Tags", "warning")
                .body(detail.to_owned());
            if !settings.ntfy_token.is_empty() {
                request = request.bearer_auth(&settings.ntfy_token);
            }
            Some(("ntfy", post(request).await))
        };
        let webhook = async {
            if !settings.webhook_enabled {
                return None;
            }
            let request = self.http.post(&settings.webhook_url).json(
                &serde_json::json!({"service":"AIOTracker","subject":subject,"detail":detail}),
            );
            Some(("webhook", post(request).await))
        };
        // One slow transport must not delay dispatch to the other channels.
        let (mail, push, hook) = tokio::join!(email, ntfy, webhook);
        [mail, push, hook].into_iter().flatten().collect()
    }
}

async fn post(request: reqwest::RequestBuilder) -> Result<(), String> {
    match request.send().await {
        Ok(response) if response.status().is_success() => Ok(()),
        Ok(response) => Err(format!("HTTP {}", response.status())),
        Err(_) => Err("error de red".into()),
    }
}
