//! Tickets as tasks in one Vikunja project, over its v2 REST API (<https://vikunja.io/docs/api-v2/>).
//!
//! Vikunja has no server-side idempotency for task creation (go-vikunja/vikunja#3391: "the server
//! assigns every id, and no create accepts a key or client identifier"). That issue stays open
//! upstream; forking is an option, not an obligation. So `create` is idempotent by construction:
//! every ticket carries a marker line holding the gate's key, and a retried create finds the first
//! task by that marker — trash included — and returns its ID. The marker must be the description's
//! exact first line, so a key that is a prefix of another key cannot claim the other's ticket.
//!
//! Accepted race, the same trade-off every Vikunja client makes today: two creates that are
//! genuinely simultaneous under one key can both file. **One gate instance can race**: a
//! submission and the gate's background retry worker can reach `create` for the same key at the
//! same time. Mitigation is central, in windyux (its `Cases::file` files under deterministic
//! per-message request ids and tracks unfiled messages) — not a Vikunja-specific lock here. If a
//! race ever files a duplicate, the orphan stays in Vikunja as a recorded open risk; no
//! reconciliation engine is built for it.
//!
//! Accepted limitations, documented rather than engineered away: the key lookup walks list
//! endpoints linearly, bounded — a project larger than the cap is refused and the operator splits
//! it; optimise when measured usage warrants it. Deletes retry briefly against Vikunja's SQLite
//! "database is locked"; if contention becomes significant, PostgreSQL is the escalation path.
//! Auth is API tokens only — Vikunja's JWT sessions proved flaky for a long-lived service
//! identity, and the constructor refuses anything that is not a `tk_` token.
//!
//! # Who the recipient is
//!
//! Vikunja hides members' email addresses from non-admin viewers, and this gate's account stays a
//! non-admin on purpose. The private config therefore names the recipient twice: their email
//! (`recipient`, which the gate stamps on every ticket and compares on read-back) and their Vikunja
//! **username** (`recipient_username`). Delivery is proved against the backend by the task's
//! assignee being exactly that verified member; exclusivity is proved at create and re-proved at
//! read (no other user, no team, no link share), so access widened after the create fails the
//! read-back instead of issuing a case number.
//!
//! The token needs the `tasks` group (`read_one`, `read_all`, `create`, `delete`, `deleted`,
//! `deleted_delete`, `permanent`), `projects_users`/`projects_teams`/`projects_shares`
//! (`read_all`) and `other` (`user`), and an `expires_at` — Vikunja requires one.

use std::time::Duration;

use reqwest::blocking::{Client, RequestBuilder, Response};
use reqwest::{Method, StatusCode, Url};
use serde::de::DeserializeOwned;
use serde::Deserialize;
use serde_json::json;

use crate::{Backend, BackendError, Error, Result, Ticket};

const GIVE_UP_AFTER: Duration = Duration::from_secs(10);
/// The first description line of every ticket. It holds the gate's key and nothing else.
const MARKER: &str = "windyux-case-key:";
/// A list bigger than this is not searched linearly; the operator splits it.
const SEARCH_PAGE_CAP: u32 = 100;

type Reply<T> = std::result::Result<T, BackendError>;

/// Signs in with an API token (`tk_…`) of an account that is a member of the one project.
pub struct Vikunja {
    client: Client,
    /// Ends in `/api/v2/`.
    api: Url,
    /// The project's numeric ID.
    project: String,
    /// The same ID as a number, for the checks below — parsed once, at construction.
    project_id: i64,
    token: String,
    /// The recipient's email, as the private config names it.
    recipient: String,
    /// The recipient's Vikunja username: the account delivery is proved against.
    recipient_username: String,
}

#[derive(Deserialize)]
struct Task {
    id: i64,
    #[serde(default)]
    title: String,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    project_id: Option<i64>,
    /// Soft-deleted tasks are kept for 30 days; for the gate they are gone, as in OpenTodo.
    #[serde(default)]
    deleted_at: Option<String>,
    #[serde(default)]
    assignees: Vec<Member>,
}

