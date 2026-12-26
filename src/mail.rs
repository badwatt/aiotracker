use lettre::{
    AsyncSmtpTransport, AsyncTransport, Message, Tokio1Executor, message::Mailbox,
    transport::smtp::authentication::Credentials,
};
use std::{env, time::Duration};

pub struct Mailer {
    sender: Mailbox,
    transport: AsyncSmtpTransport<Tokio1Executor>,
}
impl Mailer {
    pub fn from_env() -> Result<Option<Self>, Box<dyn std::error::Error>> {
        let host = env::var("SMTP_HOST").unwrap_or_default();
        if host.is_empty() {
            return Ok(None);
        }
        let port = env::var("SMTP_PORT")
            .unwrap_or_else(|_| "587".into())
            .parse()?;
        let mut builder = if port == 465 {
            AsyncSmtpTransport::<Tokio1Executor>::relay(&host)?
        } else {
            AsyncSmtpTransport::<Tokio1Executor>::starttls_relay(&host)?
        };
        let user = env::var("SMTP_USERNAME").unwrap_or_default();
        if !user.is_empty() {
            builder = builder.credentials(Credentials::new(user, env::var("SMTP_PASSWORD")?))
        }
        Ok(Some(Self {
            sender: env::var("SMTP_FROM")?.parse()?,
            transport: builder
                .port(port)
                .timeout(Some(Duration::from_secs(15)))
                .build(),
        }))
    }
    #[cfg(test)]
    pub fn local(port: u16) -> Self {
        Self {
            sender: "tracker@example.org".parse().unwrap(),
            transport: AsyncSmtpTransport::<Tokio1Executor>::builder_dangerous("127.0.0.1")
                .port(port)
                .timeout(Some(Duration::from_secs(5)))
                .build(),
        }
    }
    pub async fn send_alert(
        &self,
        email: &str,
        subject: &str,
        body: &str,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let msg = Message::builder()
            .from(self.sender.clone())
            .to(email.parse()?)
            .subject(subject.to_owned())
            .body(body.to_owned())?;
        self.transport.send(msg).await?;
        Ok(())
    }
    pub async fn send(
        &self,
        email: &str,
        link: &str,
        reset: bool,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let subject = if reset {
            "Restablece tu contraseña"
        } else {
            "Activa tu cuenta"
        };
        self.send_alert(
            email,
            &format!("AIOTracker · {subject}"),
            &format!("{subject} en AIOTracker con este enlace de un solo uso. Caduca en 20 minutos.\n\n{link}\n\nSi no lo has solicitado, ignora este correo."),
        )
        .await
    }
}
