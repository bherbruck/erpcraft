// The MRP workbench (`planning.mrp`): what to order or start on which day, each planned order with
// what it serves (pegging), and the exceptions on orders that exist. Planned orders are chosen in
// the grid and drafted with `planning.draft_purchase_orders` and `planning.draft_production_orders`,
// limited to the items chosen and released by the latest release date chosen: the server drafts
// every planned order of those items due for release by then, which is what MRP would ask for
// first anyway.

import type { GridColumn } from "@erpcraft/grid";
import { useMemo, useState } from "react";
import { Link } from "react-router";
import { ApiError, api } from "@/api/client";
import type {
  PlanningDraftProductionOrdersOutput,
  PlanningDraftPurchaseOrdersOutput,
  PlanningMrpOutput,
} from "@/api/generated";
import { useApp, useCompany } from "@/app/context";
import { Alert } from "@/components/alert";
import { Badge, type BadgeTone } from "@/components/badge";
import { Button } from "@/components/button";
import { DateInput } from "@/components/date-input";
import { Dialog } from "@/components/dialog";
import { Lookup } from "@/components/lookup";
import { PageHeader, Section } from "@/components/page";
import { DocumentLinkValue } from "@/components/references";
import { ReportGrid } from "@/components/report-grid";
import { Label } from "@/components/ui/label";
import { type MessageKey, t } from "@/i18n/t";
import { formatCalendarDate } from "@/lib/dates";
import { formatDecimal } from "@/lib/decimal";
import { peekLinkLabel, shortId, useLinkLabelsVersion } from "@/lib/link-labels";
import { canRun, findCommand, reportTitle } from "@/lib/meta";
import { paths } from "@/lib/paths";
import { newKey } from "@/lib/text";
import { useUrlState } from "@/lib/url-state";
import { useAsync } from "@/lib/use-async";
import { NotFoundPage } from "./not-found";

const REPORT = "planning.mrp";
const DRAFT_BUY = "planning.draft_purchase_orders";
const DRAFT_MAKE = "planning.draft_production_orders";

type Planned = PlanningMrpOutput["planned_orders"][number] & { index: number; chosen: boolean };
type Exception = PlanningMrpOutput["exceptions"][number];
type Peg = Planned["pegs"][number];

const EXCEPTION_WORDS: Record<string, { key: MessageKey; tone: BadgeTone }> = {
  expedite: { key: "mrp.exception.expedite", tone: "warning" },
  defer: { key: "mrp.exception.defer", tone: "info" },
  cancel: { key: "mrp.exception.cancel", tone: "destructive" },
  past_due: { key: "mrp.exception.past_due", tone: "destructive" },
  release_late: { key: "mrp.exception.release_late", tone: "warning" },
};

function exceptionWord(kind: string): string {
  const word = EXCEPTION_WORDS[kind];
  return word ? t(word.key) : kind;
}

function sourceWord(source: string): string {
  return source === "buy" ? t("mrp.buy") : source === "make" ? t("mrp.make") : source;
}

/** What a planned order serves, in words: "sales order, 12/01/2026: 5". */
function pegWord(peg: Peg): string {
  const what =
    peg.kind === "sales_order"
      ? t("mrp.peg.sales_order")
      : peg.kind === "production_order"
        ? t("mrp.peg.production_order")
        : peg.kind === "safety_stock"
          ? t("mrp.peg.safety_stock")
          : t("mrp.peg.planned_order", { number: peg.planned + 1 });
  return t("mrp.peg.line", { what, date: formatCalendarDate(peg.date), qty: formatDecimal(peg.qty) });
}

