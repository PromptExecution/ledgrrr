//! The gate against a real Vikunja server. `just cases-vikunja-test`; needs Docker, or
//! Podman via CASES_CONTAINER_RUNTIME=podman.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::process::Command;
use std::time::Duration;

use chrono::{DateTime, Utc};
use ledgerr_cases::{
    Answer, Backend, BackendError, Gate, Kind, Limits, Submission, Ticket, Vikunja,
};
use reqwest::blocking::{Client, Response};
use serde_json::{json, Value};

/// 2.9.1
const IMAGE: &str = "docker.io/vikunja/vikunja@sha256:16a1048ae97df4a591b5f58e7481445c96a1fbc66bf63c0d76533259612f200a";
const GATE_USER: &str = "gate";
const GATE_EMAIL: &str = "gate@example.com";
const RECIPIENT_USER: &str = "recipient";
const RECIPIENT_EMAIL: &str = "recipient@example.com";
const THIRD_USER: &str = "third";
const PASSWORD: &str = "correct-horse-battery-staple";

fn rt(args: &[&str]) -> String {
    let runtime = std::env::var("CASES_CONTAINER_RUNTIME").unwrap_or_else(|_| "docker".to_owned());
    let out = Command::new(&runtime).args(args).output().expect("container runtime");
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8(out.stdout).unwrap().trim().to_owned()
}

struct Server {
    container: String,
    url: String,
    http: Client,
    jwt: String,
    token: String,
    project: String,
    recipient_id: i64,
}

impl Drop for Server {
    fn drop(&mut self) {
        // CASES_VIKUNJA_KEEP=1 leaves the container running for a post-mortem (`podman logs`).
        if std::env::var("CASES_VIKUNJA_KEEP").is_ok() {
            return;
        }
        let _ = rt(&["rm", "--force", "--volumes", &self.container]);
    }
}

impl Server {
    fn start() -> Self {
        let port = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let url = format!("http://127.0.0.1:{port}");
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .subsec_nanos();
        let stamp = format!("{}-{nanos}", std::process::id());
        let container = rt(&[
            "run", "--detach", "--user", "0:0", "--publish", &format!("127.0.0.1:{port}:3456"),
            "--volume", &format!("cases-vikunja-{stamp}-files:/app/vikunja/files"),
            "--volume", &format!("cases-vikunja-{stamp}-db:/db"),
            "--env", &format!("VIKUNJA_SERVICE_PUBLICURL={url}/"),
            "--env", "VIKUNJA_JWTSECRET=vikunja-cases-test-secret",
            IMAGE,
        ]);
        let http = Client::builder().no_proxy().timeout(Duration::from_secs(20)).build().unwrap();
        let mut server = Self { container, url, http, jwt: String::new(), token: String::new(), project: String::new(), recipient_id: 0 };
        server.wait();
        server.bootstrap();
        server
    }

    fn wait(&self) {
        for _ in 0..150 {
            if self.http.get(format!("{}/api/v1/info", self.url)).send().is_ok() {
                return;
            }
            std::thread::sleep(Duration::from_millis(400));
        }
        panic!("Vikunja did not start: {}", rt(&["logs", &self.container]));
    }

    fn call(&self, auth: &str, method: &str, path: &str, body: Value) -> Response {
        let request = self.http.request(method.parse().unwrap(), format!("{}/api/v2/{path}", self.url));
        let request = if auth.is_empty() {
            request
        } else {
            request.header("Authorization", format!("Bearer {auth}"))
        };
        request.json(&body).send().unwrap()
    }

    fn ok(&self, auth: &str, method: &str, path: &str, body: Value) -> Value {
        // Vikunja's SQLite is lock-prone under this test's write pattern, and a locked session
        // read answers 401 even with a valid bearer. The adapter signs in with a tk_ token,
        // which is checked against the token store and never hit this; the bootstrap may, so
        // transient answers get a short bounded retry. Definite outcomes still assert.
        let mut response = self.call(auth, method, path, body.clone());
        for _ in 1..4 {
            let transient = response.status() == reqwest::StatusCode::UNAUTHORIZED
                || response.status().is_server_error();
            if !transient {
                break;
            }
            std::thread::sleep(Duration::from_millis(300));
            response = self.call(auth, method, path, body.clone());
        }
        assert!(response.status().is_success(), "{method} {path}: {} {:?} (auth len {})", response.status(), response.text(), auth.len());
        response.json().unwrap_or(Value::Null)
    }

    fn ok_get(&self, auth: &str, path: &str) -> Value {
        let response = self.http.get(format!("{}/api/v2/{path}", self.url))
            .header("Authorization", format!("Bearer {auth}"))
            .send().unwrap();
        assert!(response.status().is_success(), "GET {path}: {} {:?}", response.status(), response.text());
        response.json().unwrap_or(Value::Null)
    }

    fn register(&self, username: &str, email: &str) {
        self.ok("", "POST", "register", json!({"username": username, "email": email, "password": PASSWORD}));
    }

