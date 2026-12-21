//! Nonconformances and their dispositions.
//!
//! A nonconformance is opened by a failed inspection, or raised by hand,
//! and holds its goods (or, from a first piece, its operation) until
//! dispositions cover its quantity:
//!
//! - use as is: nothing moves; the hold comes off;
//! - scrap: a stock adjustment writes the goods off, to the account the
//!   company's quality settings name (or one given);
//! - return to vendor: a purchase return of goods received by a purchase
//!   receipt, against the receipt's order;
//! - rework: an inspection of the reworked goods is opened by the same
//!   plan, and its pass releases them.
//!
//! The documents are made and posted through their own commands, as the
//! caller (`post: false` leaves them drafts), keyed by the nonconformance
//! and how many decisions it had, so that a retry makes and posts nothing
//! twice; the posting comes after the decision is recorded and before any
//! hold comes off. A return is in the order line's unit, converted from
//! the stock unit by the line's factor, and refused when it does not come
//! out even. Goods are used as they are only by someone who did not raise
//! the nonconformance nor record, complete or sign off the inspection that
//! failed them.

use chrono::{DateTime, NaiveDate, Utc};
use erpcraft_kernel::{
    Command, CommandSpec, Ctx, Decimal, Error, JsonSchema, Result, async_trait, new_id, schemars,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::holds::{self, Goods, Holder};
use crate::inspection::{self, Inspection, NewInspection, Plan};
use crate::{DISPOSE, RAISE, READ, call, clean, person};

#[derive(Debug, Clone, Serialize, JsonSchema, sqlx::FromRow)]
pub struct Nonconformance {
    pub id: Uuid,
    pub company_id: Uuid,
    /// The inspection whose failure opened it.
    pub inspection_id: Option<Uuid>,
    pub item_id: Uuid,
    pub source_type: Option<String>,
    pub source_id: Option<Uuid>,
    pub order_id: Option<Uuid>,
    pub line_no: Option<i32>,
    pub warehouse_id: Option<Uuid>,
    pub lot_id: Option<Uuid>,
    pub lot_code: Option<String>,
    pub hu_id: Option<Uuid>,
    pub qty: Decimal,
    pub description: String,
    /// open or closed.
    pub status: String,
    pub held_lot: bool,
    pub held_hu: bool,
    /// Whether it holds its operation.
    pub held_step: bool,
    pub raised_by: Uuid,
    pub raised_at: DateTime<Utc>,
    pub closed_at: Option<DateTime<Utc>>,
}

const COLUMNS: &str = "id, company_id, inspection_id, item_id, source_type, source_id, \
    order_id, line_no, warehouse_id, lot_id, lot_code, hu_id, qty, description, status, \
    held_lot, held_hu, held_step, raised_by, raised_at, closed_at";

#[derive(Debug, Clone, Serialize, JsonSchema, sqlx::FromRow)]
pub struct Disposition {
    pub id: Uuid,
    /// use_as_is, rework, return_to_vendor or scrap.
    pub kind: String,
    pub qty: Decimal,
    pub reason: String,
    /// The stock adjustment or purchase return it made.
    pub document_id: Option<Uuid>,
    /// The inspection of the reworked goods.
    pub reinspection_id: Option<Uuid>,
    pub decided_by: Uuid,
    pub acting_user_id: Option<Uuid>,
    pub decided_at: DateTime<Utc>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct NonconformanceView {
    #[serde(flatten)]
    pub nonconformance: Nonconformance,
    pub dispositions: Vec<Disposition>,
    /// What no disposition covers yet.
    pub remaining_qty: Decimal,
}

async fn load(ctx: &mut Ctx<'_>, id: Uuid, lock: bool) -> Result<Option<Nonconformance>> {
    Ok(sqlx::query_as(&format!(
        "SELECT {COLUMNS} FROM nonconformance WHERE id = $1 {}",
        if lock { "FOR UPDATE" } else { "" }
    ))
    .bind(id)
    .fetch_optional(&mut *ctx.conn)
    .await?)
}

async fn view(ctx: &mut Ctx<'_>, nonconformance: Nonconformance) -> Result<NonconformanceView> {
    let dispositions: Vec<Disposition> = sqlx::query_as(
        "SELECT id, kind, qty, reason, document_id, reinspection_id, decided_by, acting_user_id,
                decided_at
         FROM disposition WHERE nonconformance_id = $1 ORDER BY decided_at, id",
    )
    .bind(nonconformance.id)
    .fetch_all(&mut *ctx.conn)
    .await?;
    let covered: Decimal = dispositions.iter().map(|d| d.qty).sum();
    Ok(NonconformanceView {
        remaining_qty: (nonconformance.qty - covered)
            .max(Decimal::ZERO)
            .normalize(),
        nonconformance,
        dispositions,
    })
}

/// What a new nonconformance is about.
struct NewNonconformance {
    company_id: Uuid,
    inspection_id: Option<Uuid>,
    item_id: Uuid,
    source_type: Option<String>,
    source_id: Option<Uuid>,
    order_id: Option<Uuid>,
    line_no: Option<i32>,
    warehouse_id: Option<Uuid>,
    lot_id: Option<Uuid>,
    lot_code: Option<String>,
    hu_id: Option<Uuid>,
    qty: Decimal,
    description: String,
}

/// Open a nonconformance, holding its lot or handling unit and, for an
/// operation, the operation.
async fn raise(ctx: &mut Ctx<'_>, new: NewNonconformance, hold: bool) -> Result<Uuid> {
    let id = new_id();
    sqlx::query(
        "INSERT INTO nonconformance (id, company_id, inspection_id, item_id, source_type,
             source_id, order_id, line_no, warehouse_id, lot_id, lot_code, hu_id, qty,
             description, raised_by)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15)",
    )
    .bind(id)
    .bind(new.company_id)
    .bind(new.inspection_id)
    .bind(new.item_id)
    .bind(&new.source_type)
    .bind(new.source_id)
    .bind(new.order_id)
    .bind(new.line_no)
    .bind(new.warehouse_id)
    .bind(new.lot_id)
    .bind(&new.lot_code)
    .bind(new.hu_id)
    .bind(new.qty)
    .bind(&new.description)
    .bind(person(ctx.actor))
    .execute(&mut *ctx.conn)
    .await?;
    ctx.touch("nonconformance", id);
    if hold {
        let reason = format!("nonconformance: {}", new.description);
        let reason: String = reason.chars().take(500).collect();
        let holder = Holder::Nonconformance(id);
        let (mut lot, mut hu, mut step) = (false, false, false);
        if let Some(lot_id) = new.lot_id {
            lot = holds::hold(ctx, Goods::Lot, lot_id, holder, &reason).await?;
        } else if let Some(hu_id) = new.hu_id {
            hu = holds::hold(ctx, Goods::Hu, hu_id, holder, &reason).await?;
        }
        if let (Some(order), Some(line)) = (new.order_id, new.line_no) {
            step = holds::hold_step(ctx, order, line, holder, &reason).await?;
        }
        sqlx::query(
            "UPDATE nonconformance SET held_lot = $2, held_hu = $3, held_step = $4 WHERE id = $1",
        )
        .bind(id)
        .bind(lot)
        .bind(hu)
        .bind(step)
        .execute(&mut *ctx.conn)
        .await?;
    }
    Ok(id)
}

