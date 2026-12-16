//! Netting: settling what a legal party owes the company against what the
//! company owes it.
//!
//! A business that both buys from and sells to the company is kept as a
//! customer record and a vendor record. A legal party (`legal_party`)
//! groups such records. A netting names open items of the records of one
//! legal party, in one currency, and how much of each it settles: the
//! receivables settled (what the party owes) and the payables settled
//! (what the company owes it) come to the same amount, and no money moves.
//!
//! Posting a netting settles the items in the open-items ledger and, in
//! the general ledger, credits the receivables accounts and debits the
//! payables accounts by what each settlement took off its item. Items in a
//! foreign currency are settled at their own booked rates, so the two
//! sides can be worth different amounts in the accounting currency: the
//! difference is a realized exchange difference (the accounts for
//! `fx_gain` and `fx_loss`, else `fx_difference`), as with a payment.
//! Posting asks the policy `netting.post`, which can send a netting for
//! approval. Reversing it takes the settlements back.
//!
//! `netting.proposal` shows, per legal party and currency, what is open on
//! both sides and how much could be netted; `netting.draft` drafts a
//! netting of that, oldest items first; `legal_party.statement` lists the
//! open items of both sides of one legal party together.

use std::collections::HashMap;

use chrono::NaiveDate;
use erpcraft_gl::GlLine;
use erpcraft_kernel::document::{self, Document, DocumentHandler, DocumentView};
use erpcraft_kernel::{
    CollectionMeta, Command, CommandSpec, Ctx, Decimal, DocTypeMeta, Error, FieldMeta, FieldType,
    JsonSchema, PgConnection, PolicyPoint, Result, StateMeta, async_trait, schemars,
};
use erpcraft_openitems::{Allocation, OpenItem};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

pub(crate) const NETTING: &str = "netting";

/// The policy point asked when a netting is posted.
pub const POST_NETTING: &str = "netting.post";

pub(crate) fn policies() -> Vec<PolicyPoint> {
    vec![
        PolicyPoint::new(
            POST_NETTING,
            "Asked when a netting is posted: may receivables and payables of one legal party be \
             settled against each other for this amount? Unless configured otherwise any \
             netting is posted. A company that wants a second person to agree adds a rule with \
             effect approve, for example when `facts.amount > 10000`, naming who approves.",
        )
        .number(
            "amount",
            "What each side settles, in the netting's currency",
        )
        .as_money(Some("currency"))
        .text("currency", "The currency of the items netted")
        .text("legal_party", "The legal party's code")
        .number("items", "How many open items the netting settles"),
    ]
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Body {
    legal_party_id: Uuid,
    /// The items' currency; the accounting currency when nothing says.
    currency: Option<String>,
    #[serde(default)]
    lines: Vec<LineInput>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct LineInput {
    /// The id of the stored line this one is, when it was read before.
    id: Option<Uuid>,
    open_item_id: Uuid,
    amount: Decimal,
}

#[derive(Debug, Serialize, sqlx::FromRow)]
struct Line {
    id: Uuid,
    line_no: i32,
    open_item_id: Uuid,
    amount: Decimal,
    kind: String,
    party_type: String,
    party_id: Uuid,
}

async fn load_lines(conn: &mut PgConnection, document_id: Uuid) -> Result<Vec<Line>> {
    Ok(sqlx::query_as(
        "SELECT l.id, l.line_no, l.open_item_id, l.amount, i.kind, i.party_type, i.party_id
         FROM netting_line l JOIN open_item i ON i.id = l.open_item_id
         WHERE l.document_id = $1 ORDER BY l.line_no",
    )
    .bind(document_id)
    .fetch_all(&mut *conn)
    .await?)
}

async fn load_header(conn: &mut PgConnection, document_id: Uuid) -> Result<(Uuid, String)> {
    Ok(
        sqlx::query_as("SELECT legal_party_id, currency FROM netting WHERE document_id = $1")
            .bind(document_id)
            .fetch_one(&mut *conn)
            .await?,
    )
}

/// The customer and vendor records of the legal party.
async fn members(conn: &mut PgConnection, legal_party_id: Uuid) -> Result<Vec<(String, Uuid)>> {
    Ok(sqlx::query_as(
        "SELECT party_type, party_id FROM legal_party_member WHERE legal_party_id = $1",
    )
    .bind(legal_party_id)
    .fetch_all(&mut *conn)
    .await?)
}

/// What each side of a netting settles, receivables and payables, in the
/// items' currency: debts less credits.
fn sides<'a>(lines: impl Iterator<Item = (&'a str, Decimal)>) -> (Decimal, Decimal) {
    let (mut receivable, mut payable) = (Decimal::ZERO, Decimal::ZERO);
    for (kind, amount) in lines {
        if kind == "receivable" {
            receivable += amount;
        } else {
            payable += amount;
        }
    }
    (receivable, payable)
}

