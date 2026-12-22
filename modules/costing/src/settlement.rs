//! Cost settlement (costing migration 4): the costs a cost object
//! collected over a period, settled into the output it produced in that
//! period at actual cost per unit.
//!
//! A cost object is a dimension value of the general ledger (a job, a
//! batch, a herd, a process). A `cost_settlement` names one, a period, the
//! accounts whose balance on it is its cost (the pool), and the items that
//! are its output, each with a weight (how many units of output one of its
//! units counts as; 0 for a by-product that takes no cost). Posting it:
//!
//! 1. **Cost.** The pool accounts' debit less credit on the cost object
//!    posted up to the period's end, less what earlier settlements of it
//!    took (so a posting dated in a period already settled is settled by
//!    the next one). Settlements and year-end closes (postings whose
//!    command starts with `year_end_close.`) are left out. A pool account
//!    cannot be one a `provisional_cost` or inventory account rule names.
//! 2. **Output.** What the stock ledger received for the cost object of the
//!    output items in the period (receipts less their reversals; goods
//!    merely moved, out of one warehouse and into another by one line, do
//!    not count), weighted; or, with `output_source` statistics, the
//!    quantity of a statistical account on the cost object.
//! 3. **Actual cost per unit.** What the receipts were posted at is their
//!    received value. Of it, what their lines credited to a
//!    `provisional_cost` account is provisional (a collect step's
//!    placeholder); the rest is firm (material a batch consumed, cost
//!    brought in). An output of weight 0 keeps its received value. The
//!    shared cost (cost plus firm value, less what weight-0 output keeps)
//!    over the output gives the actual cost per unit; each item's actual
//!    value less its received value is its difference.
//! 4. **Revaluation.** In `actual` mode, the share of each item's
//!    difference that matches what is still on hand (at most what was
//!    received, newest stock taken to be this period's; on hand at the
//!    period's end and now, less what other cost objects' settlements of
//!    the period already took to be theirs) revalues the item's stock
//!    levels, by their quantity, with value-only stock entries. An item
//!    kept at standard cost is never revalued. In `standard` mode nothing
//!    is.
//! 5. **Variance.** The rest of the cost to settle goes to the variance
//!    account (`variance_account_id`, else the account rule
//!    `cost_settlement_variance`), with the cost object stated.
//!
//! The cost to settle (cost less provisional value) is credited to the
//! settlement account (`settlement_account_id`, else the account rule
//! `cost_settlement`), with the cost object stated, so that after
//! settlement what the cost object collected is cleared. Neither account
//! may be one of the pool's.
//!
//! One posted settlement per cost object and period: a second one whose
//! period overlaps, or one before a period already settled, is refused,
//! and `cost_settlement.run` returns the one already posted for exactly
//! the period. `cost_settlement.reverse` takes
//! it back (refused by the stock ledger if revalued stock has since gone),
//! after which the period can be settled again. Until then, reversing
//! stock moved for the cost object in a settled period (a production
//! batch, a receipt) is refused. `cost_settlement.preview`
//! shows the whole computation without posting anything.

use std::collections::BTreeMap;

use chrono::NaiveDate;
use erpcraft_gl::GlLine;
use erpcraft_kernel::document::{self, Document, DocumentHandler, DocumentView, NewDocument};
use erpcraft_kernel::{
    CollectionMeta, Command, CommandSpec, Ctx, Decimal, DocTypeMeta, Error, FieldMeta, FieldType,
    JsonSchema, PgConnection, Result, StateMeta, async_trait, company, round_money, schemars,
};
use erpcraft_stock::costing::{self, Method};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

pub(crate) const COST_SETTLEMENT: &str = "cost_settlement";
/// The account purpose credited with the cost settled.
pub const SETTLEMENT_ACCOUNT: &str = "cost_settlement";
/// The account purpose of what settlement does not put into stock.
pub const SETTLEMENT_VARIANCE: &str = "cost_settlement_variance";
/// The account purpose a provisional value of output is credited to (the
/// manufacturing module's collect steps, or any receipt's offset).
const PROVISIONAL_COST: &str = "provisional_cost";

// ------------------------------------------------------------- the inputs

#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct PoolInput {
    /// The id of the stored line, when read before.
    #[serde(default)]
    id: Option<Uuid>,
    /// An account whose balance on the cost object is cost to settle.
    #[schemars(extend("x-field-type" = { "kind": "link", "entity": "account", "key": "id" }))]
    account_id: Uuid,
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct OutputInput {
    /// The id of the stored line, when read before.
    #[serde(default)]
    id: Option<Uuid>,
    /// An item the cost object produces.
    #[schemars(extend("x-field-type" = { "kind": "link", "entity": "item", "key": "id" }))]
    item_id: Uuid,
    /// How many units of output one of its stock units counts as (default
    /// 1; 0 for a by-product that takes no cost).
    weight: Option<Decimal>,
}

/// What a settlement is: its document body.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct Settings {
    /// actual (default): revalue the output still on hand, the rest to
    /// variance. standard: the whole difference to variance.
    mode: Option<String>,
    /// receipts (default): the output quantity is what the stock ledger
    /// received for the cost object. statistics: the quantity posted on
    /// statistical_account_id for it.
    output_source: Option<String>,
    /// With output_source statistics: the statistical account holding the
    /// output quantity.
    #[schemars(extend("x-field-type" = { "kind": "link", "entity": "statistical_account", "key": "id" }))]
    statistical_account_id: Option<Uuid>,
    /// Credited with the cost settled; the account rule cost_settlement
    /// when absent.
    #[schemars(extend("x-field-type" = { "kind": "link", "entity": "account", "key": "id" }))]
    settlement_account_id: Option<Uuid>,
    /// Takes what is not revalued; the account rule
    /// cost_settlement_variance when absent.
    #[schemars(extend("x-field-type" = { "kind": "link", "entity": "account", "key": "id" }))]
    variance_account_id: Option<Uuid>,
    /// The accounts whose balance on the cost object is its cost.
    #[serde(default)]
    pool_accounts: Vec<PoolInput>,
    /// The items that are its output.
    #[serde(default)]
    outputs: Vec<OutputInput>,
}

/// A document body: the settings, with the cost object and the period.
struct Body {
    cost_object_id: Option<Uuid>,
    period_from: Option<NaiveDate>,
    period_to: Option<NaiveDate>,
    settings: Settings,
}

impl Body {
    fn parse(body: &Value) -> Result<Body> {
        let mut rest = body.clone();
        let mut take = |key: &str| {
            rest.as_object_mut()
                .and_then(|m| m.remove(key))
                .unwrap_or(Value::Null)
        };
        let (cost_object_id, period_from, period_to) = (
            take("cost_object_id"),
            take("period_from"),
            take("period_to"),
        );
        if rest.is_null() {
            rest = json!({});
        }
        fn field<T: serde::de::DeserializeOwned>(value: Value, name: &str) -> Result<T> {
            serde_json::from_value(value)
                .map_err(|e| Error::validation(e.to_string()).with_field(name))
        }
        Ok(Body {
            cost_object_id: field(cost_object_id, "cost_object_id")?,
            period_from: field(period_from, "period_from")?,
            period_to: field(period_to, "period_to")?,
            settings: erpcraft_kernel::input::parse(rest, "cost settlement body")?,
        })
    }
}

