use super::*;
#[cfg(test)]
mod tests;
use crate::provider::{
    Config, Remote,
    Service::{self, *},
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use reqwest::{Client, Url};
use rusqlite::OptionalExtension;
use std::{
    sync::Weak,
    time::{SystemTime, UNIX_EPOCH},
};

const USER_AGENT: &str = concat!(
    "AIOTracker/",
    env!("CARGO_PKG_VERSION"),
    " (+https://github.com/badwatt/aiotracker)"
);
const UP: StatusCode = StatusCode::BAD_GATEWAY;
fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

impl Service {
    fn builtin_client_id(self) -> &'static str {
        match self {
            Trakt => option_env!("TRAKT_CLIENT_ID").unwrap_or(""),
            Wetrakr => option_env!("WETRAKR_CLIENT_ID").unwrap_or(""),
            Simkl => option_env!("SIMKL_CLIENT_ID").unwrap_or(""),
            Mdblist => option_env!("MDBLIST_CLIENT_ID").unwrap_or(""),
        }
    }
    pub(crate) fn env(self, suffix: &str) -> String {
        let value =
            std::env::var(format!("{}_{}", self.key().to_uppercase(), suffix)).unwrap_or_default();
        if value.is_empty() && suffix == "CLIENT_ID" {
            return self.builtin_client_id().to_string();
        }
        value
    }
    fn authorize(self) -> &'static str {
        match self {
            Trakt => "https://auth.trakt.tv/oauth/authorize",
            Wetrakr => "https://api.wetrakr.com/oauth/authorize",
            Simkl => "https://simkl.com/oauth2/authorize",
            Mdblist => "https://mdblist.com/oauth/authorize/",
        }
    }
    fn endpoint(self, refresh: bool) -> &'static str {
        match self {
            Trakt => "https://auth.trakt.tv/oauth/token",
            Wetrakr if refresh => "https://api.wetrakr.com/oauth/token/refresh",
            Wetrakr => "https://api.wetrakr.com/oauth/token",
            Simkl => "https://api.simkl.com/oauth2/token",
            Mdblist => "https://api.mdblist.com/oauth/token/",
        }
    }
}
#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct Tokens {
    pub access: String,
    pub refresh: String,
    pub expires: u64,
}
#[derive(Clone)]
pub(crate) struct ClientInfo {
    pub service: Service,
    pub id: String,
    pub redirect: String,
    secret: String,
    #[cfg(test)]
    pub test_url: Option<String>,
}
pub(crate) struct ExchangeError {
    pub status: StatusCode,
    pub detail: String,
}
fn provider_error(body: &str, status: u16) -> String {
    let parsed = serde_json::from_str::<Value>(body).ok();
    let error = parsed.as_ref().and_then(|v| v["error"].as_str());
    let description = parsed.as_ref().and_then(|v| {
        v["error_description"]
            .as_str()
            .or_else(|| v["message"].as_str())
            .or_else(|| v["error"].as_object().and_then(|e| e["message"].as_str()))
    });
    let detail = match (error, description) {
        (Some(code), Some(text)) if code != text => format!("{code}: {text}"),
        (Some(code), _) => code.to_string(),
        (None, Some(text)) => text.to_string(),
        _ => format!("HTTP {status}"),
    };
    detail.chars().take(240).collect()
}
impl ClientInfo {
    pub fn new(service: Service, id: String, redirect: String) -> Self {
        // Never send an operator secret on behalf of a user-supplied client ID.
        let secret = if id == service.env("CLIENT_ID") {
            service.env("CLIENT_SECRET")
        } else {
            String::new()
        };
        Self {
            service,
            id,
            redirect,
            secret,
            #[cfg(test)]
            test_url: None,
        }
    }
    pub fn authorization(&self, state: &str, verifier: &str) -> Result<String> {
        let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier));
        let mut url = Url::parse(self.service.authorize()).map_err(|_| INTERNAL)?;
        url.query_pairs_mut().extend_pairs([
            ("client_id", self.id.as_str()),
            ("redirect_uri", &self.redirect),
            ("response_type", "code"),
            ("state", state),
            ("code_challenge", &challenge),
            ("code_challenge_method", "S256"),
        ]);
        match self.service {
            Simkl => {
                url.query_pairs_mut()
                    .append_pair("scope", "media:read media:write");
            }
            Mdblist => {
                url.query_pairs_mut().append_pair("scope", "write");
            }
            _ => {}
        }
        Ok(url.into())
    }
    pub async fn exchange(
        &self,
        http: &Client,
        grant: Grant<'_>,
    ) -> std::result::Result<Tokens, ExchangeError> {
        let request_error = |detail: &str| ExchangeError {
            status: UP,
            detail: detail.into(),
        };
        let refresh = matches!(grant, Grant::Refresh(_));
        let mut fields = match grant {
            Grant::Code(code, verifier) => json!({"code":code,"code_verifier":verifier}),
            Grant::Refresh(token) => json!({"refresh_token":token}),
        };
        if self.service != Wetrakr {
            fields["grant_type"] = json!(if refresh {
                "refresh_token"
            } else {
                "authorization_code"
            });
            if !refresh || self.service == Trakt {
                fields["redirect_uri"] = json!(self.redirect);
            }
        }
        if self.service != Wetrakr || !refresh {
            fields["client_id"] = json!(self.id);
            if !self.secret.is_empty() {
                fields["client_secret"] = json!(self.secret);
            }
        }
        let url = self.service.endpoint(refresh);
        #[cfg(test)]
        let url = self.test_url.as_deref().unwrap_or(url);
        // Trakt sits behind Cloudflare, which answers 403 to requests without
        // a User-Agent; reqwest sends none by default.
        let req = http
            .post(url)
            .header(reqwest::header::USER_AGENT, USER_AGENT);
        let req = match self.service {
            Trakt => req
                .header("trakt-api-key", &self.id)
                .header("trakt-api-version", "2")
                .json(&fields),
            Wetrakr => req.header("wetrakr-api-version", "1").json(&fields),
            Simkl | Mdblist => req.form(&fields),
        };
        let res = req
            .send()
            .await
            .map_err(|_| request_error("error de red con el proveedor"))?;
        let status = res.status();
        if !status.is_success() {
            let body = res.text().await.unwrap_or_default();
            let detail = provider_error(&body, status.as_u16());
            eprintln!(
                "OAuth {} token endpoint returned {}: {}",
                self.service.key(),
                status.as_u16(),
                detail
            );
            let mapped = match status.as_u16() {
                400 | 401 | 403 => StatusCode::UNAUTHORIZED,
                429 => StatusCode::TOO_MANY_REQUESTS,
                _ => UP,
            };
            return Err(ExchangeError {
                status: mapped,
                detail,
            });
        }
        let v: Value = res
            .json()
            .await
            .map_err(|_| request_error("respuesta inválida del proveedor"))?;
        let access = v["access_token"]
            .as_str()
            .filter(|s| !s.is_empty())
            .ok_or_else(|| request_error("respuesta sin access_token"))?;
        let refresh = v["new_refresh_token"]
            .as_str()
            .or_else(|| v["refresh_token"].as_str())
            .or(match grant {
                Grant::Refresh(t) if matches!(self.service, Simkl | Mdblist) => Some(t),
                _ => None,
            })
            .filter(|s| !s.is_empty())
            .ok_or_else(|| request_error("respuesta sin refresh_token"))?;
        let ttl = v["expires_in"]
            .as_u64()
            .filter(|n| *n > 0)
            .ok_or_else(|| request_error("respuesta sin expires_in"))?;
        Ok(Tokens {
            access: access.into(),
            refresh: refresh.into(),
            expires: now().saturating_add(ttl),
        })
    }
}
pub(crate) enum Grant<'a> {
    Code(&'a str, &'a str),
    Refresh(&'a str),
}

