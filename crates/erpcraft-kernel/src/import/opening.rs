//! The opening position check: `import.opening_check`.
//!
//! Before a cutover's opening balances are posted, the detail loaded
//! beside them must add up to them: what customers owe to the receivables
//! accounts, what is owed to vendors to the payables accounts, what stock
//! is worth to the inventory accounts, and what fixed assets are still
//! worth to their accounts. The check puts each subledger beside the
//! general ledger at the cutover day, account by account, with the
//! opening entry that is still to be posted added to the ledger, and
//! shows every difference.
//!
//! The kernel keeps none of these ledgers: it reads each through the
//! report its module offers (`open_item.list`, `stock.on_hand`,
//! `asset.register`, `gl.trial_balance`), as the caller and with their
//! rights. A module that is not installed, or a report the caller may not
//! read, leaves its subledger out, and the answer says so.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use async_trait::async_trait;
use chrono::NaiveDate;
use erpcraft_core::{Decimal, Error, Result};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::command::{Command, CommandSpec, Ctx, Options, Origin};

/// A page of `open_item.list`.
const PAGE: i64 = 500;
/// The most open items read for one kind.
const MAX_OPEN_ITEMS: i64 = 1_000_000;

fn dec(value: &Value) -> Decimal {
    match value {
        Value::String(text) => text.parse().unwrap_or_default(),
        Value::Number(n) => n.to_string().parse().unwrap_or_default(),
        _ => Decimal::ZERO,
    }
}

