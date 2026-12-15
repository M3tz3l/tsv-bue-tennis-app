//! Application and email configuration loaded from environment variables.

use anyhow::Context;
use std::env;

/// Configuration structure for environment variables
pub struct Config {
    pub port: u16,
    pub database_url: String,
    pub jwt_secret: String,
    pub frontend_url: String,
    pub teable_api_url: String,
    pub teable_token: String,
    pub members_table_id: String,
    pub work_hours_table_id: String,
}

impl Config {
    pub fn from_env() -> anyhow::Result<Self> {
        let port = env::var("PORT")
            .unwrap_or_else(|_| "5000".to_string())
            .parse::<u16>()
            .context("PORT must be a valid port number")?;

        let jwt_secret = env::var("JWT_SECRET").context("JWT_SECRET must be set")?;
        if jwt_secret.trim().chars().count() < 32 {
            anyhow::bail!("JWT_SECRET must be at least 32 characters");
        }

        // Trim here so a stray newline/space in the secret cannot cause a
        // mysterious 401 from Teable.
        let teable_token = env::var("TEABLE_TOKEN")
            .context("TEABLE_TOKEN must be set")?
            .trim()
            .to_string();
        if teable_token.is_empty() {
            anyhow::bail!("TEABLE_TOKEN must not be empty");
        }

        Ok(Config {
            port,
            database_url: env::var("DATABASE_URL").context("DATABASE_URL must be set")?,
            jwt_secret,
            frontend_url: env::var("FRONTEND_URL")
                .unwrap_or_else(|_| "http://localhost:5173".to_string()),
            teable_api_url: env::var("TEABLE_API_URL").context("TEABLE_API_URL must be set")?,
            teable_token,
            members_table_id: env::var("MEMBERS_TABLE_ID")
                .context("MEMBERS_TABLE_ID must be set")?,
            work_hours_table_id: env::var("WORK_HOURS_TABLE_ID")
                .context("WORK_HOURS_TABLE_ID must be set")?,
        })
    }
}

/// Optional IMAP settings for saving a copy of sent bulk mail.
#[derive(Clone, Debug)]
pub struct ImapConfig {
    pub host: String,
    pub port: u16,
    pub user: String,
    pub password: String,
    pub sent_folder: String,
}

/// Email configuration structure
pub struct EmailConfig {
    pub host: String,
    pub port: u16,
    pub user: String,
    pub password: String,
    pub from_email: String,
    pub helo_domain: String,
    pub use_implicit_tls: bool,
    pub accept_invalid_certs: bool,
    pub imap_sent: Option<ImapConfig>,
}

impl EmailConfig {
    pub fn from_env() -> anyhow::Result<Self> {
        let port = env::var("EMAIL_PORT")
            .context("EMAIL_PORT must be set")?
            .parse::<u16>()
            .context("EMAIL_PORT must be a number")?;

        // Use implicit TLS for port 465, STARTTLS for other ports (like 587)
        let use_implicit_tls = port == 465;

        let accept_invalid_certs = env::var("EMAIL_ACCEPT_INVALID_CERTS")
            .ok()
            .map(|v| v.eq_ignore_ascii_case("true") || v == "1")
            .unwrap_or(false);

        let host = env::var("EMAIL_HOST").context("EMAIL_HOST must be set")?;
        let user = env::var("EMAIL_USER").context("EMAIL_USER must be set")?;
        let password = env::var("EMAIL_PASSWORD").context("EMAIL_PASSWORD must be set")?;

        // Domain announced in the SMTP EHLO command. Defaults to the relay host so
        // receivers can reverse-confirm it; without this lettre falls back to the
        // local system hostname, which has no matching PTR record.
        let helo_domain = env::var("EMAIL_HELO_DOMAIN")
            .ok()
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| host.clone());

        // Setting a folder enables the copy. The remaining values default to the
        // SMTP settings so most deployments only need EMAIL_IMAP_SENT_FOLDER.
        let imap_sent = env::var("EMAIL_IMAP_SENT_FOLDER")
            .ok()
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
            .map(|sent_folder| ImapConfig {
                host: env::var("EMAIL_IMAP_HOST")
                    .ok()
                    .map(|v| v.trim().to_string())
                    .filter(|v| !v.is_empty())
                    .unwrap_or_else(|| host.clone()),
                port: env::var("EMAIL_IMAP_PORT")
                    .ok()
                    .and_then(|v| v.parse::<u16>().ok())
                    .unwrap_or(993),
                user: env::var("EMAIL_IMAP_USER")
                    .ok()
                    .map(|v| v.trim().to_string())
                    .filter(|v| !v.is_empty())
                    .unwrap_or_else(|| user.clone()),
                password: env::var("EMAIL_IMAP_PASSWORD")
                    .ok()
                    .filter(|v| !v.is_empty())
                    .unwrap_or_else(|| password.clone()),
                sent_folder,
            });

        Ok(EmailConfig {
            host,
            port,
            user,
            password,
            from_email: env::var("EMAIL_FROM").context("EMAIL_FROM must be set")?,
            helo_domain,
            use_implicit_tls,
            accept_invalid_certs,
            imap_sent,
        })
    }
}
