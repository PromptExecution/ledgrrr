//! How many we own, where, and when somebody last counted them.
//!
//! People count by site, zone or bin, and other systems report the same shelves under their own names. This
//! brings them together without counting anything twice, and says where they disagree.
//!
//! TODO(inventory): behind the feature `inventory`, off until we come back to it. Without it, a part has one
//! number for everywhere, as somebody counted or estimated it, or none: `unknown`.

#[cfg(feature = "inventory")]
use std::collections::BTreeMap;
use std::collections::BTreeSet;

use chrono::NaiveDate;
use rust_decimal::Decimal;
use serde::Serialize;

use crate::answer::{state_of, Known, State};
use crate::record::{Basis, Counting, Place, Record};
use crate::store::Records;
use crate::SupplyError;

/// Where a number comes from, best first when two are from the same day.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Told {
    /// Somebody stood at the shelf.
    Count,
    /// Another system, by name.
    System(String),
    Estimate,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct InventoryAt {
    /// Empty if nobody said where.
    pub place: Place,
    #[serde(with = "rust_decimal::serde::str")]
    pub quantity: Decimal,
    pub at_least: bool,
    pub told_by: Told,
    pub method: Option<Counting>,
    pub on: NaiveDate,
    /// The last count that bears out `quantity`, as far as is known.
    pub last_verified: Option<NaiveDate>,
    #[serde(skip)]
    ids: Vec<String>,
}

/// Two sources give different numbers for one place. Goods may have moved between the two dates.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Difference {
    pub used: InventoryAt,
    pub other: InventoryAt,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Inventory {
    #[serde(with = "rust_decimal::serde::str")]
    pub quantity: Decimal,
    pub at_least: bool,
    /// The day by which every place had been counted; none if for one of them no count bears out its number.
    pub last_verified: Option<NaiveDate>,
    /// They add up to `quantity`.
    pub places: Vec<InventoryAt>,
    pub differences: Vec<Difference>,
    /// Numbers for a whole zone or site that something newer or better is known about a part of. They are
    /// left out, so there may be more than `quantity`. Count the rest, or retract them.
    pub partly_recounted: Vec<InventoryAt>,
    /// Counts of a zone or bin that are left out for a system's newer number for all of the zone or site.
    pub replaced_counts: Vec<InventoryAt>,
}

#[cfg(feature = "inventory")]
impl InventoryAt {
    fn contradicts(&self, other: &Self) -> bool {
        let fits = |low: &Self, high: &Self| low.at_least && high.quantity >= low.quantity;
        self.quantity != other.quantity && !fits(self, other) && !fits(other, self)
    }

    fn state(&self, fresh_from: NaiveDate) -> State {
        let basis = match self.told_by {
            Told::Estimate => Basis::Estimate,
            Told::Count | Told::System(_) => Basis::Count,
        };
        state_of(basis, self.on, fresh_from)
    }
}

#[cfg(feature = "inventory")]
type ByPlace = BTreeMap<Vec<String>, BTreeMap<Told, InventoryAt>>;

