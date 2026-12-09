use anyhow::{bail, Context};
use chrono::Utc;
use log::{error, info};
use tauri::State;
use uuid::Uuid;

use crate::database::{db::Db, models::*, repo};
use crate::email::{self, sender::CampaignSendResult};
use trust_dns_resolver::TokioAsyncResolver;

fn err(e: anyhow::Error) -> String {
    e.to_string()
}

fn parse_id(id: &str) -> Result<Uuid, String> {
    Uuid::parse_str(id).map_err(|e| e.to_string())
}

fn parse_status(status: &str) -> anyhow::Result<CampaignStatus> {
    Ok(match status.to_lowercase().as_str() {
        "draft" => CampaignStatus::Draft,
        "scheduled" => CampaignStatus::Scheduled,
        "sending" => CampaignStatus::Sending,
        "sent" => CampaignStatus::Sent,
        "paused" => CampaignStatus::Paused,
        _ => bail!("Invalid status"),
    })
}

// Campaign commands
#[tauri::command]
pub async fn get_campaigns(db: State<'_, Db>) -> Result<Vec<Campaign>, String> {
    db.with(repo::campaigns).map_err(err)
}

#[tauri::command]
pub async fn get_campaign_by_id(db: State<'_, Db>, id: String) -> Result<Option<Campaign>, String> {
    let id = parse_id(&id)?;
    db.with(|conn| repo::campaign(conn, id)).map_err(err)
}

#[tauri::command]
pub async fn create_campaign(
    db: State<'_, Db>,
    name: String,
    subject: String,
    from_email: String,
    from_name: String,
) -> Result<Campaign, String> {
    let campaign = Campaign {
        id: Uuid::new_v4(),
        name,
        subject,
        content: None,
        template_id: None,
        contact_list_ids: vec![],
        status: CampaignStatus::Draft,
        scheduled_at: None,
        created_at: Utc::now(),
        updated_at: Utc::now(),
        settings: CampaignSettings {
            from_email,
            from_name,
            reply_to: None,
        },
    };
    db.with(|conn| repo::save_campaign(conn, &campaign))
        .map_err(err)?;
    Ok(campaign)
}

/// Loads a campaign, applies `change`, and saves it, in one transaction.
fn change_campaign(
    db: &Db,
    id: &str,
    change: impl FnOnce(&mut Campaign) -> anyhow::Result<()>,
) -> Result<Campaign, String> {
    let id = parse_id(id)?;
    db.with(|conn| {
        let mut campaign = repo::campaign(conn, id)?.context("Campaign not found")?;
        change(&mut campaign)?;
        campaign.updated_at = Utc::now();
        repo::save_campaign(conn, &campaign)?;
        repo::campaign(conn, id)?.context("Campaign not found")
    })
    .map_err(err)
}

#[tauri::command]
pub async fn update_campaign(
    db: State<'_, Db>,
    id: String,
    name: Option<String>,
    subject: Option<String>,
    content: Option<String>,
    status: Option<String>,
) -> Result<Campaign, String> {
    change_campaign(&db, &id, |campaign| {
        if let Some(name) = name {
            campaign.name = name;
        }
        if let Some(subject) = subject {
            campaign.subject = subject;
        }
        if let Some(content) = content {
            campaign.content = Some(content);
        }
        if let Some(status) = status {
            campaign.status = parse_status(&status)?;
        }
        Ok(())
    })
}

#[tauri::command]
pub async fn delete_campaign(db: State<'_, Db>, id: String) -> Result<(), String> {
    let id = parse_id(&id)?;
    db.with(|conn| repo::delete_campaign(conn, id)).map_err(err)
}

// Contact List commands
#[tauri::command]
pub async fn get_contact_lists(db: State<'_, Db>) -> Result<Vec<ContactList>, String> {
    db.with(repo::contact_lists).map_err(err)
}

#[tauri::command]
pub async fn create_contact_list(
    db: State<'_, Db>,
    name: String,
    description: String,
) -> Result<ContactList, String> {
    let contact_list = ContactList {
        id: Uuid::new_v4(),
        name,
        description,
        created_at: Utc::now(),
        updated_at: Utc::now(),
        contact_count: 0,
    };
    db.with(|conn| repo::insert_contact_list(conn, &contact_list))
        .map_err(err)?;
    Ok(contact_list)
}

