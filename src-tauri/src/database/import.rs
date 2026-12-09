use crate::agent::models::AgentSessionsData;
use crate::database::models::*;
use anyhow::{bail, Context, Result};
use chrono::{DateTime, SecondsFormat, Utc};
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::Path;
use uuid::Uuid;

const MARKER: &str = "legacy_json_import";
const LEGACY_FILES: [&str; 7] = [
    "campaigns.json",
    "contacts.json",
    "templates.json",
    "settings.json",
    "analytics.json",
    "suppression.json",
    "agent_sessions.json",
];

#[derive(Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ImportReport {
    pub contact_lists: usize,
    pub contacts: usize,
    pub contacts_merged: usize,
    pub contacts_skipped: usize,
    pub memberships: usize,
    pub memberships_dropped: usize,
    pub templates: usize,
    pub campaigns: usize,
    pub campaign_lists_dropped: usize,
    pub campaign_templates_cleared: usize,
    pub analytics_dropped: usize,
    pub events: usize,
    pub suppressions: usize,
    pub agent_sessions: usize,
    pub agent_messages: usize,
}

/// Copies the legacy JSON files in `dir` into the database, once. Returns
/// `None` if a previous run already completed. A missing file counts as empty,
/// so a fresh install gets the default settings and starter templates.
pub fn import_legacy_json(conn: &mut Connection, dir: &Path) -> Result<Option<ImportReport>> {
    let done: Option<String> = conn
        .query_row("SELECT value FROM app_meta WHERE key = ?1", [MARKER], |r| {
            r.get(0)
        })
        .optional()?;
    if done.is_some() {
        return Ok(None);
    }

    // Parse everything before writing anything, so a corrupt file changes nothing.
    let campaigns: CampaignsData = read_or_default(dir, "campaigns.json")?;
    let contacts: ContactsData = read_or_default(dir, "contacts.json")?;
    let templates: TemplatesData = read_or_default(dir, "templates.json")?;
    let settings: Settings = read_or_default(dir, "settings.json")?;
    let analytics: AnalyticsData = read_or_default(dir, "analytics.json")?;
    let suppression: SuppressionData = read_or_default(dir, "suppression.json")?;
    let sessions: AgentSessionsData = read_or_default(dir, "agent_sessions.json")?;

    let mut report = ImportReport::default();
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;

    tx.execute(
        "INSERT INTO settings (id, data, updated_at) VALUES (1, ?1, ?2)",
        params![serde_json::to_string(&settings)?, ts(&Utc::now())],
    )?;

    let mut template_ids = HashSet::new();
    for t in &templates.templates {
        tx.execute(
            "INSERT INTO templates (id, name, subject, html_content, text_content, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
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
        template_ids.insert(t.id);
    }
    report.templates = template_ids.len();

    let mut list_ids = HashSet::new();
    for l in &contacts.contact_lists {
        tx.execute(
            "INSERT INTO contact_lists (id, name, description, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                l.id.to_string(),
                l.name,
                l.description,
                ts(&l.created_at),
                ts(&l.updated_at)
            ],
        )?;
        list_ids.insert(l.id);
    }
    report.contact_lists = list_ids.len();

    // The JSON store kept one record per (email, list). Merge them into one
    // contact per email, keeping the order emails first appear in.
    let mut groups: Vec<Vec<&Contact>> = Vec::new();
    let mut group_index: HashMap<String, usize> = HashMap::new();
    for c in &contacts.contacts {
        let key = c.email.trim().to_ascii_lowercase();
        if key.is_empty() {
            report.contacts_skipped += 1;
            continue;
        }
        let index = *group_index.entry(key).or_insert_with(|| {
            groups.push(Vec::new());
            groups.len() - 1
        });
        groups[index].push(c);
    }

    // Old contact id -> (kept contact id, email), for remapping analytics events.
    let mut kept: HashMap<Uuid, (Uuid, String)> = HashMap::new();
    for mut group in groups {
        group.sort_by_key(|c| c.created_at);
        let oldest = group[0];
        let newest = group[group.len() - 1];
        let email = oldest.email.trim().to_string();

        let status = group
            .iter()
            .map(|c| &c.status)
            .max_by_key(|s| severity(s))
            .unwrap_or(&oldest.status);
        let mut custom_fields = HashMap::new();
        for c in &group {
            custom_fields.extend(c.custom_fields.clone());
        }

        tx.execute(
            "INSERT INTO contacts (id, email, first_name, last_name, status, custom_fields, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                oldest.id.to_string(),
                email,
                newest_non_empty(&group, |c| &c.first_name),
                newest_non_empty(&group, |c| &c.last_name),
                variant(status)?,
                serde_json::to_string(&custom_fields)?,
                ts(&oldest.created_at),
                ts(&newest.created_at)
            ],
        )?;
        report.contacts += 1;
        report.contacts_merged += group.len() - 1;

        for c in &group {
            kept.insert(c.id, (oldest.id, email.clone()));
            for list_id in &c.list_ids {
                if !list_ids.contains(list_id) {
                    report.memberships_dropped += 1;
                    continue;
                }
                report.memberships += tx.execute(
                    "INSERT OR IGNORE INTO list_memberships (list_id, contact_id, added_at)
                     VALUES (?1, ?2, ?3)",
                    params![
                        list_id.to_string(),
                        oldest.id.to_string(),
                        ts(&c.created_at)
                    ],
                )?;
            }
        }
    }

    let mut campaign_ids = HashSet::new();
    for c in &campaigns.campaigns {
        let template_id = c.template_id.filter(|id| template_ids.contains(id));
        if c.template_id.is_some() && template_id.is_none() {
            report.campaign_templates_cleared += 1;
        }
        tx.execute(
            "INSERT INTO campaigns (id, name, subject, content, template_id, status, scheduled_at,
                                    from_email, from_name, reply_to, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
            params![
                c.id.to_string(),
                c.name,
                c.subject,
                c.content,
                template_id.map(|id| id.to_string()),
                variant(&c.status)?,
                c.scheduled_at.as_ref().map(ts),
                c.settings.from_email,
                c.settings.from_name,
                c.settings.reply_to,
                ts(&c.created_at),
                ts(&c.updated_at)
            ],
        )?;
        campaign_ids.insert(c.id);

        for (position, list_id) in c.contact_list_ids.iter().enumerate() {
            if !list_ids.contains(list_id) {
                report.campaign_lists_dropped += 1;
                continue;
            }
            tx.execute(
                "INSERT OR IGNORE INTO campaign_lists (campaign_id, list_id, position)
                 VALUES (?1, ?2, ?3)",
                params![c.id.to_string(), list_id.to_string(), position as i64],
            )?;
        }
    }
    report.campaigns = campaign_ids.len();

    for a in &analytics.campaign_analytics {
        if !campaign_ids.contains(&a.campaign_id) {
            report.analytics_dropped += 1;
            continue;
        }
        tx.execute(
            "INSERT OR REPLACE INTO campaign_stats
               (campaign_id, sent, delivered, opened, clicked, bounced, complained, unsubscribed)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                a.campaign_id.to_string(),
                a.sent,
                a.delivered,
                a.opened,
                a.clicked,
                a.bounced,
                a.complained,
                a.unsubscribed
            ],
        )?;
        for e in &a.events {
            let (contact_id, email) = match kept.get(&e.contact_id) {
                Some((id, email)) => (*id, Some(email.as_str())),
                None => (e.contact_id, None),
            };
            tx.execute(
                "INSERT INTO analytics_events
                   (campaign_id, event_type, occurred_at, contact_id, email, metadata)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![
                    a.campaign_id.to_string(),
                    variant(&e.event_type)?,
                    ts(&e.timestamp),
                    contact_id.to_string(),
                    email,
                    serde_json::to_string(&e.metadata)?
                ],
            )?;
            report.events += 1;
        }
    }

    // Keep the earliest suppression per address.
    let mut suppressed: Vec<&SuppressedEmail> = suppression.suppressed_emails.iter().collect();
    suppressed.sort_by_key(|s| s.timestamp);
    for s in suppressed {
        let email = s.email.trim();
        if email.is_empty() {
            continue;
        }
        report.suppressions += tx.execute(
            "INSERT OR IGNORE INTO suppressions (email, reason, created_at, campaign_id)
             VALUES (?1, ?2, ?3, ?4)",
            params![
                email,
                variant(&s.reason)?,
                ts(&s.timestamp),
                s.campaign_id.map(|id| id.to_string())
            ],
        )?;
    }

    for s in &sessions.sessions {
        tx.execute(
            "INSERT INTO agent_sessions (id, title, created_at, updated_at) VALUES (?1, ?2, ?3, ?4)",
            params![
                s.id.to_string(),
                s.title,
                ts(&s.created_at),
                ts(&s.updated_at)
            ],
        )?;
        report.agent_sessions += 1;
        for (seq, m) in s.messages.iter().enumerate() {
            tx.execute(
                "INSERT INTO agent_messages (id, session_id, seq, role, content, timestamp)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![
                    m.id.to_string(),
                    s.id.to_string(),
                    seq as i64,
                    variant(&m.role)?,
                    m.content,
                    ts(&m.timestamp)
                ],
            )?;
            report.agent_messages += 1;
        }
    }

    tx.execute(
        "INSERT INTO app_meta (key, value) VALUES (?1, ?2)",
        params![MARKER, serde_json::to_string(&report)?],
    )?;
    tx.commit()?;
    Ok(Some(report))
}

