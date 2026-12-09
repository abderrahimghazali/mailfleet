use anyhow::{bail, Context, Result};
use log::{error, info};
use rusqlite::Connection;
use serde::Serialize;
use std::future::Future;
use std::time::{Duration, Instant};
use uuid::Uuid;

use crate::database::db::Db;
use crate::database::models::*;
use crate::database::repo;
use crate::email::ses;

/// Sending pauses after this many failures in a row, since that usually
/// means a problem with the account rather than with one address.
const MAX_CONSECUTIVE_FAILURES: usize = 5;

#[derive(Debug, Clone, Serialize)]
pub struct CampaignSendResult {
    pub sent: u32,
    pub skipped: u32,
    pub errors: Vec<String>,
}

pub struct SendJob {
    pub campaign: Campaign,
    pub access_key: String,
    pub secret_key: String,
    pub region: String,
    pub config_set: Option<String>,
}

/// Sanitize a string for use in email headers — strip newlines to prevent header injection
fn sanitize_header(s: &str) -> String {
    s.replace(['\r', '\n'], "")
}

/// Validates the campaign, queues its recipients, and marks it as Sending.
/// A paused campaign keeps its queue, so only unsent recipients are mailed.
/// Runs in one transaction.
pub fn prepare_campaign(conn: &Connection, campaign_id: Uuid) -> Result<SendJob> {
    let campaign = repo::campaign(conn, campaign_id)?.context("Campaign not found")?;

    let resuming = match campaign.status {
        CampaignStatus::Draft | CampaignStatus::Scheduled => false,
        CampaignStatus::Paused => true,
        _ => bail!(
            "Campaign cannot be sent — current status: {:?}",
            campaign.status
        ),
    };

    if campaign
        .content
        .as_ref()
        .is_none_or(|c| c.trim().is_empty())
    {
        bail!("Campaign has no email content");
    }

    if campaign.contact_list_ids.is_empty() {
        bail!("Campaign has no contact lists assigned");
    }

    let settings = repo::settings(conn)?;
    let access_key = settings
        .ses_settings
        .access_key_id
        .context("AWS SES Access Key not configured")?;
    let secret_key = settings
        .ses_settings
        .secret_access_key
        .context("AWS SES Secret Key not configured")?;

    let queue = repo::send_progress(conn, campaign_id)?;
    if resuming && queue.pending + queue.sent + queue.failed > 0 {
        repo::retry_failed(conn, campaign_id)?;
    } else {
        repo::start_send(conn, campaign_id)?;
    }

    let pending = repo::send_progress(conn, campaign_id)?.pending;
    if pending == 0 {
        bail!("No active contacts left to send to");
    }
    info!("Campaign {}: {} contacts to send", campaign_id, pending);

    let mut sending = campaign.clone();
    sending.status = CampaignStatus::Sending;
    sending.updated_at = chrono::Utc::now();
    repo::save_campaign(conn, &sending)?;

    Ok(SendJob {
        campaign,
        access_key,
        secret_key,
        region: settings.ses_settings.region,
        config_set: settings.ses_settings.tracking_config_set,
    })
}

/// Sends the campaign's queued recipients through SES at the account's rate.
pub async fn send_queued(db: &Db, job: &SendJob) -> Result<CampaignSendResult> {
    let client = ses::build_ses_client(&job.access_key, &job.secret_key, &job.region).await?;
    let per_second = ses::max_send_rate(&client).await;
    let campaign_id = job.campaign.id.to_string();
    let from_address = format!(
        "{} <{}>",
        sanitize_header(&job.campaign.settings.from_name),
        sanitize_header(&job.campaign.settings.from_email)
    );

    let (client, from_address, campaign_id) = (&client, &from_address, &campaign_id);
    process_queue(
        db,
        &job.campaign,
        per_second,
        |to, subject, html| async move {
            ses::send_email(
                client,
                from_address,
                &to,
                &subject,
                &html,
                None,
                job.config_set.as_deref(),
                Some(campaign_id),
            )
            .await
        },
    )
    .await
}

