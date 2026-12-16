//! Tax, as far as every country needs it.
//!
//! A tax code is a rate. A company says which accounts each code posts
//! to. A module that posts an invoice asks [`quote`] what the tax on a net
//! amount is and which account it goes to, posts that to the general
//! ledger itself, and records it with [`record`] under the same posting.
//! The record is what a tax return is built from: [`tax.report`] totals it
//! by code.
//!
//! Tax is worked out per line and rounded per line, to the decimals of the
//! company's accounting currency.
//!
//! Which code a line starts with is data: tax rules for parties and
//! items, and by destination ([`destination`]) areas, registrations and
//! exemption certificates, so that US sales tax, Canada's GST/HST and
//! provincial taxes and the EU One-Stop Shop are configured, not coded.
//! The form of any country's return is not here; country modules build it
//! on the codes and on the record kept here.
//!
//! [`tax.report`]: Report

pub mod destination;
pub mod lines;

pub use destination::{Place, Proposal, Side, propose};

use std::sync::Arc;

use chrono::NaiveDate;
use erpcraft_kernel::{
    Command, CommandSpec, Ctx, Decimal, Decision, DynCommand, EntityMeta, Error, FieldMeta,
    FieldType, JsonSchema, Ledger, Migration, Module, PgConnection, PolicyPoint, Posting, Result,
    async_trait, command, company, new_id, round_money, schemars,
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use uuid::Uuid;

pub struct TaxModule;

impl Module for TaxModule {
    fn catalogues(&self) -> Vec<(&'static str, &'static str)> {
        erpcraft_kernel::catalogues!()
    }

    fn name(&self) -> &'static str {
        "tax"
    }

    fn depends_on(&self) -> Vec<&'static str> {
        vec!["gl"]
    }

    fn migrations(&self) -> Vec<Migration> {
        vec![
            Migration {
                version: 1,
                name: "tax",
                sql: include_str!("../migrations/0001_tax.sql"),
            },
            Migration {
                version: 2,
                name: "credits",
                sql: include_str!("../migrations/0002_credits.sql"),
            },
            Migration {
                version: 3,
                name: "groups",
                sql: include_str!("../migrations/0003_groups.sql"),
            },
            Migration {
                version: 4,
                name: "currency",
                sql: include_str!("../migrations/0004_currency.sql"),
            },
            Migration {
                version: 5,
                name: "entry_account",
                sql: include_str!("../migrations/0005_entry_account.sql"),
            },
            Migration {
                version: 6,
                name: "charge",
                sql: include_str!("../migrations/0006_charge.sql"),
            },
            Migration {
                version: 7,
                name: "self_assessed",
                sql: include_str!("../migrations/0007_self_assessed.sql"),
            },
            Migration {
                version: 8,
                name: "tax_rule",
                sql: include_str!("../migrations/0008_tax_rule.sql"),
            },
            Migration {
                version: 9,
                name: "adjustment",
                sql: include_str!("../migrations/0009_adjustment.sql"),
            },
            Migration {
                version: 10,
                name: "vat_category",
                sql: include_str!("../migrations/0010_vat_category.sql"),
            },
            Migration {
                version: 11,
                name: "adjustment_reversal",
                sql: include_str!("../migrations/0011_adjustment_reversal.sql"),
            },
            Migration {
                version: 12,
                name: "destination",
                sql: include_str!("../migrations/0012_destination.sql"),
            },
            Migration {
                version: 13,
                name: "exemption_lock",
                sql: include_str!("../migrations/0013_exemption_lock.sql"),
            },
            Migration {
                version: 14,
                name: "per_unit",
                sql: include_str!("../migrations/0014_per_unit.sql"),
            },
        ]
    }

    fn policies(&self) -> Vec<PolicyPoint> {
        vec![
            PolicyPoint::new(
                USE_CODE,
                "Asked for every invoice line that carries a tax code, when the invoice is \
                 posted: may the line be taxed with this code? For a group (a code made of \
                 components, such as GST and PST) it is asked for the group and for each \
                 component. Unless configured otherwise an inactive code is refused and an \
                 active one accepted. A company that still has \
                 to invoice at a retired rate allows it, for example for one code with \
                 `facts.code == 'VAT19'`, without making the code active for new work.",
            )
            .text("code", "The tax code")
            .number("rate", "Its rate in percent")
            .as_percent()
            .boolean("active", "Whether the code is active")
            .text(
                "direction",
                "collected (tax on a sale) or paid (tax a vendor charges)",
            )
            .refuse_when("!facts.active")
            .refusal("the tax code is inactive"),
        ]
    }

    fn entities(&self) -> Vec<EntityMeta> {
        let created = || FieldMeta::new("created_at", "Created", FieldType::Timestamp).readonly();
        vec![
            EntityMeta::new("tax_code", "Tax code")
                .field(FieldMeta::new("code", "Code", FieldType::Text).required())
                .field(FieldMeta::new("name", "Name", FieldType::Text).required())
                .field(
                    FieldMeta::new("rate", "Rate in percent", FieldType::Decimal)
                        .percent(6)
                        .required()
                        .help("0 for a levy per unit."),
                )
                .field(
                    FieldMeta::new(
                        "basis",
                        "Charged",
                        FieldType::labelled(&[
                            ("percent", "A percent of the net amount"),
                            ("per_unit", "An amount per unit of measure"),
                        ]),
                    )
                    .help(
                        "Per unit: a levy of the unit amount for every unit of the unit of \
                         measure on the line (per litre, per kilogram, per container), the \
                         line's quantity converted through the item's units. Percent when \
                         empty.",
                    ),
                )
                .field(
                    FieldMeta::new("unit", "Per unit of measure", FieldType::Text)
                        .help("For a levy per unit: the unit it is per, as items name it."),
                )
                .field(
                    FieldMeta::new("unit_amount", "Amount per unit", FieldType::Decimal)
                        .unit_price()
                        .currency_in("unit_currency")
                        .help("For a levy per unit: what is charged for one unit."),
                )
                .field(
                    FieldMeta::new(
                        "unit_currency",
                        "Currency of the amount per unit",
                        FieldType::link_by("currency", "code"),
                    )
                    .help(
                        "For a levy per unit. A document in another currency than this one \
                         and the company's accounting currency cannot be charged the levy.",
                    ),
                )
                .field(FieldMeta::new("active", "Active", FieldType::Bool))
                .field(
                    FieldMeta::new("compound", "Compounding", FieldType::Bool).help(
                        "As a component of a group: charged on the net amount plus the taxes \
                         of the components before it.",
                    ),
                )
                .field(
                    FieldMeta::new("authority", "Authority", FieldType::Text)
                        .help("Who the tax is owed to."),
                )
                .field(
                    FieldMeta::new(
                        "self_assessed",
                        "Accounted for by the buyer",
                        FieldType::Bool,
                    )
                    .help(
                        "Reverse charge, an intra-Community acquisition or US use tax. On \
                             a purchase the vendor charges none: the company owes the tax on \
                             the collected account and reclaims it on the paid account (an \
                             expense where it cannot). On a sale nothing is charged and the \
                             base is recorded.",
                    ),
                )
                .field(
                    FieldMeta::new(
                        "vat_category",
                        "VAT category (EN 16931)",
                        FieldType::labelled(&[
                            ("S", "Standard rate"),
                            ("Z", "Zero rated"),
                            ("E", "Exempt from VAT"),
                            ("AE", "Reverse charge"),
                            ("K", "Intra-Community supply"),
                            ("G", "Export outside the EU"),
                            ("O", "Not subject to VAT"),
                            ("L", "Canary Islands (IGIC)"),
                            ("M", "Ceuta and Melilla (IPSI)"),
                        ]),
                    )
                    .help(
                        "What a sale under the code is, as an e-invoice says it (BT-151). \
                         Empty: standard rated for a rate above 0 % the seller charges; any \
                         other code must say.",
                    ),
                )
                .field(
                    FieldMeta::new(
                        "exemption_reason_code",
                        "Exemption reason code",
                        FieldType::Text,
                    )
                    .help(
                        "BT-121, from the VATEX list: VATEX-EU-AE, VATEX-EU-IC, VATEX-EU-G, \
                         VATEX-EU-O, or an exemption's own. Only for E, AE, K, G and O.",
                    ),
                )
                .field(
                    FieldMeta::new("exemption_reason", "Exemption reason", FieldType::Text).help(
                        "BT-120, the reason in words, such as \"Steuerfreie \
                         innergemeinschaftliche Lieferung (§ 4 Nr. 1b UStG)\". Only for E, AE, \
                         K, G and O.",
                    ),
                )
                .field(
                    FieldMeta::new("country_code", "Jurisdiction: country", FieldType::Text).help(
                        "The registration a company must hold to charge the code, with the \
                         region: US and OH for an Ohio county's tax (nexus is per state), CA \
                         alone for GST and HST, CA and BC for British Columbia PST. Empty: \
                         charged by anyone.",
                    ),
                )
                .field(
                    FieldMeta::new("region", "Jurisdiction: region", FieldType::Text)
                        .help("The subdivision as ISO 3166-2 writes it without the country."),
                )
                .field(
                    FieldMeta::new(
                        "self_assessed_code_id",
                        "Accounted for by the buyer instead",
                        FieldType::link("tax_code"),
                    )
                    .help(
                        "On a purchase from a vendor outside the code's jurisdiction, which \
                         does not charge it: the code (accounted for by the buyer) the company \
                         assesses instead, such as self-assessed PST or US use tax.",
                    ),
                )
                .field(
                    FieldMeta::new(
                        "exemption_certificate",
                        "For exemption certificates",
                        FieldType::Bool,
                    )
                    .help(
                        "A sale is taxed with this code only under a customer's valid \
                         exemption certificate for the place; posting refuses it otherwise.",
                    ),
                )
                .field(created())
                .order_by(&["code"])
                .search(&["code", "name"]),
            EntityMeta::new("tax_area", "Tax area")
                .field(
                    FieldMeta::new("country_code", "Country", FieldType::Text)
                        .required()
                        .help("ISO 3166-1 alpha-2."),
                )
                .field(
                    FieldMeta::new("region", "Region", FieldType::Text).help(
                        "The subdivision as ISO 3166-2 writes it without the country: OH, BC.",
                    ),
                )
                .field(
                    FieldMeta::new("postcode_from", "Post codes from", FieldType::Text).help(
                        "Compared on as many characters as given, upper case, without spaces.",
                    ),
                )
                .field(FieldMeta::new(
                    "postcode_to",
                    "Post codes to",
                    FieldType::Text,
                ))
                .field(FieldMeta::new("city", "City", FieldType::Text))
                .field(
                    FieldMeta::new("tax_code_id", "Tax code", FieldType::link("tax_code"))
                        .required()
                        .help("A group of every jurisdiction there, or one code."),
                )
                .field(FieldMeta::new("valid_from", "Valid from", FieldType::Date))
                .field(FieldMeta::new("valid_to", "Valid to", FieldType::Date))
                .field(
                    FieldMeta::new("source", "Source", FieldType::Text)
                        .help("Where the rate was taken from."),
                )
                .field(created())
                .order_by(&["country_code", "region", "postcode_from", "valid_from"])
                .search(&["country_code", "region", "city", "postcode_from"]),
            EntityMeta::new("tax_registration", "Tax registration")
                .field(
                    FieldMeta::new("company_id", "Company", FieldType::link("company"))
                        .required()
                        .immutable(),
                )
                .field(
                    FieldMeta::new("country_code", "Country", FieldType::Text)
                        .required()
                        .help("For the One-Stop Shop, the member state of identification."),
                )
                .field(
                    FieldMeta::new("region", "Region", FieldType::Text)
                        .help("A state or province; empty: the whole country."),
                )
                .field(
                    FieldMeta::new(
                        "scheme",
                        "Scheme",
                        FieldType::labelled(&[
                            ("local", "Registered there"),
                            ("oss", "EU One-Stop Shop"),
                        ]),
                    )
                    .help(
                        "Registered there: the company charges the taxes of that jurisdiction \
                         (US nexus in a state, GST/HST, a provincial tax, VAT). One-Stop Shop: \
                         sales to consumers in the other member states are taxed there once \
                         past the threshold.",
                    ),
                )
                .field(FieldMeta::new(
                    "number",
                    "Registration number",
                    FieldType::Text,
                ))
                .field(FieldMeta::new("valid_from", "Valid from", FieldType::Date))
                .field(FieldMeta::new("valid_to", "Valid to", FieldType::Date))
                .field(
                    FieldMeta::new("consumers_only", "Consumers only", FieldType::Bool).help(
                        "Destination tax only for buyers without a VAT identifier, as for a \
                         VAT registration in another member state.",
                    ),
                )
                .field(
                    FieldMeta::new("threshold", "Threshold", FieldType::Decimal)
                        .money()
                        .help(
                            "One-Stop Shop: distance sales to consumers in a calendar year, in \
                         the accounting currency, above which they are taxed at destination \
                         (EUR 10,000 under Article 59c). 0 or empty: from the first sale.",
                        ),
                )
                .field(created())
                .order_by(&["country_code", "region", "valid_from"])
                .company_field("company_id"),
            EntityMeta::new("tax_exemption", "Exemption certificate")
                .field(
                    FieldMeta::new("company_id", "Company", FieldType::link("company"))
                        .required()
                        .immutable(),
                )
                .field(
                    FieldMeta::new("customer_id", "Customer", FieldType::link("customer"))
                        .required(),
                )
                .field(FieldMeta::new("country_code", "Country", FieldType::Text).required())
                .field(
                    FieldMeta::new("region", "Region", FieldType::Text)
                        .help("The state or province it holds in; empty: the whole country."),
                )
                .field(
                    FieldMeta::new("certificate_number", "Certificate number", FieldType::Text)
                        .required(),
                )
                .field(
                    FieldMeta::new("reason", "Reason", FieldType::Text)
                        .required()
                        .help("Resale, manufacturing, a charity, a government body."),
                )
                .field(FieldMeta::new("valid_from", "Valid from", FieldType::Date).required())
                .field(FieldMeta::new("expires_on", "Expires on", FieldType::Date))
                .field(
                    FieldMeta::new("tax_code_id", "Tax code", FieldType::link("tax_code"))
                        .required()
                        .help("The code its lines take: one marked for exemption certificates."),
                )
                .field(created())
                .order_by(&["customer_id", "certificate_number"])
                .search(&["certificate_number"])
                .company_field("company_id"),
            EntityMeta::new("tax_rule", "Tax rule")
                .field(
                    FieldMeta::new("company_id", "Company", FieldType::link("company"))
                        .required()
                        .immutable(),
                )
                .field(
                    FieldMeta::new(
                        "scope_type",
                        "For",
                        FieldType::labelled(&[
                            ("customer", "Customer"),
                            ("vendor", "Vendor"),
                            ("item", "Item"),
                        ]),
                    )
                    .help("Empty: the company's default code."),
                )
                .field(FieldMeta::new(
                    "scope_id",
                    "Record",
                    FieldType::entity_named_by("scope_type"),
                ))
                .field(
                    FieldMeta::new("tax_code_id", "Tax code", FieldType::link("tax_code"))
                        .required()
                        .help(
                            "What an invoice line starts with when it names no code: the \
                             party's rule first, then the item's, then the charge's own code, \
                             then the company's default.",
                        ),
                )
                .field(created())
                .order_by(&["scope_type", "scope_id"])
                .written_together(&["scope_type", "scope_id"])
                .company_field("company_id"),
            EntityMeta::new("tax_code_component", "Tax group component")
                .field(
                    FieldMeta::new("group_id", "Group", FieldType::link("tax_code"))
                        .required()
                        .immutable()
                        .help("The code a line carries, made of components."),
                )
                .field(
                    FieldMeta::new("component_id", "Component", FieldType::link("tax_code"))
                        .required()
                        .help("A plain code: its own rate and accounts."),
                )
                .field(
                    FieldMeta::new("position", "Position", FieldType::Int)
                        .required()
                        .help("The order the taxes are worked out in, from 1."),
                )
                .field(created())
                .order_by(&["group_id", "position"]),
            EntityMeta::new("charge", "Charge")
                .field(FieldMeta::new("code", "Code", FieldType::Text).required())
                .field(FieldMeta::new("name", "Name", FieldType::Text).required())
                .field(FieldMeta::new(
                    "kind",
                    "Kind",
                    FieldType::options(&["freight", "insurance", "handling", "service", "other"]),
                ))
                .field(
                    FieldMeta::new("tax_code_id", "Tax code", FieldType::link("tax_code"))
                        .help("The tax code a line of this charge starts with."),
                )
                .field(
                    FieldMeta::new("landed_cost", "Landed cost", FieldType::Bool).help(
                        "On a vendor invoice, a cost of the goods received, allocated to them, \
                         rather than an expense.",
                    ),
                )
                .field(FieldMeta::new("active", "Active", FieldType::Bool))
                .field(created())
                .order_by(&["code"])
                .search(&["code", "name"]),
            EntityMeta::new("tax_settings", "Tax accounts")
                .field(
                    FieldMeta::new("company_id", "Company", FieldType::link("company"))
                        .required()
                        .immutable(),
                )
                .field(
                    FieldMeta::new("tax_code_id", "Tax code", FieldType::link("tax_code"))
                        .required()
                        .immutable(),
                )
                .field(
                    FieldMeta::new(
                        "collected_account_id",
                        "Account for tax collected",
                        FieldType::link("account"),
                    )
                    .required(),
                )
                .field(
                    FieldMeta::new(
                        "paid_account_id",
                        "Account for tax paid",
                        FieldType::link("account"),
                    )
                    .required(),
                )
                .field(created())
                .company_field("company_id"),
        ]
    }

    fn ledgers(&self) -> Vec<Arc<dyn Ledger>> {
        vec![Arc::new(TaxLedger)]
    }

    fn commands(&self) -> Vec<Arc<dyn DynCommand>> {
        vec![
            command(Report),
            command(destination::Import),
            command(destination::OssReport),
            command(destination::ExemptionsReport),
        ]
    }
}

