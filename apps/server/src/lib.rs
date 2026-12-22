//! Assembles the reference ERP: the kernel plus the in-tree modules.

use std::path::Path;
use std::time::Duration;

use axum::Router;
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use erpcraft_kernel::maintenance::{self, Retention};
use erpcraft_kernel::{Kernel, KernelBuilder, PgPool, Result, outbox, scheduler};
use tower_http::catch_panic::CatchPanicLayer;
use tower_http::trace::TraceLayer;

mod ui;
pub mod verify;

/// A kernel builder holding every in-tree module, in dependency order.
/// An installation adds its own modules after these.
pub fn modules(pool: PgPool) -> KernelBuilder {
    Kernel::builder(pool)
        .module(erpcraft_auth::AuthModule)
        .module(erpcraft_gl::GlModule)
        .module(erpcraft_accounting::AccountingModule)
        .module(erpcraft_stock::StockModule)
        .module(erpcraft_inventory::InventoryModule)
        .module(erpcraft_openitems::OpenItemsModule)
        .module(erpcraft_tax::TaxModule)
        .module(erpcraft_pricing::PricingModule)
        .module(erpcraft_purchasing::PurchasingModule)
        .module(erpcraft_sales::SalesModule)
        .module(erpcraft_payments::PaymentsModule)
        .module(erpcraft_manufacturing::ManufacturingModule)
        .module(erpcraft_costing::CostingModule)
        .module(erpcraft_webhooks::WebhooksModule::from_env())
        .module(erpcraft_printing::PrintingModule)
        .module(erpcraft_setup::SetupModule)
        .module(erpcraft_banking::BankingModule)
        .module(erpcraft_assets::AssetsModule)
        .module(erpcraft_party::PartyModule)
        .module(erpcraft_einvoice::EinvoiceModule)
        .module(erpcraft_planning::PlanningModule)
        .module(erpcraft_intercompany::IntercompanyModule)
        .module(erpcraft_mail::MailModule::from_env())
        .module(erpcraft_payment_runs::PaymentRunsModule)
        .module(erpcraft_collections::CollectionsModule)
        .module(erpcraft_budgets::BudgetsModule)
        .module(erpcraft_quotes::QuotesModule)
        .module(erpcraft_recurring::RecurringModule)
        .module(erpcraft_edi::EdiModule)
        .module(erpcraft_analysis::AnalysisModule)
        .module(erpcraft_commissions::CommissionsModule)
        .module(erpcraft_exports::ExportsModule)
        .module(erpcraft_notifications::NotificationsModule::from_env())
        // Before tasks, which asks it for crews and shifts when present.
        .module(erpcraft_workforce::WorkforceModule)
        .module(erpcraft_tasks::TasksModule)
        .module(erpcraft_comments::CommentsModule)
        .module(erpcraft_connectors::ConnectorsModule::from_env())
        .module(erpcraft_warehouse::WarehouseModule)
        .module(erpcraft_quality::QualityModule)
        .module(erpcraft_shipping::ShippingModule)
        .module(erpcraft_formulation::FormulationModule)
        .module(erpcraft_weighing::WeighingModule)
        // After weighing, whose scale tickets it applies when present.
        .module(erpcraft_commodity_contracts::CommodityContractsModule)
        // After commodity contracts, whose unpriced exposure it nets.
        .module(erpcraft_hedging::HedgingModule)
}

/// The kernel with every in-tree module.
pub fn kernel(pool: PgPool) -> Result<Kernel> {
    modules(pool).build()
}

/// How many events one pass over the outbox takes.
const OUTBOX_BATCH: i64 = 100;
/// How long to wait when the outbox is empty.
const OUTBOX_IDLE: Duration = Duration::from_secs(1);
/// How often expired idempotency keys and old events are removed.
const CLEAN_EVERY: Duration = Duration::from_secs(3600);

