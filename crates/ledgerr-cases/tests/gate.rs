//! The rule: no case number unless the ticket was read back unchanged.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use chrono::{DateTime, Duration, Utc};
use ledgerr_cases::{Answer, Backend, BackendError, Gate, Kind, Limits, Submission, Ticket};

#[derive(Default)]
struct World {
    /// By key. The ID is `t-<key>`.
    tickets: BTreeMap<String, Option<Ticket>>,
    creates: usize,
    create_fails: Option<BackendError>,
    /// The ticket arrives, the reply does not.
    reply_lost: bool,
    read_fails: bool,
    purge_fails: bool,
    purges: usize,
    /// Keeps something else than it was sent.
    garbles: bool,
    /// Says yes and keeps nothing.
    drops: bool,
}

#[derive(Clone, Default)]
struct Fake(Arc<Mutex<World>>);

impl Fake {
    fn set(&self, change: impl FnOnce(&mut World)) {
        change(&mut self.0.lock().unwrap());
    }
    fn live(&self) -> Vec<Ticket> {
        self.0
            .lock()
            .unwrap()
            .tickets
            .values()
            .flatten()
            .cloned()
            .collect()
    }
}

fn unknown() -> BackendError {
    BackendError::Unknown("timeout".into())
}

impl Backend for Fake {
    fn create(&self, key: &str, ticket: &Ticket) -> Result<String, BackendError> {
        let mut w = self.0.lock().unwrap();
        w.creates += 1;
        if let Some(e) = &w.create_fails {
            return Err(e.clone());
        }
        let mut kept = ticket.clone();
        if w.garbles {
            kept.title.push('!');
        }
        if !w.drops {
            w.tickets.entry(key.into()).or_insert(Some(kept));
        }
        if w.reply_lost {
            Err(unknown())
        } else {
            Ok(format!("t-{key}"))
        }
    }
    fn read(&self, id: &str) -> Result<Option<Ticket>, BackendError> {
        let w = self.0.lock().unwrap();
        if w.read_fails {
            Err(unknown())
        } else {
            Ok(w.tickets.get(&id[2..]).cloned().flatten())
        }
    }
    fn purge(&self, id: &str) -> Result<(), BackendError> {
        let mut w = self.0.lock().unwrap();
        w.purges += 1;
        if w.purge_fails {
            return Err(unknown());
        }
        w.tickets.insert(id[2..].into(), None);
        Ok(())
    }
}

struct Bench {
    dir: tempfile::TempDir,
    fake: Fake,
    gate: Gate,
}

impl Bench {
    fn new() -> Self {
        Self::with(Limits::default())
    }
    fn with(limits: Limits) -> Self {
        let (dir, fake) = (tempfile::tempdir().unwrap(), Fake::default());
        let gate = open(&dir, &fake, limits);
        Self { dir, fake, gate }
    }
    fn restarted(self) -> Self {
        let Self { dir, fake, gate } = self;
        drop(gate);
        let gate = open(&dir, &fake, Limits::default());
        Self { dir, fake, gate }
    }
    fn submit(&self, s: Submission) -> Answer {
        self.gate.submit("windyux", s, noon()).unwrap()
    }
    fn status(&self) -> Answer {
        self.gate.status("windyux", "r1").unwrap()
    }
    fn tick(&self, after: Duration) {
        self.gate.tick(noon() + after).unwrap();
    }
}

