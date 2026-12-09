use anyhow::{Context, Result};
use chrono::Utc;
use log::{error, info};
use rusqlite::Connection;
use serde::Serialize;
use uuid::Uuid;

use crate::database::models::*;
use crate::database::repo;
use crate::email::ses;

#[derive(Debug, Clone, Serialize)]
pub struct CampaignSendResult {
    pub sent: u32,
    pub skipped: u32,
    pub errors: Vec<String>,
}

/// Sanitize a string for use in email headers — strip newlines to prevent header injection
fn sanitize_header(s: &str) -> String {
    s.replace(['\r', '\n'], "")
}

/// Loads everything needed for sending, validates it, and marks the campaign
/// as Sending. Runs in one transaction.
pub fn prepare_campaign(conn: &Connection, campaign_id: Uuid) -> Result<PreparedCampaign> {
    let mut campaign = repo::campaign(conn, campaign_id)?.context("Campaign not found")?;

    match campaign.status {
        CampaignStatus::Draft | CampaignStatus::Scheduled | CampaignStatus::Paused => {}
        _ => anyhow::bail!(
            "Campaign cannot be sent — current status: {:?}",
            campaign.status
        ),
    }

    if campaign
        .content
        .as_ref()
        .is_none_or(|c| c.trim().is_empty())
    {
        anyhow::bail!("Campaign has no email content");
    }

    if campaign.contact_list_ids.is_empty() {
        anyhow::bail!("Campaign has no contact lists assigned");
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
    let region = settings.ses_settings.region;
    let config_set = settings.ses_settings.tracking_config_set;

    let contacts = repo::campaign_recipients(conn, campaign_id)?;
    info!(
        "Campaign {}: {} contacts to send",
        campaign_id,
        contacts.len()
    );

    let before_send = campaign.clone();
    campaign.status = CampaignStatus::Sending;
    campaign.updated_at = Utc::now();
    repo::save_campaign(conn, &campaign)?;

    Ok(PreparedCampaign {
        campaign: before_send,
        contacts,
        access_key,
        secret_key,
        region,
        config_set,
    })
}

pub struct PreparedCampaign {
    pub campaign: Campaign,
    pub contacts: Vec<Contact>,
    pub access_key: String,
    pub secret_key: String,
    pub region: String,
    pub config_set: Option<String>,
}

/// Send emails — does NOT hold any storage lock. Pure network I/O.
pub async fn execute_send(
    prepared: &PreparedCampaign,
) -> Result<(CampaignSendResult, Vec<AnalyticsEvent>)> {
    let client =
        ses::build_ses_client(&prepared.access_key, &prepared.secret_key, &prepared.region).await?;

    let config_set = prepared.config_set.as_deref();
    let campaign_id_str = prepared.campaign.id.to_string();
    let from_address = format!(
        "{} <{}>",
        sanitize_header(&prepared.campaign.settings.from_name),
        sanitize_header(&prepared.campaign.settings.from_email)
    );
    let content = prepared.campaign.content.as_deref().unwrap_or("");

    let mut result = CampaignSendResult {
        sent: 0,
        skipped: 0,
        errors: Vec::new(),
    };
    let mut analytics_events: Vec<AnalyticsEvent> = Vec::new();
    let batch_size = 14;

    for (i, contact) in prepared.contacts.iter().enumerate() {
        let mut personalized_content = content.to_string();
        personalized_content = personalized_content
            .replace(
                "{{first_name}}",
                contact.first_name.as_deref().unwrap_or(""),
            )
            .replace("{{last_name}}", contact.last_name.as_deref().unwrap_or(""))
            .replace("{{email}}", &contact.email);

        let mut personalized_subject = prepared.campaign.subject.clone();
        personalized_subject = personalized_subject
            .replace(
                "{{first_name}}",
                contact.first_name.as_deref().unwrap_or(""),
            )
            .replace("{{last_name}}", contact.last_name.as_deref().unwrap_or(""))
            .replace("{{email}}", &contact.email);

        let unsubscribe_url = format!(
            "mailto:{}?subject=Unsubscribe&body=Please%20unsubscribe%20{}",
            sanitize_header(&prepared.campaign.settings.from_email),
            contact.email
        );
        personalized_content =
            personalized_content.replace("{{unsubscribe_url}}", &unsubscribe_url);

        if !personalized_content.contains("unsubscribe") {
            personalized_content.push_str(&format!(
                "<br/><hr style=\"border:none;border-top:1px solid #eee;margin:24px 0\"/><p style=\"font-size:12px;color:#999;text-align:center\">You received this email because you're subscribed. <a href=\"{}\" style=\"color:#999\">Unsubscribe</a></p>",
                unsubscribe_url
            ));
        }

        // Sanitize subject to prevent header injection
        let safe_subject = sanitize_header(&personalized_subject);

        match ses::send_email(
            &client,
            &from_address,
            &contact.email,
            &safe_subject,
            &personalized_content,
            None,
            config_set,
            Some(&campaign_id_str),
        )
        .await
        {
            Ok(_message_id) => {
                result.sent += 1;
                analytics_events.push(AnalyticsEvent {
                    event_type: EventType::Sent,
                    timestamp: Utc::now(),
                    contact_id: contact.id,
                    metadata: std::collections::HashMap::new(),
                });
            }
            Err(e) => {
                let err_msg = format!("{}: {}", contact.email, e);
                error!("Send failed: {}", err_msg);
                result.errors.push(err_msg);
            }
        }

        if (i + 1) % batch_size == 0 && i + 1 < prepared.contacts.len() {
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        }
    }

    Ok((result, analytics_events))
}
