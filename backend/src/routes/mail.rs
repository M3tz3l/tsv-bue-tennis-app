//! Bulk mail routes: test send, bulk dispatch, job status, recipient counts.

use axum::{
    extract::{Multipart, Path, Query, State},
    http::{HeaderMap, StatusCode},
    response::IntoResponse,
    routing::get,
    Json,
};
use tracing::{debug, error, info, warn};

use crate::auth;
use crate::email::{self, auto_link_html, escape_html};
use crate::models::{MailJob, MailJobStatus, Member, RecipientFilter};
use crate::state::AppState;
use crate::teable;
use crate::utils::extract_auth_claims_from_headers;

pub fn member_count_routes() -> axum::Router<AppState> {
    axum::Router::new()
        .route("/mail/recipient-counts", get(get_member_counts))
        .route("/mail/preview", axum::routing::post(preview_mail))
}

pub fn write_routes() -> axum::Router<AppState> {
    axum::Router::new()
        .route("/mail/test-send", axum::routing::post(send_test_mail))
        .route("/mail/send", axum::routing::post(send_bulk_mail))
        .layer(axum::extract::DefaultBodyLimit::max(MAX_MAIL_BODY_BYTES))
        .layer(axum::middleware::map_response(mail_error_json))
}

/// Turn empty 413 responses (body limit, attachment limits) into a JSON error
/// the composer can display.
async fn mail_error_json(response: axum::response::Response) -> axum::response::Response {
    use axum::response::IntoResponse;
    if response.status() == StatusCode::PAYLOAD_TOO_LARGE {
        return (
            StatusCode::PAYLOAD_TOO_LARGE,
            Json(serde_json::json!({
                "success": false,
                "message": format!(
                    "Die Anhänge sind zu groß (max. {} Dateien, {} MB pro Datei, {} MB gesamt).",
                    MAX_ATTACHMENT_COUNT,
                    MAX_ATTACHMENT_SIZE / (1024 * 1024),
                    MAX_TOTAL_ATTACHMENT_SIZE / (1024 * 1024)
                )
            })),
        )
            .into_response();
    }
    response
}

const MAX_ATTACHMENT_SIZE: usize = 5 * 1024 * 1024;
const MAX_ATTACHMENT_COUNT: usize = 5;
const MAX_TOTAL_ATTACHMENT_SIZE: usize = 20 * 1024 * 1024;
const MAX_MAIL_BODY_BYTES: usize = 25 * 1024 * 1024;
const BULK_MAIL_CONCURRENCY: usize = 3;
const BULK_MAIL_BATCH_SIZE: usize = 9;
const BULK_MAIL_BATCH_DELAY_SECS: u64 = 5;
const BULK_MAIL_RETRIES: usize = 3;
const BULK_MAIL_RETRY_DELAY_SECS: u64 = 3;
const BULK_SEND_BUSY_MESSAGE: &str =
    "Es läuft bereits ein Rundmail-Versand. Bitte warten Sie, bis er abgeschlossen ist.";

struct MailForm {
    subject: String,
    message: String,
    message_html: String,
    include_greeting: bool,
    attachments: Vec<email::EmailAttachment>,
    recipient_filter: String,
}

/// Build the HTML body from the rich-text editor output. The editor sends a
/// sanitized-by-schema document, but this is still untrusted input, so it is
/// cleaned again here. Clients that only send plain `message` keep the
/// escaped-newline rendering.
fn render_message_html(message: &str, message_html: &str) -> String {
    if message_html.trim().is_empty() {
        auto_link_html(&escape_html(message).replace('\n', "<br/>"))
    } else {
        ammonia::clean(message_html)
    }
}

/// True when any bulk send is still running (globally, one at a time).
// shortcut: the reservation lives in one process; use a shared store (DB/Redis)
// if the backend ever runs multiple instances.
fn has_active_job(jobs: &std::collections::HashMap<String, MailJob>) -> bool {
    jobs.values()
        .any(|job| matches!(job.status, MailJobStatus::Pending | MailJobStatus::Running))
}

/// Only the organizer who started a job may read its status.
fn owns_job(job: &MailJob, claims: &auth::AuthClaims) -> bool {
    job.user_id == claims.sub
}

