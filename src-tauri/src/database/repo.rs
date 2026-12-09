use crate::agent::models::{AgentMessage, AgentSession};
use crate::database::models::*;
use anyhow::{bail, Result};
use chrono::{DateTime, SecondsFormat, Utc};
use rusqlite::{params, types::Type, Connection, OptionalExtension, Row};
use serde::{de::DeserializeOwned, Serialize};
use uuid::Uuid;

pub fn ts(dt: &DateTime<Utc>) -> String {
    dt.to_rfc3339_opts(SecondsFormat::Micros, true)
}

/// The name of a unit enum variant, as serde writes it.
pub fn variant<T: Serialize>(value: &T) -> Result<String> {
    match serde_json::to_value(value)? {
        serde_json::Value::String(name) => Ok(name),
        other => bail!("Expected a unit enum variant, got {other}"),
    }
}

fn conversion<E>(index: usize, error: E) -> rusqlite::Error
where
    E: std::error::Error + Send + Sync + 'static,
{
    rusqlite::Error::FromSqlConversionFailure(index, Type::Text, Box::new(error))
}

fn uuid_at(row: &Row, index: usize) -> rusqlite::Result<Uuid> {
    let text: String = row.get(index)?;
    Uuid::parse_str(&text).map_err(|e| conversion(index, e))
}

fn uuids_at(row: &Row, index: usize) -> rusqlite::Result<Vec<Uuid>> {
    let text: Option<String> = row.get(index)?;
    text.unwrap_or_default()
        .split(',')
        .filter(|part| !part.is_empty())
        .map(|part| Uuid::parse_str(part).map_err(|e| conversion(index, e)))
        .collect()
}

fn time_from(index: usize, text: &str) -> rusqlite::Result<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(text)
        .map(|dt| dt.with_timezone(&Utc))
        .map_err(|e| conversion(index, e))
}

fn time_at(row: &Row, index: usize) -> rusqlite::Result<DateTime<Utc>> {
    let text: String = row.get(index)?;
    time_from(index, &text)
}

fn enum_at<T: DeserializeOwned>(row: &Row, index: usize) -> rusqlite::Result<T> {
    let text: String = row.get(index)?;
    serde_json::from_value(serde_json::Value::String(text)).map_err(|e| conversion(index, e))
}

fn query_all<T>(
    conn: &Connection,
    sql: &str,
    params: impl rusqlite::Params,
    map: impl FnMut(&Row) -> rusqlite::Result<T>,
) -> Result<Vec<T>> {
    let mut statement = conn.prepare_cached(sql)?;
    let rows = statement.query_map(params, map)?;
    Ok(rows.collect::<rusqlite::Result<Vec<T>>>()?)
}

// Campaigns

const CAMPAIGN_SELECT: &str = "
    SELECT c.id, c.name, c.subject, c.content, c.template_id, c.status, c.scheduled_at,
           c.created_at, c.updated_at, c.from_email, c.from_name, c.reply_to,
           (SELECT group_concat(list_id ORDER BY position)
              FROM campaign_lists WHERE campaign_id = c.id)
    FROM campaigns c";

fn campaign_from_row(row: &Row) -> rusqlite::Result<Campaign> {
    let template_id: Option<String> = row.get(4)?;
    let scheduled_at: Option<String> = row.get(6)?;
    Ok(Campaign {
        id: uuid_at(row, 0)?,
        name: row.get(1)?,
        subject: row.get(2)?,
        content: row.get(3)?,
        template_id: template_id
            .map(|id| Uuid::parse_str(&id).map_err(|e| conversion(4, e)))
            .transpose()?,
        status: enum_at(row, 5)?,
        scheduled_at: scheduled_at.map(|at| time_from(6, &at)).transpose()?,
        created_at: time_at(row, 7)?,
        updated_at: time_at(row, 8)?,
        settings: CampaignSettings {
            from_email: row.get(9)?,
            from_name: row.get(10)?,
            reply_to: row.get(11)?,
        },
        contact_list_ids: uuids_at(row, 12)?,
    })
}