pub(crate) struct Netting;

#[async_trait]
impl DocumentHandler for Netting {
    fn meta(&self) -> DocTypeMeta {
        DocTypeMeta {
            name: NETTING.into(),
            module: String::new(),
            label: "Netting".into(),
            number_prefix: "NET".into(),
            fields: vec![
                FieldMeta::new(
                    "legal_party_id",
                    "Legal party",
                    FieldType::link("legal_party"),
                )
                .required()
                .help("The business whose customer and vendor records are netted."),
                FieldMeta::new("currency", "Currency", FieldType::link_by("currency", "code"))
                    .help("The currency of the items netted. The accounting currency when left out."),
                FieldMeta::new("amount", "Amount", FieldType::Decimal)
                    .money()
                    .currency_in("currency")
                    .readonly()
                    .help("What each side settles."),
            ],
            collections: vec![CollectionMeta {
                name: "lines".into(),
                label: "Settles".into(),
                fields: vec![
                    FieldMeta::line_id(),
                    FieldMeta::line_no(),
                    FieldMeta::new(
                        "open_item_id",
                        "Open item",
                        FieldType::Lookup(
                            erpcraft_openitems::lookup().field("company_id", "company_id"),
                        ),
                    )
                    .required(),
                    FieldMeta::new("amount", "Amount", FieldType::Decimal)
                        .money()
                        .currency_of_document("currency")
                        .required()
                        .help("In the item's currency: more than zero for a debt, less than zero for a credit."),
                    FieldMeta::new(
                        "kind",
                        "Kind",
                        FieldType::options(&["payable", "receivable"]),
                    )
                    .readonly(),
                    FieldMeta::new(
                        "party_type",
                        "Party type",
                        FieldType::options(&["customer", "vendor"]),
                    )
                    .readonly(),
                    FieldMeta::new(
                        "party_id",
                        "Party",
                        FieldType::entity_named_by("party_type"),
                    )
                    .readonly(),
                ],
            }],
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
                FieldMeta::new(
                    "legal_party_id",
                    "Legal party",
                    FieldType::link("legal_party"),
                )
                .readonly(),
                FieldMeta::new("currency", "Currency", FieldType::link_by("currency", "code"))
                    .readonly(),
                FieldMeta::new("total", "Amount", FieldType::Decimal)
                    .money()
                    .currency_in("currency")
                    .readonly(),
            ],
            ..DocTypeMeta::default()
        }
    }

    /// A draft is checked for what cannot change: the legal party exists,
    /// the items are of its records and of the document's company, in one
    /// currency, and each line runs the way of its item. How much is open
    /// and whether the sides agree is checked when it is posted.
    async fn save_body(&self, ctx: &mut Ctx<'_>, doc: &Document, body: &Value) -> Result<()> {
        let body: Body = erpcraft_kernel::input::parse(body.clone(), "netting body")?;
        let found: bool =
            sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM legal_party WHERE id = $1)")
                .bind(body.legal_party_id)
                .fetch_one(&mut *ctx.conn)
                .await?;
        if !found {
            return Err(Error::validation("no such legal party").with_field("legal_party_id"));
        }
        let mut ids: Vec<Uuid> = body.lines.iter().map(|l| l.open_item_id).collect();
        ids.sort();
        if ids.windows(2).any(|pair| pair[0] == pair[1]) {
            return Err(Error::validation(
                "an open item can appear only once in a netting",
            ));
        }
        let items: Vec<(Uuid, Decimal, String, Uuid, String)> = sqlx::query_as(
            "SELECT id, amount, party_type, party_id, currency FROM open_item
             WHERE id = ANY($1) AND company_id = $2",
        )
        .bind(&ids)
        .bind(doc.company_id)
        .fetch_all(&mut *ctx.conn)
        .await?;
        if items.len() != ids.len() {
            return Err(Error::validation(
                "a netting settles open items of the document's company",
            ));
        }
        let members = members(&mut *ctx.conn, body.legal_party_id).await?;
        for (index, line) in body.lines.iter().enumerate() {
            let Some((_, amount, party_type, party_id, _)) =
                items.iter().find(|i| i.0 == line.open_item_id)
            else {
                continue;
            };
            if !members
                .iter()
                .any(|(t, id)| t == party_type && id == party_id)
            {
                return Err(Error::line(
                    "lines",
                    index + 1,
                    Some("open_item_id"),
                    "this item is not of a customer or vendor of the netting's legal party",
                ));
            }
            if line.amount.is_zero() || line.amount.is_sign_negative() != amount.is_sign_negative()
            {
                return Err(Error::line(
                    "lines",
                    index + 1,
                    Some("amount"),
                    if amount.is_sign_negative() {
                        "this item is a credit: what is taken of it is below zero"
                    } else {
                        "the amount must be more than zero"
                    },
                ));
            }
        }
        let mut currencies: Vec<&str> = items.iter().map(|i| i.4.as_str()).collect();
        currencies.sort();
        currencies.dedup();
        if currencies.len() > 1 {
            return Err(Error::validation(format!(
                "a netting settles items of one currency, not {}: net each currency apart",
                currencies.join(" and ")
            )));
        }
        let base = erpcraft_kernel::company::base_currency(&mut *ctx.conn, doc.company_id).await?;
        let currency = body
            .currency
            .clone()
            .or_else(|| currencies.first().map(|c| (*c).to_owned()))
            .unwrap_or(base);
        if let Some(items_currency) = currencies.first()
            && *items_currency != currency
        {
            return Err(Error::validation(format!(
                "the items are in {items_currency}, so the netting is too, not {currency}"
            ))
            .with_field("currency"));
        }
        let decimals = erpcraft_gl::currency_decimals(&mut *ctx.conn, &currency)
            .await
            .map_err(|e| e.with_field("currency"))?;
        // Amounts are in the currency's decimals: a finer one would settle
        // a fraction of a cent no ledger can hold.
        for (index, line) in body.lines.iter().enumerate() {
            if line.amount != erpcraft_kernel::round_money(line.amount, decimals) {
                return Err(Error::line(
                    "lines",
                    index + 1,
                    Some("amount"),
                    format!("{currency} amounts have at most {decimals} decimal places"),
                ));
            }
        }
        sqlx::query(
            "INSERT INTO netting (document_id, legal_party_id, currency) VALUES ($1, $2, $3)
             ON CONFLICT (document_id) DO UPDATE SET legal_party_id = EXCLUDED.legal_party_id,
                currency = EXCLUDED.currency",
        )
        .bind(doc.id)
        .bind(body.legal_party_id)
        .bind(&currency)
        .execute(&mut *ctx.conn)
        .await?;
        let line_ids = document::line_ids(
            &mut *ctx.conn,
            "netting_line",
            doc.id,
            body.lines.iter().map(|l| l.id),
        )
        .await?;
        sqlx::query("DELETE FROM netting_line WHERE document_id = $1")
            .bind(doc.id)
            .execute(&mut *ctx.conn)
            .await?;
        if body.lines.is_empty() {
            return Ok(());
        }
        let line_nos: Vec<i32> = (1..=body.lines.len() as i32).collect();
        let items: Vec<Uuid> = body.lines.iter().map(|l| l.open_item_id).collect();
        let amounts: Vec<Decimal> = body.lines.iter().map(|l| l.amount).collect();
        sqlx::query(
            "INSERT INTO netting_line (id, document_id, line_no, open_item_id, amount)
             SELECT r.id, $1, r.line_no, r.open_item_id, r.amount
             FROM unnest($2::uuid[], $3::int4[], $4::uuid[], $5::numeric[])
                AS r(id, line_no, open_item_id, amount)
             ORDER BY r.line_no",
        )
        .bind(doc.id)
        .bind(&line_ids)
        .bind(&line_nos)
        .bind(&items)
        .bind(&amounts)
        .execute(&mut *ctx.conn)
        .await?;
        Ok(())
    }

    async fn load_body(&self, conn: &mut PgConnection, doc: &Document) -> Result<Value> {
        let (legal_party_id, currency) = load_header(conn, doc.id).await?;
        let lines = load_lines(conn, doc.id).await?;
        let (receivable, _) = sides(lines.iter().map(|l| (l.kind.as_str(), l.amount)));
        Ok(json!({
            "legal_party_id": legal_party_id,
            "currency": currency,
            "amount": receivable,
            "lines": lines,
        }))
    }

    async fn summary_of(
        &self,
        _conn: &mut PgConnection,
        _doc: &Document,
        body: &Value,
    ) -> Result<Value> {
        use document::body::{amount, lines};
        let (total, _) = sides(
            lines(body, "lines")
                .iter()
                .map(|l| (l["kind"].as_str().unwrap_or_default(), amount(&l["amount"]))),
        );
        Ok(json!({
            "legal_party_id": body["legal_party_id"],
            "currency": body["currency"],
            "total": total,
        }))
    }
}

