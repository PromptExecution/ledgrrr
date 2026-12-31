//! The gate against a real OpenTodo server. `just cases-opentodo-test`; needs Docker.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::process::Command;
use std::time::Duration;

use chrono::{DateTime, Utc};
use ledgerr_cases::{
    Answer, Backend, BackendError, Gate, Kind, Limits, OpenTodo, Submission, Ticket,
};
use reqwest::blocking::{Client, Response};
use serde_json::{json, Value};

/// 1.32.0
const IMAGE: &str = "ghcr.io/opentodoapp/opentodo@sha256:f94f85bd1f6f572b00832b94279ae97094efc2fd690db5922a4594676bbcb6cf";
const OWNER: &str = "owner@example.com";

fn docker(args: &[&str]) -> String {
    let out = Command::new("docker").args(args).output().expect("docker");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap().trim().to_owned()
}

struct Server {
    container: String,
    url: String,
    http: Client,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = Command::new("docker")
            .args(["rm", "--force", "--volumes", &self.container])
            .output();
    }
}

impl Server {
    fn start() -> Self {
        let port = TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let url = format!("http://127.0.0.1:{port}");
        let (publish, base) = (
            format!("127.0.0.1:{port}:8080"),
            format!("OPENTODO_BASE_URL={url}"),
        );
        let container = docker(&[
            "run",
            "--detach",
            "--publish",
            &publish,
            "--env",
            &base,
            "--env",
            "OPENTODO_SETUP_TOKEN=invented-setup-token",
            IMAGE,
        ]);
        let http = Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(10))
            .build()
            .unwrap();
        let server = Self {
            container,
            url,
            http,
        };
        server.wait();
        server
    }
    fn wait(&self) {
        for _ in 0..100 {
            if self.http.get(&self.url).send().is_ok() {
                return;
            }
            std::thread::sleep(Duration::from_millis(200));
        }
        panic!(
            "OpenTodo did not start: {}",
            docker(&["logs", &self.container])
        );
    }
    fn call(&self, auth: &str, method: &str, path: &str, json: Value) -> Response {
        let (name, value) = auth.split_once(": ").unwrap();
        let request = self.http.request(
            method.parse().unwrap(),
            format!("{}/api/v1/{path}", self.url),
        );
        request
            .header(name, value)
            .header("origin", &self.url)
            .json(&json)
            .send()
            .unwrap()
    }
    fn ok(&self, auth: &str, method: &str, path: &str, json: Value) -> Value {
        let response = self.call(auth, method, path, json);
        assert!(
            response.status().is_success(),
            "{method} {path}: {} {:?}",
            response.status(),
            response.text()
        );
        response.json().unwrap_or(Value::Null)
    }
    /// Signs up and returns the session.
    fn register(&self, email: &str, extra: (&str, &str)) -> String {
        let mut form =
            json!({"email": email, "name": email, "password": "correct horse battery staple"});
        form[extra.0] = extra.1.into();
        let response = self.call("x-none: 1", "POST", "auth/register", form);
        assert!(response.status().is_success(), "{:?}", response.text());
        let cookies: Vec<_> = response
            .headers()
            .get_all("set-cookie")
            .iter()
            .map(|c| c.to_str().unwrap().split(';').next().unwrap())
            .collect();
        format!("cookie: {}", cookies.join("; "))
    }
    /// A second account that has joined the project.
    fn join(&self, owner: &str, project: &str, email: &str) -> String {
        let invitation = self.ok(owner, "POST", "invitations", json!({})).to_string();
        let token = invitation
            .split("/invite/")
            .nth(1)
            .unwrap()
            .split('"')
            .next()
            .unwrap();
        let session = self.register(email, ("invitation", token));
        self.ok(
            owner,
            "POST",
            &format!("projects/{project}/members"),
            json!({"email": email, "role": "editor"}),
        );
        let open = self
            .ok(&session, "GET", "me/member-invitations", Value::Null)
            .to_string();
        let id = open
            .split("\"id\":\"")
            .nth(1)
            .unwrap()
            .split('"')
            .next()
            .unwrap();
        self.ok(
            &session,
            "POST",
            &format!("me/member-invitations/{id}/accept"),
            json!({}),
        );
        session
    }
}

