use chrono::{DateTime, Duration, Utc};
use ledgerr_spend_authority::{Error, Event, Mandates, Registry, Request, Snapshot};
use rust_decimal::Decimal;

const MANDATES: &str = r#"
schema = 1
tenant = "example"

[[mandate]]
project = "shop"
reason = "answers customers"
approved_by = "owner"
valid_until = "2030-01-31"
models = ["paid/large", "paid/small-*"]
usd_per_day = "10"
holders = ["mailer", "ci-*"]
max_hours = 48

[[mandate]]
project = "game"
reason = "level design"
approved_by = "owner"
valid_until = "2030-06-30"
models = ["paid/large"]
usd_per_day = "3"
holders = ["*"]
max_hours = 1
"#;

fn at(text: &str) -> DateTime<Utc> {
    text.parse().unwrap()
}

fn noon() -> DateTime<Utc> {
    at("2030-01-10T12:00:00Z")
}

fn hash(n: u8) -> String {
    format!("sha256:{}", format!("{n:02x}").repeat(32))
}

fn ask(project: &str, holder: &str, key: u8, usd: i64, hours: i64) -> Request {
    Request {
        project: project.into(),
        holder: holder.into(),
        key_hash: hash(key),
        models: vec![],
        usd_per_day: Decimal::from(usd),
        lifetime: Duration::hours(hours),
        reason: "test".into(),
        issued_by: "tester".into(),
    }
}

fn open(dir: &tempfile::TempDir, text: &str) -> Registry {
    Registry::open(&dir.path().join("spend.db"), Mandates::load(text).unwrap()).unwrap()
}

fn setup() -> (tempfile::TempDir, Registry) {
    let dir = tempfile::tempdir().unwrap();
    let registry = open(&dir, MANDATES);
    (dir, registry)
}

fn names(s: &Snapshot) -> Vec<&str> {
    s.grants.iter().map(|g| g.name.as_str()).collect()
}

fn refused(result: Result<impl std::fmt::Debug, Error>, part: &str) {
    match result {
        Err(Error::Refused(why)) if why.contains(part) => {}
        other => panic!("wanted a refusal with `{part}`, got {other:?}"),
    }
}

#[test]
fn a_grant_ends_by_itself_and_a_copy_ends_sooner() {
    let (_dir, mut r) = setup();
    r.issue(ask("shop", "mailer", 1, 4, 2), noon()).unwrap();
    let ttl = Duration::minutes(15);
    let s = r.snapshot(ttl, noon()).unwrap();
    assert_eq!(
        (names(&s), s.grants[0].valid_until, s.grants[0].models.len()),
        (vec!["shop@mailer"], noon() + ttl, 2)
    );
    let near_end = noon() + Duration::minutes(115);
    assert_eq!(
        r.snapshot(ttl, near_end).unwrap().grants[0].valid_until,
        noon() + Duration::hours(2),
        "not beyond the grant"
    );
    assert!(r
        .snapshot(ttl, noon() + Duration::hours(2))
        .unwrap()
        .grants
        .is_empty());
}

#[test]
fn only_what_the_mandate_allows() {
    let (_dir, mut r) = setup();
    refused(
        r.issue(ask("other", "mailer", 1, 1, 1), noon()),
        "no mandate",
    );
    refused(
        r.issue(ask("shop", "stranger", 1, 1, 1), noon()),
        "may not hold",
    );
    refused(
        r.issue(ask("shop", "mailer", 1, 1, 49), noon()),
        "at most 48 hours",
    );
    refused(r.issue(ask("shop", "mailer", 1, 1, 0), noon()), "at most");
    refused(
        r.issue(ask("shop", "mailer", 1, 11, 1), noon()),
        "US$10 of `shop` left",
    );
    refused(
        r.issue(ask("shop", "mailer", 1, 0, 1), noon()),
        "above zero",
    );
    refused(r.issue(ask("game", "a@b", 1, 1, 1), noon()), "bad holder");
    for model in ["paid/other", "paid/*", "*"] {
        refused(
            r.issue(
                Request {
                    models: vec![model.into()],
                    ..ask("shop", "mailer", 1, 1, 1)
                },
                noon(),
            ),
            "not in the mandate",
        );
    }
    refused(
        r.issue(
            Request {
                key_hash: "secret".into(),
                ..ask("shop", "mailer", 1, 1, 1)
            },
            noon(),
        ),
        "key_hash",
    );
    refused(
        r.issue(
            Request {
                reason: " ".into(),
                ..ask("shop", "mailer", 1, 1, 1)
            },
            noon(),
        ),
        "reason",
    );
    let last = r
        .issue(ask("shop", "mailer", 1, 1, 48), at("2030-01-31T20:00:00Z"))
        .unwrap();
    assert_eq!(
        last.expires_at,
        at("2030-02-01T00:00:00Z"),
        "cut at the end of the mandate"
    );
    refused(
        r.issue(ask("shop", "ci-1", 2, 1, 1), at("2030-02-01T00:00:00Z")),
        "no mandate",
    );
    assert_eq!(
        r.events(0).unwrap().len(),
        1,
        "refusals leave nothing behind"
    );
}