/// The general ledger line that takes `value` (in the accounting currency,
/// the sign of the item) off an item's control account: a credit for a
/// receivable, a debit for a payable, the other way for a credit item.
fn clearing_line(account_id: Uuid, value: Decimal, receivable: bool, source: Uuid) -> GlLine {
    let credit_side = receivable == value.is_sign_positive();
    let amount = value.abs();
    GlLine {
        account_id,
        debit: if credit_side { Decimal::ZERO } else { amount },
        credit: if credit_side { amount } else { Decimal::ZERO },
        currency: None,
        fx_rate: None,
        memo: Some("Netting".into()),
        source_line_id: Some(source),
        ..GlLine::default()
    }
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct PostInput {
    /// Netting id.
    id: Uuid,
}

pub(crate) struct PostNetting;

#[async_trait]
impl Command for PostNetting {
    type Input = PostInput;
    type Output = DocumentView;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "netting.post",
            "Post a draft netting: each open item it names is settled by the amount given, which \
             may be part of what is open but never more. The receivables settled and the \
             payables settled must come to the same amount. Receivables accounts are credited \
             and payables accounts debited by what each item was booked at; a difference \
             between the two at the items' own rates is a realized exchange difference. \
             Asks the policy netting.post, which may send it for approval. Posting a netting \
             that is already posted returns it unchanged.",
        )
        .from_states(&["draft"])
        .permission("netting:post")
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: PostInput) -> Result<DocumentView> {
        let mut doc = document::lock(ctx, NETTING, input.id, "post").await?;
        if doc.status == "posted" {
            ctx.no_change();
            return document::view(ctx, doc).await;
        }
        if doc.status != "draft" {
            return Err(Error::state(format!(
                "a {} netting cannot be posted",
                doc.status
            )));
        }
        let (legal_party_id, currency) = load_header(&mut *ctx.conn, doc.id).await?;
        let lines = load_lines(&mut *ctx.conn, doc.id).await?;
        let (receivable, payable) = sides(lines.iter().map(|l| (l.kind.as_str(), l.amount)));
        if receivable <= Decimal::ZERO || payable <= Decimal::ZERO {
            return Err(Error::validation(
                "a netting settles receivables against payables: it needs items of both sides, \
                 each side coming to more than zero",
            ));
        }
        if receivable != payable {
            return Err(Error::validation(format!(
                "the receivables settled come to {} and the payables to {}: both sides of a \
                 netting settle the same amount",
                receivable.normalize(),
                payable.normalize()
            )));
        }
        let code: String = sqlx::query_scalar("SELECT code FROM legal_party WHERE id = $1")
            .bind(legal_party_id)
            .fetch_one(&mut *ctx.conn)
            .await?;
        ctx.decide(
            POST_NETTING,
            doc.company_id,
            json!({
                "amount": receivable.normalize().to_string(),
                "currency": currency,
                "legal_party": code,
                "items": lines.len(),
            }),
        )
        .await?;
        let ids: Vec<Uuid> = lines.iter().map(|l| l.open_item_id).collect();
        let items = erpcraft_openitems::lock(&mut *ctx.conn, doc.company_id, &ids).await?;
        if let Some(number) =
            erpcraft_openitems::standing_revaluation(&mut *ctx.conn, &ids, doc.doc_date).await?
        {
            return Err(Error::state(format!(
                "an item this netting settles was revalued by {number}, which is not reversed \
                 on or before the netting's date: reverse the revaluation first"
            )));
        }
        // Checked again now that the items are locked: membership may have
        // changed since the draft was saved.
        let members = members(&mut *ctx.conn, legal_party_id).await?;
        let reads_items = ctx.actor.can("open_item:read", doc.company_id);
        for (line, item) in lines.iter().zip(&items) {
            check_line(line, item, &currency, &members, doc.doc_date, reads_items)?;
        }

        let posting = document::create_posting(ctx, &doc, doc.doc_date, doc.memo.clone()).await?;
        let allocations: Vec<Allocation> = lines
            .iter()
            .map(|l| Allocation {
                open_item_id: l.open_item_id,
                amount: l.amount,
                discount: Decimal::ZERO,
                instalment: None,
            })
            .collect();
        let taken = erpcraft_openitems::settle(&mut *ctx.conn, &posting, &allocations).await?;
        let mut gl = vec![];
        let mut by_source: HashMap<Uuid, Vec<(&'static str, Uuid)>> = HashMap::new();
        for ((line, item), value) in lines.iter().zip(&items).zip(&taken) {
            if value.is_zero() {
                continue;
            }
            gl.push(clearing_line(
                item.account_id,
                *value,
                item.kind == "receivable",
                line.id,
            ));
            let scope = if item.party_type == "vendor" {
                "vendor"
            } else {
                "customer"
            };
            by_source.insert(line.id, vec![(scope, item.party_id)]);
        }
        // Booked at different rates, the two sides differ in value.
        if let Some(difference) = erpcraft_gl::exchange_difference(
            &mut *ctx.conn,
            doc.company_id,
            &gl,
            Some("Exchange difference"),
        )
        .await?
        {
            gl.push(difference);
        }
        if !gl.is_empty() {
            erpcraft_gl::add_scopes(&mut gl, &by_source, &[]);
            erpcraft_gl::post(ctx, &posting, &gl).await?;
        }
        document::transition(ctx, &mut doc, "posted").await?;
        document::view(ctx, doc).await
    }
}