/// Works through the queue, recording each result as it happens so a crash
/// loses at most the message in flight. Stops early if the campaign is no
/// longer Sending (paused or deleted), and pauses it after repeated failures.
/// `send` takes the recipient address, subject and HTML body, and returns the
/// provider's message id.
async fn process_queue<F>(
    db: &Db,
    campaign: &Campaign,
    per_second: usize,
    send: impl Fn(String, String, String) -> F,
) -> Result<CampaignSendResult>
where
    F: Future<Output = Result<String>>,
{
    let id = campaign.id;
    let mut result = CampaignSendResult {
        sent: 0,
        skipped: 0,
        errors: Vec::new(),
    };
    let mut consecutive_failures = 0;

    loop {
        let batch = db.with(|conn| {
            if !repo::is_sending(conn, id)? {
                return Ok(None);
            }
            repo::pending_recipients(conn, id, per_second).map(Some)
        })?;
        let Some(batch) = batch else {
            info!("Campaign {} is no longer sending; stopping", id);
            return Ok(result);
        };
        if batch.is_empty() {
            break;
        }

        let started = Instant::now();
        for recipient in &batch {
            let (subject, html) = personalize(campaign, recipient);
            match send(recipient.email.clone(), subject, html).await {
                Ok(message_id) => {
                    db.with(|conn| repo::record_sent(conn, id, &recipient.email, &message_id))?;
                    result.sent += 1;
                    consecutive_failures = 0;
                }
                Err(e) => {
                    let message = e.to_string();
                    error!("Send failed: {}: {}", recipient.email, message);
                    db.with(|conn| repo::record_failed(conn, id, &recipient.email, &message))?;
                    result
                        .errors
                        .push(format!("{}: {}", recipient.email, message));
                    consecutive_failures += 1;
                    if consecutive_failures >= MAX_CONSECUTIVE_FAILURES {
                        db.with(|conn| repo::finish_send(conn, id, &CampaignStatus::Paused))?;
                        bail!(
                            "Sending paused after {} failures in a row ({} sent). Last error: {}",
                            consecutive_failures,
                            result.sent,
                            message
                        );
                    }
                }
            }
        }

        // A full batch is one second's allowance.
        if batch.len() == per_second {
            tokio::time::sleep(Duration::from_secs(1).saturating_sub(started.elapsed())).await;
        }
    }

    // Nothing accepted at all means the send did not happen; leave it resumable.
    let sent_in_total = db.with(|conn| repo::send_progress(conn, id))?.sent;
    if sent_in_total == 0 {
        db.with(|conn| repo::finish_send(conn, id, &CampaignStatus::Paused))?;
        bail!(
            "No emails could be sent. First error: {}",
            result.errors.first().map_or("unknown", |e| e.as_str())
        );
    }
    db.with(|conn| repo::finish_send(conn, id, &CampaignStatus::Sent))?;
    Ok(result)
}

