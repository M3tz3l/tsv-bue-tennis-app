//! Email service using SMTP for transactional and bulk mail delivery.

use crate::config::{EmailConfig, ImapConfig};
use crate::models::MailJobStore;
use lettre::{
    message::{
        header::{ContentType, HeaderName, HeaderValue},
        Attachment, Mailbox, Message, MultiPart, SinglePart,
    },
    transport::smtp::{
        authentication::Credentials,
        client::{Tls, TlsParameters},
        extension::ClientId,
    },
    AsyncSmtpTransport, AsyncTransport, Tokio1Executor,
};
use std::collections::HashMap;
use tracing::{debug, error, info, warn};

/// Escape HTML special characters to prevent XSS in email content
pub fn escape_html(input: &str) -> String {
    input
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

/// Wrap URLs in an already HTML-escaped string into clickable `<a>` tags.
/// Input must already be escaped via [`escape_html`]. URLs are detected by the
/// `http://`, `https://` or `www.` prefix and terminated at whitespace, HTML
/// markup (`<`, `>`) or trailing punctuation.
pub fn auto_link_html(input: &str) -> String {
    let mut out = String::with_capacity(input.len() + 32);
    let mut pos = 0;
    while pos < input.len() {
        let remaining = &input[pos..];
        let Some(rel) = find_earliest_url(remaining) else {
            out.push_str(remaining);
            break;
        };

        out.push_str(&remaining[..rel]);
        let url_start = pos + rel;
        let url_end = find_url_end(input, url_start);
        let url = &input[url_start..url_end];
        let href = if url.starts_with("www.") {
            format!("http://{url}")
        } else {
            url.to_string()
        };
        out.push_str(&format!(r#"<a href="{href}">{url}</a>"#));
        pos = url_end;
    }
    out
}

/// Wrap an already-rendered message in the greeting and signature. Shared by
/// the real send and the composer preview so both render identically.
pub fn build_body_html(
    safe_message: &str,
    recipient_first_name: &str,
    include_greeting: bool,
    signature_html: &str,
) -> String {
    let safe_name = escape_html(recipient_first_name);
    // A <div> keeps block content (lists, paragraphs) valid; wrapping it in a
    // <p> would nest blocks and make the parser insert empty paragraphs.
    if include_greeting {
        format!("<p>Hallo {safe_name},</p><div>{safe_message}</div>{signature_html}")
    } else {
        format!("<div>{safe_message}</div>{signature_html}")
    }
}

/// Plain-text counterpart of [`build_body_html`].
pub fn build_body_text(
    message: &str,
    recipient_first_name: &str,
    include_greeting: bool,
    signature_text: &str,
) -> String {
    if include_greeting {
        format!("Hallo {recipient_first_name},\n\n{message}\n\n{signature_text}")
    } else {
        format!("{message}\n\n{signature_text}")
    }
}

/// Return the byte offset at which the URL starting at `url_start` ends,
/// operating on UTF-8 character boundaries. Whitepsace, HTML markup or a
/// trailing punctuation run terminates the URL.
fn find_url_end(input: &str, url_start: usize) -> usize {
    let bytes = input.as_bytes();
    let mut j = url_start;
    while j < bytes.len() {
        let c = unsafe_char_at(input, j);
        // The input is already HTML-escaped, so `&lt;`, `&gt;`, `&quot;` and
        // `&#39;` represent `&`-terminated markup/attribute boundaries and must
        // not be swallowed into the URL. `&amp;` is left alone because a real
        // `&` inside a URL is serialized as `&amp;`.
        let rest = &bytes[j..];
        if rest.starts_with(b"&lt;")
            || rest.starts_with(b"&gt;")
            || rest.starts_with(b"&quot;")
            || rest.starts_with(b"&#39;")
        {
            return j;
        }
        if c.is_whitespace() || c == '<' || c == '>' {
            return j;
        }
        if is_trail_punct(c) {
            let run_end = scan_punct_run(input, j);
            if run_end >= bytes.len() {
                // Reaches the end: trailing run stays literal text.
                return j;
            }
            let next = unsafe_char_at(input, run_end);
            if next.is_whitespace() || next == '<' || next == '>' {
                return j;
            }
            // Non-trailing run belongs to the URL; resume past it in one step.
            j = run_end;
            continue;
        }
        j += utf8_char_len(bytes[j]);
    }
    input.len()
}

/// Minimum positive length of the UTF-8 character starting at `bytes[idx]`.
/// Only called on valid character boundaries.
fn utf8_char_len(lead: u8) -> usize {
    if lead < 0x80 {
        1
    } else if lead >> 5 == 0b110 {
        2
    } else if lead >> 4 == 0b1110 {
        3
    } else if lead >> 3 == 0b11110 {
        4
    } else {
        1
    }
}

/// First character of `input` starting at `idx`. Only called on valid boundaries.
fn unsafe_char_at(input: &str, idx: usize) -> char {
    input[idx..].chars().next().unwrap()
}

/// Byte offset just past the run of trailing-punctuation characters from `start`.
fn scan_punct_run(input: &str, start: usize) -> usize {
    let bytes = input.as_bytes();
    let mut k = start;
    while k < bytes.len() {
        let c = unsafe_char_at(input, k);
        if !is_trail_punct(c) {
            break;
        }
        k += utf8_char_len(bytes[k]);
    }
    k
}

fn is_trail_punct(c: char) -> bool {
    matches!(c, '.' | ',' | ';' | ':' | '!' | '?' | ')')
}

/// Return the byte offset (relative to `input`) of the earliest valid URL
/// candidate, searching across all supported prefixes. A candidate is rejected
/// when preceded by an ASCII alphanumeric character (i.e. it is embedded inside
/// a larger token such as `abchttps://x`). When a rejected candidate is skipped,
/// scanning continues past it so a later genuine URL is still found.
fn find_earliest_url(input: &str) -> Option<usize> {
    const PREFIXES: [&str; 3] = ["http://", "https://", "www."];
    let bytes = input.as_bytes();
    let mut best: Option<usize> = None;
    for p in PREFIXES {
        let mut search_from = 0;
        while let Some(rel) = input[search_from..].find(p) {
            let pos = search_from + rel;
            let valid = pos == 0 || !(bytes[pos - 1] as char).is_ascii_alphanumeric();
            if valid {
                if best.is_none_or(|b| pos < b) {
                    best = Some(pos);
                }
                break;
            }
            search_from = pos + p.len();
        }
    }
    best
}

#[cfg(test)]
mod tests {
    use super::{
        auto_link_html, build_body_html, build_message, build_message_with_bcc, EmailAttachment,
    };

    #[test]
    fn body_html_escapes_greeting_name_and_keeps_message() {
        let html = build_body_html("<p>Inhalt</p>", "A&B", true, "<p>Signatur</p>");

        assert!(html.contains("<p>Hallo A&amp;B,</p>"));
        assert!(html.contains("<p>Inhalt</p>"));
        assert!(html.contains("<p>Signatur</p>"));
    }

    #[test]
    fn links_plain_http_url() {
        assert_eq!(
            auto_link_html("Besuch https://example.com jetzt"),
            "Besuch <a href=\"https://example.com\">https://example.com</a> jetzt"
        );
    }

    #[test]
    fn links_www_with_http_prefix() {
        assert_eq!(
            auto_link_html("Siehe www.example.com/foo"),
            "Siehe <a href=\"http://www.example.com/foo\">www.example.com/foo</a>"
        );
    }

    #[test]
    fn does_not_link_alphanumeric_token() {
        assert_eq!(auto_link_html("abcwww.example.com"), "abcwww.example.com");
    }

    #[test]
    fn does_not_link_embedded_https_token() {
        assert_eq!(
            auto_link_html("abchttps://example.com"),
            "abchttps://example.com"
        );
    }

    #[test]
    fn does_not_link_embedded_http_token() {
        assert_eq!(
            auto_link_html("abcxhttp://example.com"),
            "abcxhttp://example.com"
        );
    }

    #[test]
    fn links_genuine_url_after_rejected_embedded_token() {
        assert_eq!(
            auto_link_html("abchttps://example.com und http://pdf.com/a"),
            "abchttps://example.com und <a href=\"http://pdf.com/a\">http://pdf.com/a</a>"
        );
    }

    #[test]
    fn links_earliest_of_mixed_url_types() {
        assert_eq!(
            auto_link_html("Siehe www.example.com/first und dann https://two.example"),
            concat!(
                "Siehe <a href=\"http://www.example.com/first\">www.example.com/first</a> ",
                "und dann <a href=\"https://two.example\">https://two.example</a>"
            )
        );
    }

    #[test]
    fn strips_trailing_sentence_punctuation() {
        assert_eq!(
            auto_link_html("Klick https://example.com."),
            "Klick <a href=\"https://example.com\">https://example.com</a>."
        );
    }

    #[test]
    fn strips_trailing_punctuation_run() {
        assert_eq!(
            auto_link_html("Siehe (https://example.com)."),
            "Siehe (<a href=\"https://example.com\">https://example.com</a>)."
        );
    }

    #[test]
    fn handles_non_ascii_whitespace_without_panicking() {
        assert_eq!(
            auto_link_html("https://example.com\u{00A0}weiter"),
            "<a href=\"https://example.com\">https://example.com</a>\u{00A0}weiter"
        );
    }

    #[test]
    fn keeps_non_trailing_punctuation_run_inside_url() {
        assert_eq!(
            auto_link_html("https://example.com/path..weiter"),
            "<a href=\"https://example.com/path..weiter\">https://example.com/path..weiter</a>"
        );
    }

    #[test]
    fn stops_before_escaped_quote_and_keeps_escaped_amp() {
        assert_eq!(
            auto_link_html("https://example.com?q=1&amp;x=2&quot;\"weiter\""),
            "<a href=\"https://example.com?q=1&amp;x=2\">https://example.com?q=1&amp;x=2</a>&quot;\"weiter\""
        );
    }

    #[test]
    fn stops_at_br_tag() {
        assert_eq!(
            auto_link_html("https://example.com<br/>weiter"),
            "<a href=\"https://example.com\">https://example.com</a><br/>weiter"
        );
    }

    #[test]
    fn leaves_escaped_html_unchanged_without_url() {
        assert_eq!(auto_link_html("a &lt; b &gt; c"), "a &lt; b &gt; c");
    }

    #[test]
    fn does_not_touch_plain_text() {
        assert_eq!(auto_link_html("Hallo Mitglieder"), "Hallo Mitglieder");
    }

    /// Header values longer than 78 chars are folded over CRLF + space, so unfold
    /// before asserting on them.
    fn formatted_and_unfolded(msg: &lettre::message::Message) -> String {
        String::from_utf8(msg.formatted())
            .unwrap()
            .replace("\r\n ", "")
    }

    #[test]
    fn bulk_message_sets_reply_to_and_list_unsubscribe() {
        let msg = build_message(
            "TSV BÜ Tennis App <no-reply@example.com>".parse().unwrap(),
            "member@example.com".parse().unwrap(),
            "Betreff",
            "<p>Hallo</p>",
            "Hallo",
            &[],
        )
        .unwrap();

        let raw = formatted_and_unfolded(&msg);
        assert!(
            raw.contains("Reply-To: Tennisabteilung <tennisabteilung@tsv-bad-ueberkingen.de>"),
            "missing Reply-To header:\n{raw}"
        );
        assert!(
            raw.contains(
                "List-Unsubscribe: <mailto:tennisabteilung@tsv-bad-ueberkingen.de?subject=Abmelden>"
            ),
            "missing List-Unsubscribe header:\n{raw}"
        );
    }

    #[test]
    fn bulk_message_sets_headers_with_attachments() {
        let attachments = [EmailAttachment {
            filename: "info.txt".to_string(),
            content_type: "text/plain".to_string(),
            data: b"hallo".to_vec(),
            content_id: None,
        }];

        let msg = build_message(
            "TSV BÜ Tennis App <no-reply@example.com>".parse().unwrap(),
            "member@example.com".parse().unwrap(),
            "Betreff",
            "<p>Hallo</p>",
            "Hallo",
            &attachments,
        )
        .unwrap();

        let raw = formatted_and_unfolded(&msg);
        assert!(
            raw.contains("Reply-To: Tennisabteilung <tennisabteilung@tsv-bad-ueberkingen.de>"),
            "missing Reply-To header:\n{raw}"
        );
        assert!(
            raw.contains(
                "List-Unsubscribe: <mailto:tennisabteilung@tsv-bad-ueberkingen.de?subject=Abmelden>"
            ),
            "missing List-Unsubscribe header:\n{raw}"
        );
    }

    #[test]
    fn bulk_copy_lists_recipients_in_bcc() {
        let bcc = [
            "one@example.com".parse().unwrap(),
            "two@example.com".parse().unwrap(),
        ];
        let msg = build_message_with_bcc(
            "TSV BÜ Tennis App <no-reply@example.com>".parse().unwrap(),
            "own@example.com".parse().unwrap(),
            &bcc,
            "Betreff",
            "<p>Hallo</p>",
            "Hallo",
            &[],
        )
        .unwrap();

        let raw = formatted_and_unfolded(&msg);
        assert!(
            raw.contains("Bcc:")
                && raw.contains("one@example.com")
                && raw.contains("two@example.com"),
            "missing Bcc recipients:\n{raw}"
        );
    }

    #[serial_test::serial]
    #[test]
    fn helo_domain_defaults_to_smtp_host() {
        std::env::set_var("EMAIL_PORT", "465");
        std::env::set_var("EMAIL_HOST", "mail.example.org");
        std::env::set_var("EMAIL_USER", "user");
        std::env::set_var("EMAIL_PASSWORD", "secret");
        std::env::set_var("EMAIL_FROM", "no-reply@example.org");
        std::env::remove_var("EMAIL_HELO_DOMAIN");

        let cfg = crate::config::EmailConfig::from_env().unwrap();
        assert_eq!(cfg.helo_domain, "mail.example.org");
    }

    #[serial_test::serial]
    #[test]
    fn helo_domain_honors_explicit_override() {
        std::env::set_var("EMAIL_PORT", "465");
        std::env::set_var("EMAIL_HOST", "relay.example.org");
        std::env::set_var("EMAIL_USER", "user");
        std::env::set_var("EMAIL_PASSWORD", "secret");
        std::env::set_var("EMAIL_FROM", "no-reply@example.org");
        std::env::set_var("EMAIL_HELO_DOMAIN", "mail.example.org");

        let cfg = crate::config::EmailConfig::from_env().unwrap();
        assert_eq!(cfg.helo_domain, "mail.example.org");

        std::env::remove_var("EMAIL_HELO_DOMAIN");
    }

    #[serial_test::serial]
    #[test]
    fn imap_sent_defaults_to_smtp_settings() {
        std::env::set_var("EMAIL_PORT", "465");
        std::env::set_var("EMAIL_HOST", "mail.example.org");
        std::env::set_var("EMAIL_USER", "user");
        std::env::set_var("EMAIL_PASSWORD", "secret");
        std::env::set_var("EMAIL_FROM", "no-reply@example.org");
        std::env::set_var("EMAIL_IMAP_SENT_FOLDER", "Sent");
        std::env::remove_var("EMAIL_IMAP_HOST");
        std::env::remove_var("EMAIL_IMAP_PORT");
        std::env::remove_var("EMAIL_IMAP_USER");
        std::env::remove_var("EMAIL_IMAP_PASSWORD");

        let cfg = crate::config::EmailConfig::from_env().unwrap();
        let imap = cfg.imap_sent.unwrap();
        assert_eq!(imap.host, "mail.example.org");
        assert_eq!(imap.port, 993);
        assert_eq!(imap.user, "user");
        assert_eq!(imap.password, "secret");
        assert_eq!(imap.sent_folder, "Sent");

        std::env::remove_var("EMAIL_IMAP_SENT_FOLDER");
    }
}

/// Represents a file attachment for an email
#[derive(Clone)]
pub struct EmailAttachment {
    pub filename: String,
    pub content_type: String,
    pub data: Vec<u8>,
    pub content_id: Option<String>, // For inline images
}

/// Options that tune how a bulk mail job is sent.
pub struct BulkMailOptions {
    pub subject: String,
    pub message: String,
    pub safe_message: String,
    pub signature_html: String,
    pub signature_text: String,
    pub include_greeting: bool,
    pub max_concurrency: usize,
    pub batch_size: usize,
    pub batch_delay: std::time::Duration,
    pub retries: usize,
    pub retry_delay: std::time::Duration,
}

fn record_send_result(
    result: Result<
        (tokio::task::Id, Result<String, (String, &'static str)>),
        tokio::task::JoinError,
    >,
    task_emails: &mut HashMap<tokio::task::Id, String>,
    total_sent: &mut usize,
    total_failed: &mut usize,
    failed_recipients: &mut Vec<String>,
) {
    match result {
        Ok((id, Ok(_))) => {
            task_emails.remove(&id);
            *total_sent += 1;
        }
        Ok((id, Err((addr, err)))) => {
            task_emails.remove(&id);
            warn!(error = %err, "Bulk mail failed");
            *total_failed += 1;
            failed_recipients.push(addr);
        }
        Err(error) => {
            let addr = task_emails.remove(&error.id()).unwrap_or_default();
            error!("Task join error in bulk send: {}", error);
            *total_failed += 1;
            if !addr.is_empty() {
                failed_recipients.push(addr);
            }
        }
    }
}

async fn write_job_progress(job_store: &MailJobStore, job_id: &str, sent: usize, failed: usize) {
    let mut jobs = job_store.write().await;
    if let Some(job) = jobs.get_mut(job_id) {
        job.sent = sent as i32;
        job.failed = failed as i32;
    }
}

pub struct EmailService {
    smtp_host: String,
    smtp_port: u16,
    smtp_user: String,
    smtp_password: String,
    helo_domain: String,
    use_implicit_tls: bool,
    from_email: String,
    disable_send: bool,
    accept_invalid_certs: bool,
    imap_sent: Option<ImapConfig>,
    frontend_url: String,
}

impl EmailService {
    pub fn new() -> Result<Self, anyhow::Error> {
        let email_config = EmailConfig::from_env()?;

        let disable_send = std::env::var("EMAIL_DISABLE_SEND")
            .ok()
            .map(|v| v.eq_ignore_ascii_case("true") || v == "1")
            .unwrap_or(false);

        // Same source and default as Config::from_env, read once here so the
        // reset-mail builder does not re-parse the whole environment per send.
        let frontend_url =
            std::env::var("FRONTEND_URL").unwrap_or_else(|_| "http://localhost:5173".to_string());

        Ok(EmailService {
            smtp_host: email_config.host,
            smtp_port: email_config.port,
            smtp_user: email_config.user,
            smtp_password: email_config.password,
            helo_domain: email_config.helo_domain,
            use_implicit_tls: email_config.use_implicit_tls,
            from_email: email_config.from_email,
            disable_send,
            accept_invalid_certs: email_config.accept_invalid_certs,
            imap_sent: email_config.imap_sent,
            frontend_url,
        })
    }

    /// Build TLS parameters, optionally accepting invalid certificates (for testing with self-signed certs).
    fn build_tls_params(&self) -> Result<TlsParameters, anyhow::Error> {
        let mut builder = TlsParameters::builder(self.smtp_host.clone());
        if self.accept_invalid_certs {
            builder = builder.dangerous_accept_invalid_certs(true);
        }
        Ok(builder.build()?)
    }

    /// Creates an async SMTP transport for bulk operations (non-blocking)
    fn create_async_transport(&self) -> Result<AsyncSmtpTransport<Tokio1Executor>, anyhow::Error> {
        let builder = if self.use_implicit_tls {
            let tls = self.build_tls_params()?;
            AsyncSmtpTransport::<Tokio1Executor>::builder_dangerous(&self.smtp_host)
                .port(self.smtp_port)
                .tls(Tls::Wrapper(tls))
        } else {
            let tls = self.build_tls_params()?;
            AsyncSmtpTransport::<Tokio1Executor>::builder_dangerous(&self.smtp_host)
                .port(self.smtp_port)
                .tls(Tls::Required(tls))
        };
        let builder = if !self.smtp_user.is_empty() {
            builder.credentials(Credentials::new(
                self.smtp_user.clone(),
                self.smtp_password.clone(),
            ))
        } else {
            builder
        };
        Ok(builder
            .hello_name(ClientId::Domain(self.helo_domain.clone()))
            .build())
    }

    /// Send bulk mail in batches with bounded concurrency per batch.
    /// Each batch uses a fresh SMTP transport to avoid server-side connection limits.
    /// Returns (sent_count, failed_count, failed_recipients).
    pub async fn send_bulk_mail_concurrent(
        &self,
        recipients: &[(String, String)], // (email, first_name)
        attachments: &[EmailAttachment],
        options: BulkMailOptions,
        job_store: MailJobStore,
        job_id: String,
    ) -> (usize, usize, Vec<String>) {
        let BulkMailOptions {
            subject,
            message,
            safe_message,
            signature_html,
            signature_text,
            include_greeting,
            max_concurrency,
            batch_size,
            batch_delay,
            retries,
            retry_delay,
        } = options;

        // A zero batch_size makes `chunks(0)` panic and a zero max_concurrency
        // leaves semaphore acquisition waiting indefinitely, so reject invalid
        // options before entering the send loop.
        if batch_size == 0 || max_concurrency == 0 {
            error!(
                "Invalid bulk mail options: batch_size={}, max_concurrency={}",
                batch_size, max_concurrency
            );
            return (
                0,
                recipients.len(),
                recipients.iter().map(|(e, _)| e.clone()).collect(),
            );
        }

        if self.disable_send {
            info!(
                "EMAIL_DISABLE_SEND=true - skipping bulk send to {} recipients",
                recipients.len()
            );
            return (recipients.len(), 0, Vec::new());
        }

        let from_address = format!("TSV BÜ Tennis App <{}>", self.from_email);
        let imap_sent = self.imap_sent.clone();
        // Share one copy of the attachment bytes across the concurrent tasks
        // instead of cloning them per recipient.
        let attachments = std::sync::Arc::new(
            attachments
                .iter()
                .map(|a| EmailAttachment {
                    filename: a.filename.clone(),
                    content_type: a.content_type.clone(),
                    data: a.data.clone(),
                    content_id: a.content_id.clone(),
                })
                .collect::<Vec<_>>(),
        );

        let mut total_sent = 0;
        let mut total_failed = 0;
        let mut all_failed_recipients = Vec::new();

        // Parse from address once — it's the same for all recipients
        let from_mailbox: Mailbox = match from_address.parse() {
            Ok(m) => m,
            Err(e) => {
                error!("Invalid from address '{}': {}", from_address, e);
                return (
                    0,
                    recipients.len(),
                    recipients.iter().map(|(e, _)| e.clone()).collect(),
                );
            }
        };

        for (batch_idx, chunk) in recipients.chunks(batch_size).enumerate() {
            if batch_idx > 0 {
                info!(
                    "Batch {} complete (sent={}, failed={}), waiting {:?} before next batch",
                    batch_idx, total_sent, total_failed, batch_delay
                );
                tokio::time::sleep(batch_delay).await;
            }

            info!(
                "Starting batch {}/{} ({} recipients)",
                batch_idx + 1,
                recipients.len().div_ceil(batch_size),
                chunk.len()
            );

            // Fresh transport per batch
            let transport = match self.create_async_transport() {
                Ok(t) => std::sync::Arc::new(t),
                Err(_) => {
                    error!(
                        batch = batch_idx + 1,
                        category = "smtp_transport_setup_failed",
                        "Failed to create SMTP transport for batch"
                    );
                    total_failed += chunk.len();
                    for (email, _) in chunk {
                        all_failed_recipients.push(email.clone());
                    }
                    // Write progress before skipping this batch
                    {
                        let mut jobs = job_store.write().await;
                        if let Some(job) = jobs.get_mut(&job_id) {
                            job.sent = total_sent as i32;
                            job.failed = total_failed as i32;
                        }
                    }
                    continue;
                }
            };

            let mut sends: tokio::task::JoinSet<Result<String, (String, &'static str)>> =
                tokio::task::JoinSet::new();
            let mut task_emails = HashMap::new();
            let mut in_flight = 0usize;

            for (email, first_name) in chunk {
                if in_flight >= max_concurrency {
                    if let Some(result) = sends.join_next_with_id().await {
                        record_send_result(
                            result,
                            &mut task_emails,
                            &mut total_sent,
                            &mut total_failed,
                            &mut all_failed_recipients,
                        );
                        in_flight -= 1;
                        write_job_progress(&job_store, &job_id, total_sent, total_failed).await;
                    }
                }

                let transport = transport.clone();
                let email_addr = email.clone();
                let task_email = email.clone();
                let first = first_name.clone();
                let from_mailbox = from_mailbox.clone();
                let subject = subject.clone();
                let message = message.clone();
                let safe_message = safe_message.clone();
                let signature_html = signature_html.clone();
                let signature_text = signature_text.clone();
                let attachments = std::sync::Arc::clone(&attachments);

                let abort = sends.spawn(async move {
                    let html_content =
                        build_body_html(&safe_message, &first, include_greeting, &signature_html);
                    let text_content =
                        build_body_text(&message, &first, include_greeting, &signature_text);

                    let to_mailbox: Mailbox = match email_addr.parse() {
                        Ok(m) => m,
                        Err(_) => return Err((email_addr, "invalid_recipient")),
                    };

                    // Rebuild the message for each attempt instead of cloning
                    // a fully built message (and its attachment bytes) on retry.
                    let result = send_with_retry(
                        &transport,
                        || {
                            build_message(
                                from_mailbox.clone(),
                                to_mailbox.clone(),
                                &subject,
                                &html_content,
                                &text_content,
                                attachments.as_slice(),
                            )
                            .map_err(|_| "message_build_failed")
                        },
                        retries,
                        retry_delay,
                        SMTP_SEND_TIMEOUT,
                    )
                    .await;
                    match result {
                        Ok(_) => Ok(email_addr),
                        Err(e) => Err((email_addr, e)),
                    }
                });
                task_emails.insert(abort.id(), task_email);
                in_flight += 1;
            }

            while let Some(result) = sends.join_next_with_id().await {
                record_send_result(
                    result,
                    &mut task_emails,
                    &mut total_sent,
                    &mut total_failed,
                    &mut all_failed_recipients,
                );
                write_job_progress(&job_store, &job_id, total_sent, total_failed).await;
            }
        }

        if let Some(imap) = imap_sent {
            if total_sent > 0 {
                let copy_to = if imap.user.contains('@') {
                    imap.user.clone()
                } else {
                    self.from_email.clone()
                };
                let failed: std::collections::HashSet<&str> =
                    all_failed_recipients.iter().map(String::as_str).collect();
                let bcc: Vec<Mailbox> = recipients
                    .iter()
                    .filter(|(email, _)| !failed.contains(email.as_str()))
                    .filter_map(|(email, _)| email.parse().ok())
                    .collect();
                match copy_to.parse::<Mailbox>() {
                    Ok(to_mailbox) => {
                        let html = build_body_html(
                            &safe_message,
                            "alle",
                            include_greeting,
                            &signature_html,
                        );
                        let text =
                            build_body_text(&message, "alle", include_greeting, &signature_text);
                        match build_message_with_bcc(
                            from_mailbox,
                            to_mailbox,
                            &bcc,
                            &subject,
                            &html,
                            &text,
                            attachments.as_slice(),
                        ) {
                            Ok(copy) => {
                                let raw = copy.formatted();
                                match tokio::time::timeout(
                                    IMAP_APPEND_TIMEOUT,
                                    append_to_sent(&imap, &raw),
                                )
                                .await
                                {
                                    Ok(Ok(())) => {}
                                    Ok(Err(err)) => warn!(
                                        error = %err,
                                        "Failed to save Rundmail copy to Sent folder"
                                    ),
                                    Err(_) => {
                                        warn!("Timed out saving Rundmail copy to Sent folder")
                                    }
                                }
                            }
                            Err(_) => {
                                warn!("Failed to build Rundmail copy for Sent folder")
                            }
                        }
                    }
                    Err(_) => warn!("Invalid Sent-copy recipient address"),
                }
            }
        }

        (total_sent, total_failed, all_failed_recipients)
    }

    pub async fn send_email(
        &self,
        to: &str,
        subject: &str,
        html_content: &str,
        text_content: &str,
    ) -> Result<(), anyhow::Error> {
        if self.disable_send {
            debug!("EMAIL_DISABLE_SEND=true - skipping SMTP send");
            return Ok(());
        }

        let from_mailbox: Mailbox = format!("TSV BÜ Tennis App <{}>", self.from_email)
            .parse()
            .map_err(|_| anyhow::anyhow!("invalid_sender"))?;
        let to_mailbox: Mailbox = to
            .parse()
            .map_err(|_| anyhow::anyhow!("invalid_recipient"))?;

        let email = Message::builder()
            .from(from_mailbox)
            .to(to_mailbox)
            .subject(subject)
            .multipart(
                lettre::message::MultiPart::alternative()
                    .singlepart(
                        lettre::message::SinglePart::builder()
                            .header(ContentType::TEXT_PLAIN)
                            .body(text_content.to_string()),
                    )
                    .singlepart(
                        lettre::message::SinglePart::builder()
                            .header(ContentType::TEXT_HTML)
                            .body(html_content.to_string()),
                    ),
            )
            .map_err(|_| anyhow::anyhow!("message_build_failed"))?;

        let transport = self
            .create_async_transport()
            .map_err(|_| anyhow::anyhow!("smtp_transport_setup_failed"))?;
        match send_once(&transport, email, SMTP_SEND_TIMEOUT).await {
            Ok(response) => {
                debug!(?response, "Email sent successfully");
                Ok(())
            }
            Err(category) => {
                error!(category, "Failed to send email");
                Err(anyhow::anyhow!("{category}"))
            }
        }
    }

    /// Send an email with attachments and/or inline images
    pub async fn send_email_with_attachments(
        &self,
        to: &str,
        subject: &str,
        html_content: &str,
        text_content: &str,
        attachments: &[EmailAttachment],
    ) -> Result<(), anyhow::Error> {
        if self.disable_send {
            debug!("EMAIL_DISABLE_SEND=true - skipping SMTP send");
            return Ok(());
        }

        let from_mailbox: Mailbox = format!("TSV BÜ Tennis App <{}>", self.from_email)
            .parse()
            .map_err(|_| anyhow::anyhow!("invalid_sender"))?;
        let to_mailbox: Mailbox = to
            .parse()
            .map_err(|_| anyhow::anyhow!("invalid_recipient"))?;

        let email = build_message(
            from_mailbox,
            to_mailbox,
            subject,
            html_content,
            text_content,
            attachments,
        )
        .map_err(|_| anyhow::anyhow!("message_build_failed"))?;

        let transport = self
            .create_async_transport()
            .map_err(|_| anyhow::anyhow!("smtp_transport_setup_failed"))?;
        match send_once(&transport, email, SMTP_SEND_TIMEOUT).await {
            Ok(response) => {
                debug!(
                    attachments = attachments.len(),
                    ?response,
                    "Email sent successfully"
                );
                Ok(())
            }
            Err(category) => {
                error!(category, "Failed to send email");
                Err(anyhow::anyhow!("{category}"))
            }
        }
    }

    pub async fn send_password_reset_email(
        &self,
        email: &str,
        reset_token: &str,
    ) -> Result<(), anyhow::Error> {
        let reset_url = format!("{}/reset-password?token={}", self.frontend_url, reset_token);

        let html_content = format!(
            r#"
            <div style="font-family: Arial, sans-serif; max-width: 600px; margin: 0 auto;">
                <h2 style="color: #333;">Passwort zurücksetzen</h2>
                <p>Sie haben eine Passwort-Zurücksetzung für Ihr TSV BÜ Tennis App Konto angefordert.</p>
                <p>Klicken Sie auf die Schaltfläche unten, um Ihr Passwort zurückzusetzen:</p>
                <a href="{reset_url}" style="background-color: #007bff; color: white; padding: 12px 24px; text-decoration: none; border-radius: 4px; display: inline-block; margin: 16px 0;">Passwort zurücksetzen</a>
                <p>Oder kopieren Sie diese URL und fügen Sie sie in Ihren Browser ein:</p>
                <p style="word-break: break-all; color: #666;">{reset_url}</p>
                <p style="color: #666; font-size: 14px;">Dieser Link läuft in 24 Stunden ab.</p>
                <p style="color: #666; font-size: 14px;">Falls Sie diese Anfrage nicht gestellt haben, ignorieren Sie diese E-Mail bitte.</p>
            </div>
            "#
        );

        let text_content = format!(
            r#"
Passwort zurücksetzen

Sie haben eine Passwort-Zurücksetzung für Ihr TSV BÜ Tennis App Konto angefordert.

Klicken Sie auf diesen Link, um Ihr Passwort zurückzusetzen: {reset_url}

Dieser Link läuft in 24 Stunden ab.

Falls Sie diese Anfrage nicht gestellt haben, ignorieren Sie diese E-Mail bitte.
            "#
        );

        self.send_email(
            email,
            "Passwort zurücksetzen - TSV BÜ Tennis App",
            &html_content,
            &text_content,
        )
        .await
    }
}

/// Upper bound for one SMTP send attempt. Lettre's own timeout covers the TCP
/// connect, not a stalled response read, so without this a job could stay
/// Running forever and keep the global bulk-send reservation.
const SMTP_SEND_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);
const IMAP_APPEND_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// Send one message, bounding the whole SMTP exchange (including a stalled
/// response read). Returns a stable category instead of the raw error.
async fn send_once(
    transport: &AsyncSmtpTransport<Tokio1Executor>,
    message: Message,
    timeout: std::time::Duration,
) -> Result<lettre::transport::smtp::response::Response, &'static str> {
    match tokio::time::timeout(timeout, transport.send(message)).await {
        Ok(Ok(response)) => Ok(response),
        Ok(Err(error)) => Err(smtp_error_category(&error)),
        Err(_) => Err("smtp_timeout"),
    }
}

/// Append a copy of a successfully sent message to the configured IMAP Sent
/// folder. Best-effort: a failure here must not mark the SMTP send as failed.
async fn append_to_sent(config: &ImapConfig, raw: &[u8]) -> Result<(), String> {
    let tcp = tokio::net::TcpStream::connect((config.host.as_str(), config.port))
        .await
        .map_err(|e| format!("imap connect: {e}"))?;
    let tls = async_native_tls::TlsConnector::new();
    let stream = tls
        .connect(config.host.as_str(), tcp)
        .await
        .map_err(|e| format!("imap tls: {e}"))?;
    append_to_sent_stream(stream, config, raw).await
}

async fn append_to_sent_stream<S>(stream: S, config: &ImapConfig, raw: &[u8]) -> Result<(), String>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + std::fmt::Debug + Send,
{
    let mut client = async_imap::Client::new(stream);
    let greeting = client
        .read_response()
        .await
        .map_err(|e| format!("imap greeting: {e}"))?;
    if greeting.is_none() {
        return Err("imap greeting missing".to_string());
    }
    let mut session = client
        .login(&config.user, &config.password)
        .await
        .map_err(|(e, _)| format!("imap login: {e}"))?;
    session
        .append(&config.sent_folder, Some(r"(\Seen)"), None, raw)
        .await
        .map_err(|e| format!("imap append: {e}"))?;
    let _ = session.logout().await;
    Ok(())
}

/// Build a lettre `Message` with optional attachments (shared by sync and async paths)
/// Send with a bounded number of retries for transient failures (e.g. the SMTP
/// server dropping the connection mid-conversation, reported by lettre as
/// "incomplete response"). Non-transient errors fail immediately.
async fn send_with_retry<F>(
    transport: &AsyncSmtpTransport<Tokio1Executor>,
    build_message: F,
    max_retries: usize,
    delay: std::time::Duration,
    timeout: std::time::Duration,
) -> Result<(), &'static str>
where
    F: Fn() -> Result<Message, &'static str>,
{
    let mut attempt = 0usize;
    loop {
        let message = build_message()?;
        let result = tokio::time::timeout(timeout, transport.send(message)).await;
        let result = match result {
            Ok(result) => result,
            Err(_) => {
                // Do not retry our own timeout: the server may have accepted
                // the message and only the reply stalled, so a retry could
                // deliver it twice. Failing this recipient finishes the job.
                warn!(
                    attempt,
                    category = "smtp_timeout",
                    "Bulk mail send timed out"
                );
                return Err("smtp_timeout");
            }
        };
        match result {
            Ok(_) => return Ok(()),
            Err(e) => {
                let category = smtp_error_category(&e);
                if attempt < max_retries && is_transient_smtp_error(&e) {
                    attempt += 1;
                    warn!(
                        attempt,
                        category,
                        retries_remaining = max_retries - attempt,
                        "Bulk mail send retrying after SMTP error"
                    );
                    tokio::time::sleep(delay).await;
                    continue;
                }
                return Err(category);
            }
        }
    }
}

/// Maps a lettre SMTP error to a stable category without exposing the raw
/// server reply. Lettre's `Display` output can include the recipient address
/// from a recipient-specific rejection.
fn smtp_error_category(err: &lettre::transport::smtp::Error) -> &'static str {
    if err.is_permanent() {
        "smtp_permanent_error"
    } else if err.is_transient() {
        "smtp_transient_error"
    } else if err.is_timeout() {
        "smtp_timeout"
    } else {
        "smtp_error"
    }
}

/// Decide whether an SMTP failure is safe to retry without risking a duplicate
/// delivery. Permanent 5xx replies are never retried. Transient 4xx replies and
/// timeouts are retried. For errors lettre does not classify structurally, only
/// clearly pre-submission connection failures (e.g. refused at connect) are
/// retried. A connection loss after the server accepted DATA — such as an
/// "incomplete response" when reading the final reply — means delivery is
/// indeterminate, so it is NOT retried to avoid sending the message twice.
fn is_transient_smtp_error(err: &lettre::transport::smtp::Error) -> bool {
    if err.is_permanent() {
        return false;
    }
    if err.is_transient() || err.is_timeout() {
        return true;
    }
    let msg = err.to_string().to_lowercase();
    msg.contains("connection refused") || msg.contains("could not connect")
}

/// Unsubscribe target for Rundmail (bulk) and test mail, per RFC 2369 (mailto form).
/// Mail is From a no-reply address, so unsubscribes route to the department mailbox.
const BULK_MAIL_LIST_UNSUBSCRIBE: &str =
    "<mailto:tennisabteilung@tsv-bad-ueberkingen.de?subject=Abmelden>";

/// Reply-To for Rundmail (bulk) and test mail. Kept distinct from the From address so
/// replies land in a monitored mailbox instead of the no-reply address.
fn reply_to_mailbox() -> Result<Mailbox, anyhow::Error> {
    Ok("Tennisabteilung <tennisabteilung@tsv-bad-ueberkingen.de>".parse()?)
}

/// Shared builder for Rundmail (bulk) and test mail: applies Reply-To and
/// List-Unsubscribe. Password-reset mail uses its own builder and stays bare.
fn build_message(
    from: Mailbox,
    to: Mailbox,
    subject: &str,
    html_content: &str,
    text_content: &str,
    attachments: &[EmailAttachment],
) -> Result<Message, anyhow::Error> {
    build_message_with_bcc(
        from,
        to,
        &[],
        subject,
        html_content,
        text_content,
        attachments,
    )
}

fn build_message_with_bcc(
    from: Mailbox,
    to: Mailbox,
    bcc: &[Mailbox],
    subject: &str,
    html_content: &str,
    text_content: &str,
    attachments: &[EmailAttachment],
) -> Result<Message, anyhow::Error> {
    let body = MultiPart::alternative()
        .singlepart(
            SinglePart::builder()
                .header(ContentType::TEXT_PLAIN)
                .body(text_content.to_string()),
        )
        .singlepart(
            SinglePart::builder()
                .header(ContentType::TEXT_HTML)
                .body(html_content.to_string()),
        );

    let reply_to = reply_to_mailbox()?;
    let mut builder = Message::builder().from(from).to(to);
    for bcc_mailbox in bcc {
        builder = builder.bcc(bcc_mailbox.clone());
    }
    if !bcc.is_empty() {
        builder = builder.keep_bcc();
    }
    let builder = builder.reply_to(reply_to).subject(subject);

    let mut message = if attachments.is_empty() {
        builder.multipart(body)?
    } else {
        let mut mixed = MultiPart::mixed().multipart(body);
        for att in attachments {
            let content_type: ContentType = att
                .content_type
                .parse()
                .unwrap_or(ContentType::parse("application/octet-stream").unwrap());
            if let Some(ref cid) = att.content_id {
                let part = SinglePart::builder()
                    .header(content_type)
                    .header(lettre::message::header::ContentId::from(format!("<{cid}>")))
                    .header(
                        lettre::message::header::ContentDisposition::inline_with_name(
                            &att.filename,
                        ),
                    )
                    .body(att.data.clone());
                mixed = mixed.singlepart(part);
            } else {
                let attachment =
                    Attachment::new(att.filename.clone()).body(att.data.clone(), content_type);
                mixed = mixed.singlepart(attachment);
            }
        }
        builder.multipart(mixed)?
    };

    // lettre has no typed List-Unsubscribe header, and its `Header` trait returns a
    // crate-private error type, so insert the raw header instead.
    message.headers_mut().insert_raw(HeaderValue::new(
        HeaderName::new_from_ascii_str("List-Unsubscribe"),
        BULK_MAIL_LIST_UNSUBSCRIBE.to_string(),
    ));

    Ok(message)
}

#[cfg(test)]
mod smtp_timeout_tests {
    use super::{send_once, send_with_retry, AsyncSmtpTransport, Message, Tokio1Executor};
    use std::time::Duration;

    async fn stalled_transport() -> (
        AsyncSmtpTransport<Tokio1Executor>,
        tokio::task::JoinHandle<()>,
    ) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (_socket, _) = listener.accept().await.unwrap();
            tokio::time::sleep(Duration::from_secs(5)).await;
        });
        let transport = AsyncSmtpTransport::<Tokio1Executor>::builder_dangerous("127.0.0.1")
            .port(port)
            .build();
        (transport, server)
    }

    fn message() -> Message {
        Message::builder()
            .from("Test <test@example.com>".parse().unwrap())
            .to("Dest <dest@example.com>".parse().unwrap())
            .subject("Test")
            .body("Hallo".to_string())
            .unwrap()
    }

    #[tokio::test]
    async fn send_with_retry_times_out_when_the_server_never_replies() {
        let (transport, server) = stalled_transport().await;
        let result = send_with_retry(
            &transport,
            || Ok(message()),
            0,
            Duration::ZERO,
            Duration::from_millis(100),
        )
        .await;
        assert_eq!(result, Err("smtp_timeout"));
        server.abort();
    }

    #[tokio::test]
    async fn send_once_times_out_when_the_server_never_replies() {
        let (transport, server) = stalled_transport().await;
        let result = send_once(&transport, message(), Duration::from_millis(100)).await;
        assert_eq!(result.err(), Some("smtp_timeout"));
        server.abort();
    }
}