fn job_not_found() -> (StatusCode, Json<serde_json::Value>) {
    (
        StatusCode::NOT_FOUND,
        Json(serde_json::json!({
            "success": false,
            "code": "job_not_found",
            "message": "Job nicht gefunden"
        })),
    )
}

/// Only finished jobs may be removed by the periodic cleanup; an active job
/// must keep its reservation until its task completes.
pub fn is_stale_terminal_job(job: &MailJob, cutoff: chrono::DateTime<chrono::Utc>) -> bool {
    matches!(job.status, MailJobStatus::Completed | MailJobStatus::Failed)
        && job.created_at <= cutoff
}

async fn parse_mail_multipart(mut multipart: Multipart) -> Result<MailForm, StatusCode> {
    let mut subject = String::new();
    let mut message = String::new();
    let mut message_html = String::new();
    let mut recipient_filter = String::from("all");
    let mut include_greeting = true;
    let mut attachments: Vec<email::EmailAttachment> = Vec::new();
    let mut attachment_bytes = 0usize;

    while let Some(field) = multipart
        .next_field()
        .await
        .map_err(|error| error.status())?
    {
        let name = field.name().unwrap_or("").to_string();
        match name.as_str() {
            "subject" => {
                subject = field.text().await.map_err(|error| error.status())?;
            }
            "message" => {
                message = field.text().await.map_err(|error| error.status())?;
            }
            "message_html" => {
                message_html = field.text().await.map_err(|error| error.status())?;
            }
            "recipient_filter" => {
                recipient_filter = field.text().await.map_err(|error| error.status())?;
            }
            "include_greeting" => {
                let val = field.text().await.map_err(|error| error.status())?;
                include_greeting = val != "false" && val != "0";
            }
            _ => {
                if attachments.len() >= MAX_ATTACHMENT_COUNT {
                    return Err(StatusCode::PAYLOAD_TOO_LARGE);
                }
                let file_name = field.file_name().unwrap_or("attachment").to_string();
                let content_type = field
                    .content_type()
                    .unwrap_or("application/octet-stream")
                    .to_string();
                let data = field.bytes().await.map_err(|error| error.status())?;
                if data.len() > MAX_ATTACHMENT_SIZE
                    || attachment_bytes + data.len() > MAX_TOTAL_ATTACHMENT_SIZE
                {
                    return Err(StatusCode::PAYLOAD_TOO_LARGE);
                }
                attachment_bytes += data.len();
                attachments.push(email::EmailAttachment {
                    filename: file_name,
                    content_type,
                    data: data.to_vec(),
                    content_id: None,
                });
            }
        }
    }

    Ok(MailForm {
        subject,
        message,
        message_html,
        include_greeting,
        attachments,
        recipient_filter,
    })
}

async fn require_orga_role(
    state: &AppState,
    claims: &auth::AuthClaims,
) -> Result<Member, StatusCode> {
    let user = teable::get_member_by_id_with_projection(
        &state.teable_config,
        &state.http_client,
        &claims.sub,
        Some(&["Vorname", "Nachname", "Email", "Rolle"][..]),
    )
    .await
    .map_err(|e| {
        error!("Mail: failed to load current member: {}", e);
        teable::status_for_error(&e)
    })?
    .ok_or(StatusCode::NOT_FOUND)?;

    // The role in the token is a snapshot, so use the live member role. A
    // demoted organizer keeps a stale token for up to 24 hours otherwise.
    if !user.has_role("orga") {
        warn!("Mail denied for user {} (missing orga role)", user.id);
        return Err(StatusCode::FORBIDDEN);
    }

    Ok(user)
}

/// Live organizer-role check with a short cache. This keeps 1.5s job polling
/// cheap without trusting a token role for up to 24 hours.
async fn require_orga_role_cached(
    state: &AppState,
    claims: &auth::AuthClaims,
) -> Result<(), StatusCode> {
    if let Some(is_orga) = state.role_cache.get(&claims.sub) {
        return if is_orga {
            Ok(())
        } else {
            Err(StatusCode::FORBIDDEN)
        };
    }

    match require_orga_role(state, claims).await {
        Ok(_) => {
            state.role_cache.set(&claims.sub, true);
            Ok(())
        }
        Err(StatusCode::FORBIDDEN) => {
            state.role_cache.set(&claims.sub, false);
            Err(StatusCode::FORBIDDEN)
        }
        Err(status) => Err(status),
    }
}