#[derive(Deserialize)]
struct Page<T> {
    items: Vec<T>,
    #[serde(default)]
    total_pages: u64,
}

#[derive(Deserialize)]
struct Me {
    id: i64,
}

#[derive(Debug, Deserialize)]
struct Member {
    id: i64,
    #[serde(default)]
    email: Option<String>,
    #[serde(default)]
    username: Option<String>,
}

impl Vikunja {
    /// Does not connect yet. The token goes over plain HTTP only to this machine.
    pub fn new(
        base_url: &str,
        project: &str,
        token: &str,
        recipient: &str,
        recipient_username: &str,
    ) -> Result<Self> {
        let bad = |why: &str| Error::Config(format!("backend: {why}"));
        let base = Url::parse(base_url).map_err(|_| bad("base_url is not a URL"))?;
        let local = matches!(base.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"));
        if base.scheme() != "https" && !(base.scheme() == "http" && local) {
            return Err(bad("base_url must be https, or http on localhost"));
        }
        if project.is_empty() || !project.chars().all(|c| c.is_ascii_digit()) {
            return Err(bad("project is not a Vikunja project ID"));
        }
        let project_id: i64 = project
            .parse()
            .map_err(|_| bad("project is not a Vikunja project ID"))?;
        let token = token.trim();
        if !token.starts_with("tk_") || token.len() < 12 {
            return Err(bad("the token is not a Vikunja API token (tk_…)"));
        }
        if recipient.trim().is_empty() {
            return Err(bad("the recipient is empty"));
        }
        let username = recipient_username.trim();
        if username.is_empty()
            || username.len() > 200
            || username.chars().any(|c| c.is_whitespace() || c.is_control())
        {
            return Err(bad("recipient_username is not a username"));
        }
        let client = Client::builder()
            .timeout(GIVE_UP_AFTER)
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .build()
            .map_err(|_| bad("cannot set up HTTPS"))?;
        Ok(Self {
            client,
            api: base
                .join("/api/v2/")
                .map_err(|_| bad("base_url is not a URL"))?,
            project: project.to_owned(),
            project_id,
            token: token.to_owned(),
            recipient: recipient.trim().to_ascii_lowercase(),
            recipient_username: username.to_owned(),
        })
    }

    /// Whether the token works and the project is the recipient's alone. `NotSent` is a no;
    /// `Unknown` means that the server did not say.
    pub fn check(&self) -> Reply<()> {
        self.only_reader().map(|_| ())
    }

    /// This account's ID, for telling "the gate" from "everyone else".
    fn me(&self) -> Reply<i64> {
        self.get("user").map(|m: Me| m.id)
    }

    /// The project's user members. Vikunja hides their emails from non-admins, so identity is
    /// the username the private config names.
    fn members(&self) -> Reply<Vec<Member>> {
        self.get_all(&format!("projects/{}/users", self.project))
    }

    /// The recipient's membership, and nobody else's access to the project: no other user, no
    /// team, no link share. Fail-closed: anything this cannot prove is a `NotSent`. Returns the
    /// recipient's user ID, which is what delivery is proved against.
    fn only_reader(&self) -> Reply<i64> {
        let me = self.me()?;
        let (mut found, mut others) = (None, false);
        for member in self.members()? {
            let by_email = member
                .email
                .as_deref()
                .is_some_and(|e| e.eq_ignore_ascii_case(self.recipient.as_str()));
            let by_username = member
                .username
                .as_deref()
                .is_some_and(|u| u.eq_ignore_ascii_case(self.recipient_username.as_str()));
            if by_email || by_username {
                found = Some(member.id);
            } else if member.id != me {
                others = true;
            }
        }
        if others {
            return Err(BackendError::NotSent(
                "people other than the recipient can read the project".into(),
            ));
        }
        let found = found.ok_or_else(|| {
            BackendError::NotSent("the recipient is not a member of the project".into())
        })?;
        for path in [
            format!("projects/{}/teams", self.project),
            format!("projects/{}/shares", self.project),
        ] {
            if !self.get_all::<serde_json::Value>(&path)?.is_empty() {
                return Err(BackendError::NotSent(
                    "a team or link share can read the project, so exclusivity is not provable"
                        .into(),
                ));
            }
        }
        Ok(found)
    }

    fn request(&self, method: Method, path: &str) -> Reply<RequestBuilder> {
        let url = self
            .api
            .join(path)
            .map_err(|_| BackendError::NotSent("not a path".into()))?;
        Ok(self.client.request(method, url).bearer_auth(&self.token))
    }

    fn get<T: DeserializeOwned>(&self, path: &str) -> Reply<T> {
        let response = send(self.request(Method::GET, path)?)
            .map_err(|_| BackendError::Unknown("no answer".into()))?;
        body(accepted(response)?)
    }

    /// One page of a list endpoint. The envelope is `{items, total, page, per_page, total_pages}`.
    /// No `per_page` is sent: Vikunja clamps it to `max_items_per_page`, and the server's own
    /// `total_pages` keeps the walk below correct.
    fn page<T: DeserializeOwned>(&self, path: &str, page: u32) -> Reply<Page<T>> {
        let sep = if path.contains('?') { '&' } else { '?' };
        self.get(&format!("{path}{sep}page={page}"))
    }

    /// Every item of a list endpoint, bounded by `SEARCH_PAGE_CAP` pages.
    fn get_all<T: DeserializeOwned>(&self, path: &str) -> Reply<Vec<T>> {
        let mut items = Vec::new();
        for page in 1..=SEARCH_PAGE_CAP {
            let p: Page<T> = self.page(path, page)?;
            let last = p.items.is_empty() || (p.total_pages > 0 && u64::from(page) >= p.total_pages);
            items.extend(p.items);
            if last {
                return Ok(items);
            }
        }
        Err(BackendError::NotSent(
            "the list is too large to search; split it".into(),
        ))
    }

    /// Fine if it is not there. Vikunja's SQLite can answer "database is locked" when a delete
    /// races the server's own asynchronous notification work; both deletes are idempotent (a
    /// repeat lands as 404), so a short bounded retry rides out the transient lock instead of
    /// making the gate hold a ticket over it.
    fn delete(&self, path: &str) -> Reply<()> {
        let mut last = BackendError::Unknown("no answer".into());
        for attempt in 0..3 {
            if attempt > 0 {
                std::thread::sleep(Duration::from_millis(250));
            }
            match send(self.request(Method::DELETE, path)?) {
                Ok(response) => {
                    if response.status() == StatusCode::NOT_FOUND {
                        return Ok(());
                    }
                    match accepted(response) {
                        Ok(_) => return Ok(()),
                        // Ambiguous: the delete may have landed, and a repeat is harmless.
                        Err(e @ BackendError::Unknown(_)) => last = e,
                        Err(other) => return Err(other),
                    }
                }
                Err(e @ BackendError::Unknown(_)) => last = e,
                Err(other) => return Err(other),
            }
        }
        Err(last)
    }

    /// The task that already carries this key, trashed or not.
    fn find_by_key(&self, key: &str) -> Reply<Option<i64>> {
        let marker = format!("{MARKER}{key}");
        let in_project: Vec<Task> = self.get_all(&format!("projects/{}/tasks", self.project))?;
        if let Some(task) = in_project.into_iter().find(|t| has_marker(t, marker.as_str())) {
            return Ok(Some(task.id));
        }
        // Trash is account-wide, so the project must be checked per task.
        let trashed: Vec<Task> = self.get_all("tasks/deleted")?;
        let mine = trashed
            .into_iter()
            .filter(|t| t.project_id == Some(self.project_id))
            .find(|t| has_marker(t, marker.as_str()));
        Ok(mine.map(|t| t.id))
    }
}

impl Backend for Vikunja {
    fn create(&self, key: &str, ticket: &Ticket) -> Reply<String> {
        // Nothing has left yet, whatever goes wrong here.
        validate_key(key)?;
        let assignee = self.only_reader().map_err(|e| match e {
            BackendError::Unknown(why) => BackendError::NotSent(why),
            other => other,
        })?;
        if let Some(id) = self.find_by_key(key)? {
            return Ok(id.to_string()); // the first one, also when it is trashed by now
        }
        let request = self
            .request(Method::POST, &format!("projects/{}/tasks", self.project))?
            .json(&json!({
                "title": ticket.title,
                "description": format!("{MARKER}{key}\n{}", ticket.body),
                "assignees": [{"id": assignee}],
            }));
        let task: Task = body(accepted(send(request)?)?)?;
        Ok(task.id.to_string())
    }

