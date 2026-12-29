#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::process::Command;

use chrono::NaiveDate;
use ledgerr_supply::answer::{Supply, Tax};
use ledgerr_supply::{answer, Answer, Field, State, SupplyStore};
use serde_json::{json, Value};

const TODAY: &str = "2026-01-20";

fn day(text: &str) -> NaiveDate {
    text.parse().unwrap()
}

fn part(key: &str) -> Value {
    json!({"record": "part", "part": key, "description": "a plug", "unit": "each", "on": "2026-01-10", "by": "t"})
}

fn offer(key: &str, supplier: &str, more: Value) -> Value {
    let mut o = json!({"record": "offer", "part": key, "supplier": supplier, "basis": "listing",
        "source": "https://shop.example/1", "on": "2026-01-10", "by": "t"});
    for (k, v) in more.as_object().unwrap() {
        o[k] = v.clone();
    }
    o
}

fn lines(records: &[Value]) -> Vec<(String, String)> {
    let text = records.iter().map(|r| format!("{r}\n")).collect();
    vec![("research.jsonl".into(), text)]
}

struct Fx(tempfile::TempDir);

impl Fx {
    fn new(records: &[Value]) -> Self {
        let fx = Fx(tempfile::tempdir().unwrap());
        if !records.is_empty() {
            fx.store().submit(&lines(records), day(TODAY)).unwrap();
        }
        fx
    }
    fn store(&self) -> SupplyStore {
        SupplyStore::new(self.0.path())
    }
    fn ask(&self, part: &str) -> Answer {
        answer(&self.store().records().unwrap(), part, day(TODAY), 90).unwrap()
    }
    fn refused(&self, records: &[Value]) -> String {
        let before = std::fs::read(self.0.path().join("supply.jsonl")).ok();
        let e = self
            .store()
            .submit(&lines(records), day(TODAY))
            .unwrap_err()
            .to_string();
        let after = std::fs::read(self.0.path().join("supply.jsonl")).ok();
        assert_eq!(before, after, "a refused submission changed the store");
        e
    }
}

#[test]
fn a_part_nobody_looked_at_is_unknown_throughout() {
    for (fx, on_file) in [(Fx::new(&[]), false), (Fx::new(&[part("A:1")]), true)] {
        let a = fx.ask("A:1");
        assert_eq!(a.on_file, on_file);
        assert_eq!(a.unknown, Field::ALL);
        assert_eq!(a.price.state, State::Unknown);
        assert_eq!(a.price.value, None);
        let json = serde_json::to_value(&a).unwrap();
        assert_eq!(json["stock"]["state"], "unknown");
        assert_eq!(json["moq"]["value"], Value::Null);
        assert_eq!(json["not_tracked"][1], "past_orders");
    }
}

#[test]
fn each_answer_comes_from_the_offers_with_their_ids() {
    let fx = Fx::new(&[
        part("A:1"),
        offer(
            "A:1",
            "S1",
            json!({"currency": "AUD", "tax_included": false, "moq": 1, "stock": 0,
            "price_breaks": [{"min_qty": 1, "price": "0.16"}, {"min_qty": 1000, "price": "0.07"}],
            "lead_time": {"min_days": 112, "max_days": 112, "from": "factory"}}),
        ),
        offer(
            "A:1",
            "S2",
            json!({"currency": "USD", "price_breaks": [{"min_qty": 5, "price": "0.03"}], "moq": 5}),
        ),
        json!({"record": "inventory", "part": "A:1", "quantity": "12", "at_least": true, "basis": "count",
            "source": "shelf", "on": "2026-01-12", "by": "t"}),
    ]);
    let a = fx.ask("A:1");
    assert!(a.unknown.is_empty(), "{:?}", a.unknown);
    let prices = a.price.value.unwrap();
    assert_eq!(prices.len(), 2, "currencies are not mixed");
    assert_eq!(
        (prices[0].low.to_string(), prices[0].high.to_string()),
        ("0.07".into(), "0.16".into())
    );
    assert_eq!(prices[0].low_from_qty.to_string(), "1000");
    assert_eq!(
        (prices[0].tax, prices[1].tax),
        (Tax::Excluded, Tax::Unknown)
    );
    assert_eq!(a.price.records.len(), 2);
    assert_eq!(a.moq.value.unwrap().to_string(), "1");
    let stock = a.stock.value.unwrap();
    assert_eq!(
        (stock.len(), stock[0].quantity.to_string()),
        (1, "0".into()),
        "none left is not unknown"
    );
    let owned = a.inventory.value.unwrap();
    assert!(owned.at_least && owned.quantity.to_string() == "12");
    assert_eq!(a.evidence.len(), 3);
}

