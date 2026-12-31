//! Tickets as tasks in one project of an OpenTodo server, <https://github.com/OpenTodoApp/OpenTodo>, over its REST API.

use std::time::Duration;

use reqwest::blocking::{Client, RequestBuilder, Response};
use reqwest::{Method, StatusCode, Url};
use serde::de::DeserializeOwned;
use serde::Deserialize;
use serde_json::json;

use crate::{Backend, BackendError, Error, Result, Ticket};

const GIVE_UP_AFTER: Duration = Duration::from_secs(10);

type Reply<T> = std::result::Result<T, BackendError>;

/// Signs in as an account of its own that is an editor of that one project.
pub struct OpenTodo {
    client: Client,
    /// Ends in `/api/v1/`.
    api: Url,
    project: String,
    token: String,
}

#[derive(Deserialize)]
struct Task {
    id: String,
    title: String,
    description: Option<String>,
    assignee_id: Option<String>,
    /// The project the task lives in. Checked on read so a task ID that resolves to another
    /// project the token can read is, from the gate's side, not there.
    project_id: Option<String>,
    deleted_at: Option<serde_json::Value>,
}

#[derive(Deserialize)]
struct Members {
    members: Vec<Member>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Member {
    user_id: String,
    email: String,
}

#[derive(Deserialize)]
struct Me {
    user: User,
}

#[derive(Deserialize)]
struct User {
    id: String,
}

#[derive(Deserialize)]
struct Failure {
    error: Code,
}

#[derive(Deserialize)]
struct Code {
    code: String,
}

impl OpenTodo {
    /// Does not connect yet. The token goes over plain HTTP only to this machine.
    pub fn new(base_url: &str, project: &str, token: &str) -> Result<Self> {
        let bad = |why: &str| Error::Config(format!("backend: {why}"));
        let base = Url::parse(base_url).map_err(|_| bad("base_url is not a URL"))?;
        let local = matches!(base.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"));
        if base.scheme() != "https" && !(base.scheme() == "http" && local) {
            return Err(bad("base_url must be https, or http on localhost"));
        }
        if !is_id(project) {
            return Err(bad("project is not an ID"));
        }
        let token = token.trim();
        if token.is_empty() {
            return Err(bad("the token is empty"));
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
                .join("/api/v1/")
                .map_err(|_| bad("base_url is not a URL"))?,
            project: project.to_owned(),
            token: token.to_owned(),
        })
    }

    /// Whether the token works, and the project is the recipient's alone. `NotSent` is a no; `Unknown` means that the server
    /// did not say.
    pub fn check(&self, recipient: &str) -> Reply<()> {
        self.only_reader(recipient).map(|_| ())
    }

    /// The recipient's user ID, if nobody besides them and this account can read the project.
    fn only_reader(&self, recipient: &str) -> Reply<String> {
        let me: Me = self.get("me")?;
        let (mut found, mut others) = (None, false);
        for member in self.members()? {
            if member.email.eq_ignore_ascii_case(recipient) {
                found = Some(member.user_id);
            } else if member.user_id != me.user.id {
                others = true;
            }
        }
        if others {
            return Err(BackendError::NotSent(
                "people other than the recipient can read the project".into(),
            ));
        }
        found.ok_or_else(|| {
            BackendError::NotSent("the recipient is not a member of the project".into())
        })
    }

    fn members(&self) -> Reply<Vec<Member>> {
        self.get::<Members>(&format!("projects/{}/members", self.project))
            .map(|m| m.members)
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

    /// Fine if it is not there.
    fn delete(&self, path: &str) -> Reply<()> {
        let response = send(self.request(Method::DELETE, path)?)?;
        if response.status() != StatusCode::NOT_FOUND {
            accepted(response)?;
        }
        Ok(())
    }
}

impl Backend for OpenTodo {
    fn create(&self, key: &str, ticket: &Ticket) -> Reply<String> {
        // Nothing has left yet, whatever goes wrong here.
        let assignee = self.only_reader(&ticket.recipient).map_err(|e| match e {
            BackendError::Unknown(why) => BackendError::NotSent(why),
            other => other,
        })?;
        let request = self
            .request(Method::POST, "tasks")?
            .header("Idempotency-Key", key)
            .json(&json!({
                "title": ticket.title,
                "description": ticket.body,
                "project_id": self.project,
                "assignee_id": assignee,
            }));
        body::<Task>(accepted(send(request)?)?).map(|task| task.id)
    }

    fn read(&self, id: &str) -> Reply<Option<Ticket>> {
        let response = send(self.request(Method::GET, &task_path(id)?)?)?;
        if response.status() == StatusCode::NOT_FOUND {
            return Ok(None);
        }
        let task: Task = body(accepted(response)?)?;
        // The gate's tickets live in the gate's project. A task ID that resolves to another
        // project the token can read is, from the gate's side, not there.
        if task.project_id.as_deref() != Some(self.project.as_str()) {
            return Ok(None);
        }
        if task.deleted_at.is_some() {
            return Ok(None);
        }
        let recipient = self
            .members()?
            .into_iter()
            .find(|m| Some(&m.user_id) == task.assignee_id.as_ref())
            .map(|m| m.email.to_ascii_lowercase())
            .unwrap_or_default();
        Ok(Some(Ticket {
            title: task.title,
            body: task.description.unwrap_or_default(),
            recipient,
        }))
    }

    fn purge(&self, id: &str) -> Reply<()> {
        let task = task_path(id)?;
        self.delete(&task)?; // to the trash first, or it cannot be purged
        self.delete(&format!("{task}/purge"))
    }
}

fn is_id(id: &str) -> bool {
    !id.is_empty()
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_".contains(c))
}

/// The ID came from the server. It must not lead the token to another part of the API.
fn task_path(id: &str) -> Reply<String> {
    if is_id(id) {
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

/// Only a key conflict is `Refused`, because the gate takes that for "this ticket was here before". A bad token, for example, is
/// for the operator to repair, and the ticket waits.
fn accepted(response: Response) -> Reply<Response> {
    let status = response.status();
    if status.is_success() {
        return Ok(response);
    }
    let code = response
        .json::<Failure>()
        .map(|f| f.error.code)
        .unwrap_or_default();
    // Our own words, in case the server ever quotes the ticket.
    let code: String = code
        .chars()
        .filter(|c| c.is_ascii_lowercase() || *c == '_')
        .take(40)
        .collect();
    let why = format!("{} {code}", status.as_u16());
    Err(if code == "idempotency_conflict" {
        BackendError::Refused(why)
    } else if status.is_client_error()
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