/// A line of a netting against its item, locked: of the legal party, in
/// the netting's currency, dated by the netting, its way, and no more than
/// is open.
fn check_line(
    line: &Line,
    item: &OpenItem,
    currency: &str,
    members: &[(String, Uuid)],
    date: NaiveDate,
    reads_items: bool,
) -> Result<()> {
    let fail = |field: &str, why: String| {
        Err(Error::line(
            "lines",
            line.line_no as usize,
            Some(field),
            why,
        ))
    };
    if !members
        .iter()
        .any(|(t, id)| *t == item.party_type && *id == item.party_id)
    {
        return fail(
            "open_item_id",
            "this item is no longer of a customer or vendor of the netting's legal party".into(),
        );
    }
    if item.currency != currency {
        return fail(
            "open_item_id",
            format!(
                "this item is in {}, the netting in {currency}",
                item.currency
            ),
        );
    }
    if item.doc_date > date {
        return fail(
            "open_item_id",
            format!(
                "an item dated {} cannot be settled by a netting dated {date}",
                item.doc_date
            ),
        );
    }
    if line.amount.is_sign_negative() != item.amount.is_sign_negative() {
        return fail(
            "amount",
            "this item is a credit: what is taken of it is below zero".into(),
        );
    }
    if line.amount.abs() > item.txn_open.abs() {
        return fail(
            "amount",
            if reads_items {
                format!(
                    "only {} is still open on this item, not {}",
                    item.txn_open.normalize(),
                    line.amount.normalize()
                )
            } else {
                format!(
                    "{} is more than is still open on this item",
                    line.amount.normalize()
                )
            },
        );
    }
    Ok(())
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct ReverseInput {
    /// Netting id.
    id: Uuid,
    /// Accounting date of the reversal. Defaults to the date of the
    /// original posting, whose period must then still be open.
    posting_date: Option<NaiveDate>,
    /// Memo of the reversing posting. Defaults to "Reversal of" and the
    /// document number.
    memo: Option<String>,
}

pub(crate) struct ReverseNetting;

#[async_trait]
impl Command for ReverseNetting {
    type Input = ReverseInput;
    type Output = DocumentView;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "netting.reverse",
            "Cancel a posted netting: the items it settled are open again by what it settled, \
             and its general ledger entries are reversed.",
        )
        .from_states(&["posted"])
        .destructive()
        .permission("netting:reverse")
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: ReverseInput) -> Result<DocumentView> {
        let mut doc = document::lock(ctx, NETTING, input.id, "reverse").await?;
        if doc.status == "reversed" {
            ctx.no_change();
            return document::view(ctx, doc).await;
        }
        if doc.status != "posted" {
            return Err(Error::state(format!(
                "a {} netting cannot be reversed",
                doc.status
            )));
        }
        let original = document::original_posting(&mut *ctx.conn, &doc).await?;
        let memo = input
            .memo
            .or_else(|| doc.number.as_ref().map(|n| format!("Reversal of {n}")));
        document::reverse_posting(ctx, original.id, input.posting_date, memo).await?;
        document::transition(ctx, &mut doc, "reversed").await?;
        document::view(ctx, doc).await
    }
}