#[test]
fn packs_are_answered_per_unit() {
    let fx = Fx::new(&[
        part("SPEC:WIRE"),
        offer(
            "SPEC:WIRE",
            "S1",
            json!({"currency": "AUD", "pack_size": "30.48", "moq": 1, "stock": 16,
            "price_breaks": [{"min_qty": 1, "price": "30.14"}]}),
        ),
    ]);
    let a = fx.ask("SPEC:WIRE");
    assert_eq!(a.price.value.unwrap()[0].high.to_string(), "0.988845");
    assert_eq!(a.moq.value.unwrap().to_string(), "30.48");
    assert_eq!(a.stock.value.unwrap()[0].quantity.to_string(), "487.68");
}

#[test]
fn commodity_or_constrained() {
    let supply = |records: &[Value], key| Fx::new(records).ask(key).suppliers.value.unwrap();
    let one = supply(&[part("A:1"), offer("A:1", "S1", json!({}))], "A:1");
    assert_eq!((one.found, one.supply), (1, Supply::Undecided));

    // Two shops of one company.
    let group = json!({"supplier_group": "G"});
    let same = supply(
        &[
            part("A:1"),
            offer("A:1", "S1", group.clone()),
            offer("A:1", "S2", group),
        ],
        "A:1",
    );
    assert_eq!((same.found, same.supply), (1, Supply::Undecided));

    let two = [
        part("A:1"),
        offer("A:1", "S1", json!({})),
        offer("A:1", "S2", json!({})),
    ];
    assert_eq!(supply(&two, "A:1").supply, Supply::OneMaker);

    // A substitute counts once somebody has it and says that it fits.
    let mut with = two.to_vec();
    with.push(
        json!({"record": "substitute", "part": "A:1", "substitute": "B:1", "basis": "listing",
        "source": "the maker's cross-reference", "on": "2026-01-10", "by": "t"}),
    );
    assert_eq!(supply(&with, "A:1").supply, Supply::OneMaker);
    with.extend([part("B:1"), offer("B:1", "S1", json!({"stock": 0}))]);
    assert_eq!(supply(&with, "A:1").supply, Supply::OneMaker, "none left");
    with.push(offer("B:1", "S2", json!({"stock": 5})));
    let s = supply(&with, "A:1");
    assert_eq!(
        (s.supply, s.substitutes),
        (Supply::Commodity, vec!["B:1".to_string()])
    );

    // Nobody has tried this one.
    let mut guess = with.clone();
    guess[3]["basis"] = "estimate".into();
    guess[3]["note"] = "same drawing".into();
    let s = supply(&guess, "A:1");
    assert_eq!(
        (s.supply, s.substitutes.len(), s.unconfirmed_substitutes),
        (Supply::OneMaker, 0, vec!["B:1".to_string()])
    );

    let makers = supply(
        &[
            part("SPEC:X"),
            offer("SPEC:X", "S1", json!({"maker": "A"})),
            offer("SPEC:X", "S2", json!({"maker": "B"})),
        ],
        "SPEC:X",
    );
    assert_eq!(makers.supply, Supply::Commodity);
    let unnamed = supply(
        &[
            part("SPEC:X"),
            offer("SPEC:X", "S1", json!({})),
            offer("SPEC:X", "S2", json!({})),
        ],
        "SPEC:X",
    );
    assert_eq!(
        (unnamed.supply, unnamed.makers.len()),
        (Supply::Undecided, 0)
    );
}