/// The work a server does besides answering requests: delivering outbox
/// events, modules' jobs, schedules (unless `ERPCRAFT_SCHEDULER=off` on
/// this server) and cleaning up. Runs until the task is dropped.
pub async fn background(kernel: Kernel) {
    let mut last_clean: Option<tokio::time::Instant> = None;
    let mut last_jobs: Option<tokio::time::Instant> = None;
    let mut last_schedules: Option<tokio::time::Instant> = None;
    let schedules_on = scheduler::enabled();
    if !schedules_on {
        tracing::info!("schedules do not run on this server (ERPCRAFT_SCHEDULER=off)");
    }
    // The modules' default schedules for the whole installation, inactive
    // and without a user to run as, so that a person can pick them up.
    match scheduler::install_module_defaults(&kernel).await {
        Ok(0) => {}
        Ok(installed) => tracing::info!(installed, "installed default schedules, inactive"),
        Err(error) => tracing::error!(%error, "default schedules could not be installed"),
    }
    // Documents written before their type kept a summary get one, a batch
    // per pass, until none remain or a batch makes no progress.
    let mut summaries = Summaries::Missing(None);
    loop {
        if let Summaries::Missing(before) = summaries {
            summaries = refresh_summaries(&kernel, before).await;
        }
        // A pass runs as its own task, so a subscriber that panics costs
        // one pass and not the worker.
        let pass = tokio::spawn({
            let kernel = kernel.clone();
            async move { outbox::deliver_batch(&kernel, OUTBOX_BATCH).await }
        });
        let busy = match pass.await {
            Ok(Ok(delivered)) => delivered.total() as i64 == OUTBOX_BATCH,
            Ok(Err(error)) => {
                tracing::error!(%error, "outbox delivery pass failed");
                false
            }
            Err(error) => {
                tracing::error!(%error, "outbox delivery pass panicked");
                false
            }
        };

        // Modules' jobs say how often they run; this is how often they
        // are asked whether they are due.
        if last_jobs.is_none_or(|at| at.elapsed() >= JOBS_EVERY) {
            last_jobs = Some(tokio::time::Instant::now());
            match erpcraft_kernel::jobs::run_due(&kernel).await {
                Ok(ran) if !ran.ran.is_empty() || !ran.failed.is_empty() => {
                    tracing::debug!(?ran, "background jobs ran")
                }
                Ok(_) => {}
                Err(error) => tracing::error!(%error, "background jobs could not run"),
            }
        }
        // Schedules that are due, each locked while it runs, so that the
        // servers share them. Its own task, as the outbox pass.
        if schedules_on && last_schedules.is_none_or(|at| at.elapsed() >= SCHEDULES_EVERY) {
            last_schedules = Some(tokio::time::Instant::now());
            let pass = tokio::spawn({
                let kernel = kernel.clone();
                async move { scheduler::run_due(&kernel, SCHEDULE_BATCH).await }
            });
            match pass.await {
                Ok(Ok(0)) => {}
                Ok(Ok(ran)) => tracing::debug!(ran, "schedules ran"),
                Ok(Err(error)) => tracing::error!(%error, "schedules could not run"),
                Err(error) => tracing::error!(%error, "the schedule pass panicked"),
            }
        }
        if last_clean.is_none_or(|at| at.elapsed() >= CLEAN_EVERY) {
            last_clean = Some(tokio::time::Instant::now());
            match maintenance::clean(&kernel, Retention::default()).await {
                Ok(cleaned) => tracing::debug!(?cleaned, "cleaned up"),
                Err(error) => tracing::error!(%error, "cleanup failed"),
            }
        }
        if !busy {
            tokio::time::sleep(OUTBOX_IDLE).await;
        }
    }
}

/// How often the background task asks modules' jobs whether they are due.
const JOBS_EVERY: std::time::Duration = std::time::Duration::from_secs(15);

/// How often the background task looks for schedules that are due. Cron
/// times are whole minutes.
const SCHEDULES_EVERY: Duration = Duration::from_secs(10);
/// How many schedules one pass runs at most.
const SCHEDULE_BATCH: usize = 10;

/// Documents whose summary one background pass works out.
const SUMMARY_BATCH: i64 = 200;

/// Where the background worker is with missing document summaries.
#[derive(Clone, Copy)]
enum Summaries {
    /// Some may be missing; how many remained after the last batch.
    Missing(Option<i64>),
    Done,
}

/// One batch of missing document summaries. A batch that leaves as many as
/// the one before (a type whose summary comes out empty) ends the work.
async fn refresh_summaries(kernel: &Kernel, before: Option<i64>) -> Summaries {
    let stalled = |remaining: i64| before.is_some_and(|before| remaining >= before);
    match erpcraft_kernel::document::refresh_missing_summaries_batch(kernel, SUMMARY_BATCH).await {
        Ok(done) if done.refreshed == 0 || stalled(done.remaining) => {
            if done.remaining > 0 {
                tracing::warn!(
                    remaining = done.remaining,
                    "document summaries are missing that could not be worked out now"
                );
            }
            Summaries::Done
        }
        Ok(done) => {
            tracing::info!(
                refreshed = done.refreshed,
                remaining = done.remaining,
                "worked out missing document summaries"
            );
            if done.remaining > 0 {
                Summaries::Missing(Some(done.remaining))
            } else {
                Summaries::Done
            }
        }
        Err(error) => {
            tracing::error!(%error, "working out missing document summaries failed");
            Summaries::Done
        }
    }
}

/// The HTTP API, the sign-in routes, the MCP endpoint and the AS2
/// endpoint (`POST /edi/as2`) on one router.
pub fn app(kernel: Kernel) -> Router {
    app_with_ui(kernel, None)
}

/// Like [`app`], and when `ui_dir` is given also the admin UI: the
/// directory holds its built files (`ui/dist`), `index.html` among them.
/// Without it, `/` is the JSON index and unknown paths are JSON errors.
pub fn app_with_ui(kernel: Kernel, ui_dir: Option<&Path>) -> Router {
    let api = match ui_dir {
        Some(dir) => ui::serve(erpcraft_api::routes(kernel.clone()), dir),
        None => erpcraft_api::router(kernel.clone()),
    };
    catch_panics(
        api.merge(erpcraft_auth::router(kernel.clone()))
            .merge(erpcraft_edi::as2::server::router(kernel.clone()))
            .merge(erpcraft_mcp::router(kernel))
            .layer(TraceLayer::new_for_http()),
    )
}

/// `router`, with a panic in any handler answered as the API answers any
/// internal error, a JSON 500 whose detail stays in the log, instead of a
/// dropped connection. The outermost layer, so it also covers the others.
pub fn catch_panics(router: Router) -> Router {
    router.layer(CatchPanicLayer::custom(panic_response))
}

fn panic_response(panic: Box<dyn std::any::Any + Send + 'static>) -> Response {
    let detail = panic
        .downcast_ref::<String>()
        .map(String::as_str)
        .or_else(|| panic.downcast_ref::<&str>().copied())
        .unwrap_or("a panic without a message");
    tracing::error!(detail, "a request handler panicked");
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        [(header::CONTENT_TYPE, "application/json")],
        r#"{"error":{"code":"internal","message":"internal error"}}"#,
    )
        .into_response()
}