/// The nonconformance a failed inspection opens: its goods stay held, and
/// a failed first piece holds its operation.
pub(crate) async fn from_failure(
    ctx: &mut Ctx<'_>,
    plan: &Plan,
    inspection: &Inspection,
    failed: &[&str],
) -> Result<Uuid> {
    raise(
        ctx,
        NewNonconformance {
            company_id: inspection.company_id,
            inspection_id: Some(inspection.id),
            item_id: inspection.item_id,
            source_type: inspection.source_type.clone(),
            source_id: inspection.source_id,
            order_id: inspection.order_id,
            line_no: inspection.line_no,
            warehouse_id: inspection.warehouse_id,
            lot_id: inspection.lot_id,
            lot_code: inspection.lot_code.clone(),
            hu_id: inspection.hu_id,
            qty: inspection.qty.unwrap_or(Decimal::ONE),
            description: format!(
                "failed inspection by plan {}: {}",
                plan.code,
                failed.join(", ")
            ),
        },
        true,
    )
    .await
}

/// The nonconformance, for a caller who may act on it with `permission`;
/// not found for one who may not read it.
async fn acting_on(ctx: &mut Ctx<'_>, id: Uuid, permission: &str) -> Result<Nonconformance> {
    let Some(found) = load(ctx, id, true).await? else {
        return Err(Error::not_found("nonconformance"));
    };
    let company = found.company_id;
    if !ctx.actor.can(READ, company)
        && !ctx.actor.can(permission, company)
        && !ctx.actor.can("nonconformance:read", company)
    {
        return Err(Error::not_found("nonconformance"));
    }
    ctx.require(permission, company)?;
    ctx.touch("nonconformance", id);
    Ok(found)
}