/// A settlement as stored, ready to compute.
#[derive(Debug, Clone)]
struct Spec {
    cost_object_id: Uuid,
    period_from: NaiveDate,
    period_to: NaiveDate,
    mode: String,
    output_source: String,
    statistical_account_id: Option<Uuid>,
    settlement_account_id: Option<Uuid>,
    variance_account_id: Option<Uuid>,
    pool: Vec<Uuid>,
    outputs: Vec<(Uuid, Decimal)>,
}

type HeaderRow = (
    Option<Uuid>,
    Option<NaiveDate>,
    Option<NaiveDate>,
    String,
    String,
    Option<Uuid>,
    Option<Uuid>,
    Option<Uuid>,
    Option<Value>,
);

struct Stored {
    cost_object_id: Option<Uuid>,
    period_from: Option<NaiveDate>,
    period_to: Option<NaiveDate>,
    mode: String,
    output_source: String,
    statistical_account_id: Option<Uuid>,
    settlement_account_id: Option<Uuid>,
    variance_account_id: Option<Uuid>,
    computed: Option<Value>,
    pool: Vec<(Uuid, i32, Uuid)>,
    outputs: Vec<(Uuid, i32, Uuid, Decimal)>,
}

async fn load(conn: &mut PgConnection, document_id: Uuid) -> Result<Option<Stored>> {
    let header: Option<HeaderRow> = sqlx::query_as(
        "SELECT cost_object_id, period_from, period_to, mode, output_source,
                statistical_account_id, settlement_account_id, variance_account_id, computed
         FROM cost_settlement WHERE document_id = $1",
    )
    .bind(document_id)
    .fetch_optional(&mut *conn)
    .await?;
    let Some(h) = header else {
        return Ok(None);
    };
    let pool = sqlx::query_as(
        "SELECT id, line_no, account_id FROM cost_settlement_pool
         WHERE document_id = $1 ORDER BY line_no",
    )
    .bind(document_id)
    .fetch_all(&mut *conn)
    .await?;
    let outputs = sqlx::query_as(
        "SELECT id, line_no, item_id, weight FROM cost_settlement_output
         WHERE document_id = $1 ORDER BY line_no",
    )
    .bind(document_id)
    .fetch_all(&mut *conn)
    .await?;
    Ok(Some(Stored {
        cost_object_id: h.0,
        period_from: h.1,
        period_to: h.2,
        mode: h.3,
        output_source: h.4,
        statistical_account_id: h.5,
        settlement_account_id: h.6,
        variance_account_id: h.7,
        computed: h.8,
        pool,
        outputs,
    }))
}

impl Stored {
    /// The settlement as it must be to compute, or why it cannot be.
    fn spec(&self) -> Result<Spec> {
        let (Some(cost_object_id), Some(period_from), Some(period_to)) =
            (self.cost_object_id, self.period_from, self.period_to)
        else {
            return Err(Error::validation(
                "a cost settlement needs its cost object and period (period_from, period_to)",
            ));
        };
        if self.pool.is_empty() {
            return Err(Error::validation(
                "a cost settlement needs at least one pool account",
            ));
        }
        if self.outputs.is_empty() {
            return Err(Error::validation(
                "a cost settlement needs at least one output item",
            ));
        }
        Ok(Spec {
            cost_object_id,
            period_from,
            period_to,
            mode: self.mode.clone(),
            output_source: self.output_source.clone(),
            statistical_account_id: self.statistical_account_id,
            settlement_account_id: self.settlement_account_id,
            variance_account_id: self.variance_account_id,
            pool: self.pool.iter().map(|p| p.2).collect(),
            outputs: self.outputs.iter().map(|o| (o.2, o.3)).collect(),
        })
    }
}

// ---------------------------------------------------------- the document

pub(crate) struct CostSettlement;

#[async_trait]
impl DocumentHandler for CostSettlement {
    fn meta(&self) -> DocTypeMeta {
        let account = |name: &str, label: &str, help: &str| {
            FieldMeta::new(name, label, FieldType::link("account")).help(help)
        };
        DocTypeMeta {
            name: COST_SETTLEMENT.into(),
            module: String::new(),
            label: "Cost settlement".into(),
            number_prefix: "CS".into(),
            fields: vec![
                erpcraft_gl::cost_object_field()
                    .required()
                    .help("The cost object (a dimension value) whose costs are settled."),
                FieldMeta::new("period_from", "From", FieldType::Date).required(),
                FieldMeta::new("period_to", "To", FieldType::Date)
                    .required()
                    .help("The last day of the period, and the settlement's posting date."),
                FieldMeta::new("mode", "Mode", FieldType::options(&["actual", "standard"])).help(
                    "actual: the output still on hand is revalued to its actual cost, the \
                     rest goes to variance. standard: the whole difference goes to variance.",
                ),
                FieldMeta::new(
                    "output_source",
                    "Output from",
                    FieldType::options(&["receipts", "statistics"]),
                )
                .help(
                    "receipts: the output quantity is what the stock ledger received for the \
                     cost object. statistics: the quantity of a statistical account on it.",
                ),
                FieldMeta::new(
                    "statistical_account_id",
                    "Statistical account",
                    FieldType::link("statistical_account"),
                )
                .help("With output from statistics: the account holding the output quantity."),
                account(
                    "settlement_account_id",
                    "Settlement account",
                    "Credited with the cost settled. Empty: the account rule cost_settlement.",
                ),
                account(
                    "variance_account_id",
                    "Variance account",
                    "Takes what is not revalued. Empty: the account rule \
                     cost_settlement_variance.",
                ),
            ],
            collections: vec![
                CollectionMeta {
                    name: "pool_accounts".into(),
                    label: "Pool accounts".into(),
                    fields: vec![
                        FieldMeta::line_id(),
                        FieldMeta::line_no(),
                        FieldMeta::new("account_id", "Account", FieldType::link("account"))
                            .required()
                            .help("Its balance on the cost object is cost to settle."),
                    ],
                },
                CollectionMeta {
                    name: "outputs".into(),
                    label: "Outputs".into(),
                    fields: vec![
                        FieldMeta::line_id(),
                        FieldMeta::line_no(),
                        FieldMeta::new("item_id", "Item", FieldType::link("item")).required(),
                        FieldMeta::new("weight", "Weight", FieldType::Decimal)
                            .quantity()
                            .help(
                                "How many units of output one of its stock units counts as: \
                                 1 by default, 0 for a by-product that takes no cost.",
                            ),
                    ],
                },
            ],
            states: vec![
                StateMeta::editable("draft", "Draft"),
                StateMeta::locked("posted", "Posted"),
                StateMeta::locked("reversed", "Reversed"),
            ],
            initial_state: "draft".into(),
            transitions: vec![
                ("draft".into(), "posted".into()),
                ("posted".into(), "reversed".into()),
            ],
            summary: vec![
                FieldMeta::new("cost", "Cost", FieldType::Decimal)
                    .money()
                    .readonly()
                    .help("Known once posted: what the cost object collected in the period."),
                FieldMeta::new("unit_cost", "Cost per unit", FieldType::Decimal)
                    .unit_price()
                    .readonly()
                    .help("Known once posted: the actual cost per unit of output."),
                FieldMeta::new("variance", "Variance", FieldType::Decimal)
                    .money()
                    .readonly()
                    .help("Known once posted: what went to the variance account."),
            ],
            ..DocTypeMeta::default()
        }
    }