/// Who charged the tax.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    /// The company charged it to a customer and owes it to the authority.
    Collected,
    /// A vendor charged it to the company.
    Paid,
}

impl Direction {
    fn as_str(self) -> &'static str {
        match self {
            Direction::Collected => "collected",
            Direction::Paid => "paid",
        }
    }
}

/// The tax on one net amount, ready to post and to record.
#[derive(Debug, Clone)]
pub struct Tax {
    pub tax_code_id: Uuid,
    pub direction: Direction,
    /// Percent, as the code had it when this was worked out.
    pub rate: Decimal,
    /// The net amount taxed.
    pub base: Decimal,
    /// The tax: `base * rate / 100`, rounded to the currency's decimals.
    pub amount: Decimal,
    /// The general ledger account the tax goes to: credit it for tax
    /// collected, debit it for tax paid.
    pub account_id: Uuid,
    /// The document line taxed.
    pub source_line_id: Option<Uuid>,
    /// For a credit: the tax entry of the invoice it takes tax back from.
    /// `base` and `amount` are then below zero.
    pub credits_id: Option<Uuid>,
    /// The code the line carries when it is a group and this is one of
    /// its components.
    pub group_code_id: Option<Uuid>,
    /// Charged on the net amount plus the taxes before it in the group:
    /// `base` includes them.
    pub compound: bool,
    /// For a document in a foreign currency: `base` and `amount` are in
    /// that currency, and this is what they are worth in the accounting
    /// currency, which the tax accounts hold and a return totals.
    pub foreign: Option<Converted>,
    /// Tax the buyer accounts for itself (reverse charge, use tax): not
    /// charged by the party and not owed with the invoice. On a purchase a
    /// code gives two: `paid` (debit its account) and `collected` (credit
    /// its account), of the same amount. On a sale it is for nothing.
    pub self_assessed: bool,
    /// Taken back by a credit not tied to an invoice: below zero, with no
    /// entry of an invoice it credits. See [`as_credit`].
    pub adjustment: bool,
    /// For a levy per unit: the quantity charged, in `unit`, and the amount
    /// per unit (in the code's currency). Below zero when taken back.
    pub quantity: Option<Decimal>,
    pub unit: Option<String>,
    pub unit_amount: Option<Decimal>,
}