// ------------------------------------------------------------------ raise

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RaiseInput {
    /// The company; the lot's or the order's when left out.
    #[schemars(extend("x-field-type" = { "kind": "link", "entity": "company", "key": "id" }))]
    company_id: Option<Uuid>,
    /// The item; the lot's or the order's product when left out.
    #[schemars(extend("x-field-type" = { "kind": "link", "entity": "item", "key": "id" }))]
    item_id: Option<Uuid>,
    /// The lot (or serial) that does not conform: held.
    #[schemars(extend("x-field-type" = { "kind": "link", "entity": "stock_lot", "key": "id" }))]
    lot_id: Option<Uuid>,
    /// The handling unit, for goods of no lot: held.
    #[schemars(extend("x-field-type" = { "kind": "link", "entity": "stock_hu", "key": "id" }))]
    hu_id: Option<Uuid>,
    /// Where the goods are: where scrap is written off from.
    #[schemars(extend("x-field-type" = { "kind": "link", "entity": "warehouse", "key": "id" }))]
    warehouse_id: Option<Uuid>,
    /// For an operation: the production order. The operation is held.
    order_id: Option<Uuid>,
    /// For an operation: its line number on the order.
    line_no: Option<i32>,
    /// The purchase receipt the goods came by, for a return to the vendor.
    receipt_id: Option<Uuid>,
    /// How many do not conform, in the item's stock unit.
    qty: Decimal,
    /// What is wrong.
    description: String,
    /// Hold the goods (or the operation); on unless false.
    hold: Option<bool>,
}

pub struct Raise;

#[async_trait]
impl Command for Raise {
    type Input = RaiseInput;
    type Output = NonconformanceView;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "nonconformance.raise",
            "Raise a nonconformance by hand: goods (a lot, a handling unit) or an operation of \
             a production order that do not conform. Its goods are held (through the stock \
             status commands) and its operation too (production_order.hold_operation) until \
             dispositions cover its quantity. Takes nonconformance:raise.",
        )
        .label("Report a problem")
        .resource("nonconformance")
        .target(false)
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: RaiseInput) -> Result<NonconformanceView> {
        if input.order_id.is_some() != input.line_no.is_some() {
            return Err(Error::field(
                "line_no",
                "an operation is named by the order and its line number together",
            ));
        }
        let mut company = input.company_id;
        let mut item = input.item_id;
        let mut lot_code = None;
        if let Some(lot_id) = input.lot_id {
            let (lot_company, lot_item, code) = inspection::lot(ctx, lot_id).await?;
            if company.is_some_and(|c| c != lot_company) || item.is_some_and(|i| i != lot_item) {
                return Err(Error::field(
                    "lot_id",
                    "the lot is of another item or company",
                ));
            }
            company = Some(lot_company);
            item = Some(lot_item);
            lot_code = Some(code);
        }
        if let Some(order) = input.order_id {
            let (order_company, product) = inspection::product_of(ctx, order).await?;
            if company.is_some_and(|c| c != order_company) {
                return Err(Error::field("order_id", "the order is of another company"));
            }
            company = Some(order_company);
            item.get_or_insert(product);
        }
        let company = company.ok_or_else(|| {
            Error::field("company_id", "name the company, or a lot or order of it")
        })?;
        ctx.require(RAISE, company)?;
        let item = item.ok_or_else(|| Error::field("item_id", "name the item"))?;
        if input.qty <= Decimal::ZERO {
            return Err(Error::field("qty", "must be more than zero"));
        }
        let description = clean(Some(input.description), 2000)
            .ok_or_else(|| Error::field("description", "say what is wrong"))?;
        let id = raise(
            ctx,
            NewNonconformance {
                company_id: company,
                inspection_id: None,
                item_id: item,
                source_type: input.receipt_id.map(|_| "purchase_receipt".to_owned()),
                source_id: input.receipt_id,
                order_id: input.order_id,
                line_no: input.line_no,
                warehouse_id: input.warehouse_id,
                lot_id: input.lot_id,
                lot_code,
                hu_id: input.hu_id,
                qty: input.qty,
                description,
            },
            input.hold.unwrap_or(true),
        )
        .await?;
        let found = load(ctx, id, false)
            .await?
            .ok_or_else(|| Error::internal("a nonconformance just raised is gone"))?;
        view(ctx, found).await
    }
}

