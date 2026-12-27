//! Tasks of `ledgerr_workflow` survive a restart, and no failure loses them.
mod common;

use std::path::{Path, PathBuf};

use ledgerr_mcp::mcp_adapter::handle_workflow_tool;
use ledgerr_mcp::TurboLedgerService;
use serde_json::{json, Value};

fn start(workbook: &Path) -> TurboLedgerService {
    TurboLedgerService::from_manifest_str(&common::manifest_for_workbook(workbook, 2026))
        .expect("start")
}

fn tasks_file(workbook: &Path) -> PathBuf {
    PathBuf::from(format!("{}.ledgerr-state.tasks.json", workbook.display()))
}

fn clean_up(workbook: &Path) {
    std::fs::remove_file(tasks_file(workbook)).expect("tasks");
    let _ = std::fs::remove_file(tasks_file(workbook).with_extension("lock"));
}

fn call(service: &TurboLedgerService, arguments: Value) -> (bool, Value) {
    let answer = handle_workflow_tool(service, &arguments);
    let text = answer["content"][0]["text"].as_str().expect("text");
    (
        answer["isError"] == json!(false),
        serde_json::from_str(text).expect("json"),
    )
}

fn create(service: &TurboLedgerService, name: &str) -> (bool, Value) {
    call(
        service,
        json!({"action": "task_create", "name": name, "description": "what for"}),
    )
}

#[test]
fn tasks_and_their_status_and_notes_survive_a_restart() {
    let workbook = common::unique_workbook_path("tasks-restart");
    let service = start(&workbook);
    for name in ["a", "b", "c"] {
        assert!(create(&service, name).0);
    }
    assert!(call(&service, json!({"action": "task_done", "name": "a"})).0);
    assert!(call(&service, json!({"action": "task_update", "name": "b", "status": "blocked", "note": "waits for c"})).0);
    drop(service);

    let service = start(&workbook);
    let (_, list) = call(&service, json!({"action": "task_list"}));
    assert_eq!(
        list,
        json!({"count": 3, "tasks": [
            {"name": "a", "status": "done", "description": "what for", "notes": []},
            {"name": "b", "status": "blocked", "description": "what for", "notes": ["waits for c"]},
            {"name": "c", "status": "pending", "description": "what for", "notes": []},
        ]})
    );
    let (_, status) = call(&service, json!({"action": "task_status"}));
    let status = status.to_string();
    for expected in [
        r#""task:a":"complete""#,
        r#""task:b":"blocked""#,
        r#""task:c":"pending""#,
    ] {
        assert!(status.contains(expected), "{expected} not in {status}");
    }
    clean_up(&workbook);
}

#[test]
fn a_task_is_created_once_and_an_unknown_one_is_an_error() {
    let workbook = common::unique_workbook_path("tasks-errors");
    let service = start(&workbook);
    assert!(create(&service, "a").0);
    let (ok, says) = create(&service, "a");
    assert!(
        !ok && says["message"] == "task 'a' already exists",
        "{says}"
    );
    let (ok, says) = call(&service, json!({"action": "task_done", "name": "b"}));
    assert!(!ok && says["message"] == "task 'b' not found", "{says}");
    clean_up(&workbook);
}

#[test]
fn a_damaged_file_stops_the_start_and_is_left_alone() {
    let workbook = common::unique_workbook_path("tasks-damaged");
    std::fs::write(tasks_file(&workbook), "{\"a\": ").expect("write");
    let manifest = common::manifest_for_workbook(&workbook, 2026);
    let error = TurboLedgerService::from_manifest_str(&manifest)
        .err()
        .expect("must not start");
    assert!(
        error.to_string().contains("failed to parse tasks")
            && error.to_string().contains("move it away"),
        "{error}"
    );
    assert_eq!(
        std::fs::read_to_string(tasks_file(&workbook)).expect("read"),
        "{\"a\": "
    );
    clean_up(&workbook);
}

#[test]
fn a_change_that_cannot_be_written_is_refused_and_not_kept() {
    let workbook = common::unique_workbook_path("tasks-unwritable");
    let service = start(&workbook);
    assert!(create(&service, "a").0);
    // A folder in the place of the temporary file makes the write fail, for root as well.
    let blocker = PathBuf::from(format!("{}.tmp", tasks_file(&workbook).display()));
    std::fs::create_dir(&blocker).expect("block");
    assert!(!create(&service, "b").0);
    std::fs::remove_dir(&blocker).expect("unblock");
    let (_, list) = call(&service, json!({"action": "task_list"}));
    assert_eq!(list["count"], 1);
    clean_up(&workbook);
}

#[test]
fn servers_on_one_workbook_share_the_tasks_and_lose_none() {
    let workbook = common::unique_workbook_path("tasks-shared");
    std::thread::scope(|scope| {
        for server in 0..4 {
            let workbook = &workbook;
            scope.spawn(move || {
                let service = start(workbook);
                for task in 0..25 {
                    assert!(create(&service, &format!("{server}-{task}")).0);
                }
            });
        }
    });
    let (_, list) = call(&start(&workbook), json!({"action": "task_list"}));
    assert_eq!(list["count"], 100);
    clean_up(&workbook);
}