#[test]
fn an_estimate_gives_way_and_is_never_a_supplier() {
    let guess = offer(
        "A:1",
        "S1",
        json!({"basis": "estimate", "note": "like A:2", "currency": "USD", "moq": 50,
        "price_breaks": [{"min_qty": 50, "price": "1.42"}], "on": "2026-01-15"}),
    );
    let a = Fx::new(&[part("A:1"), guess.clone()]).ask("A:1");
    assert_eq!(
        (a.price.state, a.moq.state),
        (State::Estimate, State::Estimate)
    );
    assert_eq!(a.suppliers.state, State::Unknown);

    // Older, but the supplier's own word.
    let said = offer(
        "A:1",
        "S1",
        json!({"currency": "USD", "price_breaks": [{"min_qty": 1, "price": "2"}]}),
    );
    let a = Fx::new(&[part("A:1"), said, guess]).ask("A:1");
    assert_eq!(a.price.state, State::Known);
    assert_eq!(a.price.value.unwrap()[0].low.to_string(), "2");
    assert_eq!(
        a.moq.state,
        State::Estimate,
        "what the supplier did not say is still estimated"
    );
}

#[test]
fn newer_research_replaces_older_and_old_research_is_stale() {
    let at = |on: &str, stock: u64| offer("A:1", "S1", json!({"on": on, "stock": stock}));
    // Submitted in the wrong order on purpose.
    let fx = Fx::new(&[part("A:1"), at("2026-01-15", 7), at("2025-01-15", 900)]);
    let a = fx.ask("A:1");
    assert_eq!(a.stock.value.unwrap()[0].quantity.to_string(), "7");
    let records = fx.store().records().unwrap();
    let then = answer(&records, "A:1", day("2025-02-01"), 90).unwrap();
    assert_eq!(then.stock.value.unwrap()[0].quantity.to_string(), "900");
    let later = answer(&records, "A:1", day("2026-06-01"), 90).unwrap();
    assert_eq!(later.stock.state, State::Stale);
    assert!(!later.unknown.contains(&Field::Stock));
}

#[test]
fn a_vain_search_is_remembered_until_somebody_finds_out() {
    let vain = json!({"record": "not_found", "part": "A:1", "field": "lead_time", "looked_in": "Shop B",
        "on": "2026-01-10", "by": "t"});
    let fx = Fx::new(&[part("A:1"), vain]);
    assert_eq!(fx.ask("A:1").lead_time.looked_in, ["Shop B (2026-01-10)"]);
    let found = offer(
        "A:1",
        "S1",
        json!({"lead_time": {"min_days": 1, "max_days": 3, "from": "stock"}}),
    );
    fx.store().submit(&lines(&[found]), day(TODAY)).unwrap();
    let a = fx.ask("A:1");
    assert_eq!(
        (a.lead_time.state, a.lead_time.looked_in.len()),
        (State::Known, 0)
    );
}

#[test]
fn submitting_twice_stores_once_and_retracting_withdraws() {
    let records = [part("A:1"), offer("A:1", "S1", json!({"stock": 7}))];
    let fx = Fx::new(&records);
    let again = fx.store().submit(&lines(&records), day(TODAY)).unwrap();
    assert_eq!((again.added, again.unchanged), (0, 2));

    let retract = |id: &str| json!({"record": "retract", "id": id, "reason": "misread", "on": "2026-01-20", "by": "t"});
    let id = fx.ask("A:1").stock.records[0].clone();
    fx.store()
        .submit(&lines(&[retract(&id)]), day(TODAY))
        .unwrap();
    assert_eq!(fx.ask("A:1").stock.state, State::Unknown);
    let text = std::fs::read_to_string(fx.0.path().join("supply.jsonl")).unwrap();
    assert_eq!(text.lines().count(), 3, "nothing is deleted");

    assert!(fx.refused(&[records[1].clone()]).contains("was retracted"));
    assert!(fx.refused(&[retract("nope")]).contains("no record nope"));
}