// ---------------------------------------------------------------- dispose

#[derive(Debug, Clone, Copy, Deserialize, Serialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    UseAsIs,
    Rework,
    ReturnToVendor,
    Scrap,
}

impl Kind {
    fn text(self) -> &'static str {
        match self {
            Kind::UseAsIs => "use_as_is",
            Kind::Rework => "rework",
            Kind::ReturnToVendor => "return_to_vendor",
            Kind::Scrap => "scrap",
        }
    }
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DisposeInput {
    /// The nonconformance.
    id: Uuid,
    /// use_as_is, rework, return_to_vendor or scrap.
    kind: Kind,
    /// How many this decides, in the item's stock unit; all that is left
    /// when omitted.
    qty: Option<Decimal>,
    /// Why: kept with the decision.
    reason: String,
    /// For scrap: the warehouse the goods are written off from; the
    /// nonconformance's when omitted.
    #[schemars(extend("x-field-type" = { "kind": "link", "entity": "warehouse", "key": "id" }))]
    warehouse_id: Option<Uuid>,
    /// For scrap: the account the write-off goes to; the one the quality
    /// settings name when omitted.
    #[schemars(extend("x-field-type" = { "kind": "link", "entity": "account", "key": "id" }))]
    offset_account_id: Option<Uuid>,
    /// For scrap and return to vendor: post the document (the default), or
    /// leave it a draft.
    post: Option<bool>,
    /// The date of the document; today when omitted.
    doc_date: Option<NaiveDate>,
}

pub struct Dispose;