fn noon() -> DateTime<Utc> {
    "2030-01-10T12:00:00Z".parse().unwrap()
}

fn ticket(id: &str) -> Submission {
    Submission {
        request_id: id.into(),
        kind: Kind::Bug,
        title: "*Export* <b>does</b> nothing & 导出 🧾".into(),
        body: "- [ ] one\n\n```\n\ttab  two spaces  \n<script>x</script> ![x](https://example.com/x.png)\n\\* 失败".into(),
        product: "shop".into(),
        reporter_authenticated: false,
        expires_on: None,
    }
}

#[test]
#[ignore = "needs Docker"]
fn the_gate_works_with_a_real_server() {
    let server = Server::start();
    let owner = server.register(OWNER, ("setupToken", "invented-setup-token"));
    let project = server.ok(&owner, "POST", "projects", json!({"name": "Tickets"}))["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let gate_session = server.join(&owner, &project, "gate@example.com");
    let token = server.ok(
        &gate_session,
        "POST",
        "tokens",
        json!({"name": "gate", "scope": "full"}),
    )["secret"]
        .as_str()
        .unwrap()
        .to_owned();
    let connect = |token: &str| OpenTodo::new(&server.url, &project, token).unwrap();
    let tasks = || {
        let all = server.ok(&owner, "GET", "tasks", Value::Null);
        let all = all
            .as_array()
            .or_else(|| all["tasks"].as_array())
            .or_else(|| all["items"].as_array())
            .expect("a list")
            .clone();
        all.into_iter()
            .filter(|t| t["project_id"] == project.as_str() && t["deleted_at"].is_null())
            .collect::<Vec<_>>()
    };

    connect(&token).check(OWNER).unwrap();
    assert!(matches!(
        connect("wrong").check(OWNER),
        Err(BackendError::NotSent(_))
    ));
    assert!(matches!(
        connect(&token).check("nobody@example.com"),
        Err(BackendError::NotSent(_))
    ));

    let dir = tempfile::tempdir().unwrap();
    let gate = Gate::open(
        &dir.path().join("cases.db"),
        Box::new(connect(&token)),
        OWNER,
        Limits::default(),
    )
    .unwrap();
    let status = |id: &str| gate.status("windyux", id).unwrap();
    let logged = |a: &Answer| matches!(a, Answer::Logged { .. });

    // Read back unchanged, and it is the owner's.
    let first = gate.submit("windyux", ticket("r1"), noon()).unwrap();
    assert!(logged(&first), "{first:?}");
    let task = tasks().remove(0);
    let me = server.ok(&owner, "GET", "me", Value::Null);
    assert_eq!(task["assignee_id"], me["user"]["id"]);

    // Down: no number. Up again: one ticket, one number.
    docker(&["stop", &server.container]);
    assert!(matches!(
        connect(&token).check(OWNER),
        Err(BackendError::Unknown(_))
    ));
    assert_eq!(
        gate.submit("windyux", ticket("r2"), noon()).unwrap(),
        Answer::Pending
    );
    docker(&["start", &server.container]);
    server.wait();
    gate.tick(noon() + chrono::Duration::minutes(1)).unwrap();
    assert!(logged(&status("r2")));
    assert_eq!(tasks().len(), 2);

    // The same key never makes a second task. Other content under it is refused.
    let backend = connect(&token);
    let mut t = Ticket {
        title: "t".into(),
        body: "b".into(),
        recipient: OWNER.into(),
    };
    let id = backend.create("key-1", &t).unwrap();
    assert_eq!(backend.create("key-1", &t).unwrap(), id);
    assert_eq!(backend.read(&id).unwrap().as_ref(), Some(&t));
    t.title = "other".into();
    assert!(matches!(
        backend.create("key-1", &t),
        Err(BackendError::Refused(_))
    ));
    backend.purge(&id).unwrap();
    backend.purge(&id).unwrap();
    assert_eq!(backend.read(&id).unwrap(), None);

    // What the owner deletes stays deleted.
    server.ok(
        &owner,
        "DELETE",
        &format!("tasks/{}", task["id"].as_str().unwrap()),
        Value::Null,
    );
    gate.tick(noon() + chrono::Duration::minutes(10)).unwrap();
    assert_eq!(tasks().len(), 1);
    assert_eq!(status("r1"), first);

    // Someone else joins the project: tickets wait.
    server.join(&owner, &project, "third@example.com");
    assert!(matches!(
        connect(&token).check(OWNER),
        Err(BackendError::NotSent(_))
    ));
    assert_eq!(
        gate.submit("windyux", ticket("r3"), noon()).unwrap(),
        Answer::Pending
    );
    assert_eq!(tasks().len(), 1);

    // At expiry it is gone from the trash too.
    gate.tick(noon() + chrono::Duration::days(91)).unwrap();
    assert!(tasks().is_empty());
    for id in [task["id"].as_str().unwrap(), &id] {
        let purged = server.call(&owner, "DELETE", &format!("tasks/{id}/purge"), Value::Null);
        assert!(!purged.status().is_success());
    }
}

/// A server that gives one answer to everything.
fn always(answer: impl Into<String>) -> OpenTodo {
    let answer = answer.into();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = stream.unwrap();
            let _ = stream.read(&mut [0; 4096]);
            let _ = stream.write_all(answer.as_bytes());
        }
    });
    OpenTodo::new(&url, "p", "t").unwrap()
}