    async fn save_body(&self, ctx: &mut Ctx<'_>, doc: &Document, body: &Value) -> Result<()> {
        let body = Body::parse(body)?;
        let s = &body.settings;
        let mode = s.mode.clone().unwrap_or_else(|| "actual".into());
        if mode != "actual" && mode != "standard" {
            return Err(Error::validation("mode is actual or standard").with_field("mode"));
        }
        let source = s.output_source.clone().unwrap_or_else(|| "receipts".into());
        match (source.as_str(), s.statistical_account_id) {
            ("receipts", None) | ("statistics", Some(_)) => {}
            ("receipts", Some(_)) => {
                return Err(Error::validation(
                    "a statistical account is only for output from statistics",
                )
                .with_field("statistical_account_id"));
            }
            ("statistics", None) => {
                return Err(Error::validation(
                    "output from statistics needs the statistical account holding it",
                )
                .with_field("statistical_account_id"));
            }
            _ => {
                return Err(Error::validation("output_source is receipts or statistics")
                    .with_field("output_source"));
            }
        }
        if let (Some(from), Some(to)) = (body.period_from, body.period_to)
            && to < from
        {
            return Err(
                Error::validation("the period ends before it starts").with_field("period_to")
            );
        }
        if let Some(refusal) =
            erpcraft_gl::cost_object_refusal(&mut *ctx.conn, doc.company_id, body.cost_object_id)
                .await?
        {
            return Err(Error::validation(refusal).with_field("cost_object_id"));
        }
        let mut accounts: Vec<Uuid> = s.pool_accounts.iter().map(|p| p.account_id).collect();
        accounts.extend(s.settlement_account_id);
        accounts.extend(s.variance_account_id);
        if !company::owns_all(&mut *ctx.conn, "account", &accounts, doc.company_id).await? {
            return Err(Error::validation(
                "the accounts must belong to the document's company",
            ));
        }
        if let Some(stat) = s.statistical_account_id
            && !company::owns_all(
                &mut *ctx.conn,
                "statistical_account",
                &[stat],
                doc.company_id,
            )
            .await?
        {
            return Err(
                Error::validation("the statistical account must be one of the company's")
                    .with_field("statistical_account_id"),
            );
        }
        for (index, pool) in s.pool_accounts.iter().enumerate() {
            if s.pool_accounts[..index]
                .iter()
                .any(|p| p.account_id == pool.account_id)
            {
                return Err(Error::line(
                    "pool_accounts",
                    index + 1,
                    Some("account_id"),
                    "the account is in the pool twice",
                ));
            }
            if Some(pool.account_id) == s.settlement_account_id
                || Some(pool.account_id) == s.variance_account_id
            {
                return Err(Error::line(
                    "pool_accounts",
                    index + 1,
                    Some("account_id"),
                    "the settlement and variance accounts cannot be in the pool",
                ));
            }
        }
        let pool: Vec<Uuid> = s.pool_accounts.iter().map(|p| p.account_id).collect();
        if let Some((account, refusal)) =
            pool_refusal(&mut *ctx.conn, doc.company_id, &pool).await?
        {
            let index = pool.iter().position(|a| *a == account).unwrap_or_default();
            return Err(Error::line(
                "pool_accounts",
                index + 1,
                Some("account_id"),
                refusal,
            ));
        }
        for (index, output) in s.outputs.iter().enumerate() {
            if s.outputs[..index]
                .iter()
                .any(|o| o.item_id == output.item_id)
            {
                return Err(Error::line(
                    "outputs",
                    index + 1,
                    Some("item_id"),
                    "the item is an output twice",
                ));
            }
            if output.weight.is_some_and(|w| w.is_sign_negative()) {
                return Err(Error::line(
                    "outputs",
                    index + 1,
                    Some("weight"),
                    "the weight cannot be negative",
                ));
            }
        }

        sqlx::query(
            "INSERT INTO cost_settlement (document_id, company_id, cost_object_id, period_from,
                period_to, mode, output_source, statistical_account_id, settlement_account_id,
                variance_account_id)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)
             ON CONFLICT (document_id) DO UPDATE SET
                cost_object_id = EXCLUDED.cost_object_id, period_from = EXCLUDED.period_from,
                period_to = EXCLUDED.period_to, mode = EXCLUDED.mode,
                output_source = EXCLUDED.output_source,
                statistical_account_id = EXCLUDED.statistical_account_id,
                settlement_account_id = EXCLUDED.settlement_account_id,
                variance_account_id = EXCLUDED.variance_account_id",
        )
        .bind(doc.id)
        .bind(doc.company_id)
        .bind(body.cost_object_id)
        .bind(body.period_from)
        .bind(body.period_to)
        .bind(&mode)
        .bind(&source)
        .bind(s.statistical_account_id)
        .bind(s.settlement_account_id)
        .bind(s.variance_account_id)
        .execute(&mut *ctx.conn)
        .await?;

        let pool_ids = document::line_ids(
            &mut *ctx.conn,
            "cost_settlement_pool",
            doc.id,
            s.pool_accounts.iter().map(|p| p.id),
        )
        .await?;
        sqlx::query("DELETE FROM cost_settlement_pool WHERE document_id = $1")
            .bind(doc.id)
            .execute(&mut *ctx.conn)
            .await?;
        sqlx::query(
            "INSERT INTO cost_settlement_pool (id, document_id, line_no, account_id)
             SELECT r.id, $1, r.line_no, r.account_id
             FROM unnest($2::uuid[], $3::int4[], $4::uuid[]) AS r (id, line_no, account_id)",
        )
        .bind(doc.id)
        .bind(&pool_ids)
        .bind((1..=pool_ids.len() as i32).collect::<Vec<_>>())
        .bind(
            s.pool_accounts
                .iter()
                .map(|p| p.account_id)
                .collect::<Vec<_>>(),
        )
        .execute(&mut *ctx.conn)
        .await?;

        let output_ids = document::line_ids(
            &mut *ctx.conn,
            "cost_settlement_output",
            doc.id,
            s.outputs.iter().map(|o| o.id),
        )
        .await?;
        sqlx::query("DELETE FROM cost_settlement_output WHERE document_id = $1")
            .bind(doc.id)
            .execute(&mut *ctx.conn)
            .await?;
        sqlx::query(
            "INSERT INTO cost_settlement_output (id, document_id, line_no, item_id, weight)
             SELECT r.id, $1, r.line_no, r.item_id, r.weight
             FROM unnest($2::uuid[], $3::int4[], $4::uuid[], $5::numeric[])
                AS r (id, line_no, item_id, weight)",
        )
        .bind(doc.id)
        .bind(&output_ids)
        .bind((1..=output_ids.len() as i32).collect::<Vec<_>>())
        .bind(s.outputs.iter().map(|o| o.item_id).collect::<Vec<_>>())
        .bind(
            s.outputs
                .iter()
                .map(|o| o.weight.unwrap_or(Decimal::ONE))
                .collect::<Vec<_>>(),
        )
        .execute(&mut *ctx.conn)
        .await?;
        Ok(())
    }

    async fn summary(&self, conn: &mut PgConnection, doc: &Document) -> Result<Value> {
        let computed = load(conn, doc.id).await?.and_then(|s| s.computed);
        Ok(match computed {
            Some(c) => json!({
                "cost": c["cost"], "unit_cost": c["unit_cost"], "variance": c["variance"],
            }),
            None => json!({ "cost": null, "unit_cost": null, "variance": null }),
        })
    }

    async fn load_body(&self, conn: &mut PgConnection, doc: &Document) -> Result<Value> {
        let Some(s) = load(conn, doc.id).await? else {
            return Ok(json!({ "pool_accounts": [], "outputs": [] }));
        };
        Ok(json!({
            "cost_object_id": s.cost_object_id,
            "period_from": s.period_from,
            "period_to": s.period_to,
            "mode": s.mode,
            "output_source": s.output_source,
            "statistical_account_id": s.statistical_account_id,
            "settlement_account_id": s.settlement_account_id,
            "variance_account_id": s.variance_account_id,
            "pool_accounts": s.pool.iter().map(|(id, line_no, account_id)| json!({
                "id": id, "line_no": line_no, "account_id": account_id,
            })).collect::<Vec<_>>(),
            "outputs": s.outputs.iter().map(|(id, line_no, item_id, weight)| json!({
                "id": id, "line_no": line_no, "item_id": item_id, "weight": weight,
            })).collect::<Vec<_>>(),
        }))
    }
}