/// What a line is a quantity of, for a levy per unit: its quantity in its
/// own unit (`uom`; `None` for the item's stock unit, or for a line
/// without an item the levy's unit), how many stock units one of that
/// unit is, and the item. Without an item the quantity counts in the
/// levy's unit.
#[derive(Debug, Clone)]
pub struct Measure {
    pub qty: Decimal,
    pub uom: Option<String>,
    /// Stock units per one of `uom`; 1 for the stock unit.
    pub factor: Decimal,
    pub item_id: Option<Uuid>,
}

/// The accounting-currency value of a tax worked out in another currency.
#[derive(Debug, Clone)]
pub struct Converted {
    pub currency: String,
    pub base: Decimal,
    pub amount: Decimal,
}

/// The currency of a document and the rate it posts at: accounting
/// currency per unit.
#[derive(Debug, Clone)]
pub struct Conversion {
    pub currency: String,
    pub rate: Decimal,
}

impl Tax {
    /// The tax of several components together that the party charges, in
    /// the document's currency: what is owed with the invoice. Tax the
    /// buyer accounts for itself is not.
    pub fn total(taxes: &[Tax]) -> Decimal {
        taxes
            .iter()
            .filter(|tax| !tax.self_assessed)
            .map(|tax| tax.amount)
            .sum()
    }

    /// The general ledger line for this tax, in the accounting currency:
    /// debit the account for tax paid, credit it for tax collected, the
    /// other way round for tax taken back (an amount below zero).
    pub fn debit_credit(&self) -> (Decimal, Decimal) {
        let value = self.value();
        match (self.direction, value.is_sign_negative()) {
            (Direction::Paid, false) => (value, Decimal::ZERO),
            (Direction::Paid, true) => (Decimal::ZERO, -value),
            (Direction::Collected, false) => (Decimal::ZERO, value),
            (Direction::Collected, true) => (-value, Decimal::ZERO),
        }
    }

    /// What the tax is worth in the accounting currency.
    pub fn value(&self) -> Decimal {
        self.foreign.as_ref().map_or(self.amount, |f| f.amount)
    }
}

/// The net amount of a document line, which tax is worked out on: its
/// quantity times its unit price, rounded to `decimals`, less a percent
/// discount (rounded the same way) and an amount discount. Each line is
/// rounded on its own, so a document's total is the sum of its lines.
/// `None` when the discounts come to more than the line.
pub fn line_net(
    qty: Decimal,
    unit_price: Decimal,
    discount_percent: Option<Decimal>,
    discount_amount: Option<Decimal>,
    decimals: u32,
) -> Option<Decimal> {
    let gross = round_money(qty * unit_price, decimals);
    let percent = discount_percent
        .map(|p| round_money(gross * p / Decimal::ONE_HUNDRED, decimals))
        .unwrap_or_default();
    let net = gross - percent - discount_amount.unwrap_or_default();
    (net >= Decimal::ZERO).then_some(net)
}

/// The taxes [`quote`] worked out on a net amount, taken back instead: for
/// a credit that is not tied to an invoice, which has no invoice entry to
/// credit. Base and amount (and their accounting value) below zero, each
/// recorded as an entry of its own.
pub fn as_credit(taxes: Vec<Tax>) -> Vec<Tax> {
    taxes
        .into_iter()
        .map(|mut tax| {
            tax.base = -tax.base;
            tax.amount = -tax.amount;
            if let Some(foreign) = &mut tax.foreign {
                foreign.base = -foreign.base;
                foreign.amount = -foreign.amount;
            }
            tax.quantity = tax.quantity.map(|q| -q);
            tax.adjustment = true;
            tax
        })
        .collect()
}

