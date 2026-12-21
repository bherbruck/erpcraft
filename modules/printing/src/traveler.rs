//! Travelers (#5): the sheet that goes with an order through the shop,
//! with one code per operation. Scanning an operation's code at a station
//! offers what may be done with that operation now (start it, finish it),
//! through the actions the order's module declares (`scan.resolve`).
//!
//! The operations come from the order's module, through its
//! `<doc_type>.progress` query run as the caller: whatever document type
//! lists its operations that way (`operations: [{line_no, seq, …}]`) gets
//! a traveler. Each operation's code is a code row naming the order and
//! the operation's line number, made the first time a traveler is printed
//! (which takes the right to update the order) and the same afterwards.

use base64::Engine;
use erpcraft_kernel::command::{Options, execute};
use erpcraft_kernel::{
    Command, CommandSpec, Ctx, Error, JsonSchema, Result, async_trait, schemars,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::label_pdf::{self, Item};

const PAGE_W: f32 = 210.0;
const PAGE_H: f32 = 297.0;
const ROW_H: f32 = 30.0;
const MAX_OPERATIONS: usize = 500;

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct TravelerInput {
    /// The document type of the order; production_order unless set.
    doc_type: Option<String>,
    /// The order.
    id: Uuid,
    /// A printer to queue the traveler on as well (one that prints PDF).
    printer_id: Option<Uuid>,
}

#[derive(Serialize, JsonSchema)]
pub(crate) struct TravelerOutput {
    /// The traveler as a PDF, in base64.
    pdf: String,
    /// The order's code.
    code: String,
    /// Each operation's code.
    operations: Vec<OperationCode>,
    /// The print job, when a printer was given.
    print_job: Option<crate::labels::PrintJob>,
}

#[derive(Serialize, JsonSchema)]
pub(crate) struct OperationCode {
    line_no: i32,
    seq: Option<i64>,
    code: String,
}

pub(crate) struct Traveler;

#[async_trait]
impl Command for Traveler {
    type Input = TravelerInput;
    type Output = TravelerOutput;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "traveler.render",
            "Make the traveler of an order: a PDF with the order's code and one code per \
             operation, as the order's module lists them. Scanning an operation's code offers \
             to start or finish it. Codes are made the first time (which takes the right to \
             update the order) and the same afterwards. With a printer, it is queued there too.",
        )
        .label("Traveler")
        .resource("code")
        .target(false)
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: TravelerInput) -> Result<TravelerOutput> {
        let doc_type = input
            .doc_type
            .as_deref()
            .map(str::trim)
            .unwrap_or("production_order")
            .to_owned();
        let query = format!("{doc_type}.progress");
        if !ctx.kernel.registry().has_command(&query) {
            return Err(Error::field(
                "doc_type",
                format!("'{doc_type}' does not list its operations ({query})"),
            ));
        }
        let Some(reached) = erpcraft_kernel::code::reach(ctx, &doc_type, input.id, "read").await?
        else {
            return Err(Error::not_found(&doc_type));
        };
        let progress = execute(
            ctx.kernel,
            ctx.actor,
            &query,
            json!({ "id": input.id }),
            Options::default(),
        )
        .await?;
        let number = progress
            .get("number")
            .and_then(Value::as_str)
            .map_or_else(|| input.id.to_string(), str::to_owned);
        let rows = progress
            .get("operations")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        if rows.is_empty() {
            return Err(Error::state(
                "the order has no operations: it is not released or not tracked by operation",
            ));
        }
        if rows.len() > MAX_OPERATIONS {
            return Err(Error::state(
                "the order has too many operations for one traveler",
            ));
        }

        let order_code =
            erpcraft_kernel::code::ensure(ctx, &doc_type, input.id, None, "code128", "T").await?;
        let mut operations = Vec::new();
        let mut pages: Vec<Vec<Item>> = vec![vec![]];
        let header = |page: &mut Vec<Item>, code: &str| {
            page.push(Item::Text {
                x: 15.0,
                y: 20.0,
                size: 16.0,
                bold: true,
                text: format!("Traveler {number}"),
            });
            page.push(Item::Barcode {
                x: 15.0,
                y: 25.0,
                height: 12.0,
                module: 0.33,
                data: code.to_owned(),
                gs1: false,
            });
            page.push(Item::Text {
                x: 15.0,
                y: 42.0,
                size: 8.0,
                bold: false,
                text: code.to_owned(),
            });
        };
        header(pages.last_mut().expect("one page"), &order_code.value);
        let mut y = 52.0;
        for row in &rows {
            let Some(line_no) = row
                .get("line_no")
                .and_then(Value::as_i64)
                .and_then(|n| i32::try_from(n).ok())
            else {
                continue;
            };
            let seq = row.get("seq").and_then(Value::as_i64);
            let code = erpcraft_kernel::code::ensure(
                ctx,
                &doc_type,
                input.id,
                Some(line_no),
                "code128",
                "T",
            )
            .await?;
            if y + ROW_H > PAGE_H - 15.0 {
                pages.push(vec![]);
                header(pages.last_mut().expect("a page"), &order_code.value);
                y = 52.0;
            }
            let text = |key: &str| row.get(key).and_then(Value::as_str).unwrap_or_default();
            let title = [
                format!("Operation {}", seq.unwrap_or(i64::from(line_no))),
                text("work_center_code").to_owned(),
                text("description").to_owned(),
            ]
            .into_iter()
            .filter(|t| !t.is_empty())
            .collect::<Vec<_>>()
            .join("  ");
            let page = pages.last_mut().expect("a page");
            page.push(Item::Text {
                x: 15.0,
                y: y + 4.0,
                size: 11.0,
                bold: true,
                text: title.chars().take(90).collect(),
            });
            page.push(Item::Barcode {
                x: 15.0,
                y: y + 7.0,
                height: 14.0,
                module: 0.33,
                data: code.value.clone(),
                gs1: false,
            });
            page.push(Item::Text {
                x: 15.0,
                y: y + 25.0,
                size: 8.0,
                bold: false,
                text: code.value.clone(),
            });
            y += ROW_H;
            operations.push(OperationCode {
                line_no,
                seq,
                code: code.value,
            });
        }
        let pdf = label_pdf::render(&pages, PAGE_W, PAGE_H, &format!("Traveler {number}"))
            .map_err(|e| Error::validation(format!("the traveler cannot be drawn: {e}")))?;
        let print_job = match input.printer_id {
            Some(printer) => Some(
                crate::labels::queue(
                    ctx,
                    printer,
                    "pdf",
                    pdf.clone(),
                    1,
                    Some((&doc_type, input.id, reached.company_id)),
                    None,
                )
                .await?,
            ),
            None => None,
        };
        Ok(TravelerOutput {
            pdf: base64::engine::general_purpose::STANDARD.encode(&pdf),
            code: order_code.value,
            operations,
            print_job,
        })
    }
}