// ----------------------------------------------------------- computation

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, sqlx::FromRow)]
pub(crate) struct PoolRow {
    account_id: Uuid,
    code: String,
    /// Debit less credit on the cost object up to the period's end, less
    /// what earlier settlements of it took.
    amount: Decimal,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub(crate) struct OutputRow {
    item_id: Uuid,
    item_code: String,
    weight: Decimal,
    /// What the stock ledger received for the cost object in the period,
    /// in the item's stock unit.
    received_qty: Decimal,
    /// What those receipts were posted at.
    received_value: Decimal,
    /// Of that, what their lines credited to a provisional_cost account:
    /// a value only to be settled. The rest (material and other cost
    /// brought in) is firm and shares the cost.
    provisional_value: Decimal,
    /// What they are worth at the actual cost per unit; with weight 0,
    /// what they were received at.
    actual_value: Decimal,
    /// Actual less received value.
    difference: Decimal,
    /// What was on hand of the item in the company at the period's end
    /// (at most what is on hand now).
    on_hand_qty: Decimal,
    /// Of it, what other cost objects' settlements have not already taken
    /// to be theirs.
    available_qty: Decimal,
    /// Of what was received, what is taken to be still on hand: at most
    /// what is available.
    kept_qty: Decimal,
    /// Whether the item is kept at standard cost (never revalued).
    at_standard: bool,
    /// What its stock is revalued by.
    revalued: Decimal,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub(crate) struct LevelRow {
    item_id: Uuid,
    warehouse_id: Uuid,
    qty: Decimal,
    value: Decimal,
    revalued: Decimal,
}

/// The whole computation of a settlement.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub(crate) struct Computation {
    cost_object_id: Uuid,
    period_from: NaiveDate,
    period_to: NaiveDate,
    mode: String,
    output_source: String,
    currency: String,
    /// Each pool account's balance on the cost object.
    pool: Vec<PoolRow>,
    /// What the cost object collected: the pool's total.
    cost: Decimal,
    /// The output: the weighted quantity received, or the statistical
    /// quantity.
    output_qty: Decimal,
    /// Cost per unit of output.
    unit_cost: Decimal,
    /// What the output's receipts were posted at in all.
    received_value: Decimal,
    /// Of that, what was credited to a provisional_cost account.
    provisional_value: Decimal,
    /// The rest of it: cost the output brought in (such as material).
    firm_value: Decimal,
    /// What the output of weight above 0 shares: the cost and the firm
    /// value, less what the output of weight 0 keeps.
    shared_cost: Decimal,
    /// Cost less provisional value: credited to the settlement account.
    to_settle: Decimal,
    outputs: Vec<OutputRow>,
    /// The stock levels revalued.
    levels: Vec<LevelRow>,
    /// What went into stock.
    revalued: Decimal,
    /// What went to the variance account.
    variance: Decimal,
    settlement_account_id: Option<Uuid>,
    variance_account_id: Option<Uuid>,
}

async fn compute(conn: &mut PgConnection, company_id: Uuid, spec: &Spec) -> Result<Computation> {
    let currency = company::base_currency(&mut *conn, company_id).await?;
    let decimals = company::currency_decimals(&mut *conn, company_id).await?;
    let (from, to) = (spec.period_from, spec.period_to);
    // Cumulative up to the period's end, so that a posting dated in a
    // period already settled is settled now, less what earlier settlements
    // of the cost object took off each account. Settlements and year-end
    // closes (recognized by their command, see the accounting module's
    // year_end) are not cost.
    let pool: Vec<PoolRow> = sqlx::query_as(
        "SELECT a.id AS account_id, a.code,
                COALESCE((
                    SELECT sum(g.debit - g.credit)
                    FROM gl_entry g
                    JOIN dimension_set_value sv ON sv.set_id = g.dimension_set_id
                    JOIN posting p ON p.id = g.posting_id
                    JOIN document d ON d.id = p.document_id
                    WHERE sv.value_id = $1 AND g.account_id = a.id AND g.company_id = $2
                      AND g.posting_date <= $4 AND d.doc_type <> $6
                      AND p.command NOT LIKE 'year\\_end\\_close.%'
                ), 0)
                - COALESCE((
                    SELECT sum((x ->> 'amount')::numeric)
                    FROM cost_settlement s
                    JOIN document d ON d.id = s.document_id
                    CROSS JOIN LATERAL jsonb_array_elements(s.computed -> 'pool') x
                    WHERE s.cost_object_id = $1 AND s.company_id = $2 AND d.status = 'posted'
                      AND s.period_to < $3 AND x ->> 'account_id' = a.id::text
                ), 0) AS amount
         FROM account a WHERE a.id = ANY ($5) AND a.company_id = $2
         ORDER BY a.code",
    )
    .bind(spec.cost_object_id)
    .bind(company_id)
    .bind(from)
    .bind(to)
    .bind(&spec.pool)
    .bind(COST_SETTLEMENT)
    .fetch_all(&mut *conn)
    .await?;
    let cost: Decimal = pool.iter().map(|p| p.amount).sum();

    // Receipts for the cost object, less their reversals; goods moved by
    // one line (out of one warehouse, into another) are not output. Of
    // what they were received at, the provisional part is what their
    // lines credited to a provisional_cost account; the rest (material
    // and other cost brought in, such as a batch's components) is firm.
    let items: Vec<Uuid> = spec.outputs.iter().map(|o| o.0).collect();
    let received: Vec<(Uuid, Decimal, Decimal, Decimal)> = sqlx::query_as(
        "WITH counted AS (
             SELECT e.item_id, e.posting_id, e.source_line_id, e.qty,
                    e.value + e.variance + e.std_variance AS value
             FROM stock_entry e
             JOIN posting p ON p.id = e.posting_id
             JOIN document d ON d.id = p.document_id
             WHERE e.company_id = $1 AND e.cost_object_id = $2 AND e.item_id = ANY ($3)
               AND e.posting_date BETWEEN $4 AND $5 AND d.doc_type <> $6
               AND ((e.reverses_id IS NULL AND e.qty > 0)
                    OR (e.reverses_id IS NOT NULL AND e.qty < 0))
               AND NOT EXISTS (
                   SELECT 1 FROM stock_entry o
                   WHERE o.posting_id = e.posting_id AND o.item_id = e.item_id
                     AND o.source_line_id IS NOT DISTINCT FROM e.source_line_id
                     AND sign(o.qty) = -sign(e.qty))
         ),
         provisional AS (
             SELECT k.item_id, sum(g.credit - g.debit) AS value
             FROM (SELECT DISTINCT item_id, posting_id, source_line_id FROM counted
                   WHERE source_line_id IS NOT NULL) k
             JOIN gl_entry g ON g.posting_id = k.posting_id
                            AND g.source_line_id = k.source_line_id
             WHERE g.account_id IN (SELECT account_id FROM account_rule
                                    WHERE company_id = $1 AND purpose = $7)
             GROUP BY k.item_id
         )
         SELECT c.item_id, sum(c.qty), sum(c.value),
                COALESCE((SELECT v.value FROM provisional v WHERE v.item_id = c.item_id), 0)
         FROM counted c GROUP BY c.item_id",
    )
    .bind(company_id)
    .bind(spec.cost_object_id)
    .bind(&items)
    .bind(from)
    .bind(to)
    .bind(COST_SETTLEMENT)
    .bind(PROVISIONAL_COST)
    .fetch_all(&mut *conn)
    .await?;