#[derive(serde::Deserialize)]
struct MailPreviewRequest {
    #[serde(default)]
    message: String,
    #[serde(default)]
    message_html: String,
    #[serde(default = "default_true")]
    include_greeting: bool,
    #[serde(default)]
    sender_first_name: String,
}

#[derive(serde::Serialize)]
struct MailPreviewResponse {
    success: bool,
    html: String,
}

fn default_true() -> bool {
    true
}

/// Render the same body the mail will send, so the composer preview does not
/// duplicate the greeting/signature templates. The sender's first name is
/// client-supplied because this is display-only; the real send always uses the
/// authenticated member's live profile.
async fn preview_mail(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(payload): Json<MailPreviewRequest>,
) -> Result<Json<MailPreviewResponse>, StatusCode> {
    let claims = extract_auth_claims_from_headers(&state.jwt_secret, &headers)?;
    let claims_orga = claims
        .role
        .as_deref()
        .is_some_and(|role| role.trim().eq_ignore_ascii_case("orga"));
    // Normally the token role is enough for a display-only preview. Fall back to
    // the cached live role only for stale tokens (e.g. a member promoted after
    // login) so we do not hit Teable on every debounced keystroke.
    if !claims_orga {
        require_orga_role_cached(&state, &claims).await?;
    }

    let safe_message = render_message_html(&payload.message, &payload.message_html);
    let (signature_html, _) = build_signature(&payload.sender_first_name);
    let html = email::build_body_html(
        &safe_message,
        "[Vorname]",
        payload.include_greeting,
        &signature_html,
    );

    Ok(Json(MailPreviewResponse {
        success: true,
        html,
    }))
}

/// Drop empty-email and duplicate-email recipients, matching how the bulk send
/// counts recipients. Keeps the composer's preview count in sync with the
/// actual job recipient count.
fn dedupe_recipients_by_email(recipients: Vec<Member>) -> Vec<Member> {
    let mut seen = std::collections::HashSet::new();
    recipients
        .into_iter()
        .filter(|r| {
            let normalized = r.email.trim().to_lowercase();
            !normalized.is_empty() && seen.insert(normalized)
        })
        .collect()
}

fn build_signature(sender_first_name: &str) -> (String, String) {
    let safe_name = escape_html(sender_first_name);
    let html = format!(
        r#"<p style="margin-top: 24px; padding-top: 16px; border-top: 1px solid #e5e7eb;">mit sportlichen Grüßen,<br/>{safe_name} / die Abteilungsleitung</p><p style="margin-top: 12px;"><strong>Tennisabteilung des TSV Bad Überkingen</strong><br/><a href="mailto:tennisabteilung@tsv-bad-ueberkingen.de">tennisabteilung@tsv-bad-ueberkingen.de</a></p>"#
    );
    let text = format!(
        "mit sportlichen Grüßen,\n{sender_first_name} / die Abteilungsleitung\n\nTennisabteilung des TSV Bad Überkingen\nE-Mail: tennisabteilung@tsv-bad-ueberkingen.de"
    );
    (html, text)
}