// ------------------------------------------------------------- proposal

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct ProposalInput {
    /// The company whose open items are looked at.
    company_id: Uuid,
    /// Only this legal party. All legal parties with something to net when
    /// omitted.
    legal_party_id: Option<Uuid>,
}

#[derive(Serialize, JsonSchema, sqlx::FromRow)]
pub(crate) struct ProposalRow {
    legal_party_id: Uuid,
    /// The legal party's code and name.
    code: String,
    name: String,
    /// The currency of the items.
    currency: String,
    /// What the legal party's records owe the company, debts less credits,
    /// in that currency.
    receivable_open: Decimal,
    /// What the company owes them, debts less credits.
    payable_open: Decimal,
    /// What a netting could settle on each side: the smaller of the two,
    /// zero when either side comes to nothing.
    nettable: Decimal,
}

#[derive(Serialize, JsonSchema)]
pub(crate) struct ProposalOutput {
    rows: Vec<ProposalRow>,
}

pub(crate) struct Proposal;

#[async_trait]
impl Command for Proposal {
    type Input = ProposalInput;
    type Output = ProposalOutput;

    fn spec(&self) -> CommandSpec {
        CommandSpec::query(
            "netting.proposal",
            "What could be netted: per legal party (a business kept as both a customer and a \
             vendor) and currency, what its customer records owe the company, what the company \
             owes its vendor records, and the amount a netting could settle on each side. \
             Draft a netting of it with netting.draft.",
        )
        .report("Netting proposal")
        .permission("open_item:read")
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: ProposalInput) -> Result<ProposalOutput> {
        ctx.require("open_item:read", input.company_id)?;
        let rows: Vec<ProposalRow> = sqlx::query_as(
            "SELECT lp.id AS legal_party_id, lp.code, lp.name, i.currency,
                    COALESCE(sum(i.txn_amount - i.txn_settled) FILTER (WHERE i.kind = 'receivable'), 0)
                        AS receivable_open,
                    COALESCE(sum(i.txn_amount - i.txn_settled) FILTER (WHERE i.kind = 'payable'), 0)
                        AS payable_open,
                    GREATEST(LEAST(
                        COALESCE(sum(i.txn_amount - i.txn_settled) FILTER (WHERE i.kind = 'receivable'), 0),
                        COALESCE(sum(i.txn_amount - i.txn_settled) FILTER (WHERE i.kind = 'payable'), 0)),
                        0) AS nettable
             FROM legal_party lp
             JOIN legal_party_member m ON m.legal_party_id = lp.id
             JOIN open_item i ON i.party_type = m.party_type AND i.party_id = m.party_id
             WHERE i.company_id = $1 AND i.txn_settled <> i.txn_amount
               AND ($2::uuid IS NULL OR lp.id = $2)
             GROUP BY lp.id, lp.code, lp.name, i.currency
             ORDER BY lp.code, i.currency",
        )
        .bind(input.company_id)
        .bind(input.legal_party_id)
        .fetch_all(&mut *ctx.conn)
        .await?;
        let rows = rows
            .into_iter()
            .filter(|r| input.legal_party_id.is_some() || r.nettable > Decimal::ZERO)
            .collect();
        Ok(ProposalOutput { rows })
    }
}