/// The tax code an invoice line of `company_id` starts with when it names
/// none: the rule for its party (`("customer", id)` or `("vendor", id)`),
/// else the rule for its item, else its charge's own code, else the
/// company's default rule. `None` when nothing says.
pub async fn proposed_code(
    conn: &mut PgConnection,
    company_id: Uuid,
    party: (&str, Uuid),
    item_id: Option<Uuid>,
    charge_id: Option<Uuid>,
) -> Result<Option<Uuid>> {
    let rules: Vec<(Option<String>, Option<Uuid>, Uuid)> = sqlx::query_as(
        "SELECT scope_type, scope_id, tax_code_id FROM tax_rule
         WHERE company_id = $1
           AND (scope_type IS NULL
                OR (scope_type = $2 AND scope_id = $3)
                OR (scope_type = 'item' AND scope_id = $4))",
    )
    .bind(company_id)
    .bind(party.0)
    .bind(party.1)
    .bind(item_id)
    .fetch_all(&mut *conn)
    .await?;
    let rule = |scope: Option<&str>| {
        rules
            .iter()
            .find(|(t, ..)| t.as_deref() == scope)
            .map(|(.., code)| *code)
    };
    if let Some(code) = rule(Some(party.0)) {
        return Ok(Some(code));
    }
    if item_id.is_some()
        && let Some(code) = rule(Some("item"))
    {
        return Ok(Some(code));
    }
    if let Some(charge) = charge_id {
        let own: Option<Uuid> = sqlx::query_scalar("SELECT tax_code_id FROM charge WHERE id = $1")
            .bind(charge)
            .fetch_optional(&mut *conn)
            .await?
            .flatten();
        if own.is_some() {
            return Ok(own);
        }
    }
    Ok(rule(None))
}

/// The policy point asked by [`quote`]: may an invoice line be taxed with
/// this code?
pub const USE_CODE: &str = "tax_code.use";

/// One tax a code stands for: the code itself, or a component of a group.
#[derive(Debug, Clone, sqlx::FromRow)]
struct Part {
    id: Uuid,
    code: String,
    rate: Decimal,
    active: bool,
    compound: bool,
    self_assessed: bool,
    /// For a levy per unit: its unit, the amount per unit and its currency.
    unit: Option<String>,
    unit_amount: Option<Decimal>,
    unit_currency: Option<String>,
}

/// The code a line carries, and the taxes it is made of, in order: the
/// code alone when it has no components.
async fn parts(conn: &mut PgConnection, tax_code_id: Uuid) -> Result<(Part, Vec<Part>)> {
    let code: Option<Part> = sqlx::query_as(
        "SELECT id, code, rate, active, compound, self_assessed, unit, unit_amount, unit_currency
         FROM tax_code WHERE id = $1",
    )
    .bind(tax_code_id)
    .fetch_optional(&mut *conn)
    .await?;
    let code = code.ok_or_else(|| Error::not_found("tax code"))?;
    let components: Vec<Part> = sqlx::query_as(
        "SELECT c.id, c.code, c.rate, c.active, c.compound, c.self_assessed, c.unit,
                c.unit_amount, c.unit_currency
         FROM tax_code_component g
         JOIN tax_code c ON c.id = g.component_id
         WHERE g.group_id = $1 ORDER BY g.position",
    )
    .bind(tax_code_id)
    .fetch_all(&mut *conn)
    .await?;
    let components = if components.is_empty() {
        vec![code.clone()]
    } else {
        // A group the buyer accounts for (a reverse charge set up as a
        // group of the ordinary rates) makes each of its components so:
        // the flag is what the line's code says, not only its parts'.
        components
            .into_iter()
            .map(|mut part| {
                part.self_assessed |= code.self_assessed;
                part
            })
            .collect()
    };
    Ok((code, components))
}

/// Work out the tax on `base` for a company with the code a line carries,
/// and where it posts, for a document that is being posted: one [`Tax`]
/// per component, in the group's order, or one for a plain code. Changes
/// nothing. Asks the company's policy [`USE_CODE`] whether the code, and
/// each component of a group, may be used (by default: only an active
/// one), and fails if the company has not said which accounts a component
/// posts to.
///
/// For a document in a foreign currency (`conversion`), `base` and the tax
/// are in that currency, rounded to its decimals, and each tax also says
/// what it is worth in the accounting currency at the document's rate.
pub async fn quote(
    ctx: &mut Ctx<'_>,
    company_id: Uuid,
    tax_code_id: Uuid,
    direction: Direction,
    base: Decimal,
    source_line_id: Option<Uuid>,
    conversion: Option<&Conversion>,
) -> Result<Vec<Tax>> {
    quote_measured(
        ctx,
        company_id,
        tax_code_id,
        direction,
        base,
        None,
        source_line_id,
        conversion,
    )
    .await
}

/// [`quote`] for a line with a quantity: a levy per unit (a code, or a
/// component of a group, whose basis is `per_unit`) is charged on it. A
/// line taxed with such a code without a quantity is refused.
#[allow(clippy::too_many_arguments)]
pub async fn quote_measured(
    ctx: &mut Ctx<'_>,
    company_id: Uuid,
    tax_code_id: Uuid,
    direction: Direction,
    base: Decimal,
    measure: Option<&Measure>,
    source_line_id: Option<Uuid>,
    conversion: Option<&Conversion>,
) -> Result<Vec<Tax>> {
    let (code, components) = parts(&mut *ctx.conn, tax_code_id).await?;
    let taxes = work_out(
        &mut *ctx.conn,
        company_id,
        &code,
        &components,
        direction,
        base,
        measure,
        source_line_id,
        conversion,
    )
    .await?;
    let group = components[0].id != code.id;
    let policy = ctx.policy(USE_CODE, company_id).await?;
    let mut asked = vec![(&code, code.rate)];
    if group {
        // A group is asked at the rate of its parts together.
        asked[0].1 = components.iter().map(|c| c.rate).sum();
        asked.extend(components.iter().map(|c| (c, c.rate)));
    }
    for (part, rate) in asked {
        let facts = json!({
            "code": part.code,
            "rate": rate.normalize().to_string(),
            "active": part.active,
            "direction": direction.as_str(),
        });
        if let Decision::Refused(refusal) = policy.ruling(facts)?.decision {
            return Err(Error::validation(
                refusal
                    .message
                    .unwrap_or_else(|| format!("tax code {} is inactive", part.code)),
            ));
        }
    }
    Ok(taxes)
}

/// What [`quote`] would say, without asking the policy: for showing the
/// tax on a draft. A draft taxed with a code its company does not accept
/// is refused when it is posted.
pub async fn estimate(
    conn: &mut PgConnection,
    company_id: Uuid,
    tax_code_id: Uuid,
    direction: Direction,
    base: Decimal,
    source_line_id: Option<Uuid>,
    conversion: Option<&Conversion>,
) -> Result<Vec<Tax>> {
    estimate_measured(
        conn,
        company_id,
        tax_code_id,
        direction,
        base,
        None,
        source_line_id,
        conversion,
    )
    .await
}

/// [`estimate`] for a line with a quantity, as [`quote_measured`].
#[allow(clippy::too_many_arguments)]
pub async fn estimate_measured(
    conn: &mut PgConnection,
    company_id: Uuid,
    tax_code_id: Uuid,
    direction: Direction,
    base: Decimal,
    measure: Option<&Measure>,
    source_line_id: Option<Uuid>,
    conversion: Option<&Conversion>,
) -> Result<Vec<Tax>> {
    let (code, components) = parts(conn, tax_code_id).await?;
    work_out(
        conn,
        company_id,
        &code,
        &components,
        direction,
        base,
        measure,
        source_line_id,
        conversion,
    )
    .await
}