#[cfg(feature = "inventory")]
/// The newest word of each source on each place.
fn statements(records: &Records, part: &str, as_of: NaiveDate) -> Result<ByPlace, SupplyError> {
    let mut units: BTreeMap<(&str, &str), (NaiveDate, Decimal)> = BTreeMap::new();
    for (_, record) in records.iter().filter(|(_, r)| r.on() <= as_of) {
        if let Record::Alias {
            part: p,
            system,
            item,
            units_per_item,
            on,
            ..
        } = record
        {
            let key = (system.as_str(), item.as_str());
            if p == part && units.get(&key).is_none_or(|(old, _)| old <= on) {
                units.insert(key, (*on, units_per_item.unwrap_or(Decimal::ONE)));
            }
        }
    }

    let mut all = ByPlace::new();
    let mut readings: BTreeMap<_, InventoryAt> = BTreeMap::new();
    for (id, record) in records.iter().filter(|(_, r)| r.on() <= as_of) {
        match record {
            Record::Inventory {
                part: p,
                quantity,
                at_least,
                place,
                method,
                basis,
                on,
                ..
            } if p == part => {
                let counted = *basis == Basis::Count;
                let told_by = if counted { Told::Count } else { Told::Estimate };
                let new = InventoryAt {
                    place: place.clone().unwrap_or_default(),
                    quantity: *quantity,
                    at_least: *at_least,
                    told_by: told_by.clone(),
                    method: *method,
                    on: *on,
                    last_verified: counted.then_some(*on),
                    ids: vec![id.into()],
                };
                let here = all.entry(new.place.path()).or_default();
                if here.get(&told_by).is_none_or(|old| old.on <= new.on) {
                    here.insert(told_by, new);
                }
            }
            Record::Reading {
                system,
                item,
                quantity,
                place,
                verified_on,
                on,
                ..
            } => {
                let Some((_, units)) = units.get(&(system.as_str(), item.as_str())) else {
                    continue;
                };
                let place = place.clone().unwrap_or_default();
                let key = (place.path(), system, item);
                if readings.get(&key).is_none_or(|old| old.on <= *on) {
                    let new = InventoryAt {
                        place,
                        quantity: quantity.checked_mul(*units).ok_or(SupplyError::Overflow)?,
                        at_least: false,
                        told_by: Told::System(system.clone()),
                        method: None,
                        on: *on,
                        last_verified: *verified_on,
                        ids: vec![id.into()],
                    };
                    readings.insert(key, new);
                }
            }
            _ => {}
        }
    }
    // A system's last reading of a part is all that it has: goods that moved, or got another item name,
    // must not count at both ends.
    let mut last: BTreeMap<&str, NaiveDate> = BTreeMap::new();
    for ((_, system, _), r) in &readings {
        let day = last.entry(system.as_str()).or_insert(r.on);
        *day = r.on.max(*day);
    }
    readings.retain(|(_, system, _), r| last.get(system.as_str()) == Some(&r.on));
    // It may keep a part under several item names: together they are what it has there.
    for ((path, _, _), new) in readings {
        let here = all.entry(path).or_default();
        if let Some(sum) = here.get_mut(&new.told_by) {
            sum.quantity = add(sum.quantity, new.quantity)?;
            sum.last_verified = sum.last_verified.min(new.last_verified);
            sum.ids.extend(new.ids);
        } else {
            here.insert(new.told_by.clone(), new);
        }
    }
    Ok(all)
}

#[cfg(feature = "inventory")]
fn add(a: Decimal, b: Decimal) -> Result<Decimal, SupplyError> {
    a.checked_add(b)
        .map(|d| d.normalize())
        .ok_or(SupplyError::Overflow)
}

#[cfg(feature = "inventory")]
/// What we own, and the ids of every record that has a say in it.
pub(crate) fn inventory(
    records: &Records,
    part: &str,
    as_of: NaiveDate,
    fresh_from: NaiveDate,
) -> Result<(Option<Known<Inventory>>, BTreeSet<String>), SupplyError> {
    let all = statements(records, part, as_of)?;
    let ids = all
        .values()
        .flat_map(BTreeMap::values)
        .flat_map(|s| s.ids.clone())
        .collect();

    let mut chosen: BTreeMap<&[String], InventoryAt> = BTreeMap::new();
    let mut differences = Vec::new();
    for (path, told) in &all {
        let facts = || told.values().filter(|s| s.told_by != Told::Estimate);
        // The first of equals is the best source.
        let newest = facts().rev().max_by_key(|s| s.on);
        let Some(used) = newest.or_else(|| told.get(&Told::Estimate)) else {
            continue;
        };
        let mut used = used.clone();
        used.last_verified = facts()
            // "At least 5" does not bear out 300.
            .filter(|s| s.told_by == used.told_by || (s.quantity == used.quantity && !s.at_least))
            .filter_map(|s| s.last_verified)
            .max();
        for other in facts().filter(|s| s.told_by != used.told_by && s.contradicts(&used)) {
            differences.push(Difference {
                used: used.clone(),
                other: other.clone(),
            });
        }
        chosen.insert(path, used);
    }

    // A zone holds its bins: use either its own count or theirs.
    let (mut places, mut partly_recounted, mut replaced_counts) =
        (Vec::new(), Vec::new(), Vec::new());
    let estimated = |s: &InventoryAt| s.told_by == Told::Estimate;
    for (path, here) in &chosen {
        let related = |wider: bool| {
            chosen.iter().filter(move |(p, _)| {
                p.len() != path.len()
                    && if wider {
                        path.starts_with(p)
                    } else {
                        p.starts_with(path)
                    }
            })
        };
        let covered =
            related(true).any(|(_, w)| !estimated(w) && (estimated(here) || w.on >= here.on));
        let outdated =
            related(false).any(|(_, n)| !estimated(n) && (estimated(here) || n.on > here.on));
        let guessed_twice = estimated(here) && related(true).any(|(_, w)| estimated(w));
        if covered || guessed_twice {
            let by_system = related(true).any(|(_, w)| matches!(w.told_by, Told::System(_)));
            if by_system {
                replaced_counts.extend(
                    all.get(*path)
                        .and_then(|told| told.get(&Told::Count))
                        .cloned(),
                );
            }
            continue;
        }
        if !outdated {
            places.push(here.clone());
        } else {
            partly_recounted.push(here.clone());
        }
    }
    differences.retain(|d| places.contains(&d.used));

    let Some(state) = places.iter().map(|p| p.state(fresh_from)).max() else {
        return Ok((None, ids));
    };
    let mut quantity = Decimal::ZERO;
    for p in &places {
        quantity = add(quantity, p.quantity)?;
    }
    let value = Inventory {
        quantity,
        at_least: !partly_recounted.is_empty() || places.iter().any(|p| p.at_least),
        // None is less than any date.
        last_verified: places.iter().map(|p| p.last_verified).min().flatten(),
        differences,
        partly_recounted,
        replaced_counts,
        places,
    };
    let known = Known {
        state,
        records: value.places.iter().flat_map(|p| p.ids.clone()).collect(),
        value: Some(value),
        looked_in: Vec::new(),
    };
    Ok((Some(known), ids))
}