pub async fn send_test_mail(
    State(state): State<AppState>,
    headers: HeaderMap,
    multipart: Multipart,
) -> Result<impl IntoResponse, axum::http::StatusCode> {
    let claims = extract_auth_claims_from_headers(&state.jwt_secret, &headers)?;
    let user = require_orga_role(&state, &claims).await?;
    state.role_cache.set(&user.id, true);

    if user.email.trim().is_empty() {
        error!(
            "Send test mail denied for user {}: missing email in member record",
            user.id
        );
        return Err(StatusCode::BAD_REQUEST);
    }

    let form = parse_mail_multipart(multipart).await?;

    let subject = if form.subject.is_empty() {
        "TSV Tennis Test-Mail".to_string()
    } else {
        form.subject
    };
    let message = if form.message.is_empty() {
        "Dies ist eine Test-Mail aus dem neuen Rundmail-Modul.".to_string()
    } else {
        form.message
    };

    let safe_message = render_message_html(&message, &form.message_html);
    let (signature_html, signature_text) = build_signature(&user.first_name);

    let html_content = email::build_body_html(
        &safe_message,
        &user.first_name,
        form.include_greeting,
        &signature_html,
    );
    let text_content = email::build_body_text(
        &message,
        &user.first_name,
        form.include_greeting,
        &signature_text,
    );

    state
        .email_service
        .send_email_with_attachments(
            &user.email,
            &subject,
            &html_content,
            &text_content,
            &form.attachments,
        )
        .await
        .map_err(|e| {
            error!(user_id = %user.id, error = %e, "Send test mail failed");
            StatusCode::INTERNAL_SERVER_ERROR
        })?;

    info!(
        "Send test mail with {} attachment(s) succeeded for orga user {}",
        form.attachments.len(),
        user.id
    );

    Ok(Json(serde_json::json!({
        "success": true,
        "message": "Test mail sent successfully"
    })))
}