/// Moves the legacy JSON files out of the way after a successful import. They
/// are kept, not deleted. Safe to call again; files already moved are skipped.
pub fn archive_legacy_json(dir: &Path) -> Result<()> {
    let archive = dir.join("legacy-json");
    for name in LEGACY_FILES {
        let from = dir.join(name);
        if !from.exists() {
            continue;
        }
        std::fs::create_dir_all(&archive).context("Failed to create legacy-json directory")?;
        std::fs::rename(&from, archive.join(name))
            .with_context(|| format!("Failed to archive {name}"))?;
    }
    Ok(())
}

fn read_or_default<T: DeserializeOwned + Default>(dir: &Path, name: &str) -> Result<T> {
    match std::fs::read_to_string(dir.join(name)) {
        Ok(content) => {
            serde_json::from_str(&content).with_context(|| format!("Failed to parse {name}"))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(T::default()),
        Err(e) => Err(e).with_context(|| format!("Failed to read {name}")),
    }
}

fn ts(dt: &DateTime<Utc>) -> String {
    dt.to_rfc3339_opts(SecondsFormat::Micros, true)
}

/// The name of a unit enum variant, as serde writes it.
fn variant<T: Serialize>(value: &T) -> Result<String> {
    match serde_json::to_value(value)? {
        serde_json::Value::String(name) => Ok(name),
        other => bail!("Expected a unit enum variant, got {other}"),
    }
}

fn severity(status: &ContactStatus) -> u8 {
    match status {
        ContactStatus::Active => 0,
        ContactStatus::Unsubscribed => 1,
        ContactStatus::Bounced => 2,
        ContactStatus::Complained => 3,
    }
}

fn newest_non_empty(
    group: &[&Contact],
    field: impl Fn(&Contact) -> &Option<String>,
) -> Option<String> {
    group
        .iter()
        .rev()
        .filter_map(|c| field(c).as_deref())
        .find(|value| !value.trim().is_empty())
        .map(str::to_string)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::database::db;
    use serde_json::json;

    const LIST_A: &str = "00000000-0000-0000-0000-00000000000a";
    const LIST_B: &str = "00000000-0000-0000-0000-00000000000b";
    const MISSING: &str = "00000000-0000-0000-0000-0000000000ff";
    const OLD_CONTACT: &str = "00000000-0000-0000-0000-000000000001";
    const NEW_CONTACT: &str = "00000000-0000-0000-0000-000000000002";
    const CAMPAIGN: &str = "00000000-0000-0000-0000-0000000000c1";

    fn database() -> Connection {
        let mut conn = Connection::open_in_memory().unwrap();
        db::setup(&mut conn).unwrap();
        conn
    }

    fn count(conn: &Connection, table: &str) -> i64 {
        conn.query_row(&format!("SELECT count(*) FROM {table}"), [], |r| r.get(0))
            .unwrap()
    }

    fn write(dir: &Path, name: &str, value: serde_json::Value) {
        std::fs::write(dir.join(name), value.to_string()).unwrap();
    }

    fn list(id: &str, name: &str) -> serde_json::Value {
        json!({
            "id": id, "name": name, "description": "", "contact_count": 0,
            "created_at": "2026-01-01T00:00:00Z", "updated_at": "2026-01-01T00:00:00Z"
        })
    }

    fn write_fixture(dir: &Path) {
        write(
            dir,
            "contacts.json",
            json!({
                "contact_lists": [list(LIST_A, "A"), list(LIST_B, "B")],
                "contacts": [
                    {
                        "id": NEW_CONTACT, "email": " Ada@Example.com ", "first_name": "",
                        "last_name": "Lovelace", "list_ids": [LIST_B, MISSING],
                        "status": "Bounced", "created_at": "2026-02-01T00:00:00Z",
                        "custom_fields": {"plan": "pro"}
                    },
                    {
                        "id": OLD_CONTACT, "email": "ada@example.com", "first_name": "Ada",
                        "last_name": null, "list_ids": [LIST_A],
                        "status": "Active", "created_at": "2026-01-01T00:00:00Z",
                        "custom_fields": {"plan": "free", "city": "London"}
                    },
                    {
                        "id": MISSING, "email": "  ", "first_name": null, "last_name": null,
                        "list_ids": [LIST_A], "status": "Active",
                        "created_at": "2026-01-01T00:00:00Z", "custom_fields": {}
                    }
                ]
            }),
        );
        write(dir, "templates.json", json!({ "templates": [] }));
        write(
            dir,
            "campaigns.json",
            json!({ "campaigns": [{
                "id": CAMPAIGN, "name": "Launch", "subject": "Hi", "content": null,
                "template_id": MISSING, "contact_list_ids": [LIST_A, MISSING],
                "status": "Sent", "scheduled_at": null,
                "created_at": "2026-01-01T00:00:00Z", "updated_at": "2026-01-01T00:00:00Z",
                "settings": { "from_email": "a@b.co", "from_name": "A", "reply_to": null }
            }]}),
        );
        let event = json!({
            "event_type": "Sent", "timestamp": "2026-02-02T00:00:00Z",
            "contact_id": NEW_CONTACT, "metadata": {}
        });
        let stats = |campaign_id: &str| {
            json!({
                "campaign_id": campaign_id, "sent": 2, "delivered": 1, "opened": 0,
                "clicked": 0, "bounced": 1, "complained": 0, "unsubscribed": 0,
                "events": [event]
            })
        };
        write(
            dir,
            "analytics.json",
            json!({ "campaign_analytics": [stats(CAMPAIGN), stats(MISSING)] }),
        );
        write(
            dir,
            "suppression.json",
            json!({ "suppressed_emails": [
                { "email": "ADA@example.com", "reason": "Complained",
                  "timestamp": "2026-03-01T00:00:00Z", "campaign_id": null },
                { "email": "ada@example.com", "reason": "Bounced",
                  "timestamp": "2026-02-01T00:00:00Z", "campaign_id": CAMPAIGN }
            ]}),
        );
        write(
            dir,
            "agent_sessions.json",
            json!({ "sessions": [{
                "id": LIST_A, "title": "New Chat",
                "created_at": "2026-01-01T00:00:00Z", "updated_at": "2026-01-01T00:00:00Z",
                "messages": [
                    { "id": OLD_CONTACT, "role": "User", "content": "hi",
                      "timestamp": "2026-01-01T00:00:00Z" },
                    { "id": NEW_CONTACT, "role": "Assistant", "content": "hello",
                      "timestamp": "2026-01-01T00:00:01Z" }
                ]
            }]}),
        );
    }

    #[test]
    fn fresh_install_seeds_defaults_and_runs_once() {
        let dir = tempfile::tempdir().unwrap();
        let mut conn = database();

        let report = import_legacy_json(&mut conn, dir.path()).unwrap().unwrap();
        assert_eq!(report.templates, TemplatesData::default().templates.len());
        assert_eq!(count(&conn, "settings"), 1);
        assert_eq!(count(&conn, "contacts"), 0);

        assert_eq!(import_legacy_json(&mut conn, dir.path()).unwrap(), None);
        assert_eq!(count(&conn, "templates"), report.templates as i64);
    }

    #[test]
    fn merges_duplicate_contacts_by_email() {
        let dir = tempfile::tempdir().unwrap();
        write_fixture(dir.path());
        let mut conn = database();

        let report = import_legacy_json(&mut conn, dir.path()).unwrap().unwrap();
        assert_eq!(report.contacts, 1);
        assert_eq!(report.contacts_merged, 1);
        assert_eq!(report.contacts_skipped, 1);
        assert_eq!(report.memberships, 2);
        assert_eq!(report.memberships_dropped, 1);

        let row: (String, String, String, String, String, String, String) = conn
            .query_row(
                "SELECT id, email, first_name, last_name, status, created_at, custom_fields
                 FROM contacts",
                [],
                |r| {
                    Ok((
                        r.get(0)?,
                        r.get(1)?,
                        r.get(2)?,
                        r.get(3)?,
                        r.get(4)?,
                        r.get(5)?,
                        r.get(6)?,
                    ))
                },
            )
            .unwrap();
        assert_eq!(row.0, OLD_CONTACT);
        assert_eq!(row.1, "ada@example.com");
        assert_eq!(row.2, "Ada");
        assert_eq!(row.3, "Lovelace");
        assert_eq!(row.4, "Bounced");
        assert_eq!(row.5, "2026-01-01T00:00:00.000000Z");
        let fields: HashMap<String, String> = serde_json::from_str(&row.6).unwrap();
        assert_eq!(fields["plan"], "pro");
        assert_eq!(fields["city"], "London");
    }

    #[test]
    fn drops_dangling_references_and_remaps_events() {
        let dir = tempfile::tempdir().unwrap();
        write_fixture(dir.path());
        let mut conn = database();

        let report = import_legacy_json(&mut conn, dir.path()).unwrap().unwrap();
        assert_eq!(report.campaigns, 1);
        assert_eq!(report.campaign_lists_dropped, 1);
        assert_eq!(report.campaign_templates_cleared, 1);
        assert_eq!(report.analytics_dropped, 1);
        assert_eq!(report.events, 1);
        assert_eq!(report.suppressions, 1);
        assert_eq!(report.agent_messages, 2);

        assert_eq!(count(&conn, "campaign_lists"), 1);
        assert_eq!(count(&conn, "campaign_stats"), 1);
        let template_id: Option<String> = conn
            .query_row("SELECT template_id FROM campaigns", [], |r| r.get(0))
            .unwrap();
        assert_eq!(template_id, None);

        let event: (String, String) = conn
            .query_row("SELECT contact_id, email FROM analytics_events", [], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .unwrap();
        assert_eq!(event, (OLD_CONTACT.to_string(), "ada@example.com".into()));

        let reason: String = conn
            .query_row("SELECT reason FROM suppressions", [], |r| r.get(0))
            .unwrap();
        assert_eq!(reason, "Bounced");

        let violations: i64 = conn
            .query_row("SELECT count(*) FROM pragma_foreign_key_check", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(violations, 0);
    }

    #[test]
    fn corrupt_file_writes_nothing_and_can_be_retried() {
        let dir = tempfile::tempdir().unwrap();
        write_fixture(dir.path());
        std::fs::write(dir.path().join("campaigns.json"), "{ not json").unwrap();
        let mut conn = database();

        assert!(import_legacy_json(&mut conn, dir.path()).is_err());
        assert_eq!(count(&conn, "contacts"), 0);
        assert_eq!(count(&conn, "app_meta"), 0);

        write_fixture(dir.path());
        assert!(import_legacy_json(&mut conn, dir.path()).unwrap().is_some());
    }

    #[test]
    fn archive_moves_files_and_is_repeatable() {
        let dir = tempfile::tempdir().unwrap();
        write_fixture(dir.path());

        archive_legacy_json(dir.path()).unwrap();
        archive_legacy_json(dir.path()).unwrap();
        assert!(!dir.path().join("contacts.json").exists());
        assert!(dir.path().join("legacy-json/contacts.json").exists());
    }

    /// Dry run against a real data directory; it only reads the JSON files.
    /// MAILFLEET_LEGACY_DIR=<dir> cargo test real_data -- --ignored --nocapture
    #[test]
    #[ignore]
    fn real_data_imports_cleanly() {
        let dir = std::env::var("MAILFLEET_LEGACY_DIR").expect("set MAILFLEET_LEGACY_DIR");
        let mut conn = database();
        let report = import_legacy_json(&mut conn, Path::new(&dir))
            .unwrap()
            .unwrap();
        println!("{report:#?}");
        let violations: i64 = conn
            .query_row("SELECT count(*) FROM pragma_foreign_key_check", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(violations, 0);
    }
}