    let mut outputs = vec![];
    for (item_id, weight) in &spec.outputs {
        let (received_qty, received_value, provisional_value) = received
            .iter()
            .find(|r| r.0 == *item_id)
            .map(|r| (r.1, r.2, r.3))
            .unwrap_or_default();
        let item_code: String = sqlx::query_scalar("SELECT code FROM item WHERE id = $1")
            .bind(item_id)
            .fetch_one(&mut *conn)
            .await?;
        let at_standard =
            costing::method(&mut *conn, company_id, *item_id).await? == Method::Standard;
        // On hand at the period's end, and now: the stock revalued is
        // today's, so neither may be exceeded.
        let (at_end, now): (Decimal, Decimal) = sqlx::query_as(
            "SELECT COALESCE((SELECT sum(qty) FROM stock_entry
                              WHERE company_id = $1 AND item_id = $2 AND posting_date <= $3), 0),
                    COALESCE((SELECT sum(qty) FROM stock_level
                              WHERE company_id = $1 AND item_id = $2 AND qty > 0), 0)",
        )
        .bind(company_id)
        .bind(item_id)
        .bind(to)
        .fetch_one(&mut *conn)
        .await?;
        // What other cost objects' posted settlements already took to be
        // theirs of that stock: those of an overlapping period (one run
        // settles them one after another) out of what was on hand at the
        // period's end; those of this period or later out of what is on
        // hand now.
        let (overlapping, since): (Decimal, Decimal) = sqlx::query_as(
            "SELECT COALESCE(sum(k.kept) FILTER (WHERE s.period_from <= $5), 0),
                    COALESCE(sum(k.kept), 0)
             FROM cost_settlement s
             JOIN document d ON d.id = s.document_id
             CROSS JOIN LATERAL (
                 SELECT (o ->> 'kept_qty')::numeric AS kept
                 FROM jsonb_array_elements(s.computed -> 'outputs') o
                 WHERE o ->> 'item_id' = $3::text) k
             WHERE s.company_id = $1 AND s.cost_object_id <> $2 AND d.status = 'posted'
               AND s.period_to >= $4",
        )
        .bind(company_id)
        .bind(spec.cost_object_id)
        .bind(item_id)
        .bind(from)
        .bind(to)
        .fetch_one(&mut *conn)
        .await?;
        let available_qty = (at_end - overlapping).min(now - since).max(Decimal::ZERO);
        outputs.push(OutputRow {
            item_id: *item_id,
            item_code,
            weight: *weight,
            received_qty,
            received_value,
            provisional_value,
            actual_value: Decimal::ZERO,
            difference: Decimal::ZERO,
            on_hand_qty: at_end.min(now).max(Decimal::ZERO),
            available_qty,
            kept_qty: Decimal::ZERO,
            at_standard,
            revalued: Decimal::ZERO,
        });
    }

    let output_qty: Decimal = match spec.output_source.as_str() {
        "statistics" => {
            let account = spec
                .statistical_account_id
                .ok_or_else(|| Error::internal("output from statistics without its account"))?;
            sqlx::query_scalar(
                "SELECT COALESCE(sum(s.qty), 0)
                 FROM statistical_entry s
                 JOIN dimension_set_value sv ON sv.set_id = s.dimension_set_id
                 WHERE sv.value_id = $1 AND s.company_id = $2 AND s.statistical_account_id = $3
                   AND s.posting_date BETWEEN $4 AND $5",
            )
            .bind(spec.cost_object_id)
            .bind(company_id)
            .bind(account)
            .bind(from)
            .bind(to)
            .fetch_one(&mut *conn)
            .await?
        }
        _ => outputs.iter().map(|o| o.received_qty * o.weight).sum(),
    };
    if output_qty <= Decimal::ZERO {
        return Err(Error::validation(
            "the cost object has no output in the period to settle its cost into",
        ));
    }
    let received_value: Decimal = outputs.iter().map(|o| o.received_value).sum();
    let provisional_value: Decimal = outputs.iter().map(|o| o.provisional_value).sum();
    let firm_value = received_value - provisional_value;
    // An output of weight 0 keeps what it was received at; the rest share
    // the cost with what the output brought in.
    let kept_by_weightless: Decimal = outputs
        .iter()
        .filter(|o| o.weight.is_zero())
        .map(|o| o.received_value)
        .sum();
    let shared_cost = cost + firm_value - kept_by_weightless;
    let unit_cost: Decimal = (shared_cost / output_qty).round_dp(6);
    let to_settle = cost - provisional_value;

    let mut levels = vec![];
    for output in &mut outputs {
        output.actual_value = if output.weight.is_zero() {
            output.received_value
        } else if spec.output_source == "receipts" {
            // Exactly the shared cost, shared by weighted quantity.
            round_money(
                shared_cost * output.received_qty * output.weight / output_qty,
                decimals,
            )
        } else {
            round_money(unit_cost * output.weight * output.received_qty, decimals)
        };
        output.difference = output.actual_value - output.received_value;
        if output.received_qty <= Decimal::ZERO {
            continue;
        }
        output.kept_qty = output.available_qty.min(output.received_qty);
        if spec.mode != "actual" || output.at_standard || output.kept_qty.is_zero() {
            continue;
        }
        let share = round_money(
            output.difference * output.kept_qty / output.received_qty,
            decimals,
        );
        if share.is_zero() {
            continue;
        }
        // Over the item's levels by their quantity; the last takes what
        // rounding leaves. None is taken below nothing.
        let on_hand: Vec<(Uuid, Decimal, Decimal)> = sqlx::query_as(
            "SELECT l.warehouse_id, l.qty, l.value FROM stock_level l
             JOIN warehouse w ON w.id = l.warehouse_id
             WHERE l.company_id = $1 AND l.item_id = $2 AND l.qty > 0
             ORDER BY w.code",
        )
        .bind(company_id)
        .bind(output.item_id)
        .fetch_all(&mut *conn)
        .await?;
        let total: Decimal = on_hand.iter().map(|l| l.1).sum();
        let mut left = share;
        for (index, (warehouse_id, qty, value)) in on_hand.iter().enumerate() {
            let mut part = if index + 1 == on_hand.len() {
                left
            } else {
                round_money(share * qty / total, decimals)
            };
            if part < -*value {
                part = -*value;
            }
            left -= part;
            if part.is_zero() {
                continue;
            }
            output.revalued += part;
            levels.push(LevelRow {
                item_id: output.item_id,
                warehouse_id: *warehouse_id,
                qty: *qty,
                value: *value,
                revalued: part,
            });
        }
    }
    let revalued: Decimal = outputs.iter().map(|o| o.revalued).sum();
    Ok(Computation {
        cost_object_id: spec.cost_object_id,
        period_from: from,
        period_to: to,
        mode: spec.mode.clone(),
        output_source: spec.output_source.clone(),
        currency,
        pool,
        cost,
        output_qty,
        unit_cost,
        received_value,
        provisional_value,
        firm_value,
        shared_cost,
        to_settle,
        outputs,
        levels,
        revalued,
        variance: to_settle - revalued,
        settlement_account_id: spec.settlement_account_id,
        variance_account_id: spec.variance_account_id,
    })
}