/// `measure`'s quantity in `unit`: as it stands when the line is in that
/// unit, else through its item's units (the stock unit, or another of the
/// item's units with its factor). Refused when the item has no such unit,
/// or the line has no item and is in another unit.
async fn quantity_in(conn: &mut PgConnection, measure: &Measure, unit: &str) -> Result<Decimal> {
    let uom = measure
        .uom
        .as_deref()
        .map(str::trim)
        .filter(|u| !u.is_empty());
    if uom == Some(unit) {
        return Ok(measure.qty);
    }
    let Some(item) = measure.item_id else {
        return match uom {
            None => Ok(measure.qty),
            Some(uom) => Err(Error::validation(format!(
                "this line is in {uom} and the levy per {unit}: a line without an item is \
                 charged a levy only in the levy's unit"
            ))),
        };
    };
    let found: Option<(String, Option<Decimal>)> = sqlx::query_as(
        "SELECT i.uom, u.factor FROM item i
         LEFT JOIN item_uom u ON u.item_id = i.id AND u.uom = $2
         WHERE i.id = $1",
    )
    .bind(item)
    .bind(unit)
    .fetch_optional(&mut *conn)
    .await?;
    let (stock_unit, factor) = found.ok_or_else(|| Error::not_found("item"))?;
    let stock_qty = measure.qty * measure.factor;
    if stock_unit == unit {
        return Ok(stock_qty);
    }
    match factor {
        Some(factor) if !factor.is_zero() => Ok((stock_qty / factor).round_dp(6)),
        _ => Err(Error::validation(format!(
            "the levy is per {unit}, and the item has no such unit: add {unit} to the item's \
             units with how many {stock_unit} one is"
        ))),
    }
}

/// The tax of each component on `base`, rounded per component: a
/// compounding component of a group is charged on `base` plus the taxes
/// before it.
#[allow(clippy::too_many_arguments)]
async fn work_out(
    conn: &mut PgConnection,
    company_id: Uuid,
    code: &Part,
    components: &[Part],
    direction: Direction,
    base: Decimal,
    measure: Option<&Measure>,
    source_line_id: Option<Uuid>,
    conversion: Option<&Conversion>,
) -> Result<Vec<Tax>> {
    let ids: Vec<Uuid> = components.iter().map(|c| c.id).collect();
    let accounts: Vec<(Uuid, Uuid, Uuid)> = sqlx::query_as(
        "SELECT tax_code_id, collected_account_id, paid_account_id FROM tax_settings
         WHERE company_id = $1 AND tax_code_id = ANY($2)",
    )
    .bind(company_id)
    .bind(&ids)
    .fetch_all(&mut *conn)
    .await?;
    let base_decimals = company::currency_decimals(conn, company_id).await?;
    let decimals = match conversion {
        Some(conversion) => {
            let found: Option<i16> =
                sqlx::query_scalar("SELECT decimals FROM currency WHERE code = $1")
                    .bind(&conversion.currency)
                    .fetch_optional(&mut *conn)
                    .await?;
            found.map_or(base_decimals, |d| d as u32)
        }
        None => base_decimals,
    };
    let group = (components[0].id != code.id).then_some(code.id);
    let mut taxes: Vec<Tax> = Vec::with_capacity(components.len());
    for part in components {
        let (_, collected, paid) =
            accounts
                .iter()
                .find(|(id, ..)| *id == part.id)
                .ok_or_else(|| {
                    Error::validation(format!(
                        "this company has not said which accounts tax code {} posts to",
                        part.code
                    ))
                })?;
        let compound = part.compound && group.is_some();
        let taxed = if compound {
            base + Tax::total(&taxes)
        } else {
            base
        };
        // A levy per unit: the quantity in its unit, times its amount, in
        // the document's currency.
        let levy = match (&part.unit, part.unit_amount, &part.unit_currency) {
            (Some(unit), Some(unit_amount), Some(unit_currency)) => {
                let measure = measure.ok_or_else(|| {
                    Error::validation(format!(
                        "tax code {} is a levy per {unit}: it is charged on a line with a \
                         quantity",
                        part.code
                    ))
                })?;
                let quantity = quantity_in(conn, measure, unit).await?;
                let base_currency = company::base_currency(conn, company_id).await?;
                let document_currency =
                    conversion.map_or(base_currency.as_str(), |c| c.currency.as_str());
                let charged = quantity * unit_amount;
                let amount = if *unit_currency == document_currency {
                    round_money(charged, decimals)
                } else if *unit_currency == base_currency
                    && let Some(conversion) = conversion
                    && !conversion.rate.is_zero()
                {
                    round_money(
                        round_money(charged, base_decimals) / conversion.rate,
                        decimals,
                    )
                } else {
                    return Err(Error::validation(format!(
                        "tax code {} is a levy in {unit_currency}: it is charged on documents \
                         in {unit_currency} or in the accounting currency, not {document_currency}",
                        part.code
                    )));
                };
                // In the accounting currency it is worth its amount at the
                // document's rate, as a percent tax is: the receivable takes
                // it at that rate, and the two must balance.
                Some((quantity, unit.clone(), unit_amount, amount))
            }
            _ => None,
        };
        // A sale with tax the buyer accounts for charges none.
        let amount = if part.self_assessed && direction == Direction::Collected {
            Decimal::ZERO
        } else if let Some((.., amount)) = &levy {
            *amount
        } else {
            round_money(taxed * part.rate / Decimal::ONE_HUNDRED, decimals)
        };
        taxes.push(Tax {
            tax_code_id: part.id,
            direction,
            rate: part.rate,
            base: taxed,
            amount,
            account_id: match direction {
                Direction::Collected => *collected,
                Direction::Paid => *paid,
            },
            source_line_id,
            credits_id: None,
            group_code_id: group,
            compound,
            foreign: conversion.map(|c| Converted {
                currency: c.currency.clone(),
                base: round_money(taxed * c.rate, base_decimals),
                amount: round_money(amount * c.rate, base_decimals),
            }),
            self_assessed: part.self_assessed,
            adjustment: false,
            // A levy charged at nothing (to a buyer who accounts for it,
            // or at a zero amount per unit) records no quantity: none was
            // charged.
            quantity: levy.as_ref().filter(|_| !amount.is_zero()).map(|l| l.0),
            unit: levy.as_ref().map(|l| l.1.clone()),
            unit_amount: levy.as_ref().map(|l| l.2),
        });
        // On a purchase the company owes what it reclaims: the same tax
        // again, collected.
        if part.self_assessed && direction == Direction::Paid {
            let mut owed = taxes.last().cloned().expect("just pushed");
            owed.direction = Direction::Collected;
            owed.account_id = *collected;
            taxes.push(owed);
        }
    }
    Ok(taxes)
}