#[test]
fn a_wrong_record_stores_nothing_and_names_its_line() {
    let fx = Fx::new(&[part("A:1")]);
    let price = json!([{"min_qty": 1, "price": "1"}]);
    for (more, why) in [
        (
            json!({"currency": "AUD", "price_breaks": [{"min_qty": 1, "price": "0"}]}),
            "above 0",
        ),
        (
            json!({"currency": "AUD", "price_breaks": [{"min_qty": 1, "price": 0.16}]}),
            "fixed-point",
        ),
        (
            json!({"currency": "AUD", "price_breaks": [{"min_qty": 9, "price": "1"}, {"min_qty": 9, "price": "1"}]}),
            "rise",
        ),
        (json!({"price_breaks": price}), "currency"),
        (
            json!({"currency": "dollars", "price_breaks": price}),
            "ISO 4217",
        ),
        (json!({"basis": "estimate"}), "note"),
        (json!({"basis": "count"}), "listing"),
        (json!({"source": ""}), "source"),
        (json!({"moq": 0}), "moq"),
        (json!({"pack_size": "0"}), "pack_size"),
        (json!({"pack_size": "1000000001"}), "pack_size"),
        (
            json!({"currency": "AUD", "price_breaks": [{"min_qty": 1, "price": "79228162514264337593543950335"}]}),
            "price",
        ),
        (json!({"maker": "A Sales America"}), "the part names"),
        (json!({"supplier": "S\n1"}), "line break"),
        (json!({"maker_part": "1\n2"}), "line break"),
        (json!({"on": "2026-01-21"}), "future"),
        (json!({"stok": 7}), "stok"),
        (json!({"part": "A:2"}), "no file is open"),
        (
            json!({"lead_time": {"min_days": 3, "max_days": 1, "from": "stock"}}),
            "min_days",
        ),
    ] {
        let good = offer("A:1", "S0", json!({"stock": 1}));
        let e = fx.refused(&[good, offer("A:1", "S1", more)]);
        assert!(
            e.contains("research.jsonl line 2") && e.contains(why),
            "{why}: {e}"
        );
    }
    assert!(fx.refused(&[part("no-maker")]).contains("SPEC"));
    let mut typo = part("A:3");
    typo["descripton"] = "x".into();
    assert!(fx.refused(&[typo]).contains("descripton"));
    assert!(fx.refused(&[]).contains("no records"));
}

#[test]
fn the_command_submits_reports_and_lists_gaps() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("in.jsonl");
    let records = [
        part("A:1"),
        offer(
            "A:1",
            "S1",
            json!({"currency": "AUD", "stock": 3,
        "price_breaks": [{"min_qty": 1, "price": "0.16"}]}),
        ),
    ];
    std::fs::write(&file, &lines(&records)[0].1).unwrap();
    let run = |args: &[&str]| {
        let out = Command::new(env!("CARGO_BIN_EXE_ledgrrr-supply"))
            .env("LEDGRRR_SUPPLY_DIR", dir.path().join("store"))
            .args(args)
            .output()
            .unwrap();
        (out.status.success(), String::from_utf8(out.stdout).unwrap())
    };
    assert_eq!(
        run(&["submit", file.to_str().unwrap()]),
        (true, "2 added, 0 already on file\n".into())
    );
    let (_, table) = run(&["report", "--as-of", "2026-01-20"]);
    assert!(
        table.contains(
            "| A:1 | unknown | AUD 0.16 | unknown | 1 found, undecided | S1 3 | unknown |"
        ),
        "{table}"
    );
    let (_, gaps) = run(&["gaps", "--as-of", "2026-01-20"]);
    assert_eq!(
        gaps,
        "A:1\tinventory\nA:1\tmoq\nA:1\tsuppliers\nA:1\tlead_time\n"
    );
    let (_, json) = run(&["report", "--json", "--as-of", "2026-01-20", "B:9"]);
    let json: Value = serde_json::from_str(&json).unwrap();
    assert_eq!(
        (&json[0]["part"], &json[0]["on_file"]),
        (&json!("B:9"), &json!(false))
    );
    assert!(!run(&["submit", "/nonexistent"]).0);
}

fn vain(supplier: &str, on: &str) -> Value {
    json!({"record": "not_found", "part": "A:1", "field": "suppliers", "supplier": supplier,
        "looked_in": supplier, "on": on, "by": "t"})
}