/// The settlement and variance accounts: the document's, else the
/// account rules for the cost object.
async fn accounts(conn: &mut PgConnection, company_id: Uuid, spec: &Spec) -> Result<(Uuid, Uuid)> {
    let about = [("dimension_value", spec.cost_object_id)];
    let settlement = match spec.settlement_account_id {
        Some(a) => a,
        None => {
            erpcraft_gl::account_for(&mut *conn, company_id, SETTLEMENT_ACCOUNT, &about).await?
        }
    };
    let variance = match spec.variance_account_id {
        Some(a) => a,
        None => {
            erpcraft_gl::account_for(&mut *conn, company_id, SETTLEMENT_VARIANCE, &about).await?
        }
    };
    if spec.pool.contains(&settlement) || spec.pool.contains(&variance) {
        return Err(Error::validation(
            "the settlement and variance accounts cannot be in the pool",
        ));
    }
    if let Some((_, refusal)) = pool_refusal(&mut *conn, company_id, &spec.pool).await? {
        return Err(Error::validation(refusal));
    }
    Ok((settlement, variance))
}

/// A pool account that cannot be one, and why: an account a
/// provisional_cost rule names (it holds the output's provisional value,
/// which settlement takes off on its own) or one that carries stock (an
/// inventory rule's), whose balance is goods, not cost.
async fn pool_refusal(
    conn: &mut PgConnection,
    company_id: Uuid,
    pool: &[Uuid],
) -> Result<Option<(Uuid, String)>> {
    let hit: Option<(Uuid, String)> = sqlx::query_as(
        "SELECT account_id, purpose FROM account_rule
         WHERE company_id = $1 AND account_id = ANY ($2)
           AND purpose IN ($3, 'inventory', 'inventory_in_transit')
         ORDER BY purpose = $3 DESC LIMIT 1",
    )
    .bind(company_id)
    .bind(pool)
    .bind(PROVISIONAL_COST)
    .fetch_optional(&mut *conn)
    .await?;
    Ok(hit.map(|(account, purpose)| {
        let why = if purpose == PROVISIONAL_COST {
            "the account holds provisional value of output (the account rule \
             provisional_cost names it), which settlement takes off by itself: it cannot be \
             in the pool"
        } else {
            "the account carries stock (an inventory account rule names it): its balance is \
             goods, not cost, and it cannot be in the pool"
        };
        (account, why.to_owned())
    }))
}

/// Refuse when another posted settlement of the cost object overlaps the
/// period. Settlements of one cost object run one at a time.
async fn check_overlap(conn: &mut PgConnection, doc: &Document, spec: &Spec) -> Result<()> {
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(format!("cost_settlement:{}", spec.cost_object_id))
        .execute(&mut *conn)
        .await?;
    let other: Option<Option<String>> = sqlx::query_scalar(
        "SELECT d.number FROM cost_settlement s JOIN document d ON d.id = s.document_id
         WHERE s.cost_object_id = $1 AND d.status = 'posted' AND d.id <> $2
           AND s.period_from <= $4 AND s.period_to >= $3
         LIMIT 1",
    )
    .bind(spec.cost_object_id)
    .bind(doc.id)
    .bind(spec.period_from)
    .bind(spec.period_to)
    .fetch_optional(&mut *conn)
    .await?;
    if let Some(number) = other {
        return Err(Error::conflict(format!(
            "the cost object is already settled for a period overlapping this one ({}): \
             reverse that settlement first",
            number.unwrap_or_default()
        )));
    }
    // A settlement takes everything posted up to its period's end that
    // earlier ones did not: a later period settled already took this
    // one's cost.
    let later: Option<Option<String>> = sqlx::query_scalar(
        "SELECT d.number FROM cost_settlement s JOIN document d ON d.id = s.document_id
         WHERE s.cost_object_id = $1 AND d.status = 'posted' AND d.id <> $2
           AND s.period_from > $3
         LIMIT 1",
    )
    .bind(spec.cost_object_id)
    .bind(doc.id)
    .bind(spec.period_to)
    .fetch_optional(&mut *conn)
    .await?;
    if let Some(number) = later {
        return Err(Error::conflict(format!(
            "the cost object is already settled for a later period ({}): settle periods in \
             order, or reverse that settlement first",
            number.unwrap_or_default()
        )));
    }
    Ok(())
}