#[cfg(feature = "inventory")]
/// Items that another system has and nobody has matched to a part: (system, item).
pub fn unmatched(records: &Records, as_of: NaiveDate) -> BTreeSet<(String, String)> {
    let (mut read, mut matched) = (BTreeSet::new(), BTreeSet::new());
    for (_, record) in records.iter().filter(|(_, r)| r.on() <= as_of) {
        match record {
            Record::Reading { system, item, .. } => {
                read.insert((system.clone(), item.clone()));
            }
            Record::Alias { system, item, .. } => {
                matched.insert((system.clone(), item.clone()));
            }
            _ => {}
        }
    }
    read.difference(&matched).cloned().collect()
}

/// TODO(inventory): stub. The newest number that says nothing about where, or unknown.
#[cfg(not(feature = "inventory"))]
pub(crate) fn inventory(
    records: &Records,
    part: &str,
    as_of: NaiveDate,
    fresh_from: NaiveDate,
) -> Result<(Option<Known<Inventory>>, BTreeSet<String>), SupplyError> {
    let mut newest: Option<(&str, InventoryAt, Basis)> = None;
    for (id, record) in records.iter().filter(|(_, r)| r.on() <= as_of) {
        match record {
            Record::Inventory {
                part: p,
                quantity,
                at_least,
                place: None,
                basis,
                on,
                ..
            } if p == part => {
                if newest.as_ref().is_none_or(|(_, old, _)| old.on <= *on) {
                    let counted = *basis == Basis::Count;
                    let at = InventoryAt {
                        place: Place::default(),
                        quantity: *quantity,
                        at_least: *at_least,
                        told_by: if counted { Told::Count } else { Told::Estimate },
                        method: None,
                        on: *on,
                        last_verified: counted.then_some(*on),
                        ids: vec![id.into()],
                    };
                    newest = Some((id, at, *basis));
                }
            }
            // Stored with the feature on. Half an answer would be a wrong one.
            Record::Inventory { part: p, .. } | Record::Alias { part: p, .. } if p == part => {
                let known = Known {
                    state: State::Unknown,
                    value: None,
                    records: Vec::new(),
                    looked_in: vec![
                        "our own records: they name places or other systems, which needs the feature \
                         `inventory`"
                            .into(),
                    ],
                };
                return Ok((Some(known), BTreeSet::new()));
            }
            _ => {}
        }
    }
    let Some((id, at, basis)) = newest else {
        return Ok((None, BTreeSet::new()));
    };
    let known = Known {
        state: state_of(basis, at.on, fresh_from),
        value: Some(Inventory {
            quantity: at.quantity,
            at_least: at.at_least,
            last_verified: at.last_verified,
            places: vec![at],
            differences: Vec::new(),
            partly_recounted: Vec::new(),
            replaced_counts: Vec::new(),
        }),
        records: vec![id.into()],
        looked_in: Vec::new(),
    };
    Ok((Some(known), BTreeSet::from([id.into()])))
}