#[test]
fn old_finds_still_count_as_suppliers() {
    let old = json!({"on": "2025-09-24"});
    let mut records = vec![
        part("A:1"),
        offer("A:1", "S1", json!({})),
        vain("S9", "2026-01-10"),
    ];
    records.extend(["S2", "S3", "S4", "S5"].map(|s| offer("A:1", s, old.clone())));
    let a = Fx::new(&records).ask("A:1");
    let s = a.suppliers.value.unwrap();
    assert_eq!((s.found, s.supply), (5, Supply::OneMaker));
    assert_eq!(s.stale, ["S2", "S3", "S4", "S5"]);
    assert_eq!(a.suppliers.state, State::Stale, "one of five is fresh");

    // Two fresh ones carry the verdict without the old ones.
    records.push(offer("A:1", "S2", json!({})));
    assert_eq!(Fx::new(&records).ask("A:1").suppliers.state, State::Known);

    // The only one found, long ago.
    let a = Fx::new(&[
        part("A:1"),
        offer("A:1", "S1", old),
        vain("S9", "2026-01-10"),
    ])
    .ask("A:1");
    assert_eq!(a.suppliers.value.unwrap().supply, Supply::Undecided);
}

#[test]
fn a_vain_search_counts_only_if_recent_and_elsewhere() {
    let supply = |more: &[Value]| {
        let mut records = vec![
            part("A:1"),
            offer("A:1", "S1", json!({"supplier_group": "G"})),
            part("A:2"),
            offer("A:2", "S3", json!({"supplier_group": "G"})),
        ];
        records.extend_from_slice(more);
        Fx::new(&records).ask("A:1").suppliers.value.unwrap().supply
    };
    let mut at_large = vain("S2", "2026-01-10");
    at_large.as_object_mut().unwrap().remove("supplier");
    for (search, why) in [
        (vain("S2", "2021-01-01"), "too old"),
        (vain("S1", "2026-01-05"), "the supplier itself"),
        (vain("G", "2026-01-05"), "its company"),
        (vain("S3", "2026-01-05"), "another shop of its company"),
        (at_large, "names no shop"),
    ] {
        assert_eq!(supply(&[search]), Supply::Undecided, "{why}");
    }
    assert_eq!(supply(&[vain("S2", "2026-01-05")]), Supply::OneSupplier);
}

#[test]
fn a_shop_that_stopped_selling_is_no_supplier() {
    let mut records = vec![
        part("A:1"),
        offer("A:1", "S1", json!({})),
        offer("A:1", "S2", json!({"stock": 4})),
        vain("S2", "2026-01-09"),
    ];
    assert_eq!(
        Fx::new(&records).ask("A:1").suppliers.value.unwrap().found,
        2
    );
    records.push(vain("S2", "2026-01-11"));
    let a = Fx::new(&records).ask("A:1");
    assert_eq!(a.suppliers.value.unwrap().supply, Supply::OneSupplier);
    assert_eq!(a.stock.state, State::Unknown);
}

#[test]
fn a_group_named_once_holds_for_the_shop() {
    let a = Fx::new(&[
        part("A:1"),
        offer("A:1", "S1", json!({"supplier_group": "S2"})),
        offer("A:1", "S2", json!({})),
        offer("A:1", "S1", json!({"maker_part": "1-reel"})),
    ])
    .ask("A:1");
    assert_eq!(a.suppliers.value.unwrap().names, ["S2"]);
}

#[test]
fn the_largest_amounts_can_be_reported() {
    let max = "1000000000";
    let fx = Fx::new(&[
        part("A:1"),
        offer(
            "A:1",
            "S1",
            json!({"currency": "USD", "pack_size": max, "moq": u64::MAX, "stock": u64::MAX,
            "price_breaks": [{"min_qty": u64::MAX, "price": max}]}),
        ),
        offer(
            "A:1",
            "S2",
            json!({"currency": "USD", "pack_size": "0.000001", "price_breaks": [{"min_qty": 1, "price": max}]}),
        ),
    ]);
    assert_eq!(fx.ask("A:1").price.state, State::Known);
}

#[test]
fn one_supplier_is_a_finding_only_after_looking_elsewhere() {
    let vain = vain("S2", "2026-01-10");
    let mut records = vec![part("A:1"), offer("A:1", "S1", json!({"stock": 114}))];
    assert!(Fx::new(&records)
        .ask("A:1")
        .unknown
        .contains(&Field::Suppliers));
    records.push(vain);
    let a = Fx::new(&records).ask("A:1");
    assert_eq!(a.suppliers.value.unwrap().supply, Supply::OneSupplier);
    assert_eq!(a.suppliers.looked_in, ["S2 (2026-01-10)"]);
    assert!(!a.unknown.contains(&Field::Suppliers));
}