#[tauri::command]
pub async fn get_contact_list_by_id(
    db: State<'_, Db>,
    id: String,
) -> Result<Option<ContactList>, String> {
    let id = parse_id(&id)?;
    db.with(|conn| repo::contact_list(conn, id)).map_err(err)
}

#[tauri::command]
pub async fn update_contact_list(
    db: State<'_, Db>,
    id: String,
    name: String,
    description: String,
) -> Result<ContactList, String> {
    let id = parse_id(&id)?;
    db.with(|conn| {
        repo::update_contact_list(conn, id, &name, &description)?.context("Contact list not found")
    })
    .map_err(err)
}

#[tauri::command]
pub async fn delete_contact_list(db: State<'_, Db>, id: String) -> Result<(), String> {
    let id = parse_id(&id)?;
    db.with(|conn| {
        if !repo::delete_contact_list(conn, id)? {
            bail!("Contact list not found");
        }
        Ok(())
    })
    .map_err(err)
}

#[tauri::command]
pub async fn get_contacts_by_list_id(
    db: State<'_, Db>,
    list_id: String,
) -> Result<Vec<Contact>, String> {
    let list_id = parse_id(&list_id)?;
    db.with(|conn| repo::contacts_in_list(conn, list_id))
        .map_err(err)
}

/// With `list_id`, removes the contact from that list only, deleting the
/// contact when it is in no other list. Without it, deletes the contact.
#[tauri::command]
pub async fn delete_contact(
    db: State<'_, Db>,
    id: String,
    list_id: Option<String>,
) -> Result<(), String> {
    let id = parse_id(&id)?;
    let list_id = list_id.as_deref().map(parse_id).transpose()?;
    db.with(|conn| {
        if !repo::remove_contact(conn, id, list_id)? {
            bail!("Contact not found");
        }
        Ok(())
    })
    .map_err(err)
}

// Contact commands
/// Adds the address to the list. A contact is one address, so if it already
/// exists it is added to this list rather than duplicated.
#[tauri::command]
pub async fn create_contact(
    db: State<'_, Db>,
    email: String,
    first_name: Option<String>,
    last_name: Option<String>,
    list_id: String,
) -> Result<Contact, String> {
    let list_id = parse_id(&list_id)?;
    db.with(|conn| {
        repo::contact_list(conn, list_id)?.context("Contact list not found")?;
        repo::add_to_list(
            conn,
            list_id,
            &email,
            first_name.as_deref(),
            last_name.as_deref(),
        )?;
        repo::contact_by_email(conn, &email)?.context("Contact not found")
    })
    .map_err(err)
}

// Template commands
#[tauri::command]
pub async fn get_templates(db: State<'_, Db>) -> Result<Vec<Template>, String> {
    db.with(repo::templates).map_err(err)
}

#[tauri::command]
pub async fn create_template(
    db: State<'_, Db>,
    name: String,
    subject: String,
    html_content: String,
    text_content: Option<String>,
) -> Result<Template, String> {
    let template = Template {
        id: Uuid::new_v4(),
        name,
        subject,
        html_content,
        text_content,
        created_at: Utc::now(),
        updated_at: Utc::now(),
    };
    db.with(|conn| repo::save_template(conn, &template))
        .map_err(err)?;
    Ok(template)
}

#[tauri::command]
pub async fn update_template(
    db: State<'_, Db>,
    id: String,
    name: Option<String>,
    subject: Option<String>,
    html_content: Option<String>,
    text_content: Option<String>,
) -> Result<Template, String> {
    let id = parse_id(&id)?;
    db.with(|conn| {
        let mut template = repo::template(conn, id)?.context("Template not found")?;
        if let Some(name) = name {
            template.name = name;
        }
        if let Some(subject) = subject {
            template.subject = subject;
        }
        if let Some(html_content) = html_content {
            template.html_content = html_content;
        }
        if let Some(text_content) = text_content {
            template.text_content = Some(text_content);
        }
        template.updated_at = Utc::now();
        repo::save_template(conn, &template)?;
        Ok(template)
    })
    .map_err(err)
}

// Settings commands
#[tauri::command]
pub async fn get_settings(db: State<'_, Db>) -> Result<Settings, String> {
    db.with(repo::settings).map_err(err)
}