pub fn campaigns(conn: &Connection) -> Result<Vec<Campaign>> {
    query_all(
        conn,
        &format!("{CAMPAIGN_SELECT} ORDER BY c.rowid"),
        [],
        campaign_from_row,
    )
}

pub fn campaign(conn: &Connection, id: Uuid) -> Result<Option<Campaign>> {
    Ok(conn
        .query_row(
            &format!("{CAMPAIGN_SELECT} WHERE c.id = ?1"),
            [id.to_string()],
            campaign_from_row,
        )
        .optional()?)
}

/// Inserts the campaign, or overwrites it if it already exists. Lists that no
/// longer exist are left out.
pub fn save_campaign(conn: &Connection, c: &Campaign) -> Result<()> {
    conn.execute(
        "INSERT INTO campaigns (id, name, subject, content, template_id, status, scheduled_at,
                                from_email, from_name, reply_to, created_at, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)
         ON CONFLICT(id) DO UPDATE SET
           name = excluded.name, subject = excluded.subject, content = excluded.content,
           template_id = excluded.template_id, status = excluded.status,
           scheduled_at = excluded.scheduled_at, from_email = excluded.from_email,
           from_name = excluded.from_name, reply_to = excluded.reply_to,
           updated_at = excluded.updated_at",
        params![
            c.id.to_string(),
            c.name,
            c.subject,
            c.content,
            c.template_id.map(|id| id.to_string()),
            variant(&c.status)?,
            c.scheduled_at.as_ref().map(ts),
            c.settings.from_email,
            c.settings.from_name,
            c.settings.reply_to,
            ts(&c.created_at),
            ts(&c.updated_at)
        ],
    )?;
    conn.execute(
        "DELETE FROM campaign_lists WHERE campaign_id = ?1",
        [c.id.to_string()],
    )?;
    for (position, list_id) in c.contact_list_ids.iter().enumerate() {
        conn.execute(
            "INSERT OR IGNORE INTO campaign_lists (campaign_id, list_id, position)
             SELECT ?1, id, ?3 FROM contact_lists WHERE id = ?2",
            params![c.id.to_string(), list_id.to_string(), position as i64],
        )?;
    }
    Ok(())
}

pub fn delete_campaign(conn: &Connection, id: Uuid) -> Result<()> {
    conn.execute("DELETE FROM campaigns WHERE id = ?1", [id.to_string()])?;
    Ok(())
}

// Contact lists

const LIST_SELECT: &str = "
    SELECT l.id, l.name, l.description, l.created_at, l.updated_at,
           (SELECT count(*) FROM list_memberships WHERE list_id = l.id)
    FROM contact_lists l";

fn list_from_row(row: &Row) -> rusqlite::Result<ContactList> {
    Ok(ContactList {
        id: uuid_at(row, 0)?,
        name: row.get(1)?,
        description: row.get(2)?,
        created_at: time_at(row, 3)?,
        updated_at: time_at(row, 4)?,
        contact_count: row.get::<_, i64>(5)? as usize,
    })
}

pub fn contact_lists(conn: &Connection) -> Result<Vec<ContactList>> {
    query_all(
        conn,
        &format!("{LIST_SELECT} ORDER BY l.rowid"),
        [],
        list_from_row,
    )
}

pub fn contact_list(conn: &Connection, id: Uuid) -> Result<Option<ContactList>> {
    Ok(conn
        .query_row(
            &format!("{LIST_SELECT} WHERE l.id = ?1"),
            [id.to_string()],
            list_from_row,
        )
        .optional()?)
}

pub fn insert_contact_list(conn: &Connection, list: &ContactList) -> Result<()> {
    conn.execute(
        "INSERT INTO contact_lists (id, name, description, created_at, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5)",
        params![
            list.id.to_string(),
            list.name,
            list.description,
            ts(&list.created_at),
            ts(&list.updated_at)
        ],
    )?;
    Ok(())
}