    fn login(&self, username: &str) -> String {
        self.ok("", "POST", "login", json!({"username": username, "password": PASSWORD}))["token"]
            .as_str().expect("token").to_owned()
    }

    /// The gate account, the one project, the recipient as its only other member, and the
    /// token the adapter signs in with.
    fn bootstrap(&mut self) {
        self.register(GATE_USER, GATE_EMAIL);
        self.jwt = self.login(GATE_USER);
        let project = self.ok(&self.jwt, "POST", "projects", json!({"title": "Tickets"}))["id"]
            .as_i64().expect("project id");
        self.project = project.to_string();
        self.register(RECIPIENT_USER, RECIPIENT_EMAIL);
        // Read & write: the recipient must be able to delete (and finish) their own tickets.
        self.ok(&self.jwt, "POST", &format!("projects/{project}/users"),
            json!({"username": RECIPIENT_USER, "permission": 1}));
        let members = self.ok_get(&self.jwt, &format!("projects/{project}/users"));
        self.recipient_id = members["items"].as_array().unwrap().iter()
            .find(|u| u["username"].as_str() == Some(RECIPIENT_USER))
            .expect("recipient is a member")["id"].as_i64().unwrap();
        self.token = self.ok(&self.jwt, "POST", "tokens", json!({
            "title": "gate", "expires_at": "2027-12-31T00:00:00Z",
            "permissions": {
                "tasks": ["read_one", "read_all", "create", "delete", "deleted", "deleted_delete", "permanent"],
                "projects_users": ["read_all"], "projects_teams": ["read_all"],
                "projects_shares": ["read_all"], "other": ["user"],
            },
        }))["token"].as_str().expect("api token").to_owned();
    }

    /// Tasks of the project, trash excluded.
    fn tasks(&self) -> Vec<Value> {
        self.ok_get(&self.token, &format!("projects/{}/tasks", self.project))["items"]
            .as_array().unwrap().clone()
    }

    /// Trashed tasks of the project.
    fn trash(&self) -> Vec<Value> {
        let pid: i64 = self.project.parse().unwrap();
        self.ok_get(&self.token, "tasks/deleted")["items"].as_array().unwrap()
            .iter().filter(|t| t["project_id"].as_i64() == Some(pid)).cloned().collect()
    }

    /// Deletes a task as the named user, through their own session.
    fn delete_task(&self, username: &str, id: i64) {
        let jwt = self.login(username);
        let response = self.http.delete(format!("{}/api/v2/tasks/{id}", self.url))
            .header("Authorization", format!("Bearer {jwt}"))
            .send().unwrap();
        assert!(response.status().is_success(), "delete as {username}: {} {:?}", response.status(), response.text());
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
#[ignore = "needs Docker or Podman"]
fn the_gate_works_with_a_real_server() {
    let server = Server::start();
    let connect = || {
        Vikunja::new(&server.url, &server.project, &server.token, RECIPIENT_EMAIL, RECIPIENT_USER).unwrap()
    };

    connect().check().unwrap();
    let nobody = Vikunja::new(&server.url, &server.project, &server.token, RECIPIENT_EMAIL, "nobody").unwrap();
    assert!(matches!(nobody.check(), Err(BackendError::NotSent(_))));

    let dir = tempfile::tempdir().unwrap();
    let gate = Gate::open(&dir.path().join("cases.db"), Box::new(connect()), RECIPIENT_EMAIL, Limits::default()).unwrap();
    let status = |id: &str| gate.status("windyux", id).unwrap();
    let logged = |a: &Answer| matches!(a, Answer::Logged { .. });

    // Read back unchanged, and it is the recipient's.
    let first = gate.submit("windyux", ticket("r1"), noon()).unwrap();
    assert!(logged(&first), "{first:?}");
    let tasks = server.tasks();
    assert_eq!(tasks.len(), 1);
    assert!(tasks[0]["description"].as_str().unwrap().starts_with("windyux-case-key:"));
    let assignees = tasks[0]["assignees"].as_array().unwrap();
    assert!(assignees.iter().any(|a| a["id"].as_i64() == Some(server.recipient_id)));
    let id = tasks[0]["id"].as_i64().unwrap().to_string();
    let sent = ticket("r1");
    // The gate stamps what people wrote (metadata header + code block) before the backend sees
    // it, so the read-back carries that stamp. The marker line is gone; the content is inside.
    let read_back = connect().read(&id).unwrap().expect("the ticket reads back");
    assert_eq!(read_back.title, sent.title);
    assert_eq!(read_back.recipient, RECIPIENT_EMAIL);
    assert!(!read_back.body.contains("windyux-case-key"), "the marker stays off the read-back");
    assert!(read_back.body.contains("product: shop"), "the content survived");
    assert!(read_back.body.contains("- [ ] one"));

    // Down: no number. Up again: one ticket, one number.
    rt(&["stop", &server.container]);
    assert!(matches!(connect().check(), Err(BackendError::Unknown(_))));
    assert_eq!(gate.submit("windyux", ticket("r2"), noon()).unwrap(), Answer::Pending);
    rt(&["start", &server.container]);
    server.wait();
    gate.tick(noon() + chrono::Duration::minutes(1)).unwrap();
    assert!(logged(&status("r2")));
    assert_eq!(server.tasks().len(), 2);

    // The same key never makes a second task. Whether different content under one key is
    // refused is the gate's guarantee, not the backend's: Vikunja has no server-side conflict
    // to surface, and a mismatched read-back simply does not match.
    let backend = connect();
    let t = Ticket { title: "t".into(), body: "b".into(), recipient: RECIPIENT_EMAIL.into() };
    let id2 = backend.create("key-1", &t).unwrap();
    assert_eq!(backend.create("key-1", &t).unwrap(), id2);
    assert_eq!(backend.read(&id2).unwrap().as_ref(), Some(&t));
    backend.purge(&id2).unwrap();
    backend.purge(&id2).unwrap();
    assert_eq!(backend.read(&id2).unwrap(), None);

    // What the recipient deletes stays deleted, and the case number does not change.
    server.delete_task(RECIPIENT_USER, tasks[0]["id"].as_i64().unwrap());
    gate.tick(noon() + chrono::Duration::minutes(10)).unwrap();
    assert_eq!(server.tasks().len(), 1);
    assert_eq!(status("r1"), first);

    // Someone else joins the project: tickets wait. A fresh login: Vikunja 2.9.1 proved
    // flaky about a JWT session that has been idle a while (the bootstrap JWT was refused
    // mid-test; a fresh one was accepted at once). The adapter never depends on this — it
    // signs in with a tk_ API token, which Vikunja checks against the token store.
    server.register(THIRD_USER, "third@example.com");
    let jwt = server.login(GATE_USER);
    server.ok(&jwt, "POST", &format!("projects/{}/users", server.project),
        json!({"username": THIRD_USER, "permission": 0}));
    assert!(matches!(connect().check(), Err(BackendError::NotSent(_))));
    assert_eq!(gate.submit("windyux", ticket("r3"), noon()).unwrap(), Answer::Pending);
    assert_eq!(server.tasks().len(), 1);

    // At expiry it is gone from the trash too.
    gate.tick(noon() + chrono::Duration::days(91)).unwrap();
    assert!(server.tasks().is_empty());
    assert!(server.trash().is_empty());
}

/// A server that gives one answer to everything.
fn always(answer: &'static str) -> Vikunja {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = stream.unwrap();
            let _ = stream.read(&mut [0; 4096]);
            let _ = stream.write_all(answer.as_bytes());
        }
    });
    Vikunja::new(&url, "1", "tk_unit_test_token", "r@example.com", "ruser").unwrap()
}