#[test]
fn a_row_of_short_grants_cannot_pass_the_daily_ceiling() {
    let (_dir, mut r) = setup();
    for n in 1..=5 {
        r.issue(
            ask("shop", &format!("ci-{n}"), n, 2, 1),
            noon() + Duration::hours(n.into()),
        )
        .unwrap();
    }
    let evening = at("2030-01-10T23:00:00Z");
    assert!(r.active(evening).unwrap().is_empty());
    refused(
        r.issue(ask("shop", "ci-6", 6, 1, 1), evening),
        "US$0 of `shop` left on 2030-01-10",
    );
    r.issue(ask("shop", "ci-6", 6, 10, 1), at("2030-01-11T00:00:00Z"))
        .unwrap();
}

#[test]
fn a_long_grant_must_fit_every_day_it_touches() {
    let (_dir, mut r) = setup();
    r.issue(ask("shop", "mailer", 1, 8, 36), noon()).unwrap(); // to midnight of the 12th
    refused(
        r.issue(ask("shop", "ci-1", 2, 5, 14), noon() - Duration::hours(13)),
        "left on 2030-01-10",
    );
    refused(
        r.issue(ask("shop", "ci-1", 2, 5, 1), at("2030-01-11T23:00:00Z")),
        "left on 2030-01-11",
    );
    r.issue(ask("shop", "ci-1", 2, 5, 1), at("2030-01-12T00:00:00Z"))
        .unwrap();
}

#[test]
fn one_agent_in_two_projects_holds_two_grants_and_two_keys() {
    let (_dir, mut r) = setup();
    r.issue(ask("shop", "ci-7", 1, 2, 1), noon()).unwrap();
    refused(r.issue(ask("game", "ci-7", 1, 2, 1), noon()), "used before");
    let game = r
        .issue(ask("game", "ci-7", 2, 2, 1), noon() + Duration::seconds(1))
        .unwrap();
    refused(
        r.issue(ask("game", "ci-7", 3, 1, 1), noon() + Duration::seconds(2)),
        "already has a grant",
    );
    let now = noon() + Duration::minutes(1);
    assert_eq!(
        names(&r.snapshot(Duration::minutes(15), now).unwrap()),
        ["shop@ci-7", "game@ci-7"]
    );
    r.revoke(&game.id, "tester", "done", now).unwrap();
    assert_eq!(
        names(&r.snapshot(Duration::minutes(15), now).unwrap()),
        ["shop@ci-7"],
        "the other project is not affected"
    );
    assert!(matches!(
        r.revoke(&game.id, "tester", "again", now),
        Err(Error::NotFound(_))
    ));
}

#[test]
fn renewing_keeps_the_key_and_a_dead_grant_stays_dead() {
    let (_dir, mut r) = setup();
    let g = r.issue(ask("game", "bot", 1, 3, 1), noon()).unwrap();
    let later = noon() + Duration::minutes(50);
    let renewed = r.renew(&g.id, Duration::hours(1), "tester", later).unwrap();
    assert_eq!(
        (renewed.key_hash, renewed.expires_at),
        (g.key_hash, later + Duration::hours(1))
    );
    refused(
        r.renew(&g.id, Duration::hours(2), "tester", later),
        "at most 1 hours",
    );
    assert!(matches!(
        r.renew(
            &g.id,
            Duration::hours(1),
            "tester",
            later + Duration::hours(1)
        ),
        Err(Error::NotFound(_))
    ));
}