/// The tax to take back for crediting `base` (more than zero: the net
/// amount credited) of the invoice line `invoice_line_id`: for each tax the
/// invoice recorded on that line (each component of a group), at the code,
/// direction and rate it recorded, whatever the code says now, as negative
/// amounts. A compounding component is taken back on the amount credited
/// plus the taxes taken back before it. The last of an entry's base takes
/// the last of its tax, so that crediting a line in parts takes back
/// exactly what it charged. Empty if the invoice recorded no tax on that
/// line. Changes nothing; record it with [`record`].
///
/// A levy per unit follows the quantity, not the amount: `goods` is the
/// share of the invoice line's quantity this credit takes back as goods
/// (1 for all of it), and the levy and its quantity are taken back in that
/// share. A credit of price only (`goods` zero) takes back none.
///
/// For an invoice in a foreign currency `base` and the tax are in its
/// currency, and `rate` is the rate the credit posts at; the last of an
/// entry also takes the last of its accounting value.
pub async fn credit(
    conn: &mut PgConnection,
    company_id: Uuid,
    invoice_line_id: Uuid,
    base: Decimal,
    goods: Decimal,
    source_line_id: Option<Uuid>,
    rate: Decimal,
) -> Result<Vec<Tax>> {
    #[derive(sqlx::FromRow)]
    struct Charged {
        id: Uuid,
        tax_code_id: Uuid,
        direction: String,
        rate: Decimal,
        base: Decimal,
        amount: Decimal,
        group_code_id: Option<Uuid>,
        compound: bool,
        self_assessed: bool,
        taken_base: Decimal,
        taken: Decimal,
        collected_account_id: Option<Uuid>,
        paid_account_id: Option<Uuid>,
        currency: Option<String>,
        txn_base: Decimal,
        txn_amount: Decimal,
        txn_taken_base: Decimal,
        txn_taken: Decimal,
        quantity: Option<Decimal>,
        unit: Option<String>,
        unit_amount: Option<Decimal>,
        quantity_taken: Decimal,
    }
    // The line's taxes on the invoice's posting that still stands, in the
    // order they were worked out.
    let charged: Vec<Charged> = sqlx::query_as(
        "SELECT e.id, e.tax_code_id, e.direction, e.rate, e.base, e.amount, e.group_code_id,
                e.compound, e.self_assessed,
                COALESCE((SELECT sum(c.base) FROM tax_entry c WHERE c.credits_id = e.id), 0)
                    AS taken_base,
                COALESCE((SELECT sum(c.amount) FROM tax_entry c WHERE c.credits_id = e.id), 0)
                    AS taken,
                -- The account the invoice's tax was posted to, whatever the
                -- settings name now.
                COALESCE(e.account_id, s.collected_account_id) AS collected_account_id,
                COALESCE(e.account_id, s.paid_account_id) AS paid_account_id,
                e.currency, COALESCE(e.txn_base, e.base) AS txn_base,
                COALESCE(e.txn_amount, e.amount) AS txn_amount,
                COALESCE((SELECT sum(COALESCE(c.txn_base, c.base)) FROM tax_entry c
                          WHERE c.credits_id = e.id), 0) AS txn_taken_base,
                COALESCE((SELECT sum(COALESCE(c.txn_amount, c.amount)) FROM tax_entry c
                          WHERE c.credits_id = e.id), 0) AS txn_taken,
                e.quantity, e.unit, e.unit_amount,
                COALESCE((SELECT sum(c.quantity) FROM tax_entry c WHERE c.credits_id = e.id), 0)
                    AS quantity_taken
         FROM tax_entry e
         LEFT JOIN tax_settings s ON s.company_id = e.company_id AND s.tax_code_id = e.tax_code_id
         WHERE e.source_line_id = $1 AND e.company_id = $2 AND e.reverses_id IS NULL
           AND e.credits_id IS NULL
           AND NOT EXISTS (SELECT 1 FROM tax_entry r WHERE r.reverses_id = e.id)
         ORDER BY e.created_at, e.line_no",
    )
    .bind(invoice_line_id)
    .bind(company_id)
    .fetch_all(&mut *conn)
    .await?;
    let base_decimals = company::currency_decimals(conn, company_id).await?;
    let mut taxes: Vec<Tax> = Vec::with_capacity(charged.len());
    for entry in charged {
        let decimals = match &entry.currency {
            Some(currency) => {
                let found: Option<i16> =
                    sqlx::query_scalar("SELECT decimals FROM currency WHERE code = $1")
                        .bind(currency)
                        .fetch_optional(&mut *conn)
                        .await?;
                found.map_or(base_decimals, |d| d as u32)
            }
            None => base_decimals,
        };
        // What is credited of this tax's own base: the amount credited,
        // and for a compounding tax the taxes taken back before it.
        let credited = if entry.compound {
            base - Tax::total(&taxes)
        } else {
            base
        };
        let left_base = entry.txn_base + entry.txn_taken_base;
        let left = entry.txn_amount + entry.txn_taken;
        // A levy per unit is taken back on the quantity credited as goods,
        // its share of what is left; the last of the quantity takes the
        // last of the levy. Anything else, on the base credited.
        let (last, quantity, amount) = match entry.quantity {
            Some(quantity) => {
                let left_quantity = quantity + entry.quantity_taken;
                let taken = (quantity * goods)
                    .round_dp(6)
                    .min(left_quantity)
                    .max(Decimal::ZERO);
                let last = !left_quantity.is_zero() && taken >= left_quantity;
                let amount = if last {
                    left
                } else if left_quantity.is_zero() {
                    Decimal::ZERO
                } else {
                    round_money(left * taken / left_quantity, decimals).min(left)
                };
                (last, Some(taken), amount)
            }
            None => {
                let last = credited >= left_base;
                let amount = if last {
                    left
                } else {
                    round_money(credited * entry.rate / Decimal::ONE_HUNDRED, decimals).min(left)
                };
                (last, None, amount)
            }
        };
        // In the accounting currency: at the credit's rate, and the last
        // of the entry takes the last of its value.
        let foreign = entry.currency.clone().map(|currency| {
            let left_value_base = entry.base + entry.taken_base;
            let left_value = entry.amount + entry.taken;
            Converted {
                currency,
                base: if credited >= left_base {
                    left_value_base
                } else {
                    round_money(credited * rate, base_decimals).min(left_value_base)
                },
                amount: if last {
                    left_value
                } else {
                    round_money(amount * rate, base_decimals).min(left_value)
                },
            }
        });
        let direction = if entry.direction == "collected" {
            Direction::Collected
        } else {
            Direction::Paid
        };
        let account = match direction {
            Direction::Collected => entry.collected_account_id,
            Direction::Paid => entry.paid_account_id,
        }
        .ok_or_else(|| {
            Error::validation(
                "this company no longer says which accounts the invoice's tax code posts to",
            )
        })?;
        taxes.push(Tax {
            tax_code_id: entry.tax_code_id,
            direction,
            rate: entry.rate,
            base: -credited,
            amount: -amount,
            account_id: account,
            source_line_id,
            credits_id: Some(entry.id),
            group_code_id: entry.group_code_id,
            compound: entry.compound,
            foreign: foreign.map(|f| Converted {
                currency: f.currency,
                base: -f.base,
                amount: -f.amount,
            }),
            self_assessed: entry.self_assessed,
            adjustment: false,
            quantity: quantity.map(|q| -q),
            unit: entry.unit,
            unit_amount: entry.unit_amount,
        });
    }
    Ok(taxes)
}