#[test]
fn an_error_is_not_mistaken_for_an_answer() {
    let unauthorized = always("HTTP/1.1 401 Unauthorized\r\ncontent-length: 0\r\nconnection: close\r\n\r\n");
    assert!(matches!(unauthorized.read("1"), Err(BackendError::NotSent(_))));
    let broken = "HTTP/1.1 500 Internal Server Error\r\ncontent-length: 0\r\nconnection: close\r\n\r\n";
    assert!(matches!(always(broken).purge("1"), Err(BackendError::Unknown(_))));
    for unclear in [
        broken,
        "HTTP/1.1 302 Found\r\nlocation: /login\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
        "HTTP/1.1 200 OK\r\ncontent-length: 2\r\nconnection: close\r\n\r\n{}",
        "",
    ] {
        assert!(matches!(always(unclear).read("1"), Err(BackendError::Unknown(_))), "{unclear}");
    }
}

#[test]
fn the_token_does_not_travel_in_the_clear() {
    for (url, fine) in [
        ("https://tasks.example.com", true),
        ("http://127.0.0.1:8080", true),
        ("http://localhost:8080", true),
        ("http://tasks.example.com", false),
        ("http://localhost.example.com", false),
        ("tasks", false),
    ] {
        assert_eq!(Vikunja::new(url, "1", "tk_unit_test_token", "r@example.com", "ruser").is_ok(), fine, "{url}");
    }
    assert!(Vikunja::new("https://tasks.example.com", "../me", "tk_unit_test_token", "r@example.com", "ruser").is_err());
    assert!(Vikunja::new("https://tasks.example.com", "1", " \n", "r@example.com", "ruser").is_err());
    assert!(Vikunja::new("https://tasks.example.com", "1", "eyJhbGciOiJI", "r@example.com", "ruser").is_err());
    assert!(Vikunja::new("https://tasks.example.com", "1", "tk_unit_test_token", " ", "ruser").is_err());
    assert!(Vikunja::new("https://tasks.example.com", "1", "tk_unit_test_token", "r@example.com", " ").is_err());
}

#[test]
fn an_id_cannot_lead_elsewhere() {
    let gone = "HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\nconnection: close\r\n\r\n";
    assert_eq!(always(gone).read("1").unwrap(), None);
    for bad in ["", "../projects/1", "1?x=1", "t/../../me", "1abc"] {
        assert!(always(gone).read(bad).is_err(), "{bad}");
        assert!(always(gone).purge(bad).is_err(), "{bad}");
    }
}
