use anyhow::Context;
use chrono::Utc;
use log::{error, info};
use tauri::State;
use uuid::Uuid;

use super::models::*;
use super::{context, providers};
use crate::database::db::Db;
use crate::database::models::*;
use crate::database::repo;

fn err(e: anyhow::Error) -> String {
    e.to_string()
}

fn parse_id(id: &str) -> Result<Uuid, String> {
    Uuid::parse_str(id).map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn get_agent_sessions(db: State<'_, Db>) -> Result<Vec<AgentSession>, String> {
    db.with(repo::agent_sessions).map_err(err)
}

#[tauri::command]
pub async fn create_agent_session(
    db: State<'_, Db>,
    title: String,
) -> Result<AgentSession, String> {
    let session = AgentSession {
        id: Uuid::new_v4(),
        title,
        messages: Vec::new(),
        created_at: Utc::now(),
        updated_at: Utc::now(),
    };
    db.with(|conn| repo::insert_agent_session(conn, &session))
        .map_err(err)?;
    Ok(session)
}

#[tauri::command]
pub async fn delete_agent_session(db: State<'_, Db>, id: String) -> Result<(), String> {
    let id = parse_id(&id)?;
    db.with(|conn| repo::delete_agent_session(conn, id))
        .map_err(err)
}

#[tauri::command]
pub async fn rename_agent_session(
    db: State<'_, Db>,
    id: String,
    title: String,
) -> Result<AgentSession, String> {
    let id = parse_id(&id)?;
    db.with(|conn| {
        repo::rename_agent_session(conn, id, &title)?;
        repo::agent_session(conn, id)?.context("Session not found")
    })
    .map_err(err)
}

#[tauri::command]
pub async fn check_claude_code_status() -> Result<serde_json::Value, String> {
    let claude_bin = super::providers::find_claude_binary().ok_or("Claude Code CLI not found")?;

    let home_dir = dirs::home_dir().unwrap_or_default();
    let expanded_path = format!(
        "/opt/homebrew/bin:/usr/local/bin:{}/.npm-global/bin:{}",
        home_dir.display(),
        std::env::var("PATH").unwrap_or_default()
    );

    let output = tokio::process::Command::new(&claude_bin)
        .args(["auth", "status"])
        .env("PATH", &expanded_path)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .output()
        .await
        .map_err(|e| format!("Failed to run claude: {}", e))?;

    if !output.status.success() {
        return Ok(serde_json::json!({ "loggedIn": false }));
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    serde_json::from_str(&stdout).map_err(|_| "Invalid response from Claude Code".to_string())
}

#[tauri::command]
pub async fn get_ai_provider_models(provider: String) -> Result<Vec<String>, String> {
    Ok(match provider.as_str() {
        "Anthropic" | "ClaudeCode" => vec![
            "claude-sonnet-4-20250514".to_string(),
            "claude-opus-4-20250514".to_string(),
            "claude-haiku-4-20250414".to_string(),
        ],
        "OpenAI" => vec![
            "gpt-5".to_string(),
            "gpt-5-mini".to_string(),
            "gpt-4.1".to_string(),
            "gpt-4.1-mini".to_string(),
            "gpt-4.1-nano".to_string(),
            "gpt-4o".to_string(),
            "gpt-4o-mini".to_string(),
            "o3".to_string(),
            "o3-mini".to_string(),
            "o3-pro".to_string(),
            "o4-mini".to_string(),
        ],
        _ => vec!["custom-model".to_string()],
    })
}

#[tauri::command]
pub async fn send_agent_message(
    app: tauri::AppHandle,
    db: State<'_, Db>,
    session_id: String,
    message: String,
) -> Result<AgentMessage, String> {
    info!("Agent message in session {}", session_id);
    let session_uuid = parse_id(&session_id)?;

    let user_msg = AgentMessage {
        id: Uuid::new_v4(),
        role: MessageRole::User,
        content: message,
        timestamp: Utc::now(),
    };

    // Phase 1: Save the user message and load what the AI call needs
    let (settings, system_prompt, history) = db
        .with(|conn| {
            let session = repo::agent_session(conn, session_uuid)?.context("Session not found")?;
            repo::append_agent_message(conn, session_uuid, &user_msg)?;

            // Sliding window: keep last 20 messages to control token usage
            let max_history = 20;
            let skip = session.messages.len().saturating_sub(max_history);
            let mut history: Vec<(MessageRole, String)> = session
                .messages
                .into_iter()
                .skip(skip)
                .map(|m| (m.role, m.content))
                .collect();
            history.push((MessageRole::User, user_msg.content.clone()));

            Ok((
                repo::settings(conn)?,
                context::build_system_prompt(conn)?,
                history,
            ))
        })
        .map_err(err)?;

    // Phase 2: Call AI API (database not held)
    let ai_response = providers::send_message(
        &app,
        &settings.ai_settings,
        &session_id,
        &system_prompt,
        &history,
    )
    .await
    .map_err(|e| {
        error!("AI API call failed: {}", e);
        format!("AI error: {}", e)
    })?;

    // Phase 3: Parse actions and execute them
    let mut final_response = ai_response.clone();

    // Check for [ACTION] blocks
    if let Some(action_start) = ai_response.find("[ACTION]") {
        if let Some(action_end) = ai_response.find("[/ACTION]") {
            let action_json = &ai_response[action_start + 8..action_end];
            match serde_json::from_str::<AgentAction>(action_json) {
                Ok(AgentAction::CreateTemplate {
                    name,
                    subject,
                    html_content,
                    text_content,
                }) => {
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
                    info!("Agent created template: {}", template.name);
                    final_response.push_str("\n\n> Template created successfully.");
                }
                Ok(AgentAction::CreateCampaign {
                    name,
                    subject,
                    from_email,
                    from_name,
                    contact_list_names,
                    html_content,
                }) => {
                    db.with(|conn| {
                        // Resolve contact list names to IDs
                        let lists = repo::contact_lists(conn)?;
                        let contact_list_ids: Vec<Uuid> = contact_list_names
                            .iter()
                            .filter_map(|name| {
                                lists
                                    .iter()
                                    .find(|l| l.name.to_lowercase() == name.to_lowercase())
                                    .map(|l| l.id)
                            })
                            .collect();

                        repo::save_campaign(
                            conn,
                            &Campaign {
                                id: Uuid::new_v4(),
                                name: name.clone(),
                                subject,
                                content: html_content,
                                template_id: None,
                                contact_list_ids,
                                status: CampaignStatus::Draft,
                                scheduled_at: None,
                                created_at: Utc::now(),
                                updated_at: Utc::now(),
                                settings: CampaignSettings {
                                    from_email,
                                    from_name,
                                    reply_to: None,
                                },
                            },
                        )
                    })
                    .map_err(err)?;
                    info!("Agent created campaign: {}", name);
                    final_response.push_str("\n\n> Campaign created successfully.");
                }
                Err(e) => {
                    error!("Failed to parse ACTION block: {} — raw: {}", e, action_json);
                    final_response.push_str("\n\n> Warning: I tried to create something but the request could not be processed. Please try again.");
                }
            }
        }
    }

    // Strip [ACTION] blocks from stored content to prevent re-sending to AI
    let stored_content = final_response
        .replace(
            &final_response
                .find("[ACTION]")
                .and_then(|start| {
                    final_response
                        .find("[/ACTION]")
                        .map(|end| final_response[start..end + 9].to_string())
                })
                .unwrap_or_default(),
            "",
        )
        .trim()
        .to_string();

    // Save assistant message (cleaned for history, full response returned to frontend)
    let assistant_msg = AgentMessage {
        id: Uuid::new_v4(),
        role: MessageRole::Assistant,
        content: stored_content,
        timestamp: Utc::now(),
    };

    db.with(|conn| {
        repo::append_agent_message(conn, session_uuid, &assistant_msg)?;

        // Auto-title: use first user message as title if still default
        let session = repo::agent_session(conn, session_uuid)?.context("Session not found")?;
        if session.title == "New Chat" && session.messages.len() <= 2 {
            if let Some(first_user) = session
                .messages
                .iter()
                .find(|m| matches!(m.role, MessageRole::User))
            {
                let title = if first_user.content.chars().count() > 40 {
                    let truncated: String = first_user.content.chars().take(40).collect();
                    format!("{}...", truncated)
                } else {
                    first_user.content.clone()
                };
                repo::rename_agent_session(conn, session_uuid, &title)?;
            }
        }
        Ok(())
    })
    .map_err(err)?;

    // Return full response to frontend (includes [ACTION]/[QUESTION] for rendering)
    let frontend_msg = AgentMessage {
        id: assistant_msg.id,
        role: MessageRole::Assistant,
        content: final_response,
        timestamp: assistant_msg.timestamp,
    };

    Ok(frontend_msg)
}