#[test]
fn a_changed_mandate_takes_effect_at_once() {
    let (dir, mut r) = setup();
    r.issue(ask("shop", "mailer", 1, 4, 24), noon()).unwrap();
    let ci = r
        .issue(ask("shop", "ci-1", 2, 6, 24), noon() + Duration::seconds(1))
        .unwrap();
    let now = noon() + Duration::minutes(1);
    let mut with = |text: String| {
        r.set_mandates(Mandates::load(&text).unwrap()).unwrap();
        r.snapshot(Duration::minutes(15), now).unwrap()
    };
    assert_eq!(
        names(&with(MANDATES.replace("\"10\"", "\"5\""))),
        ["shop@mailer"],
        "the oldest keeps its limit"
    );
    assert_eq!(
        with(MANDATES.replace("\"paid/large\", ", "")).grants[0].models,
        ["paid/small-*"]
    );
    assert!(with(MANDATES.replace("2030-01-31", "2030-01-09"))
        .grants
        .is_empty());
    assert_eq!(
        names(&with(MANDATES.replace(", \"ci-*\"", ""))),
        ["shop@mailer"]
    );
    refused(
        r.renew(&ci.id, Duration::hours(1), "tester", now),
        "mandate has changed",
    );
    drop(r);
    let other = Mandates::load(&MANDATES.replace("\"example\"", "\"someone-else\"")).unwrap();
    assert!(matches!(
        Registry::open(&dir.path().join("spend.db"), other),
        Err(Error::Tenant { .. })
    ));
}

#[test]
fn the_log_survives_and_cannot_be_rewritten() {
    let (dir, mut r) = setup();
    let g = r.issue(ask("shop", "mailer", 1, 1, 1), noon()).unwrap();
    r.revoke(&g.id, "tester", "lost key", noon() + Duration::minutes(1))
        .unwrap();
    drop(r);
    let r = open(&dir, MANDATES);
    let events = r.events(0).unwrap();
    assert!(
        matches!(&events[0].2, Event::Issued { grant } if grant.reason == "test" && grant.issued_by == "tester")
    );
    assert!(matches!(&events[1].2, Event::Revoked { reason, .. } if reason == "lost key"));
    assert_eq!(r.events(1).unwrap().len(), 1);
    let db = rusqlite::Connection::open(dir.path().join("spend.db")).unwrap();
    assert!(
        db.execute("DELETE FROM event", []).is_err()
            && db.execute("UPDATE event SET body = '{}'", []).is_err()
    );
    db.execute(
        "INSERT INTO event (at, body) VALUES ('2030-01-10T12:00:00Z', '{}')",
        [],
    )
    .unwrap();
    assert!(
        matches!(
            r.snapshot(Duration::minutes(15), noon()),
            Err(Error::Corrupt(_))
        ),
        "unreadable means no snapshot, not an empty one"
    );
}

#[test]
fn a_mandate_needs_everything() {
    for (from, to) in [
        ("reason = \"answers customers\"", "reason = \"\""),
        ("approved_by = \"owner\"", "approved_by = \" \""),
        ("models = [\"paid/large\", \"paid/small-*\"]", "models = []"),
        ("paid/small-*", "*small*"),
        ("usd_per_day = \"10\"", "usd_per_day = \"0\""),
        ("holders = [\"mailer\", \"ci-*\"]", "holders = []"),
        ("max_hours = 48", "max_hours = 0"),
        ("max_hours = 48", "max_days = 2"),
        ("project = \"game\"", "project = \"shop\""),
        ("project = \"game\"", "project = \"ga@me\""),
        ("schema = 1", "schema = 2"),
    ] {
        assert!(MANDATES.contains(from));
        assert!(
            matches!(
                Mandates::load(&MANDATES.replacen(from, to, 1)),
                Err(Error::Mandates(_))
            ),
            "{to}"
        );
    }
}
