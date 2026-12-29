//! One line of research. Records are only ever added; a mistake is retracted, not edited.

use chrono::NaiveDate;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

/// Above any real price, pack or shelf count, and low enough that no answer can overflow.
const MAX_AMOUNT: Decimal = Decimal::from_parts(1_000_000_000, 0, 0, false, 0);
/// 0.000001
const MIN_AMOUNT: Decimal = Decimal::from_parts(1, 0, 0, false, 6);

/// Where a number comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Basis {
    /// Read off the supplier's own page, catalogue or API.
    Listing,
    /// Told to us by the supplier.
    Quote,
    /// Counted by us, on the shelf.
    Count,
    /// Reasoned, for example from a similar part. `note` must say how.
    Estimate,
}

/// What a buyer asks about a part.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Field {
    Inventory,
    Price,
    Moq,
    Suppliers,
    Stock,
    LeadTime,
}

impl Field {
    pub const ALL: [Field; 6] = [
        Field::Inventory,
        Field::Price,
        Field::Moq,
        Field::Suppliers,
        Field::Stock,
        Field::LeadTime,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Field::Inventory => "inventory",
            Field::Price => "price",
            Field::Moq => "moq",
            Field::Suppliers => "suppliers",
            Field::Stock => "stock",
            Field::LeadTime => "lead_time",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PriceBreak {
    /// In items as the supplier sells them; see [`Offer::pack_size`].
    pub min_qty: u64,
    #[serde(with = "rust_decimal::serde::str")]
    pub price: Decimal,
    /// The upper end, when the supplier gives a range for this quantity.
    #[serde(
        default,
        with = "rust_decimal::serde::str_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub price_max: Option<Decimal>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LeadFrom {
    /// The supplier has it on the shelf.
    Stock,
    /// The maker has to make it, or the supplier has to order it.
    Factory,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LeadTime {
    pub min_days: u32,
    pub max_days: u32,
    pub from: LeadFrom,
}

/// Where it lies. Counts of a whole site or zone, and of single bins, can be mixed.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Place {
    /// A building or warehouse, under one name everywhere and with one holder. Only an answer leaves it out, when nobody said.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub site: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub zone: Option<String>,
    /// Needs `zone`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bin: Option<String>,
    /// The supplier or warehouse company that keeps it for us, if it is not us.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub held_by: Option<String>,
}

impl Place {
    /// Site, zone, bin, as far as given, in lower case: `Main` and `main` are one shelf. A place lies in another if its path starts with the other's.
    #[cfg(feature = "inventory")]
    pub(crate) fn path(&self) -> Vec<String> {
        [&self.site, &self.zone, &self.bin]
            .into_iter()
            .flatten()
            .map(|name| name.to_lowercase())
            .collect()
    }

    pub(crate) fn same_site(&self, other: &Self) -> bool {
        let site = |p: &Self| p.site.as_ref().map(|s| s.to_lowercase());
        site(self) == site(other)
    }

    pub(crate) fn holder(&self) -> &str {
        self.held_by.as_deref().unwrap_or("us")
    }

    fn check(&self) -> Result<(), String> {
        filled("site", self.site.as_deref().unwrap_or_default())?;
        filled_if_given("zone", self.zone.as_deref())?;
        filled_if_given("bin", self.bin.as_deref())?;
        filled_if_given("held_by", self.held_by.as_deref())?;
        if self.bin.is_some() && self.zone.is_none() {
            return Err("a `bin` needs its `zone`".into());
        }
        Ok(())
    }
}

/// How somebody counted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Counting {
    /// One by one.
    Each,
    /// Full packs, times what is printed on them.
    Packs,
    /// By weight, divided by the weight of one.
    Weight,
}

/// One supplier's terms for one part on one day. A later one from the same supplier takes its place.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
// A misspelt optional field would otherwise read as "unknown".
#[serde(deny_unknown_fields)]
pub struct Offer {
    pub part: String,
    pub supplier: String,
    /// The company behind it, if several shops share one: they count as one supplier.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supplier_group: Option<String>,
    /// Who makes what is offered. For a `SPEC:` part it tells makers apart; otherwise it is the maker in
    /// the key.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub maker: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub maker_part: Option<String>,
    /// ISO 4217. Needed with `price_breaks`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub currency: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub price_breaks: Vec<PriceBreak>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tax_included: Option<bool>,
    /// Units of the part in one item sold: 4 for a pack of four, 30.48 for a 100 ft spool of a part
    /// measured in metres. Default 1.
    #[serde(
        default,
        with = "rust_decimal::serde::str_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub pack_size: Option<Decimal>,
    /// Smallest number of items sold: stated by the supplier, or where its prices start.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub moq: Option<u64>,
    /// Items the supplier has now.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stock: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lead_time: Option<LeadTime>,
    pub basis: Basis,
    /// A link, or the document it was read from.
    pub source: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    pub on: NaiveDate,
    pub by: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "record", rename_all = "snake_case", deny_unknown_fields)]