/// Compute and post a draft settlement.
async fn post_settlement(ctx: &mut Ctx<'_>, mut doc: Document) -> Result<DocumentView> {
    let stored = load(&mut *ctx.conn, doc.id)
        .await?
        .ok_or_else(|| Error::validation("the cost settlement has no body"))?;
    let spec = stored.spec()?;
    check_overlap(&mut *ctx.conn, &doc, &spec).await?;
    // The output items' levels, so that nothing moves between reading
    // them and revaluing.
    let items: Vec<Uuid> = spec.outputs.iter().map(|o| o.0).collect();
    let pairs: Vec<(Uuid, Uuid)> = sqlx::query_as(
        "SELECT item_id, warehouse_id FROM stock_level WHERE company_id = $1 AND item_id = ANY ($2)",
    )
    .bind(doc.company_id)
    .bind(&items)
    .fetch_all(&mut *ctx.conn)
    .await?;
    erpcraft_stock::lock_levels(&mut *ctx.conn, doc.company_id, pairs).await?;
    let (settlement, variance) = accounts(&mut *ctx.conn, doc.company_id, &spec).await?;
    let mut computed = compute(&mut *ctx.conn, doc.company_id, &spec).await?;
    computed.settlement_account_id = Some(settlement);
    computed.variance_account_id = Some(variance);
    sqlx::query("UPDATE cost_settlement SET computed = $2 WHERE document_id = $1")
        .bind(doc.id)
        .bind(serde_json::to_value(&computed).map_err(|e| Error::internal(e.to_string()))?)
        .execute(&mut *ctx.conn)
        .await?;

    if !computed.to_settle.is_zero() || !computed.revalued.is_zero() {
        let memo = doc.memo.clone().or_else(|| {
            Some(format!(
                "Cost settlement {} to {}",
                spec.period_from, spec.period_to
            ))
        });
        let posting = document::create_posting(ctx, &doc, spec.period_to, memo).await?;
        let stated = erpcraft_gl::Dimensions::Stated(vec![spec.cost_object_id]);
        let mut gl = vec![];
        let side = |account_id: Uuid, amount: Decimal| GlLine {
            account_id,
            debit: amount.max(Decimal::ZERO),
            credit: (-amount).max(Decimal::ZERO),
            ..GlLine::default()
        };
        if !computed.to_settle.is_zero() {
            gl.push(GlLine {
                dimensions: stated.clone(),
                ..side(settlement, -computed.to_settle)
            });
        }
        if !computed.variance.is_zero() {
            gl.push(GlLine {
                dimensions: stated.clone(),
                ..side(variance, computed.variance)
            });
        }
        if !computed.levels.is_empty() {
            let adjustments: Vec<erpcraft_stock::Adjustment> = computed
                .levels
                .iter()
                .map(|l| erpcraft_stock::Adjustment {
                    item_id: l.item_id,
                    warehouse_id: l.warehouse_id,
                    value: l.revalued,
                    source_line_id: None,
                })
                .collect();
            erpcraft_stock::adjust(&mut *ctx.conn, &posting, &adjustments).await?;
            let places = erpcraft_stock::locations(
                &mut *ctx.conn,
                computed.levels.iter().map(|l| l.warehouse_id),
            )
            .await?;
            for level in &computed.levels {
                let transit: bool = sqlx::query_scalar(
                    "SELECT COALESCE(bool_or(transit), false) FROM warehouse WHERE id = $1",
                )
                .bind(level.warehouse_id)
                .fetch_one(&mut *ctx.conn)
                .await?;
                let inventory = erpcraft_gl::account_for(
                    &mut *ctx.conn,
                    doc.company_id,
                    if transit {
                        "inventory_in_transit"
                    } else {
                        "inventory"
                    },
                    &[("item", level.item_id), ("warehouse", level.warehouse_id)],
                )
                .await?;
                gl.push(
                    side(inventory, level.revalued)
                        .about(&places.scopes(level.warehouse_id, Some(level.item_id))),
                );
            }
        }
        erpcraft_gl::post(ctx, &posting, &gl).await?;
    }
    document::transition(ctx, &mut doc, "posted").await?;
    document::view(ctx, doc).await
}

// -------------------------------------------------------------- commands

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct IdInput {
    /// Cost settlement id.
    id: Uuid,
}

pub(crate) struct Post;

#[async_trait]
impl Command for Post {
    type Input = IdInput;
    type Output = DocumentView;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "cost_settlement.post",
            "Post a draft cost settlement on its last day: the cost object's cost (the pool \
             accounts' balance on it up to the period's end, less what earlier settlements \
             took; year-end closes left out) plus the firm value its output was received at \
             (material and the like, not what was credited to provisional_cost), over its \
             output (what the stock ledger received for it of the output items, weighted, or a \
             statistical quantity) gives the actual cost per unit; output of weight 0 keeps \
             its value. The cost less the provisional value is credited to the settlement \
             account; in actual mode the part of it that matches the output still on hand \
             (less what other settlements of the period took) revalues that stock, and the \
             rest goes to the variance account, both with the cost object stated. Refused when \
             another posted settlement of the cost object overlaps the period or is of a later \
             one. Posting one already posted returns it unchanged.",
        )
        .from_states(&["draft"])
        .permission("cost_settlement:post")
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: IdInput) -> Result<DocumentView> {
        let doc = document::lock(ctx, COST_SETTLEMENT, input.id, "post").await?;
        if doc.status == "posted" {
            ctx.no_change();
            return document::view(ctx, doc).await;
        }
        if doc.status != "draft" {
            return Err(Error::state(format!(
                "a {} cost settlement cannot be posted",
                doc.status
            )));
        }
        post_settlement(ctx, doc).await
    }
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct ReverseInput {
    /// Cost settlement id.
    id: Uuid,
    /// Accounting date of the reversal. Defaults to the settlement's.
    posting_date: Option<NaiveDate>,
}

pub(crate) struct Reverse;

#[async_trait]
impl Command for Reverse {
    type Input = ReverseInput;
    type Output = DocumentView;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "cost_settlement.reverse",
            "Take back a posted cost settlement by a posting that undoes it in both ledgers. \
             Refused by the stock ledger if stock it revalued has since gone. The period can \
             then be settled again.",
        )
        .from_states(&["posted"])
        .permission("cost_settlement:reverse")
        .destructive()
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: ReverseInput) -> Result<DocumentView> {
        let mut doc = document::lock(ctx, COST_SETTLEMENT, input.id, "reverse").await?;
        if doc.status == "reversed" {
            ctx.no_change();
            return document::view(ctx, doc).await;
        }
        if doc.status != "posted" {
            return Err(Error::state(format!(
                "a {} cost settlement cannot be reversed",
                doc.status
            )));
        }
        // A settlement with nothing to settle posted nothing.
        let original = document::postings_for(&mut *ctx.conn, doc.id)
            .await?
            .into_iter()
            .find(|p| p.reverses_id.is_none());
        if let Some(original) = original {
            let memo = doc.number.as_ref().map(|n| format!("Reversal of {n}"));
            document::reverse_posting(ctx, original.id, input.posting_date, memo).await?;
        }
        document::transition(ctx, &mut doc, "reversed").await?;
        document::view(ctx, doc).await
    }
}

pub(crate) struct Preview;

#[async_trait]
impl Command for Preview {
    type Input = IdInput;
    type Output = Computation;