// ----------------------------------------------------------------- draft

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct DraftInput {
    /// The company whose open items are netted.
    company_id: Uuid,
    /// The legal party whose customer and vendor records are netted.
    legal_party_id: Uuid,
    /// The currency of the items to net. The accounting currency when
    /// omitted.
    currency: Option<String>,
    /// What each side settles. As much as both sides have open when
    /// omitted.
    amount: Option<Decimal>,
    /// Date of the netting. Today when omitted.
    doc_date: Option<NaiveDate>,
}

pub(crate) struct DraftNetting;

#[async_trait]
impl Command for DraftNetting {
    type Input = DraftInput;
    type Output = DocumentView;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "netting.draft",
            "Draft a netting for a legal party: its customers' open invoices against its \
             vendors' open invoices in one currency, oldest due first on each side, up to \
             `amount` (as much as both sides have open when omitted; the last item of each \
             side may be settled in part). Nothing is posted: check it, then post it with \
             netting.post.",
        )
        .label("Net")
        .permission("netting:create")
        .creates(NETTING)
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: DraftInput) -> Result<DocumentView> {
        ctx.require("open_item:read", input.company_id)?;
        let found: bool =
            sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM legal_party WHERE id = $1)")
                .bind(input.legal_party_id)
                .fetch_one(&mut *ctx.conn)
                .await?;
        if !found {
            return Err(Error::not_found("legal party"));
        }
        let currency = match input.currency {
            Some(currency) => currency,
            None => {
                erpcraft_kernel::company::base_currency(&mut *ctx.conn, input.company_id).await?
            }
        };
        let date = input
            .doc_date
            .unwrap_or_else(|| erpcraft_kernel::Utc::now().date_naive());
        // Debts still open, oldest due first.
        let open: Vec<(Uuid, String, Decimal)> = sqlx::query_as(
            "SELECT i.id, i.kind, i.txn_amount - i.txn_settled
             FROM open_item i
             JOIN legal_party_member m ON m.party_type = i.party_type AND m.party_id = i.party_id
             WHERE m.legal_party_id = $1 AND i.company_id = $2 AND i.currency = $3
               AND i.txn_amount > 0 AND i.txn_settled < i.txn_amount AND i.doc_date <= $4
             ORDER BY COALESCE(i.due_date, i.doc_date), i.doc_date, i.id",
        )
        .bind(input.legal_party_id)
        .bind(input.company_id)
        .bind(&currency)
        .bind(date)
        .fetch_all(&mut *ctx.conn)
        .await?;
        let (receivable, payable) =
            sides(open.iter().map(|(_, kind, open)| (kind.as_str(), *open)));
        let most = receivable.min(payable);
        if most <= Decimal::ZERO {
            return Err(Error::validation(format!(
                "nothing to net in {currency}: the legal party needs open invoices on both sides"
            )));
        }
        let amount = input.amount.unwrap_or(most);
        if amount <= Decimal::ZERO || amount > most {
            return Err(Error::validation(format!(
                "between 0 and {} can be netted",
                most.normalize()
            ))
            .with_field("amount"));
        }
        let mut lines = vec![];
        for side in ["receivable", "payable"] {
            let mut left = amount;
            for (id, kind, open) in &open {
                if kind != side || left.is_zero() {
                    continue;
                }
                let take = (*open).min(left);
                left -= take;
                lines.push(json!({ "open_item_id": id, "amount": take }));
            }
        }
        document::create(
            ctx,
            document::NewDocument {
                doc_type: NETTING.into(),
                company_id: input.company_id,
                doc_date: date,
                memo: None,
                body: json!({
                    "legal_party_id": input.legal_party_id,
                    "currency": currency,
                    "lines": lines,
                }),
            },
        )
        .await
    }
}