pub async fn send_bulk_mail(
    State(state): State<AppState>,
    headers: HeaderMap,
    multipart: Multipart,
) -> Result<impl IntoResponse, axum::http::StatusCode> {
    let claims = extract_auth_claims_from_headers(&state.jwt_secret, &headers)?;
    let user = require_orga_role(&state, &claims).await?;
    state.role_cache.set(&user.id, true);

    let form = parse_mail_multipart(multipart).await?;

    if form.subject.is_empty() || form.message.is_empty() {
        return Ok(Json(serde_json::json!({
            "success": false,
            "message": "Betreff und Nachricht sind erforderlich"
        })));
    }

    let recipient_filter: RecipientFilter = match form.recipient_filter.as_str() {
        "orga" => RecipientFilter::Orga,
        "all" | "active" => RecipientFilter::All,
        _ => {
            return Ok(Json(serde_json::json!({
                "success": false,
                "message": format!("Unknown recipient_filter: '{}'. Valid values: 'all', 'active', 'orga'", form.recipient_filter)
            })));
        }
    };

    // Cheap early check so a rejected send does not fetch all recipients first.
    if has_active_job(&*state.mail_jobs.read().await) {
        warn!("Bulk mail rejected early: another send is already running");
        return Ok(Json(serde_json::json!({
            "success": false,
            "message": BULK_SEND_BUSY_MESSAGE
        })));
    }

    // Fetch recipients, bounded: under Teable rate limiting the paginated
    // fetch can stall for minutes inside its retry loops, freezing the
    // composer on "Jetzt senden". Fail fast with a retry hint instead.
    const RECIPIENT_FETCH_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(45);
    let fetch = match recipient_filter {
        RecipientFilter::Orga => {
            teable::get_all_active_members(&state.teable_config, &state.http_client, Some("orga"))
        }
        RecipientFilter::All | RecipientFilter::Active => {
            teable::get_all_active_members(&state.teable_config, &state.http_client, None)
        }
    };
    let recipients = match tokio::time::timeout(RECIPIENT_FETCH_TIMEOUT, fetch).await {
        Ok(Ok(recipients)) => recipients,
        Ok(Err(e)) => {
            error!(
                "Send bulk mail: failed to fetch members for {:?}: {}",
                recipient_filter, e
            );
            return Err(teable::status_for_error(&e));
        }
        Err(_) => {
            warn!(
                "Send bulk mail: recipient fetch for {:?} timed out after {:?}",
                recipient_filter, RECIPIENT_FETCH_TIMEOUT
            );
            return Ok(Json(serde_json::json!({
                "success": false,
                "message": "Die Empfängerliste konnte nicht rechtzeitig geladen werden (Teable derzeit überlastet). Bitte versuchen Sie es gleich erneut."
            })));
        }
    };

    if recipients.is_empty() {
        warn!(
            "Send bulk mail: no recipients found for filter '{:?}'",
            recipient_filter
        );
        return Ok(Json(serde_json::json!({
            "success": false,
            "message": "No valid recipients found"
        })));
    }

    // Deduplicate recipients by email address
    let unique_recipients = dedupe_recipients_by_email(recipients);

    if unique_recipients.is_empty() {
        warn!(
            "Send bulk mail: no valid recipients after deduplication for filter '{:?}'",
            recipient_filter
        );
        return Ok(Json(serde_json::json!({
            "success": false,
            "message": "No valid recipients found"
        })));
    }

    let total = unique_recipients.len();

    // Pre-build template parts (done once, not per recipient)
    let safe_message = render_message_html(&form.message, &form.message_html);
    let (signature_html, signature_text) = build_signature(&user.first_name);

    // Prepare recipient data for the background task
    let recipient_data: Vec<(String, String)> = unique_recipients
        .into_iter()
        .map(|r| (r.email, r.first_name))
        .collect();

    // Create the job and register it under one lock so concurrent requests
    // cannot both start a send. Only one bulk send runs at a time.
    let job_id = uuid::Uuid::new_v4().to_string();
    {
        let mut jobs = state.mail_jobs.write().await;
        if has_active_job(&jobs) {
            warn!("Bulk mail rejected: another send is already running");
            return Ok(Json(serde_json::json!({
                "success": false,
                "message": BULK_SEND_BUSY_MESSAGE
            })));
        }
        jobs.insert(
            job_id.clone(),
            MailJob {
                id: job_id.clone(),
                user_id: user.id.clone(),
                status: MailJobStatus::Pending,
                total_recipients: total as i32,
                sent: 0,
                failed: 0,
                failed_recipients: Vec::new(),
                error: None,
                created_at: chrono::Utc::now(),
            },
        );
    }

    // Spawn background task
    let email_service = state.email_service.clone();
    let job_store = state.mail_jobs.clone();
    let jid = job_id.clone();
    let subject = form.subject;
    let message = form.message;
    let attachments = form.attachments;
    let include_greeting = form.include_greeting;

    tokio::spawn(async move {
        // Mark as running
        {
            let mut jobs = job_store.write().await;
            if let Some(job) = jobs.get_mut(&jid) {
                job.status = MailJobStatus::Running;
            }
        }

        // Run the actual send in a nested spawn so we can detect panics
        // via the JoinHandle (catch_unwind is not async-safe)
        let job_store_inner = job_store.clone();
        let jid_inner = jid.clone();
        let send_handle = tokio::spawn(async move {
            let options = email::BulkMailOptions {
                subject,
                message,
                safe_message,
                signature_html,
                signature_text,
                include_greeting,
                max_concurrency: BULK_MAIL_CONCURRENCY,
                batch_size: BULK_MAIL_BATCH_SIZE,
                batch_delay: std::time::Duration::from_secs(BULK_MAIL_BATCH_DELAY_SECS),
                retries: BULK_MAIL_RETRIES,
                retry_delay: std::time::Duration::from_secs(BULK_MAIL_RETRY_DELAY_SECS),
            };
            email_service
                .send_bulk_mail_concurrent(
                    &recipient_data,
                    &attachments,
                    options,
                    job_store_inner,
                    jid_inner,
                )
                .await
        });

        let result = send_handle.await;
        let mut jobs = job_store.write().await;
        if let Some(job) = jobs.get_mut(&jid) {
            match result {
                Ok((sent, failed, failed_recipients)) => {
                    if sent == 0 && failed > 0 {
                        job.status = MailJobStatus::Failed;
                        job.error = Some(format!("All {} emails failed to send", failed));
                    } else {
                        job.status = MailJobStatus::Completed;
                    }
                    job.sent = sent as i32;
                    job.failed = failed as i32;
                    job.failed_recipients = failed_recipients;
                    info!(
                        "Bulk mail job {} completed: sent={}, failed={}",
                        jid, sent, failed
                    );
                }
                Err(join_err) => {
                    job.status = MailJobStatus::Failed;
                    job.error = Some(format!("Background task panicked: {}", join_err));
                    error!("Bulk mail job {} panicked: {}", jid, join_err);
                }
            }
        }
    });

    info!(
        "Bulk mail job {} created for {} recipients by user {}",
        job_id, total, user.id
    );

    Ok(Json(serde_json::json!({
        "success": true,
        "job_id": job_id,
        "total_recipients": total,
        "message": format!("Mail-Versand gestartet für {} Empfänger", total),
    })))
}