#[async_trait]
impl Command for Dispose {
    type Input = DisposeInput;
    type Output = NonconformanceView;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "nonconformance.dispose",
            "Decide what becomes of nonconforming goods, for all of a nonconformance or a \
             part: use_as_is (nothing moves), scrap (a stock adjustment writes the goods off, \
             through stock_adjustment.post), return_to_vendor (a purchase return against the \
             order of the receipt they came by, through purchase_return.post) or rework (an \
             inspection of the reworked goods is opened by the same plan). The documents are \
             posted unless post is false. Once dispositions cover its quantity the \
             nonconformance closes and its holds come off, unless an open inspection (such as \
             that of rework) or another nonconformance still holds the goods. Decisions are \
             kept as made. Takes nonconformance:dispose, and the rights the documents take.",
        )
        .label("Dispose")
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: DisposeInput) -> Result<NonconformanceView> {
        let found = acting_on(ctx, input.id, DISPOSE).await?;
        if found.status != "open" {
            return Err(Error::state("the nonconformance is closed"));
        }
        let reason =
            clean(Some(input.reason), 2000).ok_or_else(|| Error::field("reason", "say why"))?;
        let (covered, decided): (Decimal, i64) = sqlx::query_as(
            "SELECT COALESCE(sum(qty), 0), count(*) FROM disposition WHERE nonconformance_id = $1",
        )
        .bind(found.id)
        .fetch_one(&mut *ctx.conn)
        .await?;
        let remaining = found.qty - covered;
        let qty = input.qty.unwrap_or(remaining);
        if qty <= Decimal::ZERO {
            return Err(Error::field("qty", "must be more than zero"));
        }
        if qty > remaining {
            return Err(Error::field(
                "qty",
                format!("only {} is left to decide", remaining.normalize()),
            ));
        }
        if input.kind == Kind::UseAsIs {
            not_own_work(ctx, &found).await?;
        }
        // The documents this decision makes are keyed by the
        // nonconformance and how many decisions it had: a retry after a
        // failure (by the same caller) finds the document it made and the
        // posting it did, and makes and posts nothing twice.
        let key = format!("quality.dispose:{}:{decided}", found.id);
        let post = input.post.unwrap_or(true);
        let date = input.doc_date.unwrap_or_else(|| Utc::now().date_naive());
        let lots = |qty: Decimal| match &found.lot_code {
            Some(code) => json!([{ "lot": code, "qty": qty.normalize().to_string() }]),
            None => json!([]),
        };
        let (mut document, mut reinspection_id) = (None, None);
        match input.kind {
            Kind::UseAsIs => {}
            Kind::Scrap => {
                let warehouse = input.warehouse_id.or(found.warehouse_id).ok_or_else(|| {
                    Error::field("warehouse_id", "name the warehouse the goods are in")
                })?;
                let account = match input.offset_account_id {
                    Some(account) => Some(account),
                    None => crate::settings::load(&mut *ctx.conn, found.company_id)
                        .await?
                        .and_then(|s| s.scrap_account_id),
                };
                let account = account.ok_or_else(|| {
                    Error::field(
                        "offset_account_id",
                        "name the account scrap goes to, or set it in the quality settings",
                    )
                })?;
                let mut line = json!({
                    "item_id": found.item_id, "warehouse_id": warehouse,
                    "qty": (-qty).normalize().to_string(), "lots": lots(qty),
                });
                if found.lot_id.is_none()
                    && let Some(hu) = found.hu_id
                {
                    line["hu_id"] = json!(hu);
                }
                let body = json!({ "offset_account_id": account, "lines": [line] });
                let id = create(
                    ctx,
                    "stock_adjustment",
                    found.company_id,
                    date,
                    body,
                    &reason,
                    &key,
                )
                .await?;
                document = Some(("stock_adjustment", id));
            }
            Kind::ReturnToVendor => {
                let receipt = match (&found.source_type, found.source_id) {
                    (Some(kind), Some(id)) if kind == "purchase_receipt" => id,
                    _ => {
                        return Err(Error::state(
                            "only goods received by a purchase receipt are returned to the \
                             vendor here",
                        ));
                    }
                };
                let (order, order_line) = receipt_line(ctx, receipt, found.item_id).await?;
                let line_qty = in_line_units(ctx, order, order_line, qty).await?;
                let body = json!({ "purchase_order_id": order, "lines": [{
                    "order_line_id": order_line, "qty": line_qty.normalize().to_string(),
                    "lots": lots(qty) }] });
                let id = create(
                    ctx,
                    "purchase_return",
                    found.company_id,
                    date,
                    body,
                    &reason,
                    &key,
                )
                .await?;
                document = Some(("purchase_return", id));
            }
            Kind::Rework => {
                let failed = match found.inspection_id {
                    Some(id) => inspection::load(ctx, id, false).await?,
                    None => None,
                }
                .ok_or_else(|| {
                    Error::state(
                        "rework is inspected again by the plan that failed it: this \
                         nonconformance came from no inspection",
                    )
                })?;
                let mut plan = inspection::plan(ctx, failed.plan_id)
                    .await?
                    .ok_or_else(|| Error::internal("an inspection without its plan"))?;
                // The reworked goods stay held until it passes, whatever
                // the plan says of holding while open.
                plan.hold = true;
                let (again, _) = inspection::open(
                    ctx,
                    &plan,
                    NewInspection {
                        source_type: failed.source_type.clone(),
                        source_id: failed.source_id,
                        order_id: failed.order_id,
                        line_no: failed.line_no,
                        warehouse_id: failed.warehouse_id,
                        lot_id: failed.lot_id,
                        lot_code: failed.lot_code.clone(),
                        hu_id: failed.hu_id,
                        qty: Some(qty),
                        reinspects_id: Some(failed.id),
                        note: Some(format!("rework: {reason}")),
                    },
                )
                .await?;
                reinspection_id = Some(again.id);
            }
        }
        sqlx::query(
            "INSERT INTO disposition (id, nonconformance_id, company_id, kind, qty, reason,
                 document_id, reinspection_id, decided_by, acting_user_id)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)",
        )
        .bind(new_id())
        .bind(found.id)
        .bind(found.company_id)
        .bind(input.kind.text())
        .bind(qty)
        .bind(&reason)
        .bind(document.map(|(_, id)| id))
        .bind(reinspection_id)
        .bind(ctx.actor.user_id)
        .bind(ctx.actor.acting_user_id())
        .execute(&mut *ctx.conn)
        .await?;
        // Posted once the decision is recorded, before any hold comes off:
        // a posting that fails undoes the decision and leaves the goods
        // held.
        if post
            && let Some((doc_type, id)) = document
            && !ctx.is_trial()
        {
            call(
                ctx,
                &format!("{doc_type}.post"),
                json!({ "id": id }),
                Some(format!("{key}:post")),
            )
            .await?;
        }
        let mut found = found;
        if qty == remaining {
            found = sqlx::query_as(&format!(
                "UPDATE nonconformance SET status = 'closed', closed_at = now() WHERE id = $1
                 RETURNING {COLUMNS}"
            ))
            .bind(found.id)
            .fetch_one(&mut *ctx.conn)
            .await?;
            let why = format!(
                "nonconformance closed: {}",
                input.kind.text().replace('_', " ")
            );
            let holder = Holder::Nonconformance(found.id);
            if found.held_lot
                && let Some(lot) = found.lot_id
            {
                holds::release(ctx, Goods::Lot, lot, holder, &why).await?;
            }
            if found.held_hu
                && let Some(hu) = found.hu_id
            {
                holds::release(ctx, Goods::Hu, hu, holder, &why).await?;
            }
            if found.held_step
                && let (Some(order), Some(line)) = (found.order_id, found.line_no)
            {
                holds::release_step(ctx, order, line, holder, &why).await?;
            }
        }
        view(ctx, found).await
    }
}

