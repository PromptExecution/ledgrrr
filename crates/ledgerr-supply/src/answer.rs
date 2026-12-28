//! Turns the records of a part into the answers a buyer needs. What nobody found out is `unknown`,
//! never left out and never zero.

use std::collections::{BTreeMap, BTreeSet};

use chrono::{Days, NaiveDate};
use rust_decimal::Decimal;
use serde::Serialize;

use crate::record::{maker_of, Basis, Field, LeadTime, Offer, Record};
use crate::store::Records;
use crate::SupplyError;

/// Not kept yet: they need an ERP system.
pub const NOT_TRACKED: [&str; 3] = ["supplier_account", "past_orders", "pending_deliveries"];

/// Best first: an answer uses only the best kind of evidence there is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum State {
    Known,
    /// Was known, but the research is older than asked for.
    Stale,
    Estimate,
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Known<T> {
    pub state: State,
    pub value: Option<T>,
    /// The records it rests on.
    pub records: Vec<String>,
    /// Where somebody looked without finding out. For `suppliers`, places that do not sell it; the other
    /// answers name them only while the state is `unknown`.
    pub looked_in: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Quantity {
    #[serde(with = "rust_decimal::serde::str")]
    pub quantity: Decimal,
    pub at_least: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Tax {
    Included,
    Excluded,
    /// Not every price in the range says the same about tax.
    Mixed,
    Unknown,
}

/// Per unit of the part, over every quantity on offer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PriceRange {
    pub currency: String,
    #[serde(with = "rust_decimal::serde::str")]
    pub low: Decimal,
    /// How many units one has to buy for `low`.
    #[serde(with = "rust_decimal::serde::str")]
    pub low_from_qty: Decimal,
    #[serde(with = "rust_decimal::serde::str")]
    pub high: Decimal,
    #[serde(with = "rust_decimal::serde::str")]
    pub high_from_qty: Decimal,
    pub tax: Tax,
}

/// Is it a commodity, or do we depend on somebody?
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Supply {
    /// Several suppliers, and several makers or a confirmed substitute that is on offer.
    Commodity,
    /// Several suppliers, all selling the product of the one maker that the part names.
    OneMaker,
    /// One supplier, and somebody looked at another one in vain, both lately. Its stock is what there is.
    OneSupplier,
    /// Not enough research to say: one supplier found and nobody recorded looking at another lately, or
    /// a `SPEC:` part without a second maker on file. It may well be a commodity.
    Undecided,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Suppliers {
    /// Found so far, however long ago; there may be more.
    pub found: usize,
    pub names: Vec<String>,
    /// Those of `names` that nobody has looked at lately.
    pub stale: Vec<String>,
    pub makers: Vec<String>,
    /// Substitutes that somebody offers and has, as far as is known.
    pub substitutes: Vec<String>,
    /// The same, but nobody has confirmed that they do the job. They do not count for `supply`.
    pub unconfirmed_substitutes: Vec<String>,
    pub supply: Supply,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct StockAt {
    pub supplier: String,
    pub maker_part: Option<String>,
    pub on: NaiveDate,
    #[serde(with = "rust_decimal::serde::str")]
    pub quantity: Decimal,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LeadAt {
    pub supplier: String,
    pub maker_part: Option<String>,
    #[serde(flatten)]
    pub lead_time: LeadTime,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Evidence {
    pub id: String,
    #[serde(flatten)]
    pub record: Record,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Answer {
    pub part: String,
    pub as_of: NaiveDate,
    /// False if nobody has opened a file for this part; then everything is unknown.
    pub on_file: bool,
    pub description: Option<String>,
    pub unit: Option<String>,
    pub note: Option<String>,
    /// We own it.
    pub inventory: Known<Quantity>,
    /// One range per currency; nothing is converted.
    pub price: Known<Vec<PriceRange>>,
    /// The smallest one of any supplier, in units of the part.
    #[serde(serialize_with = "decimal_value")]
    pub moq: Known<Decimal>,
    pub suppliers: Known<Suppliers>,
    /// Can be ordered: what each supplier has.
    pub stock: Known<Vec<StockAt>>,
    pub lead_time: Known<Vec<LeadAt>>,
    /// What is still to be found out. `suppliers` is here too while its `supply` is undecided.
    pub unknown: Vec<Field>,
    pub not_tracked: [&'static str; 3],
    pub evidence: Vec<Evidence>,
}

fn decimal_value<S: serde::Serializer>(k: &Known<Decimal>, s: S) -> Result<S::Ok, S::Error> {
    Known {
        state: k.state,
        value: k.value.map(|v| v.to_string()),
        records: k.records.clone(),
        looked_in: k.looked_in.clone(),
    }
    .serialize(s)
}

struct Held<'a> {
    id: &'a str,
    offer: &'a Offer,
    state: State,
}

impl Held<'_> {
    fn pack(&self) -> Decimal {
        self.offer.pack_size.unwrap_or(Decimal::ONE)
    }

    fn units(&self, items: u64) -> Result<Decimal, SupplyError> {
        Decimal::from(items)
            .checked_mul(self.pack())
            .map(|d| d.normalize())
            .ok_or(SupplyError::Overflow)
    }

    fn maker(&self) -> Option<&str> {
        maker_of(&self.offer.part).or(self.offer.maker.as_deref())
    }
}

/// Which company is behind a shop. Said once, for any part, it holds for all of the shop's records.
struct Groups<'a>(BTreeMap<&'a str, (NaiveDate, &'a str)>);

impl<'a> Groups<'a> {
    fn new(records: &'a Records, as_of: NaiveDate) -> Self {
        let mut groups: BTreeMap<&str, (NaiveDate, &str)> = BTreeMap::new();
        for (_, record) in records.iter().filter(|(_, r)| r.on() <= as_of) {
            let Record::Offer(offer) = record else {
                continue;
            };
            if let Some(group) = offer.supplier_group.as_deref() {
                if groups
                    .get(offer.supplier.as_str())
                    .is_none_or(|(on, _)| *on <= offer.on)
                {
                    groups.insert(&offer.supplier, (offer.on, group));
                }
            }
        }
        Self(groups)
    }

    fn of(&self, supplier: &'a str) -> &'a str {
        self.0.get(supplier).map_or(supplier, |(_, group)| group)
    }
}

/// Who sells `part`, and do we depend on them? `None` if nobody was found.
fn suppliers(
    part: &str,
    offers: &[Held],
    groups: &Groups,
    vain: &[(&str, NaiveDate)],
    fresh_from: NaiveDate,
    (substitutes, unconfirmed_substitutes): (Vec<String>, Vec<String>),
) -> Option<(State, Suppliers)> {
    let judge = |used: &[&Held]| {
        let names: BTreeSet<String> = used
            .iter()
            .map(|h| groups.of(&h.offer.supplier).into())
            .collect();
        let makers: BTreeSet<String> = used
            .iter()
            .filter_map(|h| h.maker().map(String::from))
            .collect();
        let only_one = || {
            used.iter().any(|h| h.state == State::Known)
                && vain
                    .iter()
                    .any(|(shop, on)| *on >= fresh_from && !names.contains(groups.of(shop)))
        };
        let supply = match names.len() {
            0 | 1 if only_one() => Supply::OneSupplier,
            0 | 1 => Supply::Undecided,
            _ if makers.len() > 1 || !substitutes.is_empty() => Supply::Commodity,
            _ if maker_of(part).is_none() => Supply::Undecided,
            _ => Supply::OneMaker,
        };
        (names, makers, supply)
    };
    // An estimate says what it might cost, not who sells it.
    let all: Vec<&Held> = offers
        .iter()
        .filter(|h| h.state != State::Estimate)
        .collect();
    if all.is_empty() {
        return None;
    }
    let fresh: Vec<&Held> = all
        .iter()
        .copied()
        .filter(|h| h.state == State::Known)
        .collect();
    let (names, makers, supply) = judge(&all);
    let (fresh_names, _, fresh_supply) = judge(&fresh);
    // Old finds still count, but a verdict that needs them is an old verdict.
    let state = if !fresh.is_empty() && fresh_supply == supply {
        State::Known
    } else {
        State::Stale
    };
    Some((
        state,
        Suppliers {
            found: names.len(),
            stale: names.difference(&fresh_names).cloned().collect(),
            names: names.into_iter().collect(),
            makers: makers.into_iter().collect(),
            substitutes,
            unconfirmed_substitutes,
            supply,
        },
    ))
}

fn state_of(basis: Basis, on: NaiveDate, fresh_from: NaiveDate) -> State {
    match basis {
        Basis::Estimate => State::Estimate,
        _ if on < fresh_from => State::Stale,
        _ => State::Known,
    }
}

/// The answer from the best evidence: `pick` says what an offer has to say on the matter.
fn best<'a, T>(
    offers: &'a [Held<'a>],
    looked_in: Vec<String>,
    pick: impl Fn(&Held) -> bool,
    make: impl FnOnce(&[&'a Held<'a>]) -> Result<T, SupplyError>,
) -> Result<Known<T>, SupplyError> {
    let state = offers.iter().filter(|h| pick(h)).map(|h| h.state).min();
    let Some(state) = state else {
        return Ok(Known {
            state: State::Unknown,
            value: None,
            records: Vec::new(),
            looked_in,
        });
    };
    let used: Vec<&Held> = offers
        .iter()
        .filter(|h| h.state == state && pick(h))
        .collect();
    Ok(Known {
        state,
        value: Some(make(&used)?),
        records: used.iter().map(|h| h.id.to_string()).collect(),
        looked_in: Vec::new(),
    })
}

fn price_ranges(offers: &[&Held]) -> Result<Vec<PriceRange>, SupplyError> {
    let mut ranges: BTreeMap<&str, PriceRange> = BTreeMap::new();
    for held in offers {
        let Some(currency) = held.offer.currency.as_deref() else {
            continue;
        };
        let tax = match held.offer.tax_included {
            Some(true) => Tax::Included,
            Some(false) => Tax::Excluded,
            None => Tax::Unknown,
        };
        for b in &held.offer.price_breaks {
            let per_unit = |price: Decimal| {
                price
                    .checked_div(held.pack())
                    .map(|p| p.round_dp(6).normalize())
                    .ok_or(SupplyError::Overflow)
            };
            let (low, high) = (
                per_unit(b.price)?,
                per_unit(b.price_max.unwrap_or(b.price))?,
            );
            let qty = held.units(b.min_qty)?;
            let range = ranges.entry(currency).or_insert_with(|| PriceRange {
                currency: currency.into(),
                low,
                low_from_qty: qty,
                high,
                high_from_qty: qty,
                tax,
            });
            if low < range.low {
                (range.low, range.low_from_qty) = (low, qty);
            }
            if high > range.high {
                (range.high, range.high_from_qty) = (high, qty);
            }
            if range.tax != tax {
                range.tax = Tax::Mixed;
            }
        }
    }
    Ok(ranges.into_values().collect())
}

/// Offers that hold on `as_of`: the newest of each supplier and product.
fn offers_of<'a>(
    records: &'a Records,
    part: &str,
    as_of: NaiveDate,
    fresh_from: NaiveDate,
) -> Vec<Held<'a>> {
    let mut newest: BTreeMap<_, Held> = BTreeMap::new();
    for (id, record) in records.iter().filter(|(_, r)| r.on() <= as_of) {
        let Record::Offer(offer) = record else {
            continue;
        };
        if offer.part != part {
            continue;
        }
        // An estimate never takes the place of what a supplier said.
        let key = (
            &offer.supplier,
            &offer.maker_part,
            offer.basis == Basis::Estimate,
        );
        if newest.get(&key).is_none_or(|old| old.offer.on <= offer.on) {
            let state = state_of(offer.basis, offer.on, fresh_from);
            newest.insert(key, Held { id, offer, state });
        }
    }
    newest.into_values().collect()
}

/// What is known about `part` on `as_of`. Research older than `max_age_days` counts as stale.
pub fn answer(
    records: &Records,
    part: &str,
    as_of: NaiveDate,
    max_age_days: u32,
) -> Result<Answer, SupplyError> {
    let fresh_from = as_of
        .checked_sub_days(Days::new(max_age_days.into()))
        .unwrap_or(NaiveDate::MIN);
    let mut offers = offers_of(records, part, as_of, fresh_from);
    let groups = Groups::new(records, as_of);

    let (mut file, mut inventory, mut substitutes) = (None, None, BTreeMap::new());
    let mut looked: BTreeMap<Field, Vec<String>> = BTreeMap::new();
    let mut vain = Vec::new();
    for (id, record) in records
        .iter()
        .filter(|(_, r)| r.on() <= as_of && r.part() == Some(part))
    {
        match record {
            Record::Part { on, .. } => {
                if file.is_none_or(|(_, old): (_, &Record)| old.on() <= *on) {
                    file = Some((id, record));
                }
            }
            Record::Inventory { on, .. } => {
                if inventory.is_none_or(|(_, old): (_, &Record)| old.on() <= *on) {
                    inventory = Some((id, record));
                }
            }
            Record::Substitute {
                substitute, basis, ..
            } => {
                let confirmed = *basis != Basis::Estimate;
                let best = substitutes
                    .entry(substitute.as_str())
                    .or_insert((confirmed, id, record));
                if confirmed || !best.0 {
                    *best = (confirmed, id, record);
                }
            }
            Record::NotFound {
                field,
                supplier,
                looked_in,
                on,
                ..
            } => {
                looked
                    .entry(*field)
                    .or_default()
                    .push(format!("{looked_in} ({on})"));
                if let (Field::Suppliers, Some(supplier)) = (field, supplier) {
                    vain.push((supplier.as_str(), *on));
                }
            }
            Record::Offer(_) | Record::Retract { .. } => {}
        }
    }
    // Whoever has stopped selling it since is no supplier any more.
    offers.retain(|h| {
        !vain
            .iter()
            .any(|(shop, on)| *shop == h.offer.supplier && *on > h.offer.on)
    });
    let mut looked_in = |field| looked.remove(&field).unwrap_or_default();

    let inventory_answer = match inventory {
        Some((
            id,
            Record::Inventory {
                quantity,
                at_least,
                basis,
                on,
                ..
            },
        )) => Known {
            state: state_of(*basis, *on, fresh_from),
            value: Some(Quantity {
                quantity: *quantity,
                at_least: *at_least,
            }),
            records: vec![id.to_string()],
            looked_in: Vec::new(),
        },
        _ => Known {
            state: State::Unknown,
            value: None,
            records: Vec::new(),
            looked_in: looked_in(Field::Inventory),
        },
    };

    let price = best(
        &offers,
        looked_in(Field::Price),
        |h| !h.offer.price_breaks.is_empty(),
        price_ranges,
    )?;
    let moq = best(
        &offers,
        looked_in(Field::Moq),
        |h| h.offer.moq.is_some(),
        |used| {
            let mut least = None;
            for held in used {
                if let Some(moq) = held.offer.moq {
                    let units = held.units(moq)?;
                    least = Some(least.map_or(units, |l: Decimal| l.min(units)));
                }
            }
            Ok(least.unwrap_or_default())
        },
    )?;
    let offered = |want: bool| {
        substitutes
            .iter()
            .filter(|(_, (confirmed, ..))| *confirmed == want)
            .filter(|(s, _)| {
                offers_of(records, s, as_of, fresh_from)
                    .iter()
                    .any(|h| h.state == State::Known && h.offer.stock != Some(0))
            })
            .map(|(s, _)| s.to_string())
            .collect()
    };
    let (suppliers_state, suppliers_value) = suppliers(
        part,
        &offers,
        &groups,
        &vain,
        fresh_from,
        (offered(true), offered(false)),
    )
    .map_or((State::Unknown, None), |(state, s)| (state, Some(s)));
    let suppliers = Known {
        state: suppliers_state,
        value: suppliers_value,
        records: offers
            .iter()
            .filter(|h| h.state != State::Estimate)
            .map(|h| h.id.to_string())
            .collect(),
        looked_in: looked_in(Field::Suppliers),
    };
    let stock = best(
        &offers,
        looked_in(Field::Stock),
        |h| h.offer.stock.is_some(),
        |used| {
            used.iter()
                .filter_map(|h| h.offer.stock.map(|stock| (h, stock)))
                .map(|(h, stock)| {
                    Ok(StockAt {
                        supplier: h.offer.supplier.clone(),
                        maker_part: h.offer.maker_part.clone(),
                        on: h.offer.on,
                        quantity: h.units(stock)?,
                    })
                })
                .collect()
        },
    )?;
    let lead_time = best(
        &offers,
        looked_in(Field::LeadTime),
        |h| h.offer.lead_time.is_some(),
        |used| {
            Ok(used
                .iter()
                .filter_map(|h| {
                    Some(LeadAt {
                        supplier: h.offer.supplier.clone(),
                        maker_part: h.offer.maker_part.clone(),
                        lead_time: h.offer.lead_time.clone()?,
                    })
                })
                .collect())
        },
    )?;

    let undecided = suppliers
        .value
        .as_ref()
        .is_some_and(|s| s.supply == Supply::Undecided);
    let states = [
        (Field::Inventory, inventory_answer.state),
        (Field::Price, price.state),
        (Field::Moq, moq.state),
        (Field::Suppliers, suppliers.state),
        (Field::Stock, stock.state),
        (Field::LeadTime, lead_time.state),
    ];
    let (description, unit, note) = match file {
        Some((
            _,
            Record::Part {
                description,
                unit,
                note,
                ..
            },
        )) => (Some(description.clone()), Some(unit.clone()), note.clone()),
        _ => (None, None, None),
    };
    let evidence = offers
        .iter()
        .map(|h| (h.id, Record::Offer(h.offer.clone())))
        .chain(
            inventory
                .into_iter()
                .chain(substitutes.into_values().map(|(_, id, r)| (id, r)))
                .map(|(id, r)| (id, r.clone())),
        )
        .map(|(id, record)| Evidence {
            id: id.to_string(),
            record,
        })
        .collect();
    Ok(Answer {
        part: part.into(),
        as_of,
        on_file: file.is_some(),
        description,
        unit,
        note,
        inventory: inventory_answer,
        price,
        moq,
        suppliers,
        stock,
        lead_time,
        unknown: states
            .iter()
            .filter(|(f, s)| *s == State::Unknown || (*f == Field::Suppliers && undecided))
            .map(|(f, _)| *f)
            .collect(),
        not_tracked: NOT_TRACKED,
        evidence,
    })
}

/// Every part that has a file, in alphabetical order.
pub fn parts(records: &Records) -> Vec<String> {
    let parts: BTreeSet<&str> = records.iter().filter_map(|(_, r)| r.part()).collect();
    parts.into_iter().map(String::from).collect()
}