#[cfg(test)]
mod imap_append_tests {
    use super::{append_to_sent_stream, ImapConfig};
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

    async fn mock_imap(stream: tokio::io::DuplexStream) {
        let (reader, mut writer) = tokio::io::split(stream);
        let mut reader = BufReader::new(reader);
        writer
            .write_all(b"* OK mock IMAP4rev1 ready\r\n")
            .await
            .unwrap();
        writer.flush().await.unwrap();

        let mut line = String::new();
        reader.read_line(&mut line).await.unwrap();
        let tag = line.split_once(' ').unwrap().0;
        writer
            .write_all(format!("{tag} OK LOGIN completed\r\n").as_bytes())
            .await
            .unwrap();
        writer.flush().await.unwrap();

        line.clear();
        reader.read_line(&mut line).await.unwrap();
        let tag = line.split_once(' ').unwrap().0.to_string();
        let open = line.rfind('{').unwrap();
        let close = line.rfind('}').unwrap();
        let len: usize = line[open + 1..close].parse().unwrap();
        writer.write_all(b"+ OK\r\n").await.unwrap();
        writer.flush().await.unwrap();
        let mut literal = vec![0u8; len + 2];
        reader.read_exact(&mut literal).await.unwrap();
        assert!(literal.ends_with(b"\r\n"));
        writer
            .write_all(format!("{tag} OK APPEND completed\r\n").as_bytes())
            .await
            .unwrap();
        writer.flush().await.unwrap();

        line.clear();
        reader.read_line(&mut line).await.unwrap();
        let tag = line.split_once(' ').unwrap().0;
        writer
            .write_all(format!("{tag} OK LOGOUT completed\r\n").as_bytes())
            .await
            .unwrap();
        writer.flush().await.unwrap();
    }

    #[tokio::test]
    async fn appends_message_to_sent_folder() {
        let config = ImapConfig {
            host: "localhost".to_string(),
            port: 993,
            user: "user".to_string(),
            password: "secret".to_string(),
            sent_folder: "Sent".to_string(),
        };
        let (client, server) = tokio::io::duplex(4096);
        let server = tokio::spawn(mock_imap(server));
        let result =
            append_to_sent_stream(client, &config, b"From: a@example.org\r\n\r\nHallo\r\n").await;
        assert_eq!(result, Ok(()));
        server.await.unwrap();
    }
}