#[test]
fn an_error_is_not_mistaken_for_an_answer() {
    let unauthorized =
        always("HTTP/1.1 401 Unauthorized\r\ncontent-length: 0\r\nconnection: close\r\n\r\n");
    assert!(matches!(
        unauthorized.read("x"),
        Err(BackendError::NotSent(_))
    ));
    let broken =
        "HTTP/1.1 500 Internal Server Error\r\ncontent-length: 0\r\nconnection: close\r\n\r\n";
    assert!(matches!(
        always(broken).purge("x"),
        Err(BackendError::Unknown(_))
    ));
    for unclear in [
        broken,
        "HTTP/1.1 302 Found\r\nlocation: /login\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
        "HTTP/1.1 200 OK\r\ncontent-length: 2\r\nconnection: close\r\n\r\n{}",
        "",
    ] {
        assert!(
            matches!(always(unclear).read("x"), Err(BackendError::Unknown(_))),
            "{unclear}"
        );
    }
}

#[test]
fn the_token_does_not_travel_in_the_clear() {
    for (url, fine) in [
        ("https://todo.example.com", true),
        ("http://127.0.0.1:8080", true),
        ("http://localhost:8080", true),
        ("http://todo.example.com", false),
        ("http://localhost.example.com", false),
        ("todo", false),
    ] {
        assert_eq!(OpenTodo::new(url, "p", "t").is_ok(), fine, "{url}");
    }
    assert!(OpenTodo::new("https://todo.example.com", "../me", "t").is_err());
    assert!(OpenTodo::new("https://todo.example.com", "p", " \n").is_err());
}

#[test]
fn an_id_cannot_lead_elsewhere() {
    let gone = "HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\nconnection: close\r\n\r\n";
    assert_eq!(always(gone).read("t-1").unwrap(), None);
    for bad in ["", "../projects/p", "t/../../me", "t?x=1"] {
        assert!(always(gone).read(bad).is_err(), "{bad}");
        assert!(always(gone).purge(bad).is_err(), "{bad}");
    }
}

/// A 200 answer carrying one task JSON, for the fake server above.
fn task_answer(task_json: &str) -> String {
    format!(
        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
        task_json.len(),
        task_json
    )
}

#[test]
fn a_task_from_another_project_is_not_there() {
    // The gate's tickets live in the gate's project. A task ID that resolves to another project
    // the token can read is, from the gate's side, not there; a task with no project_id at all
    // fails closed too, rather than being taken for the gate's own.
    let wrong_project = r#"{"id":"t-1","title":"x","description":"y","assignee_id":null,"project_id":"another-project","deleted_at":null}"#;
    assert_eq!(always(task_answer(wrong_project)).read("t-1").unwrap(), None);
    let no_project = r#"{"id":"t-1","title":"x","description":"y","assignee_id":null,"deleted_at":null}"#;
    assert_eq!(always(task_answer(no_project)).read("t-1").unwrap(), None);
}