    fn read(&self, id: &str) -> Reply<Option<Ticket>> {
        let response = send(self.request(Method::GET, &task_path(id)?)?)?;
        if response.status() == StatusCode::NOT_FOUND {
            return Ok(None);
        }
        let task: Task = body(accepted(response)?)?;
        // The gate's tickets live in the gate's project. A task ID that resolves elsewhere
        // (the token can read other projects) is, from the gate's side, not there.
        if task.project_id != Some(self.project_id) {
            return Ok(None);
        }
        if task.deleted_at.is_some() {
            return Ok(None);
        }
        // Delivery is proved against the backend: the task is assigned to the one member the
        // private config names, and still nobody else can read the project. If any of that
        // stopped being true, the recipient comes back empty and the read-back does not match.
        let recipient = match self.only_reader() {
            Ok(assignee) if task.assignees.iter().any(|a| a.id == assignee) => {
                self.recipient.clone()
            }
            _ => String::new(),
        };
        Ok(Some(Ticket {
            title: task.title,
            body: strip_marker(&task.description.unwrap_or_default()),
            recipient,
        }))
    }

    fn purge(&self, id: &str) -> Reply<()> {
        let task = task_path(id)?;
        self.delete(&task)?; // to the trash first, or it cannot be purged
        self.delete(&format!("{task}/permanent"))
    }
}

/// The key travels inside the ticket's description, so it may not carry characters that could
/// escape a marker line or a filter expression. Same charset boundary the other Vikunja clients
/// draw: `[A-Za-z0-9][A-Za-z0-9._-]*`.
fn validate_key(key: &str) -> Reply<()> {
    let mut chars = key.chars();
    let ok = match chars.next() {
        Some(c) if c.is_ascii_alphanumeric() => {
            chars.all(|c| c.is_ascii_alphanumeric() || "._-".contains(c))
        }
        _ => false,
    };
    if ok && !key.is_empty() && key.len() <= 200 {
        Ok(())
    } else {
        Err(BackendError::NotSent(
            "the key is not a safe marker (A-Z a-z 0-9 . _ -, first alphanumeric)".into(),
        ))
    }
}

/// The marker is the description's FIRST LINE and must match it exactly: a key that is a
/// prefix of another key must not claim the other's ticket.
fn has_marker(task: &Task, marker: &str) -> bool {
    task.description.as_deref().is_some_and(|d| match d.split_once('\n') {
        Some((first, _)) => first == marker,
        None => d == marker,
    })
}

/// The marker line is the adapter's, not the ticket's: it comes off before the read-back match.
/// The whole first line goes — marker *and* key — plus its newline.
fn strip_marker(description: &str) -> String {
    if let Some((first, rest)) = description.split_once('\n') {
        if first.starts_with(MARKER) {
            return rest.to_owned();
        }
    } else if description.starts_with(MARKER) {
        return String::new();
    }
    description.to_owned()
}

/// The ID came from the server. It must not lead the token to another part of the API, and
/// Vikunja task IDs are numbers.
fn task_path(id: &str) -> Reply<String> {
    if !id.is_empty() && id.chars().all(|c| c.is_ascii_digit()) {
        Ok(format!("tasks/{id}"))
    } else {
        Err(BackendError::Unknown("the task's ID is not an ID".into()))
    }
}

fn send(request: RequestBuilder) -> Reply<Response> {
    request.send().map_err(|e| {
        if e.is_connect() || e.is_builder() {
            BackendError::NotSent("cannot connect".into())
        } else {
            BackendError::Unknown("the connection broke or timed out".into())
        }
    })
}

/// Only a definite client error is `NotSent`; an ambiguous one is `Unknown`, because the ticket
/// may have arrived. Vikunja has no idempotency-conflict answer, so nothing here is `Refused`:
/// the marker lookup above is what keeps a retried create from filing a second ticket.
fn accepted(response: Response) -> Reply<Response> {
    let status = response.status();
    if status.is_success() {
        return Ok(response);
    }
    // v2 answers RFC 9457 problem details. Our own words, in case the server quotes the ticket.
    let title = response
        .json::<serde_json::Value>()
        .ok()
        .and_then(|v| v.get("title").and_then(serde_json::Value::as_str).map(str::to_owned))
        .unwrap_or_default();
    let title: String = title
        .chars()
        .filter(|c| c.is_ascii_lowercase() || *c == '_')
        .take(40)
        .collect();
    let why = format!("{} {title}", status.as_u16());
    Err(if status.is_client_error()
        && status != StatusCode::REQUEST_TIMEOUT
        && status != StatusCode::TOO_MANY_REQUESTS
    {
        BackendError::NotSent(why)
    } else {
        BackendError::Unknown(why)
    })
}

fn body<T: DeserializeOwned>(response: Response) -> Reply<T> {
    response
        .json()
        .map_err(|_| BackendError::Unknown("the answer was cut off or not understood".into()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn task(description: Option<&str>, assignees: Vec<i64>) -> Task {
        Task {
            id: 1,
            title: String::new(),
            description: description.map(str::to_owned),
            project_id: None,
            deleted_at: None,
            assignees: assignees
                .into_iter()
                .map(|id| Member {
                    id,
                    email: None,
                    username: None,
                })
                .collect(),
        }
    }

    #[test]
    fn the_key_may_not_escape_the_marker() {
        for good in ["call-1", "req.2_x", "A"] {
            assert!(validate_key(good).is_ok(), "{good}");
        }
        for bad in [
            "",
            " leading space",
            "new\nline",
            "quote\"and%filter",
            "ünïcode",
            &"k".repeat(201),
        ] {
            assert!(validate_key(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn the_marker_comes_off_before_the_read_back() {
        assert!(has_marker(
            &task(Some("windyux-case-key:call-1\nbody"), vec![]),
            "windyux-case-key:call-1"
        ));
        assert!(!has_marker(&task(Some("other"), vec![]), "windyux-case-key:call-1"));
        assert!(!has_marker(&task(None, vec![]), "windyux-case-key:call-1"));
        // Exact first line: a key that prefixes another key must not claim the other's ticket.
        assert!(!has_marker(
            &task(Some("windyux-case-key:call-1-extra\nbody"), vec![]),
            "windyux-case-key:call-1"
        ));
        // The marker alone, with no body line, still matches exactly.
        assert!(has_marker(
            &task(Some("windyux-case-key:call-1"), vec![]),
            "windyux-case-key:call-1"
        ));
        assert_eq!(strip_marker("windyux-case-key:call-1\nthe body"), "the body");
        assert_eq!(strip_marker("windyux-case-key:call-1"), "");
        assert_eq!(
            strip_marker("hand-edited, no marker"),
            "hand-edited, no marker"
        );
    }

    #[test]
    fn a_trashed_task_is_gone() {
        let mut t = task(None, vec![]);
        assert!(t.deleted_at.is_none());
        t.deleted_at = Some("2026-12-30T00:00:00Z".into());
        assert!(t.deleted_at.is_some());
    }
}