/// Refuse to use goods as they are for whoever had a hand in finding them
/// nonconforming: who raised the nonconformance, or who recorded, completed
/// or signed off the inspection that failed them. Nobody approves their
/// own work.
async fn not_own_work(ctx: &mut Ctx<'_>, found: &Nonconformance) -> Result<()> {
    let me: Vec<Uuid> = [Some(ctx.actor.user_id), ctx.actor.acting_user_id()]
        .into_iter()
        .flatten()
        .collect();
    let involved: bool = sqlx::query_scalar(
        "SELECT $2::uuid[] && ARRAY[$3::uuid]
             OR EXISTS (SELECT 1 FROM inspection i
                         WHERE i.id = $1 AND (i.decided_by = ANY ($2) OR i.signed_by = ANY ($2)))
             OR EXISTS (SELECT 1 FROM inspection_result r
                         WHERE r.inspection_id = $1
                           AND (r.recorded_by = ANY ($2) OR r.acting_user_id = ANY ($2)))",
    )
    .bind(found.inspection_id)
    .bind(&me)
    .bind(found.raised_by)
    .fetch_one(&mut *ctx.conn)
    .await?;
    if involved {
        return Err(Error::forbidden(
            "goods are used as they are by someone who did not raise the nonconformance nor \
             record, complete or sign off the inspection that failed them",
        ));
    }
    Ok(())
}