// ------------------------------------------------------------- statement

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct StatementInput {
    /// The company whose open items are shown.
    company_id: Uuid,
    /// The legal party.
    legal_party_id: Uuid,
    /// Also list items that are fully settled or were called off.
    #[serde(default)]
    include_settled: bool,
}

#[derive(Serialize, JsonSchema, sqlx::FromRow)]
pub(crate) struct StatementItem {
    open_item_id: Uuid,
    /// `receivable` (the party owes the company) or `payable` (the company
    /// owes the party).
    kind: String,
    /// The record the item is of: `customer` or `vendor`, and its id.
    party_type: String,
    party_id: Uuid,
    doc_date: NaiveDate,
    due_date: Option<NaiveDate>,
    currency: String,
    /// The item's amount and what is still open of it, in its currency.
    amount: Decimal,
    open: Decimal,
    /// The document that created the item; absent for a caller who may not
    /// read it.
    document_id: Option<Uuid>,
    doc_type: Option<String>,
    number: Option<String>,
}

#[derive(Serialize, JsonSchema)]
pub(crate) struct StatementTotal {
    currency: String,
    /// What the legal party owes the company, debts less credits.
    receivable_open: Decimal,
    /// What the company owes the legal party, debts less credits.
    payable_open: Decimal,
    /// Receivable less payable: more than zero when the legal party owes
    /// the company on balance.
    net: Decimal,
}