// A fresh binding on reconfiguration prevents an in-flight renewal from overwriting a new login.
#[derive(Clone)]
pub(crate) struct Session {
    pub info: ClientInfo,
    pub tokens: Arc<Mutex<Tokens>>,
    pub binding: String,
    pub app: Weak<App<Remote>>,
}
impl Session {
    pub async fn bearer(&self, http: &Client, rejected: Option<&str>) -> Result<String> {
        let mut tokens = self.tokens.clone().lock_owned().await;
        if tokens.expires > now() + 60 && rejected != Some(&tokens.access) {
            return Ok(tokens.access.clone());
        }
        // A refresh token may be single-use. Once dispatched, finish persisting
        // the rotation even if the caller times out or drops the HTTP request.
        let app = self.app.upgrade().ok_or(INTERNAL)?;
        let info = self.info.clone();
        let http = http.clone();
        let binding = self.binding.clone();
        tokio::spawn(async move {
            let next = match info.exchange(&http, Grant::Refresh(&tokens.refresh)).await {
                Ok(next) => next,
                Err(error) => {
                    let state = if error.status == StatusCode::UNAUTHORIZED {
                        "needs_reauth"
                    } else {
                        "error"
                    };
                    app.mark_binding_health(
                        &binding,
                        state,
                        &format!("HTTP {}", error.status.as_u16()),
                    )
                    .await;
                    return Err(error.status);
                }
            };
            let encoded = serde_json::to_string(&next).map_err(|_| INTERNAL)?;
            let changed = app
                .db
                .lock()
                .await
                .execute(
                    "UPDATE oauth SET tokens=? WHERE binding=?",
                    params![encoded, binding],
                )
                .map_err(|_| INTERNAL)?;
            if changed != 1 {
                return Err(StatusCode::UNAUTHORIZED);
            }
            *tokens = next;
            app.mark_binding_health(&binding, "ok", "").await;
            Ok(tokens.access.clone())
        })
        .await
        .map_err(|_| INTERNAL)?
    }
}
impl App<Remote> {
    pub async fn install_refreshable(
        self: &Arc<Self>,
        manifest: &str,
        mut cfg: Config,
        refresh: String,
        redirect: String,
    ) -> std::result::Result<(), Box<dyn std::error::Error>> {
        if refresh.is_empty()
            || cfg.client_id.is_empty()
            || (cfg.service == Trakt && redirect.is_empty())
        {
            return Err("OAuth requires client ID, refresh token and (Trakt) redirect URI".into());
        }
        let binding = digest(&format!(
            "headless:{}:{}:{}:{}",
            cfg.service.key(),
            cfg.client_id,
            refresh,
            cfg.token
        ));
        let tokens = {
            let db = self.db.lock().await;
            let saved: Option<String> = db
                .query_row(
                    "SELECT tokens FROM oauth WHERE binding=?",
                    [&binding],
                    |r| r.get(0),
                )
                .optional()?;
            if let Some(data) = saved {
                serde_json::from_str(&data)?
            } else {
                let tokens = Tokens {
                    access: cfg.token.clone(),
                    refresh,
                    expires: if cfg.token.is_empty() { 0 } else { u64::MAX },
                };
                db.execute("INSERT INTO oauth(binding,tokens,owner) VALUES(?,?,'headless') ON CONFLICT(binding) DO UPDATE SET tokens=excluded.tokens",params![binding,serde_json::to_string(&tokens)?])?;
                tokens
            }
        };
        cfg.token = binding.clone();
        let info = ClientInfo::new(cfg.service, cfg.client_id.clone(), redirect);
        let mut remote = Remote::new(cfg)?;
        remote.session = Some(Session {
            info,
            tokens: Arc::new(Mutex::new(tokens)),
            binding,
            app: Arc::downgrade(self),
        });
        self.install(manifest, remote).await;
        Ok(())
    }
}