export function MrpPage() {
  const { meta } = useApp();
  const { code, company } = useCompany();
  const url = useUrlState();
  const command = findCommand(meta, REPORT);
  const allowed = command !== undefined && canRun(meta, REPORT);
  const asOf = url.get("as_of");
  const item = url.get("item");
  const shown = url.get("planned");
  const labels = useLinkLabelsVersion();

  const report = useAsync(allowed && company ? `${company.id}|${asOf}|${item}` : null, (signal) =>
    api.run(REPORT, { company_id: company?.id ?? "", as_of: asOf || null, item_id: item || null }, { signal }),
  );
  const [chosen, setChosen] = useState<Set<number>>(new Set());
  const [drafting, setDrafting] = useState<"buy" | "make" | null>(null);
  const [busy, setBusy] = useState(false);
  const [failure, setFailure] = useState<ApiError | null>(null);
  const [drafted, setDrafted] = useState<
    | { source: "buy"; result: PlanningDraftPurchaseOrdersOutput }
    | { source: "make"; result: PlanningDraftProductionOrdersOutput }
    | null
  >(null);

  const data = report.data;
  const planned = useMemo<Planned[] | undefined>(
    () => data?.planned_orders.map((order, index) => ({ ...order, index, chosen: chosen.has(index) })),
    [data, chosen],
  );
  const picked = (planned ?? []).filter((order) => order.chosen);
  const pickedBuy = picked.filter((order) => order.source === "buy");
  const pickedMake = picked.filter((order) => order.source === "make");

  const toggle = (row: Planned, on: boolean) =>
    setChosen((previous) => {
      const next = new Set(previous);
      if (on) next.add(row.index);
      else next.delete(row.index);
      return next;
    });

  // biome-ignore lint/correctness/useExhaustiveDependencies: labels that arrive name the vendors
  const columns = useMemo<GridColumn<Planned>[]>(
    () => [
      { id: "chosen", header: t("mrp.choose"), type: "boolean", value: (row) => row.chosen, editable: true, width: 70 },
      {
        id: "source",
        header: t("mrp.source"),
        type: "text",
        value: (row) => sourceWord(row.source),
        width: 90,
      },
      { id: "item", header: t("mrp.item"), type: "text", value: (row) => row.item_code ?? shortId(row.item_id) },
      {
        id: "warehouse",
        header: t("mrp.warehouse"),
        type: "text",
        value: (row) => row.warehouse_code ?? shortId(row.warehouse_id),
      },
      {
        id: "vendor",
        header: t("mrp.vendor"),
        type: "text",
        value: (row) => (row.vendor_id ? (peekLinkLabel("vendor", "id", row.vendor_id) ?? shortId(row.vendor_id)) : ""),
      },
      { id: "qty", header: t("mrp.qty"), type: "number", value: (row) => row.qty },
      { id: "release_date", header: t("mrp.release_date"), type: "date", value: (row) => row.release_date },
      { id: "due_date", header: t("mrp.due_date"), type: "date", value: (row) => row.due_date },
      {
        id: "pegs",
        header: t("mrp.serves"),
        type: "text",
        value: (row) => row.pegs.map(pegWord).join("; "),
        width: 320,
      },
    ],
    [labels],
  );

  async function draft(source: "buy" | "make"): Promise<void> {
    if (!company) return;
    const orders = source === "buy" ? pickedBuy : pickedMake;
    const releaseBy =
      orders
        .map((order) => order.release_date)
        .sort()
        .at(-1) ?? null;
    const items = [...new Set(orders.map((order) => order.item_id))];
    setBusy(true);
    setFailure(null);
    try {
      if (source === "buy") {
        const result = await api.run(
          DRAFT_BUY,
          { company_id: company.id, release_by: releaseBy, item_ids: items },
          { idempotencyKey: newKey() },
        );
        setDrafted({ source, result });
      } else {
        const result = await api.run(
          DRAFT_MAKE,
          { company_id: company.id, release_by: releaseBy, item_ids: items },
          { idempotencyKey: newKey() },
        );
        setDrafted({ source, result });
      }
      setDrafting(null);
      setChosen(new Set());
      report.reload();
    } catch (cause) {
      setFailure(cause instanceof ApiError ? cause : new ApiError(0, "error", t("error.unexpected")));
    } finally {
      setBusy(false);
    }
  }

  if (!allowed || !command) return <NotFoundPage />;
  const shownOrder = shown !== "" ? planned?.[Number.parseInt(shown, 10)] : undefined;
  const draftedIds = drafted
    ? drafted.source === "buy"
      ? drafted.result.purchase_order_ids
      : drafted.result.production_order_ids
    : [];
  const draftedType = drafted?.source === "buy" ? "purchase_order" : "production_order";
  const notDrafted = drafted
    ? drafted.source === "buy"
      ? drafted.result.planned_without_vendor.length +
        drafted.result.planned_without_price.length +
        drafted.result.without_vendor.length +
        drafted.result.without_price.length
      : drafted.result.without_bill.length
    : 0;

  return (
    <>
      <PageHeader
        title={reportTitle(command)}
        meta={data ? t("mrp.as_of", { date: formatCalendarDate(data.as_of) }) : undefined}
        actions={
          <>
            {canRun(meta, DRAFT_BUY) ? (
              <Button variant="outline" disabled={pickedBuy.length === 0} onClick={() => setDrafting("buy")}>
                {t("mrp.draft_buy", { count: pickedBuy.length })}
              </Button>
            ) : null}
            {canRun(meta, DRAFT_MAKE) ? (
              <Button variant="outline" disabled={pickedMake.length === 0} onClick={() => setDrafting("make")}>
                {t("mrp.draft_make", { count: pickedMake.length })}
              </Button>
            ) : null}
          </>
        }
      />
      <div className="mb-3 flex flex-wrap items-end gap-3">
        <div className="space-y-1">
          <Label htmlFor="mrp-as-of">{t("report.as_of")}</Label>
          <DateInput
            id="mrp-as-of"
            className="w-44"
            value={asOf}
            onChange={(next) => url.set({ as_of: next, planned: "" }, { replace: true })}
          />
        </div>
        <div className="w-72 space-y-1">
          <Label htmlFor="mrp-item">{t("mrp.item")}</Label>
          <Lookup
            id="mrp-item"
            entity="item"
            keyField="id"
            value={item || null}
            onChange={(next) => url.set({ item: next ?? "", planned: "" })}
            allowCreate={false}
            placeholder={t("mrp.all_items")}
          />
        </div>
      </div>
      {drafted ? (
        <Alert tone={notDrafted > 0 ? "warning" : "info"} title={t("mrp.drafted", { count: draftedIds.length })}>
          <ul className="flex flex-wrap gap-x-4 gap-y-1">
            {draftedIds.map((id) => (
              <li key={id}>
                <DocumentLinkValue docType={draftedType} id={id} linkify />
              </li>
            ))}
          </ul>
          {notDrafted > 0 ? <p className="mt-2">{t("mrp.not_drafted", { count: notDrafted })}</p> : null}
        </Alert>
      ) : null}

      <Section title={t("mrp.exceptions")}>
        <ExceptionList exceptions={data?.exceptions} loading={report.loading} />
      </Section>

      <div className="mt-6">
        <Section title={t("mrp.planned_orders")}>
          <ReportGrid<Planned>
            id="mrp-planned"
            label={t("mrp.planned_orders")}
            columns={columns}
            rows={company ? planned : []}
            loading={report.loading}
            error={report.error}
            onRetry={report.reload}
            linkColumn="due_date"
            rowHref={(row) => `?${new URLSearchParams({ as_of: asOf, item, planned: String(row.index) })}`}
            check={{
              columnId: "chosen",
              label: (row) => t("mrp.choose_one", { item: row.item_code ?? "", date: row.due_date }),
              onToggle: toggle,
            }}
            empty={<p>{company ? t("mrp.none") : t("report.needs_company")}</p>}
          />
        </Section>
      </div>

      {shownOrder ? (
        <div className="mt-6">
          <Section
            title={t("mrp.pegging", {
              item: shownOrder.item_code ?? "",
              date: formatCalendarDate(shownOrder.due_date),
            })}
          >
            <ul className="max-w-2xl divide-y rounded-md border bg-card text-sm">
              {shownOrder.pegs.map((peg, index) => (
                // biome-ignore lint/suspicious/noArrayIndexKey: pegs have no id; their order is the plan's
                <li key={index} className="grid grid-cols-[1fr_auto_auto] items-center gap-x-4 px-3 py-2">
                  <span>
                    {"document_id" in peg && peg.kind === "sales_order" ? (
                      <DocumentLinkValue docType="sales_order" id={peg.document_id} linkify />
                    ) : "document_id" in peg && peg.kind === "production_order" ? (
                      <DocumentLinkValue docType="production_order" id={peg.document_id} linkify />
                    ) : peg.kind === "planned_order" ? (
                      <Link
                        to={`?${new URLSearchParams({ as_of: asOf, item, planned: String(peg.planned) })}`}
                        className="underline underline-offset-2 hover:no-underline"
                      >
                        {t("mrp.peg.planned_order", { number: peg.planned + 1 })}
                      </Link>
                    ) : (
                      t("mrp.peg.safety_stock")
                    )}
                  </span>
                  <span className="text-muted-foreground">{formatCalendarDate(peg.date)}</span>
                  <span className="text-end">
                    <span className="tabular-nums">{formatDecimal(peg.qty)}</span>
                  </span>
                </li>
              ))}
            </ul>
          </Section>
        </div>
      ) : null}

      {drafting ? (
        <Dialog
          open
          onClose={() => setDrafting(null)}
          dirty={busy}
          title={drafting === "buy" ? t("mrp.confirm_buy") : t("mrp.confirm_make")}
          description={t("mrp.confirm_text", {
            count: (drafting === "buy" ? pickedBuy : pickedMake).length,
            date: formatCalendarDate(
              (drafting === "buy" ? pickedBuy : pickedMake)
                .map((order) => order.release_date)
                .sort()
                .at(-1) ?? "",
            ),
          })}
          footer={
            <>
              <Button variant="outline" onClick={() => setDrafting(null)} disabled={busy}>
                {t("action.cancel")}
              </Button>
              <Button busy={busy} onClick={() => void draft(drafting)}>
                {drafting === "buy" ? t("mrp.draft_buy_go") : t("mrp.draft_make_go")}
              </Button>
            </>
          }
        >
          {failure ? <Alert>{failure.message}</Alert> : null}
        </Dialog>
      ) : null}
      <p className="mt-4 text-sm text-muted-foreground">
        <Link to={paths.report(code, "planning.suggestions")} className="underline underline-offset-2">
          {t("mrp.suggestions_link")}
        </Link>
      </p>
    </>
  );
}