pub async fn get_mail_job_status(
    State(state): State<AppState>,
    Path(job_id): Path<String>,
    headers: HeaderMap,
) -> Result<impl IntoResponse, (StatusCode, Json<serde_json::Value>)> {
    let claims =
        extract_auth_claims_from_headers(&state.jwt_secret, &headers).map_err(|status| {
            (
                status,
                Json(serde_json::json!({ "success": false, "message": "Nicht autorisiert" })),
            )
        })?;
    let job = {
        let jobs = state.mail_jobs.read().await;
        jobs.get(&job_id).cloned().ok_or_else(job_not_found)?
    };
    if !owns_job(&job, &claims) {
        // Wrong owner gets 404 so the response does not reveal whether the job
        // exists.
        return Err(job_not_found());
    }
    require_orga_role_cached(&state, &claims)
        .await
        .map_err(|status| {
            // A creator who is no longer an organizer gets the same response
            // as a missing job, so the client can clear the stale send guard.
            if status == StatusCode::FORBIDDEN || status == StatusCode::NOT_FOUND {
                job_not_found()
            } else {
                (
                    status,
                    Json(serde_json::json!({
                        "success": false,
                        "code": "forbidden",
                        "message": "Kein Zugriff"
                    })),
                )
            }
        })?;

    debug!(job_id = %job_id, status = ?job.status, "Mail job status lookup");
    Ok(Json(serde_json::json!({
        "success": true,
        "job": job,
    })))
}

#[derive(serde::Deserialize, Default)]
pub struct MemberCountsQuery {
    /// The confirmation step asks for a live count instead of the cache.
    #[serde(default)]
    refresh: bool,
}

pub async fn get_member_counts(
    State(state): State<AppState>,
    Query(query): Query<MemberCountsQuery>,
    headers: HeaderMap,
) -> Result<impl IntoResponse, axum::http::StatusCode> {
    let claims = extract_auth_claims_from_headers(&state.jwt_secret, &headers)?;
    require_orga_role_cached(&state, &claims).await?;

    // Every cache refresh respects a short floor, so neither `?refresh=true` nor
    // repeated normal requests can hammer Teable during an outage. Failed
    // attempts count too.
    const REFRESH_FLOOR: std::time::Duration = std::time::Duration::from_secs(5);
    // Pre-lock optimization: return a fresh cache without waiting for the lock.
    let cached = if query.refresh {
        state.member_counts.get_within(REFRESH_FLOOR)
    } else {
        state.member_counts.get()
    };
    if let Some((all, orga)) = cached {
        return Ok(Json(serde_json::json!({
            "success": true,
            "data": { "all": all, "orga": orga }
        })));
    }

    // Serialize refreshes so concurrent expired-cache misses perform a single
    // Teable fetch instead of N. Re-check the cache once the lock is held.
    let _refresh_guard = state.member_counts.lock_refresh().await;
    let cached = if query.refresh {
        state.member_counts.get_within(REFRESH_FLOOR)
    } else {
        state.member_counts.get()
    };
    if let Some((all, orga)) = cached {
        return Ok(Json(serde_json::json!({
            "success": true,
            "data": { "all": all, "orga": orga }
        })));
    }

    // Check the floor and record the attempt under the lock, immediately before
    // the fetch, so no request can start a fetch too soon after another.
    if !state.member_counts.begin_refresh(REFRESH_FLOOR) {
        return Err(StatusCode::TOO_MANY_REQUESTS);
    }

    // Fetch all active members count using Teable filtering
    let all_members =
        teable::get_all_active_members(&state.teable_config, &state.http_client, None)
            .await
            .map_err(|e| {
                error!("Failed to fetch all member counts: {}", e);
                teable::status_for_error(&e)
            })?;

    // Fetch orga members count using Teable role filtering
    let orga_members =
        teable::get_all_active_members(&state.teable_config, &state.http_client, Some("orga"))
            .await
            .map_err(|e| {
                error!("Failed to fetch orga member counts: {}", e);
                teable::status_for_error(&e)
            })?;

    let all = dedupe_recipients_by_email(all_members).len();
    let orga = dedupe_recipients_by_email(orga_members).len();
    state.member_counts.set((all, orga));

    Ok(Json(serde_json::json!({
        "success": true,
        "data": {
            "all": all,
            "orga": orga
        }
    })))
}