#[tauri::command]
#[allow(clippy::too_many_arguments)]
pub async fn update_settings(
    db: State<'_, Db>,
    ses_access_key: Option<String>,
    ses_secret_key: Option<String>,
    ses_region: Option<String>,
    default_from_email: Option<String>,
    default_from_name: Option<String>,
    theme: Option<String>,
    ai_provider: Option<String>,
    ai_api_key: Option<String>,
    ai_model: Option<String>,
    ai_custom_endpoint: Option<String>,
) -> Result<Settings, String> {
    db.with(|conn| {
        let mut settings = repo::settings(conn)?;

        if let Some(access_key) = ses_access_key {
            settings.ses_settings.access_key_id = Some(access_key);
        }
        if let Some(secret_key) = ses_secret_key {
            settings.ses_settings.secret_access_key = Some(secret_key);
        }
        if let Some(region) = ses_region {
            settings.ses_settings.region = region;
        }
        if let Some(email) = default_from_email {
            settings.app_settings.default_from_email = Some(email);
        }
        if let Some(name) = default_from_name {
            settings.app_settings.default_from_name = Some(name);
        }
        if let Some(theme_str) = theme {
            settings.app_settings.theme = match theme_str.as_str() {
                "dark" => Theme::Dark,
                _ => Theme::Light,
            };
        }
        if let Some(provider) = ai_provider {
            settings.ai_settings.provider = match provider.as_str() {
                "ClaudeCode" => crate::agent::models::AIProvider::ClaudeCode,
                "OpenAI" => crate::agent::models::AIProvider::OpenAI,
                "Custom" => crate::agent::models::AIProvider::Custom,
                _ => crate::agent::models::AIProvider::Anthropic,
            };
        }
        if let Some(key) = ai_api_key {
            settings.ai_settings.api_key = if key.is_empty() { None } else { Some(key) };
        }
        if let Some(model) = ai_model {
            settings.ai_settings.model = model;
        }
        if let Some(endpoint) = ai_custom_endpoint {
            settings.ai_settings.custom_endpoint = if endpoint.is_empty() {
                None
            } else {
                Some(endpoint)
            };
        }

        repo::save_settings(conn, &settings)?;
        Ok(settings)
    })
    .map_err(err)
}

// Analytics commands
#[tauri::command]
pub async fn get_campaign_analytics(
    db: State<'_, Db>,
    campaign_id: String,
) -> Result<Option<CampaignAnalytics>, String> {
    let campaign_id = parse_id(&campaign_id)?;
    db.with(|conn| repo::campaign_analytics(conn, campaign_id))
        .map_err(err)
}

#[tauri::command]
pub async fn get_all_analytics(db: State<'_, Db>) -> Result<Vec<CampaignAnalytics>, String> {
    db.with(repo::all_analytics).map_err(err)
}

// Template commands
#[tauri::command]
pub async fn get_template_by_id(db: State<'_, Db>, id: String) -> Result<Option<Template>, String> {
    let id = parse_id(&id)?;
    db.with(|conn| repo::template(conn, id)).map_err(err)
}

#[tauri::command]
pub async fn delete_template(db: State<'_, Db>, id: String) -> Result<(), String> {
    let id = parse_id(&id)?;
    db.with(|conn| repo::delete_template(conn, id)).map_err(err)
}

// Campaign enhancement commands
#[tauri::command]
pub async fn update_campaign_contact_lists(
    db: State<'_, Db>,
    id: String,
    list_ids: Vec<String>,
) -> Result<Campaign, String> {
    let list_ids = list_ids
        .iter()
        .map(|s| parse_id(s))
        .collect::<Result<Vec<_>, _>>()?;
    change_campaign(&db, &id, |campaign| {
        campaign.contact_list_ids = list_ids;
        Ok(())
    })
}

#[tauri::command]
pub async fn update_campaign_status(
    db: State<'_, Db>,
    id: String,
    status: String,
    scheduled_at: Option<String>,
) -> Result<Campaign, String> {
    change_campaign(&db, &id, |campaign| {
        campaign.status = parse_status(&status)?;
        if let Some(at) = scheduled_at {
            campaign.scheduled_at = Some(
                chrono::DateTime::parse_from_rfc3339(&at)
                    .map_err(|e| anyhow::anyhow!("Invalid date: {}", e))?
                    .with_timezone(&Utc),
            );
        }
        Ok(())
    })
}