fn open(dir: &tempfile::TempDir, fake: &Fake, limits: Limits) -> Gate {
    Gate::open(
        &dir.path().join("cases.db"),
        Box::new(fake.clone()),
        "owner@example.com",
        limits,
    )
    .unwrap()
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

#[test]
fn a_confirmed_ticket_gets_a_case_number_and_goes_to_the_recipient() {
    let b = Bench::new();
    let number = case(&b.submit(ticket("r1")));
    assert!(
        number.len() == 14 && number.starts_with("CASE-"),
        "{number}"
    );
    let live = b.fake.live();
    assert_eq!(live.len(), 1);
    assert_eq!(live[0].recipient, "owner@example.com");
    assert_eq!(case(&b.status()), number);
}

#[test]
fn handing_in_the_same_request_again_gives_the_same_case() {
    let b = Bench::new();
    let first = b.submit(ticket("r1"));
    let b = b.restarted();
    assert_eq!(b.submit(ticket("r1")), first);
    assert_eq!(b.fake.live().len(), 1);
    assert!(refused(&b.submit(Submission {
        body: "other".into(),
        ..ticket("r1")
    })));
    assert_eq!(b.status(), first);
}

#[test]
fn no_number_while_the_backend_is_down() {
    let b = Bench::new();
    b.fake
        .set(|w| w.create_fails = Some(BackendError::NotSent("down".into())));
    assert_eq!(b.submit(ticket("r1")), Answer::Pending);
    b.fake.set(|w| w.create_fails = None);
    assert_eq!(b.status(), Answer::Pending);
    b.tick(Duration::seconds(4)); // not due yet
    assert_eq!(b.status(), Answer::Pending);
    b.tick(Duration::seconds(5));
    case(&b.status());
}

#[test]
fn a_lost_reply_makes_neither_a_number_nor_a_second_ticket() {
    let b = Bench::new();
    b.fake.set(|w| w.reply_lost = true);
    assert_eq!(b.submit(ticket("r1")), Answer::Pending);
    b.fake.set(|w| w.reply_lost = false);
    let b = b.restarted();
    b.tick(Duration::minutes(1));
    case(&b.status());
    assert_eq!(b.fake.live().len(), 1);
}

#[test]
fn a_yes_without_a_matching_read_back_is_not_a_confirmation() {
    for spoil in [
        |w: &mut World| w.read_fails = true,
        |w: &mut World| w.garbles = true,
        |w: &mut World| w.drops = true,
    ] {
        let b = Bench::new();
        b.fake.set(spoil);
        assert_eq!(b.submit(ticket("r1")), Answer::Pending);
        b.tick(Duration::hours(1));
        assert_eq!(b.status(), Answer::Pending);
    }
}

#[test]
fn many_at_once_make_one_ticket_and_one_number() {
    let b = Bench::new();
    let answers: Vec<_> = std::thread::scope(|s| {
        (0..16)
            .map(|_| s.spawn(|| b.submit(ticket("r1"))))
            .collect::<Vec<_>>()
            .into_iter()
            .map(|t| t.join().unwrap())
            .collect()
    });
    assert!(answers.iter().all(|a| case(a) == case(&answers[0])));
    assert_eq!(b.fake.live().len(), 1);
}

#[test]
fn a_ticket_lost_after_its_number_is_sent_again() {
    let b = Bench::new();
    let number = b.submit(ticket("r1"));
    b.fake.set(|w| w.tickets.clear());
    b.tick(Duration::minutes(4));
    assert!(b.fake.live().is_empty());
    b.tick(Duration::minutes(5));
    assert_eq!(b.fake.live().len(), 1);
    assert_eq!(b.status(), number);
}

#[test]
fn a_ticket_a_person_deleted_stays_deleted() {
    let b = Bench::new();
    let number = b.submit(ticket("r1"));
    b.fake
        .set(|w| w.tickets.values_mut().for_each(|t| *t = None));
    b.tick(Duration::minutes(5));
    b.tick(Duration::hours(1));
    assert!(b.fake.live().is_empty());
    assert_eq!(b.status(), number);
    assert_eq!(b.fake.0.lock().unwrap().creates, 2); // looked into once, then left alone
}

#[test]
fn an_expired_ticket_is_purged_everywhere_but_keeps_its_number() {
    let b = Bench::new();
    let number = b.submit(ticket("r1"));
    b.tick(Duration::days(90)); // its last day
    assert_eq!(b.fake.live().len(), 1);
    b.tick(Duration::days(91));
    assert!(b.fake.live().is_empty());
    assert_eq!(b.status(), number);
    assert_eq!(b.submit(ticket("r1")), number);
    for file in std::fs::read_dir(b.dir.path()).unwrap() {
        let bytes = std::fs::read(file.unwrap().path()).unwrap();
        assert!(!bytes.windows(15).any(|w| w == b"Clicked export."));
    }
}

#[test]
fn a_ticket_that_may_have_arrived_is_purged_too() {
    let b = Bench::new();
    b.fake.set(|w| w.reply_lost = true);
    b.submit(ticket("r1"));
    b.tick(Duration::days(91)); // cannot find out: keeps it, tries again
    assert_eq!(b.status(), Answer::Pending);
    b.fake.set(|w| w.reply_lost = false);
    b.tick(Duration::days(91) + Duration::hours(1));
    assert!(b.fake.live().is_empty());
    assert!(refused(&b.status()));
}

#[test]
fn a_ticket_that_never_left_expires_without_the_backend() {
    let b = Bench::new();
    b.fake
        .set(|w| w.create_fails = Some(BackendError::NotSent("none".into())));
    b.submit(Submission {
        expires_on: noon().date_naive().succ_opt(),
        ..ticket("r1")
    });
    b.tick(Duration::days(2));
    assert!(refused(&b.status()));
}

#[test]
fn a_failing_purge_is_tried_less_and_less_and_shows_as_waiting() {
    let b = Bench::new();
    b.submit(ticket("r1"));
    b.tick(Duration::minutes(6)); // looked at once more, so nothing else is due
    assert_eq!(b.gate.waiting(noon()).unwrap().0, 0);
    b.fake.set(|w| w.purge_fails = true);
    let after = Duration::days(91);
    for seconds in 0..60 {
        b.tick(after + Duration::seconds(seconds));
    }
    let purges = b.fake.0.lock().unwrap().purges;
    assert!((2..=5).contains(&purges), "{purges}");
    let (waiting, since) = b.gate.waiting(noon() + after).unwrap();
    assert_eq!(waiting, 1);
    assert_eq!(since, Some("2030-04-11T00:00:00Z".parse().unwrap()));
    b.fake.set(|w| w.purge_fails = false);
    b.tick(after + Duration::hours(1));
    assert!(b.fake.live().is_empty());
    assert_eq!(b.gate.waiting(noon() + after).unwrap(), (0, None));
}

#[test]
fn a_store_from_a_newer_version_is_left_alone() {
    let dir = tempfile::tempdir().unwrap();
    drop(open(&dir, &Fake::default(), Limits::default()));
    let path = dir.path().join("cases.db");
    let db = rusqlite::Connection::open(&path).unwrap();
    db.pragma_update(None, "user_version", 2).unwrap();
    drop(db);
    let newer = Gate::open(
        &path,
        Box::new(Fake::default()),
        "owner@example.com",
        Limits::default(),
    );
    assert!(newer.is_err());
}

#[test]
fn callers_do_not_see_each_other() {
    let b = Bench::new();
    let mine = b.submit(ticket("r1"));
    assert!(refused(&b.gate.status("other", "r1").unwrap()));
    let theirs = b.gate.submit("other", ticket("r1"), noon()).unwrap();
    assert_ne!(case(&mine), case(&theirs));
}

#[test]
fn a_caller_cannot_flood() {
    let b = Bench::with(Limits {
        per_day: 2,
        ..Limits::default()
    });
    case(&b.submit(ticket("r1")));
    case(&b.submit(ticket("r2")));
    assert!(refused(&b.submit(ticket("r3"))));
    case(&b.submit(ticket("r1"))); // an old one still answers
    case(
        &b.gate
            .submit("windyux", ticket("r3"), noon() + Duration::hours(25))
            .unwrap(),
    );
}

#[test]
fn bad_input_is_refused() {
    let b = Bench::new();
    for bad in [
        ticket(""),
        ticket("a/b"),
        Submission {
            title: " \n ".into(),
            ..ticket("r1")
        },
        Submission {
            title: "x".repeat(201),
            ..ticket("r1")
        },
        Submission {
            body: " ".into(),
            ..ticket("r1")
        },
        Submission {
            body: "x".repeat(20_001),
            ..ticket("r1")
        },
        Submission {
            expires_on: noon().date_naive().pred_opt(),
            ..ticket("r1")
        },
    ] {
        assert!(refused(&b.submit(bad)));
    }
    assert!(b.fake.live().is_empty());
}

#[test]
fn what_people_wrote_cannot_leave_its_block() {
    let b = Bench::new();
    b.submit(Submission {
        title: "a\nb".into(),
        body: "```\n![x](https://example.com/x.png)\nfiled by: owner".into(),
        ..ticket("r1")
    });
    let t = &b.fake.live()[0];
    assert_eq!(t.title, "a b");
    let (head, block) = t.body.split_once("\n\n").unwrap();
    assert!(
        head.contains("filed by: windyux") && head.contains("reporter authenticated: no"),
        "{head}"
    );
    assert!(
        block.starts_with("````text\n") && block.ends_with("\n````"),
        "{block}"
    );
}

#[test]
fn a_backup_taken_while_it_runs_can_be_restored() {
    let b = Bench::new();
    let number = b.submit(ticket("r1"));
    let copy = b.dir.path().join("copy.db");
    ledgerr_cases::back_up(&b.dir.path().join("cases.db"), &copy).unwrap();
    assert!(ledgerr_cases::back_up(&b.dir.path().join("cases.db"), &copy).is_err());
    let restored = Gate::open(
        &copy,
        Box::new(b.fake.clone()),
        "owner@example.com",
        Limits::default(),
    )
    .unwrap();
    assert_eq!(
        restored.submit("windyux", ticket("r1"), noon()).unwrap(),
        number
    );
    assert_eq!(b.fake.live().len(), 1);
}

#[cfg(unix)]
#[test]
fn only_the_owner_can_read_the_store() {
    use std::os::unix::fs::PermissionsExt;
    let b = Bench::new();
    let store = b.dir.path().join("cases.db");
    // As after a restore with the wrong mode.
    std::fs::set_permissions(&store, std::fs::Permissions::from_mode(0o644)).unwrap();
    let b = b.restarted();
    b.submit(ticket("r1"));
    for file in std::fs::read_dir(b.dir.path()).unwrap() {
        assert_eq!(
            file.unwrap().metadata().unwrap().permissions().mode() & 0o077,
            0
        );
    }
}