pub fn update_contact_list(
    conn: &Connection,
    id: Uuid,
    name: &str,
    description: &str,
) -> Result<Option<ContactList>> {
    conn.execute(
        "UPDATE contact_lists SET name = ?2, description = ?3, updated_at = ?4 WHERE id = ?1",
        params![id.to_string(), name, description, ts(&Utc::now())],
    )?;
    contact_list(conn, id)
}

/// Deletes the list, and any contacts that were only in this list.
pub fn delete_contact_list(conn: &Connection, id: Uuid) -> Result<bool> {
    let deleted = conn.execute("DELETE FROM contact_lists WHERE id = ?1", [id.to_string()])?;
    conn.execute(
        "DELETE FROM contacts
         WHERE NOT EXISTS (SELECT 1 FROM list_memberships WHERE contact_id = contacts.id)",
        [],
    )?;
    Ok(deleted > 0)
}

// Contacts

const CONTACT_SELECT: &str = "
    SELECT c.id, c.email, c.first_name, c.last_name, c.status, c.created_at, c.custom_fields,
           (SELECT group_concat(list_id) FROM list_memberships WHERE contact_id = c.id)
    FROM contacts c";

fn contact_from_row(row: &Row) -> rusqlite::Result<Contact> {
    let custom_fields: String = row.get(6)?;
    Ok(Contact {
        id: uuid_at(row, 0)?,
        email: row.get(1)?,
        first_name: row.get(2)?,
        last_name: row.get(3)?,
        status: enum_at(row, 4)?,
        created_at: time_at(row, 5)?,
        custom_fields: serde_json::from_str(&custom_fields).map_err(|e| conversion(6, e))?,
        list_ids: uuids_at(row, 7)?,
    })
}

pub fn contacts_in_list(conn: &Connection, list_id: Uuid) -> Result<Vec<Contact>> {
    query_all(
        conn,
        &format!(
            "{CONTACT_SELECT}
             WHERE c.id IN (SELECT contact_id FROM list_memberships WHERE list_id = ?1)
             ORDER BY c.rowid"
        ),
        [list_id.to_string()],
        contact_from_row,
    )
}

pub fn contact_by_email(conn: &Connection, email: &str) -> Result<Option<Contact>> {
    Ok(conn
        .query_row(
            &format!("{CONTACT_SELECT} WHERE c.email = ?1"),
            [email.trim()],
            contact_from_row,
        )
        .optional()?)
}

/// Adds the address to the list, creating the contact if the address is new.
/// Returns false if it was already in the list.
pub fn add_to_list(
    conn: &Connection,
    list_id: Uuid,
    email: &str,
    first_name: Option<&str>,
    last_name: Option<&str>,
) -> Result<bool> {
    let email = email.trim();
    if email.is_empty() {
        bail!("Email is required");
    }
    let now = ts(&Utc::now());
    conn.prepare_cached(
        "INSERT OR IGNORE INTO contacts (id, email, first_name, last_name, created_at, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?5)",
    )?
    .execute(params![
        Uuid::new_v4().to_string(),
        email,
        first_name,
        last_name,
        now
    ])?;
    let added = conn
        .prepare_cached(
            "INSERT OR IGNORE INTO list_memberships (list_id, contact_id, added_at)
             SELECT ?1, id, ?3 FROM contacts WHERE email = ?2",
        )?
        .execute(params![list_id.to_string(), email, now])?;
    Ok(added > 0)
}