/// The stored SES access key, secret key and settings.
fn ses_credentials(db: &Db) -> Result<(String, String, Settings), String> {
    let settings = db.with(repo::settings).map_err(err)?;
    let access_key = settings
        .ses_settings
        .access_key_id
        .clone()
        .ok_or("AWS SES Access Key not configured")?;
    let secret_key = settings
        .ses_settings
        .secret_access_key
        .clone()
        .ok_or("AWS SES Secret Key not configured")?;
    Ok((access_key, secret_key, settings))
}

// SES commands
#[tauri::command]
pub async fn verify_ses_credentials(
    access_key: String,
    secret_key: String,
    region: String,
) -> Result<bool, String> {
    info!("Verifying SES credentials for region {}", region);
    let client = email::ses::build_ses_client(&access_key, &secret_key, &region)
        .await
        .map_err(|e| {
            error!("Failed to build SES client: {}", e);
            format!("Failed to build SES client: {}", e)
        })?;

    email::ses::verify_credentials(&client)
        .await
        .map_err(|e| format!("SES verification failed: {}", e))?;

    Ok(true)
}

#[tauri::command]
pub async fn send_test_email(
    db: State<'_, Db>,
    to: String,
    subject: String,
    html_content: String,
    from_email: String,
    from_name: String,
) -> Result<String, String> {
    let (access_key, secret_key, settings) = ses_credentials(&db)?;

    let client =
        email::ses::build_ses_client(&access_key, &secret_key, &settings.ses_settings.region)
            .await
            .map_err(|e| format!("Failed to build SES client: {}", e))?;

    // Sanitize headers to prevent injection
    let safe_from = format!(
        "{} <{}>",
        from_name.replace(['\r', '\n'], ""),
        from_email.replace(['\r', '\n'], "")
    );
    let safe_subject = subject.replace(['\r', '\n'], "");

    let message_id = email::ses::send_email(
        &client,
        &safe_from,
        &to,
        &safe_subject,
        &html_content,
        None,
        None,
        None,
    )
    .await
    .map_err(|e| format!("Failed to send test email: {}", e))?;

    Ok(message_id)
}

#[tauri::command]
pub async fn send_campaign(
    db: State<'_, Db>,
    campaign_id: String,
) -> Result<CampaignSendResult, String> {
    info!("Sending campaign {}", campaign_id);
    let campaign_uuid = parse_id(&campaign_id)?;

    let prepared = db
        .with(|conn| email::sender::prepare_campaign(conn, campaign_uuid))
        .map_err(|e| {
            error!("Campaign prepare failed: {}", e);
            format!("Campaign send failed: {}", e)
        })?;

    let (result, analytics_events) = email::sender::execute_send(&prepared).await.map_err(|e| {
        error!("Campaign send failed: {}", e);
        format!("Campaign send failed: {}", e)
    })?;

    db.with(|conn| {
        repo::record_send(
            conn,
            campaign_uuid,
            result.sent,
            result.errors.len() as u32,
            &analytics_events,
        )
    })
    .map_err(|e| {
        error!("Campaign finalize failed: {}", e);
        format!("Failed to save campaign results: {}", e)
    })?;

    info!(
        "Campaign {} complete: {} sent, {} errors",
        campaign_id,
        result.sent,
        result.errors.len()
    );
    Ok(result)
}