function ExceptionList({ exceptions, loading }: { exceptions: Exception[] | undefined; loading: boolean }) {
  if (exceptions === undefined) {
    return loading ? <p className="text-sm text-muted-foreground">{t("app.loading")}</p> : null;
  }
  if (exceptions.length === 0) return <p className="text-sm text-muted-foreground">{t("mrp.no_exceptions")}</p>;
  return (
    <ul className="divide-y rounded-md border bg-card text-sm">
      {exceptions.map((exception, index) => {
        const word = EXCEPTION_WORDS[exception.kind];
        const docType = exception.receipt?.replace(/^draft_/, "") ?? null;
        return (
          // biome-ignore lint/suspicious/noArrayIndexKey: exceptions have no id; their order is the plan's
          <li key={index} className="flex flex-wrap items-center gap-x-4 gap-y-1 px-3 py-2">
            <Badge tone={word?.tone ?? "neutral"}>{exceptionWord(exception.kind)}</Badge>
            <span className="font-medium">{exception.item_code ?? shortId(exception.item_id)}</span>
            <span>
              {exception.document_id && docType ? (
                <DocumentLinkValue docType={docType} id={exception.document_id} linkify />
              ) : exception.planned !== null ? (
                t("mrp.peg.planned_order", { number: exception.planned + 1 })
              ) : null}
            </span>
            <span className="text-muted-foreground">
              {exception.to_date
                ? t("mrp.exception.dates", {
                    date: formatCalendarDate(exception.date),
                    to: formatCalendarDate(exception.to_date),
                  })
                : formatCalendarDate(exception.date)}
            </span>
            <span className="ms-auto tabular-nums">{formatDecimal(exception.qty)}</span>
          </li>
        );
      })}
    </ul>
  );
}