/// With a list, removes the contact from that list and deletes the contact
/// only if no lists remain. Without one, deletes the contact outright.
pub fn remove_contact(conn: &Connection, contact_id: Uuid, list_id: Option<Uuid>) -> Result<bool> {
    let id = contact_id.to_string();
    let Some(list_id) = list_id else {
        return Ok(conn.execute("DELETE FROM contacts WHERE id = ?1", [&id])? > 0);
    };
    let removed = conn.execute(
        "DELETE FROM list_memberships WHERE contact_id = ?1 AND list_id = ?2",
        params![id, list_id.to_string()],
    )?;
    conn.execute(
        "DELETE FROM contacts WHERE id = ?1
           AND NOT EXISTS (SELECT 1 FROM list_memberships WHERE contact_id = ?1)",
        [&id],
    )?;
    Ok(removed > 0)
}

/// Active, unsuppressed contacts in the campaign's lists, one per address.
pub fn campaign_recipients(conn: &Connection, campaign_id: Uuid) -> Result<Vec<Contact>> {
    query_all(
        conn,
        &format!(
            "{CONTACT_SELECT}
             WHERE c.status = 'Active'
               AND c.id IN (SELECT m.contact_id FROM list_memberships m
                            JOIN campaign_lists cl ON cl.list_id = m.list_id
                            WHERE cl.campaign_id = ?1)
               AND NOT EXISTS (SELECT 1 FROM suppressions s WHERE s.email = c.email)
             ORDER BY c.rowid"
        ),
        [campaign_id.to_string()],
        contact_from_row,
    )
}

/// Marks the address as bounced or complained and adds it to the suppression list.
pub fn suppress(
    conn: &Connection,
    email: &str,
    status: &ContactStatus,
    reason: &SuppressionReason,
    campaign_id: Uuid,
) -> Result<()> {
    let email = email.trim().to_lowercase();
    let now = ts(&Utc::now());
    conn.execute(
        "UPDATE contacts SET status = ?2, updated_at = ?3 WHERE email = ?1",
        params![email, variant(status)?, now],
    )?;
    conn.execute(
        "INSERT OR IGNORE INTO suppressions (email, reason, created_at, campaign_id)
         VALUES (?1, ?2, ?3, ?4)",
        params![email, variant(reason)?, now, campaign_id.to_string()],
    )?;
    Ok(())
}

// Templates

const TEMPLATE_SELECT: &str = "
    SELECT id, name, subject, html_content, text_content, created_at, updated_at FROM templates";

fn template_from_row(row: &Row) -> rusqlite::Result<Template> {
    Ok(Template {
        id: uuid_at(row, 0)?,
        name: row.get(1)?,
        subject: row.get(2)?,
        html_content: row.get(3)?,
        text_content: row.get(4)?,
        created_at: time_at(row, 5)?,
        updated_at: time_at(row, 6)?,
    })
}

pub fn templates(conn: &Connection) -> Result<Vec<Template>> {
    query_all(
        conn,
        &format!("{TEMPLATE_SELECT} ORDER BY rowid"),
        [],
        template_from_row,
    )
}

pub fn template(conn: &Connection, id: Uuid) -> Result<Option<Template>> {
    Ok(conn
        .query_row(
            &format!("{TEMPLATE_SELECT} WHERE id = ?1"),
            [id.to_string()],
            template_from_row,
        )
        .optional()?)
}

/// Inserts the template, or overwrites it if it already exists.
pub fn save_template(conn: &Connection, t: &Template) -> Result<()> {
    conn.execute(
        "INSERT INTO templates (id, name, subject, html_content, text_content, created_at, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
         ON CONFLICT(id) DO UPDATE SET
           name = excluded.name, subject = excluded.subject,
           html_content = excluded.html_content, text_content = excluded.text_content,
           updated_at = excluded.updated_at",
        params![
            t.id.to_string(),
            t.name,
            t.subject,
            t.html_content,
            t.text_content,
            ts(&t.created_at),
            ts(&t.updated_at)
        ],
    )?;
    Ok(())
}

pub fn delete_template(conn: &Connection, id: Uuid) -> Result<()> {
    conn.execute("DELETE FROM templates WHERE id = ?1", [id.to_string()])?;
    Ok(())
}

// Settings