#[test]
fn a_supplier_may_give_a_range() {
    let range = |max: &str| {
        offer(
            "A:1",
            "S1",
            json!({"currency": "USD",
            "price_breaks": [{"min_qty": 1000, "price": "0.20", "price_max": max}]}),
        )
    };
    let fx = Fx::new(&[part("A:1"), range("0.30")]);
    let p = &fx.ask("A:1").price.value.unwrap()[0];
    assert_eq!(
        (p.low.to_string(), p.high.to_string()),
        ("0.2".into(), "0.3".into())
    );
    assert!(fx.refused(&[range("0.10")]).contains("price_max"));
}

#[cfg(not(feature = "inventory"))]
#[test]
fn places_and_other_systems_are_off_for_now() {
    let owned = json!({"record": "inventory", "part": "A:1", "quantity": "1", "at_least": true,
        "basis": "count", "source": "photo", "on": "2026-01-10", "by": "t"});
    let fx = Fx::new(&[part("A:1"), owned.clone()]);
    assert_eq!(
        fx.ask("A:1").inventory.value.unwrap().quantity.to_string(),
        "1"
    );
    let mut placed = owned;
    placed["place"] = json!({"site": "Main"});
    assert!(fx
        .refused(&[placed.clone()])
        .contains("feature `inventory`"));

    // Written with the feature on: the rest of the store still answers.
    let store = fx.0.path().join("supply.jsonl");
    let text = std::fs::read_to_string(&store).unwrap();
    std::fs::write(&store, format!("{text}{placed}\n")).unwrap();
    let a = fx.ask("A:1");
    assert_eq!(a.inventory.state, State::Unknown);
    assert!(a.inventory.looked_in[0].contains("feature `inventory`"));
}

/// TODO(inventory): run them with `--features inventory`.
#[cfg(feature = "inventory")]
mod inventory {
    use super::*;
    use ledgerr_supply::inventory::{unmatched, Inventory, Told};

    fn count(quantity: &str, on: &str, place: Value) -> Value {
        json!({"record": "inventory", "part": "A:1", "quantity": quantity, "basis": "count", "place": place,
        "source": "shelf", "on": on, "by": "t"})
    }

    fn reading(item: &str, quantity: &str, on: &str, place: Value) -> Value {
        json!({"record": "reading", "system": "3PL", "item": item, "quantity": quantity, "place": place,
        "source": "export", "on": on, "by": "t"})
    }

    fn alias(key: &str, item: &str, units: &str) -> Value {
        json!({"record": "alias", "part": key, "system": "3PL", "item": item, "units_per_item": units,
        "source": "label", "on": "2026-01-02", "by": "t"})
    }

    fn owned(records: &[Value]) -> Inventory {
        let mut all = vec![part("A:1")];
        all.extend_from_slice(records);
        Fx::new(&all).ask("A:1").inventory.value.unwrap()
    }

    #[test]
    fn inventory_adds_up_places_without_counting_twice() {
        let bin = |b: &str| json!({"site": "Main", "zone": "B", "bin": b});
        let zone = |z: &str| json!({"site": "Main", "zone": z});
        let total = |records: &[Value]| {
            let i = owned(records);
            (i.quantity.to_string(), i.at_least, i.places.len())
        };
        let two = [
            count("5", "2026-01-03", bin("1")),
            count("7", "2026-01-05", bin("2")),
        ];
        assert_eq!(total(&two), ("12".into(), false, 2));
        assert_eq!(
            owned(&two).last_verified,
            Some(day("2026-01-03")),
            "all of it was last verified when the oldest count was made"
        );

        // The zone was counted as a whole after its bins; another zone is apart.
        let mut whole = two.to_vec();
        whole.extend([
            count("10", "2026-01-06", zone("B")),
            count("1", "2026-01-01", zone("C")),
        ]);
        assert_eq!(total(&whole), ("11".into(), false, 2));

        // One of its bins was counted later: the rest of the zone is open.
        whole.push(count("4", "2026-01-08", bin("1")));
        let i = owned(&whole);
        assert_eq!((i.quantity.to_string(), i.at_least), ("5".into(), true));
        assert_eq!(i.partly_recounted[0].quantity.to_string(), "10");

        // The same shelf in another spelling, and an estimate beside a count.
        let mut guess = count("99", "2026-01-15", zone("b"));
        guess["basis"] = "estimate".into();
        guess["note"] = "by eye".into();
        assert_eq!(total(&[two[0].clone(), guess]), ("5".into(), true, 1));
        assert_eq!(
            total(&[
                count("8", "2026-01-01", zone("B")),
                count("9", "2026-01-02", zone("b"))
            ]),
            ("9".into(), false, 1)
        );
    }