    fn spec(&self) -> CommandSpec {
        CommandSpec::query(
            "cost_settlement.preview",
            "The computation of a cost settlement: each pool account's balance on the cost \
             object, the cost, the output quantity and cost per unit, each output item's \
             receipts with their provisional and actual value, what is still on hand and \
             what its stock would be revalued by (level by level), and the variance. For a \
             draft, as posting it now would compute it, posting nothing; for a posted or \
             reversed settlement, as it was posted.",
        )
        .permission("cost_settlement:read")
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: IdInput) -> Result<Computation> {
        let doc = document::header(ctx, COST_SETTLEMENT, input.id).await?;
        let stored = load(&mut *ctx.conn, doc.id)
            .await?
            .ok_or_else(|| Error::validation("the cost settlement has no body"))?;
        if doc.status != "draft"
            && let Some(computed) = stored.computed.clone()
        {
            return serde_json::from_value(computed).map_err(|e| Error::internal(e.to_string()));
        }
        let spec = stored.spec()?;
        let mut computed = compute(&mut *ctx.conn, doc.company_id, &spec).await?;
        // The accounts it would post to, where the rules give them.
        if let Ok((settlement, variance)) = accounts(&mut *ctx.conn, doc.company_id, &spec).await {
            computed.settlement_account_id = Some(settlement);
            computed.variance_account_id = Some(variance);
        }
        Ok(computed)
    }
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct RunInput {
    /// The company.
    company_id: Uuid,
    /// The cost objects to settle (dimension values of the company).
    cost_object_ids: Vec<Uuid>,
    /// First day of the period.
    period_from: NaiveDate,
    /// Last day of the period: the settlements' date.
    period_to: NaiveDate,
    /// Post the settlements (default true). False: leave them as drafts to
    /// preview and post one by one.
    post: Option<bool>,
    /// The settings every settlement of the run gets: pool accounts,
    /// outputs, mode, output source and accounts, as in a cost settlement's
    /// body.
    settings: Settings,
}

#[derive(Serialize, JsonSchema)]
pub(crate) struct RunRow {
    cost_object_id: Uuid,
    /// The settlement of the cost object for the period.
    id: Uuid,
    number: Option<String>,
    status: String,
    /// created: made by this run; existing: there already (posted or a
    /// draft), returned as it is or posted.
    outcome: &'static str,
}

#[derive(Serialize, JsonSchema)]
pub(crate) struct RunOutput {
    settlements: Vec<RunRow>,
}

pub(crate) struct Run;

#[async_trait]
impl Command for Run {
    type Input = RunInput;
    type Output = RunOutput;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "cost_settlement.run",
            "Settle several cost objects for one period with the same settings (pool accounts, \
             outputs, mode, accounts), one cost settlement each, posted unless post is false. \
             Safe to repeat: a cost object already settled for exactly this period keeps its \
             settlement, which is returned (existing); a draft for the period is used (and \
             posted) rather than a second made. All or nothing.",
        )
        .permission("cost_settlement:create")
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: RunInput) -> Result<RunOutput> {
        ctx.require("cost_settlement:create", input.company_id)?;
        if input.cost_object_ids.is_empty() {
            return Err(
                Error::validation("name at least one cost object").with_field("cost_object_ids")
            );
        }
        let post = input.post.unwrap_or(true);
        let mut settlements = vec![];
        let mut seen = BTreeMap::new();
        for cost_object in &input.cost_object_ids {
            if seen.insert(*cost_object, ()).is_some() {
                continue;
            }
            sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
                .bind(format!("cost_settlement:{cost_object}"))
                .execute(&mut *ctx.conn)
                .await?;
            let existing: Option<(Uuid, String)> = sqlx::query_as(
                "SELECT d.id, d.status FROM cost_settlement s JOIN document d ON d.id = s.document_id
                 WHERE s.company_id = $1 AND s.cost_object_id = $2 AND s.period_from = $3
                   AND s.period_to = $4 AND d.status IN ('posted', 'draft')
                 ORDER BY d.status = 'posted' DESC, d.created_at LIMIT 1",
            )
            .bind(input.company_id)
            .bind(cost_object)
            .bind(input.period_from)
            .bind(input.period_to)
            .fetch_optional(&mut *ctx.conn)
            .await?;
            let (view, outcome) = match existing {
                Some((id, status)) => {
                    let doc = if post && status == "draft" {
                        let doc = document::lock(ctx, COST_SETTLEMENT, id, "post").await?;
                        post_settlement(ctx, doc).await?.header
                    } else {
                        document::header(ctx, COST_SETTLEMENT, id).await?
                    };
                    (doc, "existing")
                }
                None => {
                    let mut body = serde_json::to_value(SettingsOut::from(&input.settings))
                        .unwrap_or_default();
                    body["cost_object_id"] = json!(cost_object);
                    body["period_from"] = json!(input.period_from);
                    body["period_to"] = json!(input.period_to);
                    let created = document::create(
                        ctx,
                        NewDocument {
                            doc_type: COST_SETTLEMENT.into(),
                            company_id: input.company_id,
                            doc_date: input.period_to,
                            memo: None,
                            body,
                        },
                    )
                    .await?;
                    let doc = if post {
                        let doc =
                            document::lock(ctx, COST_SETTLEMENT, created.header.id, "post").await?;
                        post_settlement(ctx, doc).await?.header
                    } else {
                        created.header
                    };
                    (doc, "created")
                }
            };
            settlements.push(RunRow {
                cost_object_id: *cost_object,
                id: view.id,
                number: view.number,
                status: view.status,
                outcome,
            });
        }
        Ok(RunOutput { settlements })
    }
}

/// The settings written back as a document body.
#[derive(Serialize)]
struct SettingsOut {
    mode: Option<String>,
    output_source: Option<String>,
    statistical_account_id: Option<Uuid>,
    settlement_account_id: Option<Uuid>,
    variance_account_id: Option<Uuid>,
    pool_accounts: Vec<Value>,
    outputs: Vec<Value>,
}

impl From<&Settings> for SettingsOut {
    fn from(s: &Settings) -> Self {
        SettingsOut {
            mode: s.mode.clone(),
            output_source: s.output_source.clone(),
            statistical_account_id: s.statistical_account_id,
            settlement_account_id: s.settlement_account_id,
            variance_account_id: s.variance_account_id,
            pool_accounts: s
                .pool_accounts
                .iter()
                .map(|p| json!({ "account_id": p.account_id }))
                .collect(),
            outputs: s
                .outputs
                .iter()
                .map(|o| json!({ "item_id": o.item_id, "weight": o.weight }))
                .collect(),
        }
    }
}

// ---------------------------------------------------------- the guard

/// Stock moved for a cost object in a period settled for it is part of
/// that settlement: reversing it (a production batch, a receipt, an
/// issue) would change the output or cost the settlement was posted on.
/// Such a reversal is refused, whatever document made the movement,
/// until the settlement is reversed; so is a reversal dated in a settled
/// period. Runs before the other costing hook so nothing is posted first.
pub(crate) struct SettledReversal;

#[async_trait]
impl document::ReversalHook for SettledReversal {
    async fn after_reverse(
        &self,
        ctx: &mut Ctx<'_>,
        original: &erpcraft_kernel::Posting,
        reversal: &erpcraft_kernel::Posting,
    ) -> Result<()> {
        let settled: Option<Option<String>> = sqlx::query_scalar(
            "SELECT d.number
             FROM stock_entry e
             JOIN cost_settlement s ON s.cost_object_id = e.cost_object_id
                                   AND s.company_id = e.company_id
             JOIN document d ON d.id = s.document_id AND d.status = 'posted'
             WHERE e.posting_id = $1 AND e.cost_object_id IS NOT NULL
               AND (e.posting_date BETWEEN s.period_from AND s.period_to
                    OR $2::date BETWEEN s.period_from AND s.period_to)
               AND NOT EXISTS (SELECT 1 FROM document o
                               WHERE o.id = $3 AND o.doc_type = $4)
             LIMIT 1",
        )
        .bind(original.id)
        .bind(reversal.posting_date)
        .bind(original.document_id)
        .bind(COST_SETTLEMENT)
        .fetch_optional(&mut *ctx.conn)
        .await?;
        match settled {
            Some(number) => Err(Error::conflict(format!(
                "this moved stock for a cost object in a period already settled ({}): reverse \
                 the cost settlement first",
                number.unwrap_or_default()
            ))),
            None => Ok(()),
        }
    }
}