/// The subject and HTML body for one recipient.
fn personalize(campaign: &Campaign, recipient: &Recipient) -> (String, String) {
    let fill = |text: &str| {
        text.replace(
            "{{first_name}}",
            recipient.first_name.as_deref().unwrap_or(""),
        )
        .replace(
            "{{last_name}}",
            recipient.last_name.as_deref().unwrap_or(""),
        )
        .replace("{{email}}", &recipient.email)
    };

    let unsubscribe_url = format!(
        "mailto:{}?subject=Unsubscribe&body=Please%20unsubscribe%20{}",
        sanitize_header(&campaign.settings.from_email),
        recipient.email
    );
    let mut html = fill(campaign.content.as_deref().unwrap_or(""))
        .replace("{{unsubscribe_url}}", &unsubscribe_url);

    if !html.contains("unsubscribe") {
        html.push_str(&format!(
            "<br/><hr style=\"border:none;border-top:1px solid #eee;margin:24px 0\"/><p style=\"font-size:12px;color:#999;text-align:center\">You received this email because you're subscribed. <a href=\"{}\" style=\"color:#999\">Unsubscribe</a></p>",
            unsubscribe_url
        ));
    }

    // Sanitize subject to prevent header injection
    (sanitize_header(&fill(&campaign.subject)), html)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;
    use std::cell::RefCell;

    /// A database with one campaign whose list holds `emails`, and SES keys set.
    fn setup(emails: &[&str]) -> (Db, Uuid) {
        let db = Db::in_memory().unwrap();
        let campaign_id = db
            .with(|conn| {
                let mut settings = Settings::default();
                settings.ses_settings.access_key_id = Some("key".into());
                settings.ses_settings.secret_access_key = Some("secret".into());
                repo::save_settings(conn, &settings)?;

                let list = ContactList {
                    id: Uuid::new_v4(),
                    name: "List".into(),
                    description: String::new(),
                    created_at: Utc::now(),
                    updated_at: Utc::now(),
                    contact_count: 0,
                };
                repo::insert_contact_list(conn, &list)?;
                for email in emails {
                    repo::add_to_list(conn, list.id, email, Some("Ada"), None)?;
                }

                let campaign = Campaign {
                    id: Uuid::new_v4(),
                    name: "Launch".into(),
                    subject: "Hi {{first_name}}".into(),
                    content: Some("<p>Hello {{email}}</p>".into()),
                    template_id: None,
                    contact_list_ids: vec![list.id],
                    status: CampaignStatus::Draft,
                    scheduled_at: None,
                    created_at: Utc::now(),
                    updated_at: Utc::now(),
                    settings: CampaignSettings {
                        from_email: "a@b.co".into(),
                        from_name: "A".into(),
                        reply_to: None,
                    },
                };
                repo::save_campaign(conn, &campaign)?;
                Ok(campaign.id)
            })
            .unwrap();
        (db, campaign_id)
    }

    fn status(db: &Db, id: Uuid) -> CampaignStatus {
        db.with(|conn| Ok(repo::campaign(conn, id)?.unwrap().status))
            .unwrap()
    }

    fn progress(db: &Db, id: Uuid) -> (u32, u32, u32) {
        let p = db.with(|conn| repo::send_progress(conn, id)).unwrap();
        (p.pending, p.sent, p.failed)
    }

    fn block_on<T>(future: impl std::future::Future<Output = T>) -> T {
        tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap()
            .block_on(future)
    }

    /// Prepares and runs a send, with `send` standing in for SES.
    fn run<F>(
        db: &Db,
        id: Uuid,
        send: impl Fn(String, String, String) -> F,
    ) -> Result<CampaignSendResult>
    where
        F: Future<Output = Result<String>>,
    {
        let job = db.with(|conn| prepare_campaign(conn, id))?;
        block_on(process_queue(db, &job.campaign, 100, send))
    }

    #[test]
    fn sends_everyone_once_with_personalized_content() {
        let (db, id) = setup(&["a@example.com", "b@example.com"]);
        let seen = RefCell::new(Vec::new());

        let result = run(&db, id, |to, subject, html| {
            seen.borrow_mut().push((to, subject, html));
            async { Ok("msg".to_string()) }
        })
        .unwrap();

        assert_eq!(result.sent, 2);
        assert!(result.errors.is_empty());
        assert!(matches!(status(&db, id), CampaignStatus::Sent));
        assert_eq!(progress(&db, id), (0, 2, 0));
        let seen = seen.borrow();
        assert_eq!(seen[0].0, "a@example.com");
        assert_eq!(seen[0].1, "Hi Ada");
        assert!(seen[0].2.contains("Hello a@example.com"));

        // Already sent, so a second send is refused rather than repeated.
        assert!(db.with(|conn| prepare_campaign(conn, id)).is_err());
    }

    #[test]
    fn pauses_after_repeated_failures_and_resumes_without_resending() {
        let emails: Vec<String> = (0..8).map(|i| format!("user{i}@example.com")).collect();
        let (db, id) = setup(&emails.iter().map(String::as_str).collect::<Vec<_>>());

        // The first address goes through, then SES starts rejecting everything.
        let error = run(&db, id, |to, _, _| async move {
            if to == "user0@example.com" {
                Ok("msg".to_string())
            } else {
                bail!("rejected")
            }
        })
        .unwrap_err();
        assert!(error.to_string().contains("paused after 5 failures"));
        assert!(matches!(status(&db, id), CampaignStatus::Paused));
        assert_eq!(progress(&db, id), (2, 1, 5));

        let resumed = RefCell::new(Vec::new());
        let result = run(&db, id, |to, _, _| {
            resumed.borrow_mut().push(to);
            async { Ok("msg".to_string()) }
        })
        .unwrap();

        assert_eq!(result.sent, 7);
        assert!(!resumed.borrow().contains(&"user0@example.com".to_string()));
        assert!(matches!(status(&db, id), CampaignStatus::Sent));
        assert_eq!(progress(&db, id), (0, 8, 0));
        let stats = db
            .with(|conn| repo::campaign_analytics(conn, id))
            .unwrap()
            .unwrap();
        assert_eq!((stats.sent, stats.bounced), (8, 0));
    }

    #[test]
    fn a_send_where_nothing_goes_out_is_not_marked_sent() {
        let (db, id) = setup(&["a@example.com", "b@example.com"]);

        let error = run(&db, id, |_, _, _| async { bail!("sandbox") }).unwrap_err();
        assert!(error.to_string().contains("No emails could be sent"));
        assert!(matches!(status(&db, id), CampaignStatus::Paused));
        assert_eq!(progress(&db, id), (0, 0, 2));
    }

    #[test]
    fn stops_when_the_campaign_is_paused_mid_send() {
        let (db, id) = setup(&["a@example.com", "b@example.com", "c@example.com"]);
        let job = db.with(|conn| prepare_campaign(conn, id)).unwrap();

        // One recipient per batch, so the pause is seen before the second.
        let result = block_on(process_queue(&db, &job.campaign, 1, |_, _, _| async {
            db.with(|conn| repo::finish_send(conn, id, &CampaignStatus::Paused))?;
            Ok("msg".to_string())
        }))
        .unwrap();

        assert_eq!(result.sent, 1);
        assert!(matches!(status(&db, id), CampaignStatus::Paused));
        assert_eq!(progress(&db, id), (2, 1, 0));
    }

    #[test]
    fn a_resend_starts_a_fresh_queue() {
        let (db, id) = setup(&["a@example.com"]);
        run(&db, id, |_, _, _| async { Ok("msg".to_string()) }).unwrap();

        // "Resend" in the UI moves a sent campaign back to Draft.
        db.with(|conn| {
            let mut campaign = repo::campaign(conn, id)?.unwrap();
            campaign.status = CampaignStatus::Draft;
            repo::save_campaign(conn, &campaign)
        })
        .unwrap();

        let result = run(&db, id, |_, _, _| async { Ok("msg".to_string()) }).unwrap();
        assert_eq!(result.sent, 1);
        assert_eq!(progress(&db, id), (0, 1, 0));
    }
}