#[cfg(test)]
mod tests {
    use super::{has_active_job, is_stale_terminal_job, owns_job, render_message_html};
    use crate::auth::AuthClaims;
    use crate::models::{MailJob, MailJobStatus};
    use std::collections::HashMap;

    #[test]
    fn rich_message_is_sanitized_and_keeps_formatting() {
        let html = render_message_html(
            "Hallo",
            "<p><strong>Fett</strong></p><ul><li>Punkt</li></ul><script>alert(1)</script>",
        );

        assert!(html.contains("<strong>Fett</strong>"));
        assert!(html.contains("<li>Punkt</li>"));
        assert!(!html.contains("<script>"));
    }

    #[test]
    fn message_without_html_falls_back_to_escaped_plain_text() {
        let html = render_message_html("Zeile 1\nZeile 2 <b>", "");

        assert_eq!(html, "Zeile 1<br/>Zeile 2 &lt;b&gt;");
    }

    fn job_at(
        id: &str,
        status: MailJobStatus,
        created_at: chrono::DateTime<chrono::Utc>,
    ) -> MailJob {
        MailJob {
            id: id.into(),
            user_id: "orga-1".into(),
            status,
            total_recipients: 0,
            sent: 0,
            failed: 0,
            failed_recipients: vec![],
            error: None,
            created_at,
        }
    }

    fn job(id: &str, status: MailJobStatus) -> MailJob {
        job_at(id, status, chrono::Utc::now())
    }

    fn claims(user_id: &str, role: Option<&str>) -> AuthClaims {
        AuthClaims {
            sub: user_id.into(),
            role: role.map(Into::into),
            exp: 0,
            iat: 0,
        }
    }

    #[test]
    fn job_ownership_only_matches_the_creator() {
        let job = job("job-1", MailJobStatus::Completed);

        assert!(owns_job(&job, &claims("orga-1", Some("orga"))));
        assert!(owns_job(&job, &claims("orga-1", None)));
        assert!(!owns_job(&job, &claims("orga-2", Some("orga"))));
    }

    #[test]
    fn pending_or_running_jobs_block_new_sends() {
        let mut running = HashMap::new();
        running.insert("a".into(), job("a", MailJobStatus::Running));
        assert!(has_active_job(&running));

        let mut pending = HashMap::new();
        pending.insert("b".into(), job("b", MailJobStatus::Pending));
        assert!(has_active_job(&pending));

        let mut finished = HashMap::new();
        finished.insert("c".into(), job("c", MailJobStatus::Completed));
        finished.insert("d".into(), job("d", MailJobStatus::Failed));
        assert!(!has_active_job(&finished));
    }

    #[test]
    fn cleanup_only_removes_old_terminal_jobs() {
        let cutoff = chrono::Utc::now();
        let old = cutoff - chrono::Duration::hours(2);

        assert!(is_stale_terminal_job(
            &job_at("done", MailJobStatus::Completed, old),
            cutoff
        ));
        assert!(is_stale_terminal_job(
            &job_at("failed", MailJobStatus::Failed, old),
            cutoff
        ));
        assert!(!is_stale_terminal_job(
            &job_at("running", MailJobStatus::Running, old),
            cutoff
        ));
        assert!(!is_stale_terminal_job(
            &job_at("pending", MailJobStatus::Pending, old),
            cutoff
        ));
        assert!(!is_stale_terminal_job(
            &job_at(
                "recent",
                MailJobStatus::Completed,
                cutoff + chrono::Duration::seconds(1),
            ),
            cutoff
        ));
    }
}