pub fn settings(conn: &Connection) -> Result<Settings> {
    let data: String =
        conn.query_row("SELECT data FROM settings WHERE id = 1", [], |r| r.get(0))?;
    Ok(serde_json::from_str(&data)?)
}

pub fn save_settings(conn: &Connection, settings: &Settings) -> Result<()> {
    conn.execute(
        "INSERT OR REPLACE INTO settings (id, data, updated_at) VALUES (1, ?1, ?2)",
        params![serde_json::to_string(settings)?, ts(&Utc::now())],
    )?;
    Ok(())
}

// Analytics

const STATS_SELECT: &str = "
    SELECT campaign_id, sent, delivered, opened, clicked, bounced, complained, unsubscribed
    FROM campaign_stats";

// `events` is left empty: nothing reads it, and it grows with every send.
fn stats_from_row(row: &Row) -> rusqlite::Result<CampaignAnalytics> {
    Ok(CampaignAnalytics {
        campaign_id: uuid_at(row, 0)?,
        sent: row.get(1)?,
        delivered: row.get(2)?,
        opened: row.get(3)?,
        clicked: row.get(4)?,
        bounced: row.get(5)?,
        complained: row.get(6)?,
        unsubscribed: row.get(7)?,
        events: Vec::new(),
    })
}

pub fn all_analytics(conn: &Connection) -> Result<Vec<CampaignAnalytics>> {
    query_all(
        conn,
        &format!("{STATS_SELECT} ORDER BY rowid"),
        [],
        stats_from_row,
    )
}

pub fn campaign_analytics(
    conn: &Connection,
    campaign_id: Uuid,
) -> Result<Option<CampaignAnalytics>> {
    Ok(conn
        .query_row(
            &format!("{STATS_SELECT} WHERE campaign_id = ?1"),
            [campaign_id.to_string()],
            stats_from_row,
        )
        .optional()?)
}

/// Marks the campaign as sent and records the send. Send errors count as
/// bounces only on a campaign's first send, as before.
pub fn record_send(
    conn: &Connection,
    campaign_id: Uuid,
    sent: u32,
    errors: u32,
    events: &[AnalyticsEvent],
) -> Result<()> {
    let id = campaign_id.to_string();
    conn.execute(
        "UPDATE campaigns SET status = 'Sent', updated_at = ?2 WHERE id = ?1",
        params![id, ts(&Utc::now())],
    )?;
    conn.execute(
        "INSERT INTO campaign_stats (campaign_id, sent, bounced) VALUES (?1, ?2, ?3)
         ON CONFLICT(campaign_id) DO UPDATE SET sent = sent + excluded.sent",
        params![id, sent, errors],
    )?;
    let mut insert = conn.prepare_cached(
        "INSERT INTO analytics_events
           (campaign_id, event_type, occurred_at, contact_id, email, metadata)
         VALUES (?1, ?2, ?3, ?4, (SELECT email FROM contacts WHERE id = ?4), ?5)",
    )?;
    for event in events {
        insert.execute(params![
            id,
            variant(&event.event_type)?,
            ts(&event.timestamp),
            event.contact_id.to_string(),
            serde_json::to_string(&event.metadata)?
        ])?;
    }
    Ok(())
}

/// Adds one to a campaign's counter. Returns false if the campaign has no
/// stats yet, which means it has not finished sending.
pub fn count_event(conn: &Connection, campaign_id: Uuid, event: &EventType) -> Result<bool> {
    let column = match event {
        EventType::Sent => "sent",
        EventType::Delivered => "delivered",
        EventType::Opened => "opened",
        EventType::Clicked => "clicked",
        EventType::Bounced => "bounced",
        EventType::Complained => "complained",
        EventType::Unsubscribed => "unsubscribed",
    };
    let updated = conn.execute(
        &format!("UPDATE campaign_stats SET {column} = {column} + 1 WHERE campaign_id = ?1"),
        [campaign_id.to_string()],
    )?;
    Ok(updated > 0)
}