#[derive(Serialize, JsonSchema)]
pub(crate) struct StatementOutput {
    legal_party_id: Uuid,
    code: String,
    name: String,
    /// Its customer and vendor records.
    members: Vec<StatementMember>,
    /// Receivables first, then payables, each oldest first.
    items: Vec<StatementItem>,
    /// Per currency.
    totals: Vec<StatementTotal>,
}

#[derive(Serialize, JsonSchema, sqlx::FromRow)]
pub(crate) struct StatementMember {
    /// `customer` or `vendor`.
    party_type: String,
    party_id: Uuid,
}

pub(crate) struct Statement;

#[async_trait]
impl Command for Statement {
    type Input = StatementInput;
    type Output = StatementOutput;

    fn spec(&self) -> CommandSpec {
        CommandSpec::query(
            "legal_party.statement",
            "A statement of one legal party (a business kept as both a customer and a vendor): \
             the open items of all its customer and vendor records, receivables and payables \
             together, with what is open on each side and the balance per currency.",
        )
        .report("Legal party statement")
        .permission("open_item:read")
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: StatementInput) -> Result<StatementOutput> {
        ctx.require("open_item:read", input.company_id)?;
        let party: Option<(String, String)> =
            sqlx::query_as("SELECT code, name FROM legal_party WHERE id = $1")
                .bind(input.legal_party_id)
                .fetch_optional(&mut *ctx.conn)
                .await?;
        let (code, name) = party.ok_or_else(|| Error::not_found("legal party"))?;
        let members: Vec<StatementMember> = sqlx::query_as(
            "SELECT party_type, party_id FROM legal_party_member WHERE legal_party_id = $1
             ORDER BY party_type, party_id",
        )
        .bind(input.legal_party_id)
        .fetch_all(&mut *ctx.conn)
        .await?;
        let mut items: Vec<StatementItem> = sqlx::query_as(
            "SELECT i.id AS open_item_id, i.kind, i.party_type, i.party_id, i.doc_date, i.due_date,
                    i.currency, i.txn_amount AS amount, i.txn_amount - i.txn_settled AS open,
                    d.id AS document_id, d.doc_type, d.number
             FROM open_item i
             JOIN legal_party_member m ON m.party_type = i.party_type AND m.party_id = i.party_id
             JOIN posting p ON p.id = i.posting_id
             JOIN document d ON d.id = p.document_id
             WHERE m.legal_party_id = $1 AND i.company_id = $2
               AND ($3 OR i.txn_settled <> i.txn_amount)
             ORDER BY i.kind DESC, i.doc_date, i.id",
        )
        .bind(input.legal_party_id)
        .bind(input.company_id)
        .bind(input.include_settled)
        .fetch_all(&mut *ctx.conn)
        .await?;
        let documents: Vec<Uuid> = items.iter().filter_map(|i| i.document_id).collect();
        let readable = document::readable(ctx, &documents).await?;
        for item in &mut items {
            if !item.document_id.is_some_and(|id| readable.contains(&id)) {
                item.document_id = None;
                item.doc_type = None;
                item.number = None;
            }
        }
        let mut totals: Vec<StatementTotal> = vec![];
        for item in &items {
            let total = match totals.iter_mut().find(|t| t.currency == item.currency) {
                Some(total) => total,
                None => {
                    totals.push(StatementTotal {
                        currency: item.currency.clone(),
                        receivable_open: Decimal::ZERO,
                        payable_open: Decimal::ZERO,
                        net: Decimal::ZERO,
                    });
                    totals.last_mut().expect("just pushed")
                }
            };
            if item.kind == "receivable" {
                total.receivable_open += item.open;
            } else {
                total.payable_open += item.open;
            }
            total.net = total.receivable_open - total.payable_open;
        }
        totals.sort_by(|a, b| a.currency.cmp(&b.currency));
        Ok(StatementOutput {
            legal_party_id: input.legal_party_id,
            code,
            name,
            members,
            items,
            totals,
        })
    }
}