/// The tax to take back when an early-payment discount of `discount` is
/// taken on an open item of `gross` (both in the item's currency, more than
/// zero) that the posting `posting_id` opened: of each tax that posting
/// recorded, the same share of its base and its amount, at its code,
/// direction and rate, as negative amounts that credit the invoice's entry.
/// What has been taken back of an entry before (by a credit note) bounds
/// what can be. Empty when the invoice recorded no tax. Changes nothing;
/// record it with [`record`] under the payment's posting, so the tax return
/// shows it in the payment's period.
///
/// For an item in a foreign currency the tax is in that currency, and
/// `rate` (the payment's) gives what it is worth in the accounting
/// currency.
pub async fn discount(
    conn: &mut PgConnection,
    company_id: Uuid,
    posting_id: Uuid,
    discount: Decimal,
    gross: Decimal,
    rate: Decimal,
    source_line_id: Option<Uuid>,
) -> Result<Vec<Tax>> {
    #[derive(sqlx::FromRow)]
    struct Charged {
        id: Uuid,
        tax_code_id: Uuid,
        direction: String,
        rate: Decimal,
        group_code_id: Option<Uuid>,
        compound: bool,
        account_id: Option<Uuid>,
        currency: Option<String>,
        left_base: Decimal,
        left: Decimal,
        txn_base: Decimal,
        txn_amount: Decimal,
        txn_left_base: Decimal,
        txn_left: Decimal,
    }
    if gross <= Decimal::ZERO || discount <= Decimal::ZERO {
        return Ok(vec![]);
    }
    let charged: Vec<Charged> = sqlx::query_as(
        "SELECT e.id, e.tax_code_id, e.direction, e.rate, e.group_code_id, e.compound,
                COALESCE(e.account_id,
                         CASE e.direction WHEN 'collected' THEN s.collected_account_id
                                          ELSE s.paid_account_id END) AS account_id,
                e.currency,
                e.base + COALESCE((SELECT sum(c.base) FROM tax_entry c WHERE c.credits_id = e.id), 0)
                    AS left_base,
                e.amount + COALESCE((SELECT sum(c.amount) FROM tax_entry c
                                     WHERE c.credits_id = e.id), 0) AS left,
                COALESCE(e.txn_base, e.base) AS txn_base,
                COALESCE(e.txn_amount, e.amount) AS txn_amount,
                COALESCE(e.txn_base, e.base)
                    + COALESCE((SELECT sum(COALESCE(c.txn_base, c.base)) FROM tax_entry c
                                WHERE c.credits_id = e.id), 0) AS txn_left_base,
                COALESCE(e.txn_amount, e.amount)
                    + COALESCE((SELECT sum(COALESCE(c.txn_amount, c.amount)) FROM tax_entry c
                                WHERE c.credits_id = e.id), 0) AS txn_left
         FROM tax_entry e
         LEFT JOIN tax_settings s ON s.company_id = e.company_id AND s.tax_code_id = e.tax_code_id
         WHERE e.posting_id = $1 AND e.company_id = $2 AND e.reverses_id IS NULL
           AND e.credits_id IS NULL AND NOT e.self_assessed
           AND NOT EXISTS (SELECT 1 FROM tax_entry r WHERE r.reverses_id = e.id)
         ORDER BY e.line_no",
    )
    .bind(posting_id)
    .bind(company_id)
    .fetch_all(&mut *conn)
    .await?;
    let base_decimals = company::currency_decimals(conn, company_id).await?;
    let mut taxes = Vec::with_capacity(charged.len());
    for entry in charged {
        let decimals = match &entry.currency {
            Some(currency) => {
                let found: Option<i16> =
                    sqlx::query_scalar("SELECT decimals FROM currency WHERE code = $1")
                        .bind(currency)
                        .fetch_optional(&mut *conn)
                        .await?;
                found.map_or(base_decimals, |d| d as u32)
            }
            None => base_decimals,
        };
        let share = |of: Decimal| round_money(of * discount / gross, decimals);
        let base = share(entry.txn_base).min(entry.txn_left_base);
        let amount = share(entry.txn_amount).min(entry.txn_left);
        if base <= Decimal::ZERO && amount <= Decimal::ZERO {
            continue;
        }
        let foreign = entry.currency.map(|currency| Converted {
            currency,
            base: -round_money(base * rate, base_decimals).min(entry.left_base),
            amount: -round_money(amount * rate, base_decimals).min(entry.left),
        });
        let account = entry.account_id.ok_or_else(|| {
            Error::validation(
                "this company no longer says which accounts the invoice's tax code posts to",
            )
        })?;
        taxes.push(Tax {
            tax_code_id: entry.tax_code_id,
            direction: if entry.direction == "collected" {
                Direction::Collected
            } else {
                Direction::Paid
            },
            rate: entry.rate,
            base: -base.max(Decimal::ZERO),
            amount: -amount.max(Decimal::ZERO),
            account_id: account,
            source_line_id,
            credits_id: Some(entry.id),
            group_code_id: entry.group_code_id,
            compound: entry.compound,
            foreign,
            self_assessed: false,
            adjustment: false,
            quantity: None,
            unit: None,
            unit_amount: None,
        });
    }
    Ok(taxes)
}

/// The tax a document's posting (that still stands) recorded, in the
/// accounting currency, as a positive amount: what it posted to the tax
/// accounts.
pub async fn posted_value(conn: &mut PgConnection, document_id: Uuid) -> Result<Decimal> {
    let value: Decimal = sqlx::query_scalar(
        "SELECT COALESCE(sum(e.amount), 0) FROM tax_entry e JOIN posting p ON p.id = e.posting_id
         WHERE p.document_id = $1 AND p.reverses_id IS NULL AND NOT e.self_assessed
           AND NOT EXISTS (SELECT 1 FROM posting r WHERE r.reverses_id = p.id)",
    )
    .bind(document_id)
    .fetch_one(&mut *conn)
    .await?;
    Ok(value.abs())
}

/// Record tax under `posting`, after the caller has posted it to the
/// general ledger. Can be called more than once for one posting.
///
/// Each entry keeps the place of the parties the document kept (its
/// `ship_to`, else its `buyer`) and whether the buyer was a consumer, so a
/// document keeps its parties before its tax is recorded. A sale at a code
/// for exemption certificates is refused unless the customer has a valid
/// certificate for the place on the posting date, which the entry names.
pub async fn record(conn: &mut PgConnection, posting: &Posting, taxes: &[Tax]) -> Result<()> {
    let kept = destination::kept(&mut *conn, posting.id).await?;
    let ids: Vec<Uuid> = taxes.iter().map(|t| t.tax_code_id).collect();
    let certified: Vec<Uuid> =
        sqlx::query_scalar("SELECT id FROM tax_code WHERE id = ANY($1) AND exemption_certificate")
            .bind(&ids)
            .fetch_all(&mut *conn)
            .await?;
    let mut exemptions = Vec::with_capacity(taxes.len());
    for tax in taxes {
        let exemption = if tax.direction == Direction::Collected
            && tax.credits_id.is_none()
            && !tax.adjustment
            && certified.contains(&tax.tax_code_id)
        {
            Some(
                destination::exemption_for(
                    &mut *conn,
                    posting.company_id,
                    &kept,
                    tax.tax_code_id,
                    posting.posting_date,
                )
                .await?,
            )
        } else {
            None
        };
        exemptions.push(exemption);
    }
    let numbered: i32 =
        sqlx::query_scalar("SELECT COALESCE(max(line_no), 0) FROM tax_entry WHERE posting_id = $1")
            .bind(posting.id)
            .fetch_one(&mut *conn)
            .await?;
    for (index, tax) in taxes.iter().enumerate() {
        sqlx::query(
            "INSERT INTO tax_entry (id, company_id, posting_id, line_no, source_line_id,
                tax_code_id, direction, posting_date, rate, base, amount, credits_id,
                group_code_id, compound, currency, txn_base, txn_amount, account_id,
                self_assessed, adjustment, country_code, region, consumer, exemption_id,
                quantity, unit, unit_amount)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17,
                     $18, $19, $20, $21, $22, $23, $24, $25, $26, $27)",
        )
        .bind(new_id())
        .bind(posting.company_id)
        .bind(posting.id)
        .bind(numbered + index as i32 + 1)
        .bind(tax.source_line_id)
        .bind(tax.tax_code_id)
        .bind(tax.direction.as_str())
        .bind(posting.posting_date)
        .bind(tax.rate)
        // A return totals the accounting currency; the document's own
        // currency is kept beside it.
        .bind(tax.foreign.as_ref().map_or(tax.base, |f| f.base))
        .bind(tax.value())
        .bind(tax.credits_id)
        .bind(tax.group_code_id)
        .bind(tax.compound)
        .bind(tax.foreign.as_ref().map(|f| f.currency.as_str()))
        .bind(tax.foreign.as_ref().map(|_| tax.base))
        .bind(tax.foreign.as_ref().map(|_| tax.amount))
        .bind(tax.account_id)
        .bind(tax.self_assessed)
        .bind(tax.adjustment)
        .bind(&kept.country_code)
        .bind(&kept.region)
        .bind(kept.consumer)
        .bind(exemptions[index])
        .bind(tax.quantity)
        .bind(&tax.unit)
        .bind(tax.unit_amount)
        .execute(&mut *conn)
        .await?;
    }
    Ok(())
}

struct TaxLedger;

/// One tax entry as a document shows it under its posting. Amounts are
/// decimals as text. The code's code and name are absent for a reader
/// who may not read tax codes.
#[derive(JsonSchema)]
#[allow(dead_code)] // describes the rows `entries` builds in SQL
struct TaxEntryRow {
    /// Entry id.
    id: Option<Uuid>,
    /// Position within the posting, from 1.
    line_no: Option<i32>,
    /// The document line the entry comes from.
    source_line_id: Option<Uuid>,
    tax_code_id: Option<Uuid>,
    /// Tax code.
    code: Option<String>,
    /// Name of the tax code.
    name: Option<String>,
    /// `collected` or `paid`.
    direction: Option<String>,
    /// Percent.
    rate: Option<String>,
    /// The net amount taxed.
    base: Option<String>,
    /// The tax.
    amount: Option<String>,
    /// Where the goods went, as the document kept it.
    country_code: Option<String>,
    region: Option<String>,
    /// The exemption certificate the sale was exempt under.
    exemption_id: Option<Uuid>,
    /// For a levy per unit: the quantity charged, its unit and the amount
    /// per unit.
    quantity: Option<String>,
    unit: Option<String>,
    unit_amount: Option<String>,
}