// Agent sessions

fn message_from_row(row: &Row) -> rusqlite::Result<AgentMessage> {
    Ok(AgentMessage {
        id: uuid_at(row, 0)?,
        role: enum_at(row, 1)?,
        content: row.get(2)?,
        timestamp: time_at(row, 3)?,
    })
}

fn session_from_row(row: &Row) -> rusqlite::Result<AgentSession> {
    Ok(AgentSession {
        id: uuid_at(row, 0)?,
        title: row.get(1)?,
        created_at: time_at(row, 2)?,
        updated_at: time_at(row, 3)?,
        messages: Vec::new(),
    })
}

fn with_messages(conn: &Connection, mut session: AgentSession) -> Result<AgentSession> {
    session.messages = query_all(
        conn,
        "SELECT id, role, content, timestamp FROM agent_messages
         WHERE session_id = ?1 ORDER BY seq",
        [session.id.to_string()],
        message_from_row,
    )?;
    Ok(session)
}

/// Newest first.
pub fn agent_sessions(conn: &Connection) -> Result<Vec<AgentSession>> {
    query_all(
        conn,
        "SELECT id, title, created_at, updated_at FROM agent_sessions
         ORDER BY created_at DESC, rowid DESC",
        [],
        session_from_row,
    )?
    .into_iter()
    .map(|session| with_messages(conn, session))
    .collect()
}

pub fn agent_session(conn: &Connection, id: Uuid) -> Result<Option<AgentSession>> {
    conn.query_row(
        "SELECT id, title, created_at, updated_at FROM agent_sessions WHERE id = ?1",
        [id.to_string()],
        session_from_row,
    )
    .optional()?
    .map(|session| with_messages(conn, session))
    .transpose()
}

pub fn insert_agent_session(conn: &Connection, session: &AgentSession) -> Result<()> {
    conn.execute(
        "INSERT INTO agent_sessions (id, title, created_at, updated_at) VALUES (?1, ?2, ?3, ?4)",
        params![
            session.id.to_string(),
            session.title,
            ts(&session.created_at),
            ts(&session.updated_at)
        ],
    )?;
    Ok(())
}

pub fn delete_agent_session(conn: &Connection, id: Uuid) -> Result<()> {
    conn.execute("DELETE FROM agent_sessions WHERE id = ?1", [id.to_string()])?;
    Ok(())
}

pub fn rename_agent_session(conn: &Connection, id: Uuid, title: &str) -> Result<()> {
    conn.execute(
        "UPDATE agent_sessions SET title = ?2, updated_at = ?3 WHERE id = ?1",
        params![id.to_string(), title, ts(&Utc::now())],
    )?;
    Ok(())
}