pub enum Record {
    /// Opens the file of a part. Everything about it is unknown until somebody submits more.
    Part {
        /// `<maker>:<maker's part number>`, or `SPEC:<what is specified>` when any maker's will do.
        part: String,
        description: String,
        /// What one of it is: `each`, `m`.
        unit: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        note: Option<String>,
        on: NaiveDate,
        by: String,
    },
    Offer(Offer),
    /// How many we own, in one place or, without `place`, wherever they are.
    Inventory {
        part: String,
        #[serde(with = "rust_decimal::serde::str")]
        quantity: Decimal,
        /// There may be more than `quantity`.
        #[serde(default)]
        at_least: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        place: Option<Place>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        method: Option<Counting>,
        basis: Basis,
        source: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        note: Option<String>,
        on: NaiveDate,
        by: String,
    },
    /// How many of ours another system says there are, under its own name for the item. An `alias` says
    /// which part that is. Hand in all places and items of a part on the same day: a later day replaces
    /// everything that this system said about the part before.
    Reading {
        system: String,
        item: String,
        #[serde(with = "rust_decimal::serde::str")]
        quantity: Decimal,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        place: Option<Place>,
        /// When somebody last counted, if the system knows.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        verified_on: Option<NaiveDate>,
        source: String,
        /// The day the system was read.
        on: NaiveDate,
        by: String,
    },
    /// What another system calls a part.
    Alias {
        part: String,
        system: String,
        item: String,
        /// Units of the part in one of its items: 100 if it counts bags of 100. Default 1.
        #[serde(
            default,
            with = "rust_decimal::serde::str_option",
            skip_serializing_if = "Option::is_none"
        )]
        units_per_item: Option<Decimal>,
        /// How we know that they are the same.
        source: String,
        on: NaiveDate,
        by: String,
    },
    /// Another part that should do the same job. With basis `estimate` nobody has confirmed that it does.
    Substitute {
        part: String,
        substitute: String,
        basis: Basis,
        source: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        note: Option<String>,
        on: NaiveDate,
        by: String,
    },
    /// Somebody looked and did not find out, so the next one need not look there again. For `suppliers`:
    /// this place does not sell it.
    NotFound {
        part: String,
        field: Field,
        /// Whose shop it was, spelt as in its offers. Only then can it show that somebody else does not
        /// sell the part.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        supplier: Option<String>,
        looked_in: String,
        on: NaiveDate,
        by: String,
    },
    /// Withdraws a wrong record. It stays in the file.
    Retract {
        id: String,
        reason: String,
        on: NaiveDate,
        by: String,
    },
}

fn filled(name: &str, value: &str) -> Result<(), String> {
    if value.trim().is_empty() || value.trim() != value {
        return Err(format!(
            "`{name}` is empty or has spaces around it: {value:?}"
        ));
    }
    // It would break the table.
    if value.chars().any(char::is_control) {
        return Err(format!(
            "`{name}` has a line break or control character in it: {value:?}"
        ));
    }
    Ok(())
}