/// Make a document through `document.create`, keyed so that a retry finds
/// the one made before. Its id.
async fn create(
    ctx: &mut Ctx<'_>,
    doc_type: &str,
    company: Uuid,
    date: NaiveDate,
    body: Value,
    memo: &str,
    key: &str,
) -> Result<Uuid> {
    let memo: String = memo.chars().take(500).collect();
    if ctx.is_trial() {
        return Ok(Uuid::nil());
    }
    let made = call(
        ctx,
        "document.create",
        json!({ "doc_type": doc_type, "company_id": company, "doc_date": date,
                "memo": memo, "body": body }),
        Some(format!("{key}:create")),
    )
    .await?;
    made["id"]
        .as_str()
        .and_then(|v| Uuid::parse_str(v).ok())
        .ok_or_else(|| Error::internal("document.create returned no id"))
}

/// A quantity in the item's stock unit, in the unit of a purchase order
/// line (its factor: stock units in one). Refused when it does not come
/// out even.
async fn in_line_units(
    ctx: &mut Ctx<'_>,
    order: Uuid,
    order_line: Uuid,
    qty: Decimal,
) -> Result<Decimal> {
    let doc = erpcraft_kernel::document::get(ctx, "purchase_order", order).await?;
    let line = doc.body["lines"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|l| l["id"].as_str() == Some(order_line.to_string().as_str()))
        .ok_or_else(|| Error::state("the receipt's order line is gone"))?;
    let factor = match &line["factor"] {
        Value::String(text) => text.parse::<Decimal>().ok(),
        Value::Number(n) => n.to_string().parse::<Decimal>().ok(),
        _ => None,
    }
    .filter(|f| *f > Decimal::ZERO)
    .unwrap_or(Decimal::ONE);
    line_qty(qty, factor).ok_or_else(|| {
        let unit = line["uom"].as_str().unwrap_or("the order's unit");
        Error::field(
            "qty",
            format!(
                "{} in stock units is not a whole number of {unit} ({} stock units each) on \
                 the order line: return a quantity that is",
                qty.normalize(),
                factor.normalize()
            ),
        )
    })
}

/// `qty` stock units in a unit of `factor` stock units, when it comes out
/// even (to six decimals, as quantities are kept).
fn line_qty(qty: Decimal, factor: Decimal) -> Option<Decimal> {
    if factor == Decimal::ONE {
        return Some(qty);
    }
    let line = qty.checked_div(factor)?;
    let kept = line.round_dp(6);
    (kept * factor == qty).then(|| kept.normalize())
}

/// The purchase order and its line that a receipt received an item
/// against, as the caller may read the receipt.
async fn receipt_line(ctx: &mut Ctx<'_>, receipt: Uuid, item: Uuid) -> Result<(Uuid, Uuid)> {
    let doc = erpcraft_kernel::document::get(ctx, "purchase_receipt", receipt).await?;
    let uuid = |v: &Value| v.as_str().and_then(|v| Uuid::parse_str(v).ok());
    let order = uuid(&doc.body["purchase_order_id"])
        .ok_or_else(|| Error::internal("a receipt without its order"))?;
    // The receipt's lines that brought the item in, by its stock entries.
    let item_text = item.to_string();
    let source_lines: Vec<String> = doc
        .postings
        .iter()
        .flat_map(|p| p.entries.get("stock").cloned().unwrap_or_default())
        .filter(|e| e["item_id"].as_str() == Some(item_text.as_str()))
        .filter_map(|e| e["source_line_id"].as_str().map(str::to_owned))
        .collect();
    doc.body["lines"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|line| {
            line["id"]
                .as_str()
                .is_some_and(|id| source_lines.iter().any(|s| s == id))
                || line["item_id"].as_str() == Some(item_text.as_str())
        })
        .and_then(|line| uuid(&line["order_line_id"]))
        .map(|line| (order, line))
        .ok_or_else(|| Error::state("the receipt received none of this item"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_return_comes_out_even_in_the_order_unit() {
        let d = |s: &str| s.parse::<Decimal>().unwrap();
        assert_eq!(line_qty(d("24"), d("12")), Some(d("2")));
        assert_eq!(line_qty(d("6"), d("12")), Some(d("0.5")));
        assert_eq!(line_qty(d("5"), d("1")), Some(d("5")));
        assert_eq!(line_qty(d("10"), d("3")), None);
    }
}
