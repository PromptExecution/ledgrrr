//! The same gate on the Postgres store. Skipped unless `LEDGRRR_CASES_TEST_PG_URL` names a database
//! the test role may write: CI stays independent of a live database. The gate's own role reaches only
//! its schema `ledgrrr_gate`, so these tests also prove the code assumes nothing beyond it.
//!
//! Live-run procedure: the migrate test resets the schema first (`reset_schema`), so the one-shot
//! copy is deterministic whatever ran before; run with `--test-threads=1`. The gate tests bootstrap
//! the schema and use unique callers per run, so the suite is order-agnostic.

use std::sync::{Arc, Mutex};

use chrono::{DateTime, Duration, Utc};
use ledgerr_cases::{
    Answer, Backend, BackendError, Gate, Kind, Limits, NoBackend, PostgresStore, Store, Submission,
    Ticket,
};

fn url() -> Option<String> {
    std::env::var("LEDGRRR_CASES_TEST_PG_URL")
        .ok()
        .filter(|s| !s.trim().is_empty())
}

fn skip(what: &str) {
    eprintln!("skipping {what}: LEDGRRR_CASES_TEST_PG_URL is not set");
}

/// Unique per run, so a database kept between runs never collides with an older one.
fn run() -> String {
    format!(
        "{:x}-{:x}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos(),
        rand::random::<u32>()
    )
}

fn noon() -> DateTime<Utc> {
    "2030-01-10T12:00:00Z".parse().unwrap()
}

fn ticket(id: &str) -> Submission {
    Submission {
        request_id: id.into(),
        kind: Kind::Bug,
        title: "Export does nothing".into(),
        body: "Clicked export.".into(),
        product: "shop".into(),
        reporter_authenticated: false,
        expires_on: None,
    }
}

fn case(a: &Answer) -> String {
    match a {
        Answer::Logged { case } => case.clone(),
        other => panic!("not logged: {other:?}"),
    }
}

fn refused(a: &Answer) -> bool {
    matches!(a, Answer::Refused { .. })
}

/// A ticket system that keeps what it is sent and reads it back unchanged.
#[derive(Clone, Default)]
struct Fake(Arc<Mutex<std::collections::BTreeMap<String, Option<Ticket>>>>);

impl Backend for Fake {
    fn create(&self, key: &str, ticket: &Ticket) -> Result<String, BackendError> {
        self.0
            .lock()
            .unwrap()
            .entry(key.into())
            .or_insert(Some(ticket.clone()));
        Ok(format!("t-{key}"))
    }
    fn read(&self, id: &str) -> Result<Option<Ticket>, BackendError> {
        Ok(self.0.lock().unwrap().get(&id[2..]).cloned().flatten())
    }
    fn purge(&self, id: &str) -> Result<(), BackendError> {
        self.0.lock().unwrap().insert(id[2..].into(), None);
        Ok(())
    }
}

fn open(store: PostgresStore, backend: Box<dyn Backend>) -> Gate {
    Gate::open_store(Box::new(store), backend, "owner@example.com", Limits::default()).unwrap()
}

#[test]
fn migrating_a_sqlite_ledger_to_postgres_keeps_its_rows() {
    let Some(url) = url() else {
        skip("migrating_a_sqlite_ledger_to_postgres_keeps_its_rows");
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("cases.db");
    let caller = format!("pgtest-{}", run());
    // Own the clean-database precondition: a kept database holds earlier runs'
    // seqs and migrate skips taken ones (documented: nothing is overwritten).
    // Reset first — then the copy is deterministic whatever ran before.
    ledgerr_cases::reset_schema(&url).unwrap();
    let gate = Gate::open(
        &path,
        Box::new(NoBackend),
        "owner@example.com",
        Limits::default(),
    )
    .unwrap();
    let before = gate.submit(&caller, ticket("r1"), noon()).unwrap();
    assert_eq!(before, Answer::Pending);
    drop(gate);
    let (requests, events) = ledgerr_cases::migrate(&path, &url).unwrap();
    assert_eq!(
        (requests, events),
        (1, 1),
        "the ledger did not copy: migrate skips seqs a kept database already holds \
         (documented: nothing is overwritten). reset_schema should have prevented this — \
         re-run the gated suite with --test-threads=1"
    );
    // Running it again copies nothing: the rows are already there.
    assert_eq!(ledgerr_cases::migrate(&path, &url).unwrap(), (0, 0));
    // The row in postgres is the row from sqlite: same seq, same ticket, same answer.
    let store = PostgresStore::open(&url).unwrap();
    let entry = store.find(&caller, "r1").unwrap().expect("the row is there");
    assert_eq!(entry.ticket.map(|t| t.title), Some("Export does nothing".to_string()));
    let gate = open(store, Box::new(NoBackend));
    assert_eq!(gate.status(&caller, "r1").unwrap(), Answer::Pending);
}

#[test]
fn the_gate_runs_on_postgres_and_keeps_its_promises() {
    let Some(url) = url() else {
        skip("the_gate_runs_on_postgres_and_keeps_its_promises");
        return;
    };
    let caller = format!("pgtest-{}", run());
    let store = PostgresStore::open(&url).unwrap();
    let gate = open(store, Box::new(NoBackend));
    // No ticket system: the ticket waits, and there is no case number.
    assert_eq!(gate.submit(&caller, ticket("r1"), noon()).unwrap(), Answer::Pending);
    // Handing it in again is safe and answers the same.
    assert_eq!(gate.submit(&caller, ticket("r1"), noon()).unwrap(), Answer::Pending);
    // A different ticket under the same request_id is refused.
    assert!(refused(
        &gate
            .submit(
                &caller,
                Submission {
                    body: "other".into(),
                    ..ticket("r1")
                },
                noon()
            )
            .unwrap()
    ));
    // It tries again when due, and keeps waiting while the ticket system is away.
    gate.tick(noon() + Duration::seconds(5)).unwrap();
    assert_eq!(
        gate.status(&caller, "r1").unwrap(),
        Answer::Pending
    );
    // A second gate over the same database sees the same row: the store, not the process, holds it.
    let again = open(PostgresStore::open(&url).unwrap(), Box::new(NoBackend));
    assert_eq!(again.status(&caller, "r1").unwrap(), Answer::Pending);
    // Past its last day and without a ticket system to purge from: it expires, text and all.
    gate.tick(noon() + Duration::days(91)).unwrap();
    assert!(refused(&gate.status(&caller, "r1").unwrap()));
}

#[test]
fn a_case_number_on_postgres_outlives_its_ticket() {
    let Some(url) = url() else {
        skip("a_case_number_on_postgres_outlives_its_ticket");
        return;
    };
    let caller = format!("pgtest-{}", run());
    let fake = Fake::default();
    let gate = open(PostgresStore::open(&url).unwrap(), Box::new(fake.clone()));
    let number = case(&gate.submit(&caller, ticket("r1"), noon()).unwrap());
    assert!(number.starts_with("CASE-"));
    assert_eq!(case(&gate.status(&caller, "r1").unwrap()), number);
    // Its last day: the ticket goes to the ticket system and out of the ledger; the number stays.
    gate.tick(noon() + Duration::days(91)).unwrap();
    assert_eq!(gate.status(&caller, "r1").unwrap(), Answer::Logged { case: number.clone() });
    // And handing in the same request again still answers with the same number.
    assert_eq!(
        gate.submit(&caller, ticket("r1"), noon()).unwrap(),
        Answer::Logged { case: number }
    );
}