fn filled_if_given(name: &str, value: Option<&str>) -> Result<(), String> {
    value.map_or(Ok(()), |v| filled(name, v))
}

fn amount(name: &str, value: Decimal) -> Result<(), String> {
    if value < MIN_AMOUNT || value > MAX_AMOUNT {
        return Err(format!(
            "`{name}` must be above 0, from {MIN_AMOUNT} to {MAX_AMOUNT}; leave it out when unknown"
        ));
    }
    Ok(())
}

fn owned(quantity: Decimal, place: Option<&Place>) -> Result<(), String> {
    if quantity.is_sign_negative() {
        return Err("`quantity` is negative".into());
    }
    if quantity > MAX_AMOUNT {
        return Err(format!("`quantity` is above {MAX_AMOUNT}"));
    }
    place.map_or(Ok(()), Place::check)
}

/// The maker that a key names; none for a `SPEC:` part.
pub(crate) fn maker_of(key: &str) -> Option<&str> {
    key.split_once(':')
        .map(|(maker, _)| maker)
        .filter(|m| *m != "SPEC")
}

fn part_key(key: &str) -> Result<(), String> {
    filled("part", key)?;
    match key.split_once(':') {
        Some((maker, number)) if !maker.trim().is_empty() && !number.trim().is_empty() => Ok(()),
        _ => Err(format!(
            "part {key:?} is not `<maker>:<part number>` or `SPEC:<specification>`"
        )),
    }
}

/// An estimate that does not say how it was made cannot be checked.
fn grounded(basis: Basis, source: &str, note: Option<&str>) -> Result<(), String> {
    filled("source", source)?;
    if basis == Basis::Estimate && note.is_none_or(|n| n.trim().is_empty()) {
        return Err("an estimate needs a `note` that says how it was made".into());
    }
    Ok(())
}

impl Offer {
    fn check(&self) -> Result<(), String> {
        part_key(&self.part)?;
        filled("supplier", &self.supplier)?;
        filled_if_given("supplier_group", self.supplier_group.as_deref())?;
        filled_if_given("maker", self.maker.as_deref())?;
        filled_if_given("maker_part", self.maker_part.as_deref())?;
        if let (Some(of_key), Some(maker)) = (maker_of(&self.part), self.maker.as_deref()) {
            if of_key != maker {
                return Err(format!(
                    "`maker` is {maker:?} but the part names {of_key:?}: leave it out if that is the same \
                     company, else submit it as a substitute"
                ));
            }
        }
        grounded(self.basis, &self.source, self.note.as_deref())?;
        if self.basis == Basis::Count {
            return Err("an offer is a `listing`, a `quote` or an `estimate`".into());
        }
        match &self.currency {
            Some(c) if c.len() == 3 && c.bytes().all(|b| b.is_ascii_uppercase()) => {}
            Some(c) => return Err(format!("currency {c:?} is not an ISO 4217 code")),
            None if self.price_breaks.is_empty() => {}
            None => return Err("prices need a `currency`".into()),
        }
        self.pack_size.map_or(Ok(()), |p| amount("pack_size", p))?;
        if self.moq == Some(0) {
            return Err("`moq` must be above 0; leave it out when unknown".into());
        }
        let mut last = 0;
        for b in &self.price_breaks {
            if b.min_qty <= last {
                return Err("`price_breaks` must start above 0 and rise in `min_qty`".into());
            }
            amount("price", b.price)?;
            b.price_max.map_or(Ok(()), |p| amount("price_max", p))?;
            if b.price_max.is_some_and(|max| max < b.price) {
                return Err("`price_max` is below `price`".into());
            }
            last = b.min_qty;
        }
        if self
            .lead_time
            .as_ref()
            .is_some_and(|l| l.min_days > l.max_days)
        {
            return Err("`lead_time` has min_days above max_days".into());
        }
        Ok(())
    }
}

impl Record {
    pub(crate) fn place(&self) -> Option<&Place> {
        match self {
            Record::Inventory { place, .. } | Record::Reading { place, .. } => place.as_ref(),
            _ => None,
        }
    }