fn uuid(value: &Value) -> Option<Uuid> {
    value.as_str().and_then(|s| s.parse().ok())
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct OpeningRef {
    /// Its document type, such as `journal_entry`.
    doc_type: String,
    /// The document.
    id: Uuid,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct OpeningInput {
    /// The company being taken over.
    #[schemars(extend("x-field-type" = { "kind": "link", "entity": "company", "key": "id" }))]
    company_id: Uuid,
    /// The cutover day: the ledgers as they stood at its end.
    as_of: NaiveDate,
    /// The opening entry still to be posted, such as a draft journal entry
    /// of the old trial balance: its lines (account, debit, credit) are
    /// added to the ledger. One that has posted is in the ledger already
    /// and is not added again.
    opening: Option<OpeningRef>,
}

/// One subledger, and whether it was read.
#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct SourceView {
    /// `receivables`, `payables`, `stock` or `fixed_assets`.
    source: String,
    /// The report it was read through.
    command: String,
    /// Whether it was read; when not, `note` says why.
    included: bool,
    /// Its total, debit less credit, in the accounting currency.
    total: Decimal,
    #[serde(skip_serializing_if = "Option::is_none")]
    note: Option<String>,
}

/// One account the subledgers put a value on.
#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct AccountView {
    account_id: Uuid,
    code: Option<String>,
    name: Option<String>,
    /// The subledgers that put a value on it.
    sources: Vec<String>,
    /// What they put on it, debit less credit.
    subledger: Decimal,
    /// Its balance in the general ledger at the end of the day, debit less
    /// credit.
    ledger: Decimal,
    /// What the opening entry still to be posted puts on it.
    opening: Decimal,
    /// Ledger and opening entry together: the balance once it is posted.
    expected: Decimal,
    /// Subledger less expected: zero when they agree.
    difference: Decimal,
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct OpeningOutput {
    company_id: Uuid,
    as_of: NaiveDate,
    /// The accounting currency, which every amount is in.
    currency: Option<String>,
    sources: Vec<SourceView>,
    /// The accounts the subledgers put values on, by code.
    accounts: Vec<AccountView>,
    /// The sum of every difference.
    total_difference: Decimal,
    /// Every account agrees with the subledgers read.
    ties: bool,
    /// The opening entry has posted already: its lines are in `ledger`.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    opening_posted: bool,
}

pub(super) struct OpeningCheck;

/// Run a report as the caller.
async fn read(ctx: &Ctx<'_>, command: &str, input: Value) -> Result<Value> {
    crate::command::execute(
        ctx.kernel,
        ctx.actor,
        command,
        input,
        Options {
            origin: Origin::Api,
            ..Options::default()
        },
    )
    .await
}

/// The values one subledger puts on accounts, or why it was not read.
type Read = std::result::Result<BTreeMap<Uuid, Decimal>, String>;

fn why(error: Error) -> String {
    match error {
        Error::Forbidden(_) | Error::NotFound(_) => {
            "you may not read it for this company".to_owned()
        }
        other => other.to_string(),
    }
}

async fn open_items(ctx: &Ctx<'_>, company: Uuid, as_of: NaiveDate, kind: &str) -> Read {
    let mut by_account: BTreeMap<Uuid, Decimal> = BTreeMap::new();
    let sign = if kind == "payable" {
        -Decimal::ONE
    } else {
        Decimal::ONE
    };
    let mut offset = 0;
    while offset < MAX_OPEN_ITEMS {
        let page = read(
            ctx,
            "open_item.list",
            json!({ "company_id": company, "kind": kind, "as_of": as_of,
                    "limit": PAGE, "offset": offset }),
        )
        .await
        .map_err(why)?;
        let items = page["items"].as_array().cloned().unwrap_or_default();
        for item in &items {
            if let Some(account) = uuid(&item["account_id"]) {
                *by_account.entry(account).or_default() += sign * dec(&item["carried"]);
            }
        }
        if (items.len() as i64) < PAGE {
            break;
        }
        offset += PAGE;
    }
    Ok(by_account)
}

/// The account rules of a purpose, as `account_for` of the ledger reads
/// them: by the item, then the warehouse, then the company's default.
async fn rules(ctx: &Ctx<'_>, company: Uuid, purpose: &str) -> Result<Vec<Value>> {
    let mut out = vec![];
    let mut offset = 0;
    loop {
        let page = read(
            ctx,
            "entity.list",
            json!({ "entity": "account_rule",
                    "filters": { "company_id": company.to_string(), "purpose": purpose },
                    "limit": PAGE, "offset": offset }),
        )
        .await?;
        let items = page["items"].as_array().cloned().unwrap_or_default();
        let n = items.len() as i64;
        out.extend(items);
        if n < PAGE {
            return Ok(out);
        }
        offset += PAGE;
    }
}

fn account_for(rules: &[Value], item: Option<Uuid>, warehouse: Option<Uuid>) -> Option<Uuid> {
    let find = |scope: Option<(&str, Uuid)>| {
        rules
            .iter()
            .find(|r| match scope {
                Some((ty, id)) => r["scope_type"] == ty && uuid(&r["scope_id"]) == Some(id),
                None => r["scope_type"].is_null(),
            })
            .and_then(|r| uuid(&r["account_id"]))
    };
    item.and_then(|i| find(Some(("item", i))))
        .or_else(|| warehouse.and_then(|w| find(Some(("warehouse", w)))))
        .or_else(|| find(None))
}

async fn stock(ctx: &Ctx<'_>, company: Uuid) -> Read {
    let on_hand = read(ctx, "stock.on_hand", json!({ "company_id": company }))
        .await
        .map_err(why)?;
    if on_hand["total_value"].is_null() {
        return Err("the value of stock is withheld from you".into());
    }
    let mut by_purpose: HashMap<&str, Vec<Value>> = HashMap::new();
    let mut by_account: BTreeMap<Uuid, Decimal> = BTreeMap::new();
    let mut unassigned = Decimal::ZERO;
    for row in on_hand["rows"].as_array().into_iter().flatten() {
        let purpose = if row["transit"].as_bool() == Some(true) {
            "inventory_in_transit"
        } else {
            "inventory"
        };
        if !by_purpose.contains_key(purpose) {
            let found = rules(ctx, company, purpose).await.map_err(why)?;
            by_purpose.insert(purpose, found);
        }
        let account = account_for(
            &by_purpose[purpose],
            uuid(&row["item_id"]),
            uuid(&row["warehouse_id"]),
        );
        match account {
            Some(account) => *by_account.entry(account).or_default() += dec(&row["value"]),
            None => unassigned += dec(&row["value"]),
        }
    }
    if !unassigned.is_zero() {
        return Err(format!(
            "stock worth {unassigned} has no inventory account rule to go by"
        ));
    }
    Ok(by_account)
}

async fn fixed_assets(ctx: &Ctx<'_>, company: Uuid, as_of: NaiveDate) -> Read {
    let register = read(
        ctx,
        "asset.register",
        json!({ "company_id": company, "as_of": as_of }),
    )
    .await
    .map_err(why)?;
    let mut by_account = BTreeMap::new();
    for account in register["accounts"].as_array().into_iter().flatten() {
        if let Some(id) = uuid(&account["account_id"]) {
            *by_account.entry(id).or_default() += dec(&account["register"]);
        }
    }
    Ok(by_account)
}

#[async_trait]
impl Command for OpeningCheck {
    type Input = OpeningInput;
    type Output = OpeningOutput;

    fn spec(&self) -> CommandSpec {
        CommandSpec::query(
            "import.opening_check",
            "Before the opening balances of a cutover are posted: open receivables, open \
             payables, stock value and fixed assets' book value, account by account, beside \
             the general ledger at the end of the cutover day with the opening entry still to \
             be posted added, and the difference on each account. Each subledger is read \
             through its module's report with your rights; one not installed, or that you may \
             not read, is listed as left out. Stock is as it stands now. Nothing is changed.",
        )
        .report("Opening position check")
        .resource("import")
        .target(false)
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: OpeningInput) -> Result<OpeningOutput> {
        let company = input.company_id;
        ctx.actor.require(super::RUN, company)?;
        let registry = ctx.kernel.registry();
        if !registry.has_command("gl.trial_balance") {
            return Err(Error::state(
                "the general ledger is not installed: there is nothing to check against",
            ));
        }
        let ledger = read(
            ctx,
            "gl.trial_balance",
            json!({ "company_id": company, "as_of": input.as_of }),
        )
        .await?;
        let mut names: HashMap<Uuid, (String, String)> = HashMap::new();
        let mut balances: HashMap<Uuid, Decimal> = HashMap::new();
        for row in ledger["rows"].as_array().into_iter().flatten() {
            if let Some(id) = uuid(&row["account_id"]) {
                *balances.entry(id).or_default() += dec(&row["balance"]);
                names.insert(
                    id,
                    (
                        row["code"].as_str().unwrap_or_default().to_owned(),
                        row["name"].as_str().unwrap_or_default().to_owned(),
                    ),
                );
            }
        }

        // The opening entry, when it has not posted.
        let mut opening: HashMap<Uuid, Decimal> = HashMap::new();
        let mut opening_posted = false;
        if let Some(entry) = &input.opening {
            let doc = read(
                ctx,
                "document.get",
                json!({ "doc_type": entry.doc_type, "id": entry.id }),
            )
            .await
            .map_err(|e| e.with_field("opening"))?;
            if doc["company_id"].as_str() != Some(company.to_string().as_str()) {
                return Err(Error::field("opening", "is a document of another company"));
            }
            let posted = doc["postings"]
                .as_array()
                .is_some_and(|p| p.iter().any(|p| p["reverses_id"].is_null()));
            if posted {
                opening_posted = true;
            } else {
                for line in doc["body"]["lines"].as_array().into_iter().flatten() {
                    let Some(account) = uuid(&line["account_id"]) else {
                        continue;
                    };
                    let rate = match &line["fx_rate"] {
                        Value::Null => Decimal::ONE,
                        rate => dec(rate),
                    };
                    *opening.entry(account).or_default() +=
                        (dec(&line["debit"]) - dec(&line["credit"])) * rate;
                }
            }
        }

        // Each subledger, as far as it can be read.
        let mut sources = vec![];
        let mut by_account: BTreeMap<Uuid, (Decimal, BTreeSet<String>)> = BTreeMap::new();
        let plan: [(&str, &str); 4] = [
            ("receivables", "open_item.list"),
            ("payables", "open_item.list"),
            ("stock", "stock.on_hand"),
            ("fixed_assets", "asset.register"),
        ];
        for (source, command) in plan {
            let found: Read = if !registry.has_command(command) {
                Err("its module is not installed".into())
            } else {
                match source {
                    "receivables" => open_items(ctx, company, input.as_of, "receivable").await,
                    "payables" => open_items(ctx, company, input.as_of, "payable").await,
                    "stock" => stock(ctx, company).await,
                    _ => fixed_assets(ctx, company, input.as_of).await,
                }
            };
            match found {
                Ok(values) => {
                    let total = values.values().copied().sum();
                    for (account, value) in values {
                        let entry = by_account.entry(account).or_default();
                        entry.0 += value;
                        entry.1.insert(source.to_owned());
                    }
                    sources.push(SourceView {
                        source: source.into(),
                        command: command.into(),
                        included: true,
                        total,
                        note: (source == "stock").then(|| "as it stands now".to_owned()),
                    });
                }
                Err(note) => sources.push(SourceView {
                    source: source.into(),
                    command: command.into(),
                    included: false,
                    total: Decimal::ZERO,
                    note: Some(note),
                }),
            }
        }

        let mut accounts: Vec<AccountView> = by_account
            .into_iter()
            .map(|(account, (subledger, sources))| {
                let ledger = balances.get(&account).copied().unwrap_or_default();
                let opening = opening.get(&account).copied().unwrap_or_default();
                let expected = ledger + opening;
                AccountView {
                    account_id: account,
                    code: names.get(&account).map(|n| n.0.clone()),
                    name: names.get(&account).map(|n| n.1.clone()),
                    sources: sources.into_iter().collect(),
                    subledger,
                    ledger,
                    opening,
                    expected,
                    difference: subledger - expected,
                }
            })
            .collect();
        accounts.sort_by(|a, b| a.code.cmp(&b.code).then(a.account_id.cmp(&b.account_id)));
        let total_difference = accounts.iter().map(|a| a.difference).sum();
        Ok(OpeningOutput {
            company_id: company,
            as_of: input.as_of,
            currency: ledger["currency"].as_str().map(str::to_owned),
            ties: accounts.iter().all(|a| a.difference.is_zero()),
            sources,
            accounts,
            total_difference,
            opening_posted,
        })
    }
}