pub fn append_agent_message(
    conn: &Connection,
    session_id: Uuid,
    message: &AgentMessage,
) -> Result<()> {
    let session = session_id.to_string();
    conn.execute(
        "INSERT INTO agent_messages (id, session_id, seq, role, content, timestamp)
         VALUES (?1, ?2,
                 (SELECT coalesce(max(seq) + 1, 0) FROM agent_messages WHERE session_id = ?2),
                 ?3, ?4, ?5)",
        params![
            message.id.to_string(),
            session,
            variant(&message.role)?,
            message.content,
            ts(&message.timestamp)
        ],
    )?;
    conn.execute(
        "UPDATE agent_sessions SET updated_at = ?2 WHERE id = ?1",
        params![session, ts(&Utc::now())],
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::models::MessageRole;
    use crate::database::db;

    fn database() -> Connection {
        let mut conn = Connection::open_in_memory().unwrap();
        db::setup(&mut conn).unwrap();
        conn
    }

    fn list(conn: &Connection, name: &str) -> Uuid {
        let list = ContactList {
            id: Uuid::new_v4(),
            name: name.into(),
            description: String::new(),
            created_at: Utc::now(),
            updated_at: Utc::now(),
            contact_count: 0,
        };
        insert_contact_list(conn, &list).unwrap();
        list.id
    }

    fn campaign_for(conn: &Connection, lists: Vec<Uuid>) -> Campaign {
        let campaign = Campaign {
            id: Uuid::new_v4(),
            name: "Launch".into(),
            subject: "Hi".into(),
            content: Some("<p>Hi</p>".into()),
            template_id: None,
            contact_list_ids: lists,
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
        save_campaign(conn, &campaign).unwrap();
        campaign
    }

    #[test]
    fn one_contact_per_address_shared_between_lists() {
        let conn = database();
        let (a, b) = (list(&conn, "A"), list(&conn, "B"));

        assert!(add_to_list(&conn, a, "ada@example.com", Some("Ada"), None).unwrap());
        assert!(!add_to_list(&conn, a, " ADA@example.com ", None, None).unwrap());
        assert!(add_to_list(&conn, b, "Ada@Example.com", None, None).unwrap());

        let in_a = contacts_in_list(&conn, a).unwrap();
        assert_eq!(in_a.len(), 1);
        assert_eq!(in_a[0].first_name.as_deref(), Some("Ada"));
        assert_eq!(in_a[0].list_ids.len(), 2);
        assert_eq!(contact_list(&conn, a).unwrap().unwrap().contact_count, 1);
        assert!(add_to_list(&conn, a, "  ", None, None).is_err());
    }

    #[test]
    fn removing_from_a_list_keeps_the_contact_while_other_lists_have_it() {
        let conn = database();
        let (a, b) = (list(&conn, "A"), list(&conn, "B"));
        add_to_list(&conn, a, "ada@example.com", None, None).unwrap();
        add_to_list(&conn, b, "ada@example.com", None, None).unwrap();
        let id = contact_by_email(&conn, "ada@example.com")
            .unwrap()
            .unwrap()
            .id;

        assert!(remove_contact(&conn, id, Some(a)).unwrap());
        assert!(contacts_in_list(&conn, a).unwrap().is_empty());
        assert_eq!(contacts_in_list(&conn, b).unwrap().len(), 1);
        assert!(!remove_contact(&conn, id, Some(a)).unwrap());

        assert!(remove_contact(&conn, id, Some(b)).unwrap());
        assert!(contact_by_email(&conn, "ada@example.com")
            .unwrap()
            .is_none());
    }

    #[test]
    fn deleting_a_list_updates_campaigns_and_drops_its_only_contacts() {
        let conn = database();
        let (a, b) = (list(&conn, "A"), list(&conn, "B"));
        add_to_list(&conn, a, "only-a@example.com", None, None).unwrap();
        add_to_list(&conn, a, "both@example.com", None, None).unwrap();
        add_to_list(&conn, b, "both@example.com", None, None).unwrap();
        let campaign = campaign_for(&conn, vec![b, a]);
        assert_eq!(
            super::campaign(&conn, campaign.id)
                .unwrap()
                .unwrap()
                .contact_list_ids,
            vec![b, a]
        );

        assert!(delete_contact_list(&conn, a).unwrap());
        assert!(!delete_contact_list(&conn, a).unwrap());
        assert_eq!(
            super::campaign(&conn, campaign.id)
                .unwrap()
                .unwrap()
                .contact_list_ids,
            vec![b]
        );
        assert!(contact_by_email(&conn, "only-a@example.com")
            .unwrap()
            .is_none());
        assert!(contact_by_email(&conn, "both@example.com")
            .unwrap()
            .is_some());
    }

    #[test]
    fn recipients_are_active_unsuppressed_and_unique() {
        let conn = database();
        let (a, b) = (list(&conn, "A"), list(&conn, "B"));
        for email in ["ok@example.com", "bounced@example.com"] {
            add_to_list(&conn, a, email, None, None).unwrap();
            add_to_list(&conn, b, email, None, None).unwrap();
        }
        add_to_list(&conn, list(&conn, "Other"), "other@example.com", None, None).unwrap();
        let campaign = campaign_for(&conn, vec![a, b]);

        suppress(
            &conn,
            "Bounced@Example.com",
            &ContactStatus::Bounced,
            &SuppressionReason::Bounced,
            campaign.id,
        )
        .unwrap();

        let recipients = campaign_recipients(&conn, campaign.id).unwrap();
        assert_eq!(recipients.len(), 1);
        assert_eq!(recipients[0].email, "ok@example.com");
    }

    #[test]
    fn send_and_tracking_counters() {
        let conn = database();
        let a = list(&conn, "A");
        add_to_list(&conn, a, "ada@example.com", None, None).unwrap();
        let contact = contact_by_email(&conn, "ada@example.com").unwrap().unwrap();
        let campaign = campaign_for(&conn, vec![a]);

        // No stats until the first send is recorded.
        assert!(!count_event(&conn, campaign.id, &EventType::Opened).unwrap());

        let event = AnalyticsEvent {
            event_type: EventType::Sent,
            timestamp: Utc::now(),
            contact_id: contact.id,
            metadata: Default::default(),
        };
        record_send(&conn, campaign.id, 1, 2, std::slice::from_ref(&event)).unwrap();
        record_send(&conn, campaign.id, 3, 5, &[event]).unwrap();
        assert!(count_event(&conn, campaign.id, &EventType::Opened).unwrap());

        let stats = campaign_analytics(&conn, campaign.id).unwrap().unwrap();
        assert_eq!((stats.sent, stats.bounced, stats.opened), (4, 2, 1));
        let saved = super::campaign(&conn, campaign.id).unwrap().unwrap();
        assert!(matches!(saved.status, CampaignStatus::Sent));
        let email: String = conn
            .query_row("SELECT email FROM analytics_events LIMIT 1", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(email, "ada@example.com");
    }

    #[test]
    fn settings_templates_and_sessions_round_trip() {
        let conn = database();

        let mut stored = Settings::default();
        stored.ses_settings.region = "eu-west-1".into();
        save_settings(&conn, &stored).unwrap();
        assert_eq!(settings(&conn).unwrap().ses_settings.region, "eu-west-1");

        let mut t = Template {
            id: Uuid::new_v4(),
            name: "Welcome".into(),
            subject: "Hi".into(),
            html_content: "<p>Hi</p>".into(),
            text_content: None,
            created_at: Utc::now(),
            updated_at: Utc::now(),
        };
        save_template(&conn, &t).unwrap();
        t.name = "Welcome 2".into();
        save_template(&conn, &t).unwrap();
        assert_eq!(templates(&conn).unwrap().len(), 1);
        assert_eq!(template(&conn, t.id).unwrap().unwrap().name, "Welcome 2");

        let session = AgentSession {
            id: Uuid::new_v4(),
            title: "New Chat".into(),
            messages: Vec::new(),
            created_at: Utc::now(),
            updated_at: Utc::now(),
        };
        insert_agent_session(&conn, &session).unwrap();
        for (role, content) in [(MessageRole::User, "hi"), (MessageRole::Assistant, "hello")] {
            let message = AgentMessage {
                id: Uuid::new_v4(),
                role,
                content: content.into(),
                timestamp: Utc::now(),
            };
            append_agent_message(&conn, session.id, &message).unwrap();
        }
        rename_agent_session(&conn, session.id, "Greeting").unwrap();
        let loaded = agent_session(&conn, session.id).unwrap().unwrap();
        assert_eq!(loaded.title, "Greeting");
        let contents: Vec<&str> = loaded.messages.iter().map(|m| m.content.as_str()).collect();
        assert_eq!(contents, ["hi", "hello"]);

        delete_agent_session(&conn, session.id).unwrap();
        assert!(agent_sessions(&conn).unwrap().is_empty());
    }
}
