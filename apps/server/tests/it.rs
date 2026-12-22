//! The server's integration tests, built as one binary: one link and one
//! file on disk instead of one per test file. Each test still gets its own
//! database (`common::TestApp`). Files that change process-wide state
//! (environment variables, the global tracing subscriber) stay binaries of
//! their own, listed as `[[test]]` in Cargo.toml.

mod common;

#[path = "account_rules.rs"]
mod account_rules;
#[path = "analysis.rs"]
mod analysis;
#[path = "api_contract.rs"]
mod api_contract;
#[path = "approval_sensitive.rs"]
mod approval_sensitive;
#[path = "approvals.rs"]
mod approvals;
#[path = "assets.rs"]
mod assets;
#[path = "audit.rs"]
mod audit;
#[path = "banking.rs"]
mod banking;
#[path = "batch.rs"]
mod batch;
#[path = "blockers.rs"]
mod blockers;
#[path = "budgets.rs"]
mod budgets;
#[path = "client_policy.rs"]
mod client_policy;
#[path = "command_origin.rs"]
mod command_origin;
#[path = "commissions.rs"]
mod commissions;
#[path = "consolidation.rs"]
mod consolidation;
#[path = "counts.rs"]
mod counts;
#[path = "currency.rs"]
mod currency;
#[path = "dimensions.rs"]
mod dimensions;
#[path = "document_bodies.rs"]
mod document_bodies;
#[path = "edifact.rs"]
mod edifact;
#[path = "entities.rs"]
mod entities;
#[path = "error_translations.rs"]
mod error_translations;
#[path = "exports.rs"]
mod exports;
#[path = "external_keys.rs"]
mod external_keys;
#[path = "follow_on.rs"]
mod follow_on;
#[path = "intercompany.rs"]
mod intercompany;
#[path = "ledger.rs"]
mod ledger;
#[path = "ledger_trigger.rs"]
mod ledger_trigger;
#[path = "lines.rs"]
mod lines;
#[path = "list_conditions.rs"]
mod list_conditions;
#[path = "list_indexes.rs"]
mod list_indexes;
#[path = "lists.rs"]
mod lists;
#[path = "lots.rs"]
mod lots;
#[path = "manufacturing.rs"]
mod manufacturing;
#[path = "metadata.rs"]
mod metadata;
#[path = "mrp.rs"]
mod mrp;
#[path = "negative_stock.rs"]
mod negative_stock;
#[path = "numbering.rs"]
mod numbering;
#[path = "operations.rs"]
mod operations;
#[path = "outbox.rs"]
mod outbox;
#[path = "panics.rs"]
mod panics;
#[path = "party.rs"]
mod party;
#[path = "payloads.rs"]
mod payloads;
#[path = "payments.rs"]
mod payments;
#[path = "permissions.rs"]
mod permissions;
#[path = "planning.rs"]
mod planning;
#[path = "policies.rs"]
mod policies;
#[path = "pricing.rs"]
mod pricing;
#[path = "printing.rs"]
mod printing;
#[path = "printing_de.rs"]
mod printing_de;
#[path = "printing_fr.rs"]
mod printing_fr;
#[path = "purchasing.rs"]
mod purchasing;
#[path = "queues.rs"]
mod queues;
#[path = "quotes_recurring.rs"]
mod quotes_recurring;
#[path = "reports.rs"]
mod reports;
#[path = "returns.rs"]
mod returns;
#[path = "revaluation.rs"]
mod revaluation;
#[path = "review.rs"]
mod review;
#[path = "review10_blockers.rs"]
mod review10_blockers;
#[path = "review10_edi_change.rs"]
mod review10_edi_change;
#[path = "review10_edi_parser.rs"]
mod review10_edi_parser;
#[path = "review10_edi_remit_out.rs"]
mod review10_edi_remit_out;
#[path = "review10_edi_remittance.rs"]
mod review10_edi_remittance;
#[path = "review10_exports_findings.rs"]
mod review10_exports_findings;
#[path = "review10_units_conversions.rs"]
mod review10_units_conversions;
#[path = "review8_collections_stale.rs"]
mod review8_collections_stale;
#[path = "review8_counts_races.rs"]
mod review8_counts_races;
#[path = "review8_edi_receive.rs"]
mod review8_edi_receive;
#[path = "review8_lots_trace_permissions.rs"]
mod review8_lots_trace_permissions;
#[path = "review8_lots_tracking_flip.rs"]
mod review8_lots_tracking_flip;
#[path = "review8_migrations_edi.rs"]
mod review8_migrations_edi;
#[path = "review8_payruns_files.rs"]
mod review8_payruns_files;
#[path = "review8_periods_split.rs"]
mod review8_periods_split;
#[path = "review8_pricing_holes.rs"]
mod review8_pricing_holes;
#[path = "review8_tax_destination.rs"]
mod review8_tax_destination;
#[path = "review8_units_last_paid.rs"]
mod review8_units_last_paid;
#[path = "review9_costing_holes.rs"]
mod review9_costing_holes;
#[path = "review9_finance_budgets_cash_flow.rs"]
mod review9_finance_budgets_cash_flow;
#[path = "review9_finance_quotes_recurring.rs"]
mod review9_finance_quotes_recurring;
#[path = "review9_fixes_reverse_hook.rs"]
mod review9_fixes_reverse_hook;
#[path = "review9_fixes_settle_dates.rs"]
mod review9_fixes_settle_dates;
#[path = "review9_i18n_messages.rs"]
mod review9_i18n_messages;
#[path = "review9_i18n_printing.rs"]
mod review9_i18n_printing;
#[path = "review9_ops_migrations.rs"]
mod review9_ops_migrations;
#[path = "review9_ops_verify.rs"]
mod review9_ops_verify;
#[path = "sales.rs"]
mod sales;
#[path = "scheduler.rs"]
mod scheduler;
#[path = "security_fixes.rs"]
mod security_fixes;
#[path = "sensitive_failures.rs"]
mod sensitive_failures;
#[path = "service_principals.rs"]
mod service_principals;
#[path = "setup.rs"]
mod setup;
#[path = "sites.rs"]
mod sites;
#[path = "standard_cost.rs"]
mod standard_cost;
#[path = "statement_cache.rs"]
mod statement_cache;
#[path = "stock.rs"]
mod stock;
#[path = "summaries.rs"]
mod summaries;
#[path = "tax.rs"]
mod tax;
#[path = "tax_destination.rs"]
mod tax_destination;
#[path = "tax_groups.rs"]
mod tax_groups;
#[path = "tax_self_assessed.rs"]
mod tax_self_assessed;
#[path = "terms.rs"]
mod terms;
#[path = "transit.rs"]
mod transit;
#[path = "translations.rs"]
mod translations;
#[path = "ui_serving.rs"]
mod ui_serving;
#[path = "units.rs"]
mod units;
#[path = "upgrade_service_principals.rs"]
mod upgrade_service_principals;
#[path = "users.rs"]
mod users;
#[path = "write_offs.rs"]
mod write_offs;
#[path = "year_end.rs"]
mod year_end;
#[path = "wires.rs"]
mod wires;
#[path = "attachments.rs"]
mod attachments;
#[path = "acting_person.rs"]
mod acting_person;
#[path = "live_updates.rs"]
mod live_updates;
#[path = "custom_fields.rs"]
mod custom_fields;
#[path = "saved_views.rs"]
mod saved_views;
#[path = "tasks.rs"]
mod tasks;
#[path = "comments.rs"]
mod comments;
#[path = "value_policies.rs"]
mod value_policies;
#[path = "module_routes.rs"]
mod module_routes;
#[path = "notifications.rs"]
mod notifications;
#[path = "zones.rs"]
mod zones;
#[path = "lot_sources.rs"]
mod lot_sources;
#[path = "site_cost.rs"]
mod site_cost;
#[path = "intercompany_lots.rs"]
mod intercompany_lots;
#[path = "cost_objects.rs"]
mod cost_objects;
#[path = "statistical_quantities.rs"]
mod statistical_quantities;
#[path = "netting.rs"]
mod netting;
#[path = "unit_levies.rs"]
mod unit_levies;
#[path = "ship_to_prices.rs"]
mod ship_to_prices;
#[path = "handling_units.rs"]
mod handling_units;
#[path = "lot_status.rs"]
mod lot_status;
#[path = "import.rs"]
mod import;
#[path = "reporting.rs"]
mod reporting;
#[path = "production_operations.rs"]
mod production_operations;
#[path = "record_types.rs"]
mod record_types;
#[path = "bundles.rs"]
mod bundles;
#[path = "secrets.rs"]
mod secrets;
#[path = "surfaces.rs"]
mod surfaces;