#[async_trait]
impl Ledger for TaxLedger {
    fn name(&self) -> &'static str {
        "tax"
    }

    fn label(&self) -> String {
        "Tax".into()
    }

    fn entry_schema(&self) -> serde_json::Value {
        erpcraft_kernel::document::row_schema::<TaxEntryRow>()
    }

    fn entry_tables(&self) -> &'static [&'static str] {
        &["tax_entry"]
    }

    /// Record the opposite of every entry of the original posting, dated
    /// as the reversal, so the tax leaves the period it is reversed in.
    async fn reverse(
        &self,
        conn: &mut PgConnection,
        original: &Posting,
        reversal: &Posting,
    ) -> Result<()> {
        // Each reversing entry gets a time-ordered id, in the order of the
        // original lines, so that it sorts after everything recorded
        // before it.
        let originals: Vec<Uuid> =
            sqlx::query_scalar("SELECT id FROM tax_entry WHERE posting_id = $1 ORDER BY line_no")
                .bind(original.id)
                .fetch_all(&mut *conn)
                .await?;
        let ids: Vec<Uuid> = originals.iter().map(|_| new_id()).collect();
        // The trigger copies code, direction and rate from the original
        // and negates its amounts.
        sqlx::query(
            "INSERT INTO tax_entry (id, company_id, posting_id, line_no, source_line_id,
                tax_code_id, direction, posting_date, rate, base, amount, reverses_id)
             SELECT m.new_id, e.company_id, $2, e.line_no, e.source_line_id,
                e.tax_code_id, e.direction, $3, e.rate, 0, 0, e.id
             FROM unnest($1::uuid[], $4::uuid[]) AS m(old_id, new_id)
             JOIN tax_entry e ON e.id = m.old_id
             ORDER BY e.line_no",
        )
        .bind(&originals)
        .bind(reversal.id)
        .bind(reversal.posting_date)
        .bind(&ids)
        .execute(&mut *conn)
        .await?;
        Ok(())
    }

    /// The tax recorded under the posting, with its code. The code and
    /// name come only with the right to read tax codes.
    async fn entries(
        &self,
        ctx: &mut Ctx<'_>,
        posting: &Posting,
    ) -> Result<Option<Vec<serde_json::Value>>> {
        let actor = ctx.actor;
        if !actor.can("tax_entry:read", posting.company_id) {
            return Ok(None);
        }
        let codes = actor.can_any("tax_code:read")
            && !["code", "name"]
                .iter()
                .any(|field| actor.may_withhold("tax_code:read", field));
        let rows = sqlx::query_scalar(
            "SELECT jsonb_build_object(
                'id', e.id, 'line_no', e.line_no, 'source_line_id', e.source_line_id,
                'tax_code_id', e.tax_code_id,
                'code', CASE WHEN $2 THEN c.code END,
                'name', CASE WHEN $2 THEN c.name END,
                'direction', e.direction, 'rate', e.rate::text,
                'base', e.base::text, 'amount', e.amount::text,
                'country_code', e.country_code, 'region', e.region,
                'exemption_id', e.exemption_id,
                'quantity', e.quantity::text, 'unit', e.unit,
                'unit_amount', e.unit_amount::text)
             FROM tax_entry e JOIN tax_code c ON c.id = e.tax_code_id
             WHERE e.posting_id = $1 ORDER BY e.line_no",
        )
        .bind(posting.id)
        .bind(codes)
        .fetch_all(&mut *ctx.conn)
        .await?;
        Ok(Some(rows))
    }
}

// ------------------------------------------------------------------- report

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct ReportInput {
    /// The company to report on.
    company_id: Uuid,
    /// First posting date to include.
    from: NaiveDate,
    /// Last posting date to include.
    to: NaiveDate,
    /// A row per code and place (the country and region the goods went
    /// to, as the document kept them), as a US state's or a province's
    /// return needs.
    #[serde(default)]
    by_place: bool,
}

#[derive(Serialize, JsonSchema, sqlx::FromRow)]
struct ReportRow {
    tax_code_id: Uuid,
    code: String,
    name: String,
    /// With `by_place`: where the goods went.
    country_code: Option<String>,
    region: Option<String>,
    /// Net sales taxed with this code, and the tax charged on them.
    collected_base: Decimal,
    collected: Decimal,
    /// Net purchases taxed with this code, and the tax vendors charged.
    paid_base: Decimal,
    paid: Decimal,
    /// For a levy per unit: the unit, and the quantities the levy was
    /// collected and paid on (credits and reversals below zero). Null for a
    /// percent code.
    unit: Option<String>,
    collected_quantity: Option<Decimal>,
    paid_quantity: Option<Decimal>,
}

#[derive(Serialize, JsonSchema)]
struct ReportOutput {
    company_id: Uuid,
    from: NaiveDate,
    to: NaiveDate,
    currency: String,
    rows: Vec<ReportRow>,
    total_collected: Decimal,
    total_paid: Decimal,
    /// Collected minus paid. Whether tax paid can be set off against tax
    /// collected depends on the country and the code.
    net: Decimal,
}

struct Report;

#[async_trait]
impl Command for Report {
    type Input = ReportInput;
    type Output = ReportOutput;

    fn spec(&self) -> CommandSpec {
        CommandSpec::query(
            "tax.report",
            "Tax by code for a company over a range of posting dates: the net amount taxed and \
             the tax, separately for tax collected from customers and tax paid to vendors. \
             Reversals count in the period they were posted in. With by_place, a row per code \
             and place the goods went to. For a levy per unit the row also gives the quantities \
             it was charged on, in its unit. This is the raw material for a tax return, not the \
             return of any country.",
        )
        .report("Tax report")
        .permission("tax_entry:read")
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: ReportInput) -> Result<ReportOutput> {
        ctx.require("tax_entry:read", input.company_id)?;
        if input.from > input.to {
            return Err(Error::validation("'from' must not be after 'to'"));
        }
        let currency = company::base_currency(&mut *ctx.conn, input.company_id).await?;
        let place = if input.by_place {
            "e.country_code, e.region"
        } else {
            "NULL::text AS country_code, NULL::text AS region"
        };
        let rows: Vec<ReportRow> = sqlx::query_as(&format!(
            "SELECT c.id AS tax_code_id, c.code, c.name, {place},
                    COALESCE(sum(e.base) FILTER (WHERE e.direction = 'collected'), 0) AS collected_base,
                    COALESCE(sum(e.amount) FILTER (WHERE e.direction = 'collected'), 0) AS collected,
                    COALESCE(sum(e.base) FILTER (WHERE e.direction = 'paid'), 0) AS paid_base,
                    COALESCE(sum(e.amount) FILTER (WHERE e.direction = 'paid'), 0) AS paid,
                    max(e.unit) AS unit,
                    CASE WHEN bool_or(e.quantity IS NOT NULL) THEN COALESCE(
                        sum(e.quantity) FILTER (WHERE e.direction = 'collected'), 0) END
                        AS collected_quantity,
                    CASE WHEN bool_or(e.quantity IS NOT NULL) THEN COALESCE(
                        sum(e.quantity) FILTER (WHERE e.direction = 'paid'), 0) END
                        AS paid_quantity
             FROM tax_entry e JOIN tax_code c ON c.id = e.tax_code_id
             WHERE e.company_id = $1 AND e.posting_date BETWEEN $2 AND $3
             GROUP BY c.id, 4, 5 ORDER BY c.code, 4, 5"
        ))
        .bind(input.company_id)
        .bind(input.from)
        .bind(input.to)
        .fetch_all(&mut *ctx.conn)
        .await?;
        let total_collected: Decimal = rows.iter().map(|r| r.collected).sum();
        let total_paid: Decimal = rows.iter().map(|r| r.paid).sum();
        Ok(ReportOutput {
            company_id: input.company_id,
            from: input.from,
            to: input.to,
            currency,
            rows,
            total_collected,
            total_paid,
            net: total_collected - total_paid,
        })
    }
}