// CSV Import
#[tauri::command]
pub async fn import_contacts_csv(
    db: State<'_, Db>,
    file_path: String,
    list_id: String,
    column_mapping: String,
    has_header: bool,
) -> Result<ImportResult, String> {
    let list_uuid = parse_id(&list_id)?;

    // Parse column mapping
    let mapping: std::collections::HashMap<String, usize> =
        serde_json::from_str(&column_mapping)
            .map_err(|e| format!("Invalid column mapping: {}", e))?;

    let email_col = mapping
        .get("email")
        .copied()
        .ok_or("Email column mapping is required")?;
    let first_name_col = mapping.get("first_name").copied();
    let last_name_col = mapping.get("last_name").copied();

    // Validate file path — must end in .csv
    if !file_path.to_lowercase().ends_with(".csv") {
        return Err("Only CSV files are allowed".to_string());
    }

    // Check file size — max 50 MB
    let metadata = tokio::fs::metadata(&file_path)
        .await
        .map_err(|e| format!("Cannot access file: {}", e))?;
    if metadata.len() > 50 * 1024 * 1024 {
        return Err("File too large (max 50 MB)".to_string());
    }

    info!("Importing CSV: {} ({} bytes)", file_path, metadata.len());

    // Read file
    let content = tokio::fs::read_to_string(&file_path)
        .await
        .map_err(|e| format!("Failed to read file: {}", e))?;

    let mut reader = csv::ReaderBuilder::new()
        .has_headers(has_header)
        .from_reader(content.as_bytes());

    let mut rows: Vec<(String, Option<String>, Option<String>)> = Vec::new();
    let mut errors: Vec<String> = Vec::new();
    let max_rows: usize = 100_000;

    for (row_idx, record) in reader.records().enumerate() {
        if row_idx >= max_rows {
            errors.push(format!("Import capped at {} rows", max_rows));
            break;
        }
        let record = match record {
            Ok(r) => r,
            Err(e) => {
                errors.push(format!("Row {}: {}", row_idx + 1, e));
                continue;
            }
        };

        let email = match record.get(email_col) {
            Some(e) if !e.trim().is_empty() => e.trim().to_string(),
            _ => {
                errors.push(format!("Row {}: missing email", row_idx + 1));
                continue;
            }
        };

        // Basic email validation
        if !email.contains('@') || !email.contains('.') {
            errors.push(format!("Row {}: invalid email '{}'", row_idx + 1, email));
            continue;
        }

        let field = |col: Option<usize>| {
            col.and_then(|col| record.get(col))
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
        };
        rows.push((email, field(first_name_col), field(last_name_col)));
    }

    // Addresses already in the list, or repeated in the file, are skipped.
    let (imported, skipped) = db
        .with(|conn| {
            repo::contact_list(conn, list_uuid)?.context("Contact list not found")?;
            let (mut imported, mut skipped) = (0u32, 0u32);
            for (email, first_name, last_name) in &rows {
                let added = repo::add_to_list(
                    conn,
                    list_uuid,
                    email,
                    first_name.as_deref(),
                    last_name.as_deref(),
                )?;
                if added {
                    imported += 1;
                } else {
                    skipped += 1;
                }
            }
            Ok((imported, skipped))
        })
        .map_err(err)?;

    Ok(ImportResult {
        imported,
        skipped,
        errors,
    })
}

// Tracking commands
#[tauri::command]
pub async fn setup_tracking(db: State<'_, Db>) -> Result<email::tracking::TrackingConfig, String> {
    let (access_key, secret_key, settings) = ses_credentials(&db)?;

    let config =
        email::tracking::setup_tracking(&access_key, &secret_key, &settings.ses_settings.region)
            .await
            .map_err(|e| format!("Tracking setup failed: {}", e))?;

    // Re-read the settings so changes made during the AWS calls are kept.
    db.with(|conn| {
        let mut settings = repo::settings(conn)?;
        settings.ses_settings.tracking_config_set = Some(config.configuration_set_name.clone());
        settings.ses_settings.tracking_queue_url = Some(config.sqs_queue_url.clone());
        repo::save_settings(conn, &settings)
    })
    .map_err(err)?;

    Ok(config)
}

#[tauri::command]
pub async fn poll_tracking_events(db: State<'_, Db>) -> Result<u32, String> {
    let (access_key, secret_key, settings) = ses_credentials(&db)?;
    let queue_url = settings
        .ses_settings
        .tracking_queue_url
        .as_ref()
        .ok_or("Tracking not configured. Run Setup Tracking first.")?;

    email::tracking::poll_events(
        &db,
        &access_key,
        &secret_key,
        &settings.ses_settings.region,
        queue_url,
    )
    .await
    .map_err(|e| format!("Poll failed: {}", e))
}

// Email validation
const DISPOSABLE_DOMAINS: &[&str] = &[
    "mailinator.com",
    "guerrillamail.com",
    "tempmail.com",
    "throwaway.email",
    "yopmail.com",
    "sharklasers.com",
    "guerrillamailblock.com",
    "grr.la",
    "dispostable.com",
    "trashmail.com",
    "fakeinbox.com",
    "mailnesia.com",
    "maildrop.cc",
    "discard.email",
    "temp-mail.org",
    "10minutemail.com",
    "tempail.com",
    "burnermail.io",
    "getnada.com",
    "mohmal.com",
    "emailondeck.com",
    "crazymailing.com",
    "tmail.ws",
];