    /// The part it is about; none for a retraction or a reading.
    pub fn part(&self) -> Option<&str> {
        match self {
            Record::Part { part, .. }
            | Record::Inventory { part, .. }
            | Record::Alias { part, .. }
            | Record::Substitute { part, .. }
            | Record::NotFound { part, .. } => Some(part),
            Record::Offer(o) => Some(&o.part),
            Record::Reading { .. } | Record::Retract { .. } => None,
        }
    }

    pub fn on(&self) -> NaiveDate {
        match self {
            Record::Part { on, .. }
            | Record::Inventory { on, .. }
            | Record::Reading { on, .. }
            | Record::Alias { on, .. }
            | Record::Substitute { on, .. }
            | Record::NotFound { on, .. }
            | Record::Retract { on, .. } => *on,
            Record::Offer(o) => o.on,
        }
    }

    fn by(&self) -> &str {
        match self {
            Record::Part { by, .. }
            | Record::Inventory { by, .. }
            | Record::Reading { by, .. }
            | Record::Alias { by, .. }
            | Record::Substitute { by, .. }
            | Record::NotFound { by, .. }
            | Record::Retract { by, .. } => by,
            Record::Offer(o) => &o.by,
        }
    }

    /// TODO(inventory): these are kept out until we come back to them.
    #[cfg(not(feature = "inventory"))]
    fn needs_inventory_feature(&self) -> bool {
        match self {
            Record::Inventory { place, method, .. } => place.is_some() || method.is_some(),
            Record::Reading { .. } | Record::Alias { .. } => true,
            _ => false,
        }
    }

    pub(crate) fn check(&self, today: NaiveDate) -> Result<(), String> {
        #[cfg(not(feature = "inventory"))]
        if self.needs_inventory_feature() {
            return Err(
                "places, readings and aliases need the feature `inventory`, which is off".into(),
            );
        }
        filled("by", self.by())?;
        if self.on() > today {
            return Err(format!("dated {}, which is in the future", self.on()));
        }
        match self {
            Record::Part {
                part,
                description,
                unit,
                ..
            } => {
                part_key(part)?;
                filled("description", description)?;
                filled("unit", unit)
            }
            Record::Offer(offer) => offer.check(),
            Record::Inventory {
                part,
                quantity,
                place,
                method,
                basis,
                source,
                note,
                ..
            } => {
                part_key(part)?;
                owned(*quantity, place.as_ref())?;
                if !matches!(basis, Basis::Count | Basis::Estimate) {
                    return Err("inventory is a `count` or an `estimate`".into());
                }
                if method.is_some() && *basis != Basis::Count {
                    return Err("only a `count` has a `method`".into());
                }
                grounded(*basis, source, note.as_deref())
            }
            Record::Reading {
                system,
                item,
                quantity,
                place,
                verified_on,
                source,
                on,
                ..
            } => {
                filled("system", system)?;
                filled("item", item)?;
                filled("source", source)?;
                if verified_on.is_some_and(|v| v > *on) {
                    return Err("`verified_on` is after `on`".into());
                }
                owned(*quantity, place.as_ref())
            }
            Record::Alias {
                part,
                system,
                item,
                units_per_item,
                source,
                ..
            } => {
                part_key(part)?;
                filled("system", system)?;
                filled("item", item)?;
                filled("source", source)?;
                units_per_item.map_or(Ok(()), |u| amount("units_per_item", u))
            }
            Record::Substitute {
                part,
                substitute,
                basis,
                source,
                note,
                ..
            } => {
                part_key(part)?;
                part_key(substitute)?;
                if part == substitute {
                    return Err("a part does not replace itself".into());
                }
                grounded(*basis, source, note.as_deref())
            }
            Record::NotFound {
                part,
                supplier,
                looked_in,
                ..
            } => {
                part_key(part)?;
                filled_if_given("supplier", supplier.as_deref())?;
                filled("looked_in", looked_in)
            }
            Record::Retract { id, reason, .. } => {
                filled("id", id)?;
                filled("reason", reason)
            }
        }
    }
}