    #[test]
    fn another_system_is_matched_compared_and_never_a_count() {
        let there = json!({"site": "Sydney", "held_by": "3PL"});
        let read = |q: &str, on: &str| reading("SKU-9", q, on, there.clone());
        let fx = Fx::new(&[part("A:1"), part("A:2"), read("3", "2026-01-10")]);
        let unmatched = |fx: &Fx| unmatched(&fx.store().records().unwrap(), day(TODAY)).len();
        assert_eq!(
            (fx.ask("A:1").inventory.state, unmatched(&fx)),
            (State::Unknown, 1)
        );

        fx.store()
            .submit(&lines(&[alias("A:1", "SKU-9", "100")]), day(TODAY))
            .unwrap();
        let i = fx.ask("A:1").inventory.value.unwrap();
        assert_eq!(
            (i.quantity.to_string(), i.last_verified),
            ("300".into(), None)
        );
        assert_eq!(
            (i.places[0].told_by.clone(), unmatched(&fx)),
            (Told::System("3PL".into()), 0)
        );
        assert!(fx
            .refused(&[alias("A:2", "SKU-9", "1")])
            .contains("matched to \"A:1\" already"));

        // A second item of the same part adds to it; a count of the same day wins and shows the difference.
        fx.store()
            .submit(
                &lines(&[
                    alias("A:1", "SKU-10", "1"),
                    reading("SKU-10", "20", "2026-01-10", there.clone()),
                    count("310", "2026-01-10", there.clone()),
                ]),
                day(TODAY),
            )
            .unwrap();
        let i = fx.ask("A:1").inventory.value.unwrap();
        assert_eq!((i.quantity.to_string(), i.places.len()), ("310".into(), 1));
        assert_eq!(i.differences[0].other.quantity.to_string(), "320");

        // A later reading is used, but nobody has counted that number.
        fx.store()
            .submit(
                &lines(&[
                    read("2", "2026-01-12"),
                    reading("SKU-10", "0", "2026-01-12", there.clone()),
                ]),
                day(TODAY),
            )
            .unwrap();
        let i = fx.ask("A:1").inventory.value.unwrap();
        assert_eq!(
            (i.quantity.to_string(), i.last_verified),
            ("200".into(), None)
        );
    }

    #[test]
    fn a_wrong_place_or_reading_is_refused() {
        let fx = Fx::new(&[part("A:1")]);
        let mut late = reading("S", "1", "2026-01-10", json!({"site": "Main"}));
        late["verified_on"] = "2026-01-11".into();
        let mut guess = count("1", "2026-01-10", json!({"site": "Main"}));
        guess["basis"] = "estimate".into();
        guess["note"] = "by eye".into();
        guess["method"] = "weight".into();
        for (record, why) in [
            (count("1", "2026-01-10", json!({"zone": "B"})), "site"),
            (
                count("1", "2026-01-10", json!({"site": "Main", "bin": "1"})),
                "needs its `zone`",
            ),
            (
                reading("S", "-1", "2026-01-10", json!({"site": "Main"})),
                "negative",
            ),
            (late, "verified_on"),
            (guess, "method"),
            (alias("A:9", "S", "1"), "no file is open"),
        ] {
            let e = fx.refused(&[record]);
            assert!(e.contains(why), "{why}: {e}");
        }
    }