#[path = "workforce.rs"]
mod workforce;
#[path = "bundle_updates.rs"]
mod bundle_updates;
#[path = "file_fields.rs"]
mod file_fields;
#[path = "link_names.rs"]
mod link_names;
#[path = "connectors.rs"]
mod connectors;
#[path = "golive.rs"]
mod golive;
#[path = "warehouse.rs"]
mod warehouse;
#[path = "connectors_inbound.rs"]
mod connectors_inbound;
#[path = "push_notifications.rs"]
mod push_notifications;
#[path = "crew_reminders.rs"]
mod crew_reminders;
#[path = "quality.rs"]
mod quality;
#[path = "identification.rs"]
mod identification;
#[path = "order_amend.rs"]
mod order_amend;
#[path = "kernel7.rs"]
mod kernel7;
#[path = "shipping.rs"]
mod shipping;

/// Every file in tests/ is either a module here or a `[[test]]` of its own,
/// so a new test file cannot be left out without anyone noticing.
#[test]
fn every_test_file_is_built() {
    let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/tests");
    let here = include_str!("it.rs");
    let manifest = include_str!("../Cargo.toml");
    for entry in std::fs::read_dir(dir).unwrap() {
        let name = entry.unwrap().file_name().into_string().unwrap();
        let Some(stem) = name.strip_suffix(".rs") else { continue };
        if stem == "it" { continue; }
        let module = format!("mod {stem};");
        let own = format!("path = \"tests/{name}\"");
        assert!(
            here.contains(&module) || manifest.contains(&own),
            "tests/{name} is in neither tests/it.rs nor a [[test]] in Cargo.toml"
        );
    }
}

#[path = "production_batches.rs"]
mod production_batches;
#[path = "settle.rs"]
mod settle;
#[path = "formulation.rs"]
mod formulation;
#[path = "forecast.rs"]
mod forecast;
#[path = "weighing.rs"]
mod weighing;
#[path = "assets_construction.rs"]
mod assets_construction;
#[path = "commodity.rs"]
mod commodity;
#[path = "hedging.rs"]
mod hedging;