const ROLE_PREFIXES: &[&str] = &[
    "admin",
    "info",
    "support",
    "sales",
    "contact",
    "noreply",
    "no-reply",
    "webmaster",
    "postmaster",
    "abuse",
    "help",
    "office",
    "mail",
    "billing",
    "marketing",
    "team",
    "hello",
    "enquiries",
];

#[tauri::command]
pub async fn validate_emails(emails: Vec<String>) -> Result<ValidationSummary, String> {
    if emails.len() > 5000 {
        return Err("Maximum 5,000 emails per validation request".to_string());
    }

    let resolver = TokioAsyncResolver::tokio_from_system_conf()
        .map_err(|e| format!("DNS resolver error: {}", e))?;

    let mut results = Vec::new();
    let mut valid = 0u32;
    let mut invalid = 0u32;
    let mut risky = 0u32;

    for email in &emails {
        let email = email.trim().to_lowercase();
        if email.is_empty() {
            continue;
        }

        // Format check
        let parts: Vec<&str> = email.split('@').collect();
        if parts.len() != 2 || parts[0].is_empty() || parts[1].is_empty() || !parts[1].contains('.')
        {
            invalid += 1;
            results.push(EmailValidationResult {
                email: email.clone(),
                valid_format: false,
                has_mx: false,
                is_disposable: false,
                is_role_based: false,
                status: "invalid".to_string(),
                reason: "Invalid email format".to_string(),
            });
            continue;
        }

        let local = parts[0];
        let domain = parts[1];

        let is_disposable = DISPOSABLE_DOMAINS.contains(&domain);
        let is_role_based = ROLE_PREFIXES.contains(&local);

        // MX record check with 5s timeout
        let mx_future = async {
            match resolver.mx_lookup(domain).await {
                Ok(mx) => mx.iter().next().is_some(),
                Err(_) => resolver.lookup_ip(domain).await.is_ok(),
            }
        };
        let has_mx: bool = tokio::time::timeout(std::time::Duration::from_secs(5), mx_future)
            .await
            .unwrap_or_default();

        if !has_mx {
            invalid += 1;
            results.push(EmailValidationResult {
                email,
                valid_format: true,
                has_mx: false,
                is_disposable,
                is_role_based,
                status: "invalid".to_string(),
                reason: "Domain has no mail server (no MX record)".to_string(),
            });
            continue;
        }

        if is_disposable {
            risky += 1;
            results.push(EmailValidationResult {
                email,
                valid_format: true,
                has_mx: true,
                is_disposable: true,
                is_role_based,
                status: "risky".to_string(),
                reason: "Disposable/temporary email provider".to_string(),
            });
            continue;
        }

        if is_role_based {
            risky += 1;
            results.push(EmailValidationResult {
                email,
                valid_format: true,
                has_mx: true,
                is_disposable: false,
                is_role_based: true,
                status: "risky".to_string(),
                reason: "Role-based email address".to_string(),
            });
            continue;
        }

        valid += 1;
        results.push(EmailValidationResult {
            email,
            valid_format: true,
            has_mx: true,
            is_disposable: false,
            is_role_based: false,
            status: "valid".to_string(),
            reason: "Valid email address".to_string(),
        });
    }

    Ok(ValidationSummary {
        total: results.len() as u32,
        valid,
        invalid,
        risky,
        results,
    })
}

#[tauri::command]
pub async fn validate_contact_list(
    db: State<'_, Db>,
    list_id: String,
) -> Result<ValidationSummary, String> {
    let list_id = parse_id(&list_id)?;
    let emails: Vec<String> = db
        .with(|conn| repo::contacts_in_list(conn, list_id))
        .map_err(err)?
        .into_iter()
        .map(|c| c.email)
        .collect();

    if emails.is_empty() {
        return Err("No contacts in this list".to_string());
    }

    validate_emails(emails).await
}

#[tauri::command]
pub fn get_log_path() -> Result<String, String> {
    let home = dirs::home_dir().ok_or("Could not find home directory")?;

    // Tauri log plugin uses: ~/Library/Logs/{bundle_identifier}/mailfleet.log
    let candidates = [
        home.join("Library/Logs/com.abderrahim.mailfleet/mailfleet.log"),
        home.join("Library/Logs/mailfleet/mailfleet.log"),
    ];

    for path in &candidates {
        if path.exists() {
            return Ok(path.to_string_lossy().to_string());
        }
    }

    // Return the expected path even if it doesn't exist yet
    Ok(candidates[0].to_string_lossy().to_string())
}