    #[test]
    fn the_command_shows_places_and_what_is_open() {
        let fx = Fx::new(&[
            part("A:1"),
            count("5", "2026-01-03", json!({"site": "Main", "zone": "B"})),
            reading(
                "S1",
                "1",
                "2026-01-10",
                json!({"site": "Sydney", "held_by": "3PL"}),
            ),
            reading(
                "S2",
                "1",
                "2026-01-10",
                json!({"site": "sydney", "held_by": "3PL"}),
            ),
            alias("A:1", "S1", "1"),
        ]);
        let run = |command: &str| {
            let out = Command::new(env!("CARGO_BIN_EXE_ledgrrr-supply"))
                .args([
                    "--dir",
                    fx.0.path().to_str().unwrap(),
                    command,
                    "--as-of",
                    TODAY,
                ])
                .output()
                .unwrap();
            String::from_utf8(out.stdout).unwrap()
        };
        let table = run("report");
        assert!(
            table.contains("| A:1 | 6 each: Main/B 5; Sydney at 3PL 1, not verified | "),
            "{table}"
        );
        let gaps = run("gaps");
        assert!(gaps.starts_with("S2 in 3PL\twhich_part\n"), "{gaps}");
        assert!(gaps.ends_with("A:1\tinventory_never_verified\n"), "{gaps}");
    }

    #[test]
    fn goods_that_moved_in_a_system_count_once() {
        let bin = |b: &str| json!({"site": "W", "zone": "A", "bin": b});
        let aliases = [alias("A:1", "I", "1"), alias("A:1", "J", "1")];
        for moved in [
            reading("I", "10", "2026-01-10", bin("2")),
            reading("J", "10", "2026-01-10", bin("1")),
        ] {
            let mut records = aliases.to_vec();
            records.extend([reading("I", "10", "2026-01-03", bin("1")), moved]);
            assert_eq!(owned(&records).quantity.to_string(), "10");
        }
    }

    #[test]
    fn a_number_nobody_counted_is_not_verified() {
        let site = json!({"site": "W"});
        let bin = json!({"site": "W", "zone": "A", "bin": "1"});
        let read = |q: &str| {
            [
                alias("A:1", "I", "1"),
                reading("I", q, "2026-01-11", site.clone()),
            ]
        };
        let with = |c: Value, q: &str| {
            let mut records = read(q).to_vec();
            records.push(c);
            owned(&records)
        };
        let i = with(count("40", "2026-01-10", site.clone()), "400");
        assert_eq!((i.last_verified, i.differences.len()), (None, 1));
        let i = with(count("40", "2026-01-10", site.clone()), "40");
        assert_eq!(i.last_verified, Some(day("2026-01-10")), "borne out");
        let mut least = count("5", "2026-01-10", site.clone());
        least["at_least"] = true.into();
        let i = with(least.clone(), "300");
        assert_eq!((i.last_verified, i.differences.len()), (None, 0));
        assert_eq!(owned(&[least]).last_verified, Some(day("2026-01-10")));

        let i = with(count("40", "2026-01-10", bin), "400");
        assert_eq!(
            (i.quantity.to_string(), i.last_verified),
            ("400".into(), None)
        );
        assert_eq!(i.replaced_counts[0].quantity.to_string(), "40");
    }

    #[test]
    fn our_shelf_and_theirs_are_two_sites() {
        let fx = Fx::new(&[
            part("A:1"),
            count("5", "2026-01-10", json!({"site": "Sydney"})),
        ]);
        let theirs = |site: &str| {
            reading(
                "I",
                "300",
                "2026-01-10",
                json!({"site": site, "held_by": "3PL"}),
            )
        };
        assert!(fx.refused(&[theirs("sydney")]).contains("held by us"));
        fx.store()
            .submit(
                &lines(&[alias("A:1", "I", "1"), theirs("3PL Sydney")]),
                day(TODAY),
            )
            .unwrap();
        assert_eq!(
            fx.ask("A:1").inventory.value.unwrap().quantity.to_string(),
            "305"
        );
    }

    #[test]
    fn a_count_within_an_estimated_zone_is_a_minimum() {
        let mut guess = count("500", "2026-01-10", json!({"site": "W", "zone": "A"}));
        guess["basis"] = "estimate".into();
        guess["note"] = "by eye".into();
        let i = owned(&[
            guess,
            count(
                "3",
                "2026-01-05",
                json!({"site": "W", "zone": "A", "bin": "1"}),
            ),
        ]);
        assert_eq!((i.quantity.to_string(), i.at_least), ("3".into(), true));
        assert_eq!(i.partly_recounted.len(), 1);
    }
}
