// Business analysis at a glance (`analysis.kpis`): the key figures as tiles, the top customers and
// items over the same days (`analysis.top`), and the way to every analysis report. Everything is
// the server's figure; nothing is worked out here.

import type { ReactNode } from "react";
import { Link } from "react-router";
import { api } from "@/api/client";
import type { AnalysisTopOutput } from "@/api/generated";
import { useApp, useCompany } from "@/app/context";
import { Alert } from "@/components/alert";
import { DateInput } from "@/components/date-input";
import { Amount } from "@/components/field-value";
import { PageHeader, Section } from "@/components/page";
import { Label } from "@/components/ui/label";
import { NativeSelect } from "@/components/ui/native-select";
import { Skeleton } from "@/components/ui/skeleton";
import { type MessageKey, t } from "@/i18n/t";
import { formatCalendarDate } from "@/lib/dates";
import { formatDecimal, roundDecimal } from "@/lib/decimal";
import { canRun, findCommand, reports, reportTitle } from "@/lib/meta";
import { paths } from "@/lib/paths";
import { useUrlState } from "@/lib/url-state";
import { useAsync } from "@/lib/use-async";
import { NotFoundPage } from "./not-found";

const REPORT = "analysis.kpis";
const TOP = "analysis.top";
const DAYS = ["30", "90", "365"];

type TopRow = AnalysisTopOutput["rows"][number];

function Tile({ label, children, hint }: { label: string; children: ReactNode; hint?: string }) {
  return (
    <div className="rounded-lg border bg-card p-4" title={hint}>
      <div className="text-sm text-muted-foreground">{label}</div>
      <div className="mt-1 text-2xl font-semibold tabular-nums">{children}</div>
    </div>
  );
}

function Days({ value }: { value: string | null }) {
  return value === null ? (
    <span>{t("dashboard.none")}</span>
  ) : (
    <span>{t("dashboard.days", { days: formatDecimal(roundDecimal(value, 0)) })}</span>
  );
}

export function AnalysisDashboardPage() {
  const { meta, currencyDecimals } = useApp();
  const { code, company } = useCompany();
  const url = useUrlState();
  const command = findCommand(meta, REPORT);
  const allowed = command !== undefined && canRun(meta, REPORT);
  const asOf = url.get("as_of");
  const days = DAYS.includes(url.get("days")) ? url.get("days") : "365";

  const kpis = useAsync(allowed && company ? `${company.id}|${asOf}|${days}` : null, (signal) =>
    api.run(
      REPORT,
      { company_id: company?.id ?? "", as_of: asOf || null, days: Number.parseInt(days, 10) },
      { signal },
    ),
  );
  const range = kpis.data ? { from: kpis.data.from, to: kpis.data.as_of } : null;
  const topAllowed = canRun(meta, TOP);
  const topKey = (of: string) =>
    topAllowed && company && range ? `${company.id}|${of}|${range.from}|${range.to}` : null;
  const customers = useAsync(topKey("customers"), (signal) =>
    api.run(
      TOP,
      { company_id: company?.id ?? "", from: range?.from ?? "", to: range?.to ?? "", of: "customers", n: 5 },
      { signal },
    ),
  );
  const items = useAsync(topKey("items"), (signal) =>
    api.run(
      TOP,
      { company_id: company?.id ?? "", from: range?.from ?? "", to: range?.to ?? "", of: "items", n: 5 },
      { signal },
    ),
  );

  if (!allowed || !command) return <NotFoundPage />;
  const data = kpis.data;
  const decimals = currencyDecimals[data?.currency ?? company?.base_currency ?? ""] ?? 2;
  const money = (value: string) => <Amount value={value} decimals={decimals} />;
  const analysisReports = reports(meta).filter(
    (report) => report.name.startsWith("analysis.") && report.name !== REPORT && canRun(meta, report.name),
  );

  return (
    <>
      <PageHeader
        title={reportTitle(command)}
        meta={
          data
            ? t("dashboard.range", {
                from: formatCalendarDate(data.from),
                to: formatCalendarDate(data.as_of),
                currency: data.currency,
              })
            : undefined
        }
      />
      <div className="mb-4 flex flex-wrap items-end gap-3">
        <div className="space-y-1">
          <Label htmlFor="kpi-as-of">{t("report.as_of")}</Label>
          <DateInput
            id="kpi-as-of"
            className="w-44"
            value={asOf}
            onChange={(next) => url.set({ as_of: next }, { replace: true })}
          />
        </div>
        <div className="space-y-1">
          <Label htmlFor="kpi-days">{t("dashboard.over")}</Label>
          <NativeSelect id="kpi-days" className="w-44" value={days} onChange={(e) => url.set({ days: e.target.value })}>
            {DAYS.map((value) => (
              <option key={value} value={value}>
                {t("dashboard.last_days", { days: value })}
              </option>
            ))}
          </NativeSelect>
        </div>
      </div>
      {kpis.error ? <Alert>{kpis.error.message}</Alert> : null}
      {!company ? <p>{t("report.needs_company")}</p> : null}
      {data ? (
        <div className="grid grid-cols-2 gap-3 md:grid-cols-3 xl:grid-cols-4">
          <Tile label={t("dashboard.revenue")}>{money(data.revenue)}</Tile>
          <Tile label={t("dashboard.gross_margin")}>
            {data.gross_margin_percent === null
              ? t("dashboard.none")
              : t("dashboard.percent", { value: formatDecimal(roundDecimal(data.gross_margin_percent, 1)) })}
          </Tile>
          <Tile label={t("dashboard.receivables")}>{money(data.receivables)}</Tile>
          <Tile label={t("dashboard.payables")}>{money(data.payables)}</Tile>
          <Tile label={t("dashboard.inventory")}>{money(data.inventory)}</Tile>
          <Tile label={t("dashboard.dso")} hint={t("dashboard.dso_hint")}>
            <Days value={data.dso} />
          </Tile>
          <Tile label={t("dashboard.dpo")} hint={t("dashboard.dpo_hint")}>
            <Days value={data.dpo} />
          </Tile>
          <Tile label={t("dashboard.dio")} hint={t("dashboard.dio_hint")}>
            <Days value={data.dio} />
          </Tile>
          <Tile label={t("dashboard.current_ratio")}>
            {data.current_ratio === null ? t("dashboard.none") : formatDecimal(roundDecimal(data.current_ratio, 2))}
          </Tile>
          <Tile label={t("dashboard.open_orders")}>{formatDecimal(String(data.open_orders))}</Tile>
          <Tile label={t("dashboard.backlog_deliver")}>{money(data.backlog_to_deliver)}</Tile>
          <Tile label={t("dashboard.backlog_invoice")}>{money(data.backlog_to_invoice)}</Tile>
        </div>
      ) : kpis.loading ? (
        <div className="grid grid-cols-2 gap-3 md:grid-cols-3 xl:grid-cols-4">
          {Array.from({ length: 8 }, (_, index) => (
            // biome-ignore lint/suspicious/noArrayIndexKey: placeholders
            <Skeleton key={index} className="h-20" />
          ))}
        </div>
      ) : null}

      {topAllowed && data ? (
        <div className="mt-6 grid gap-6 md:grid-cols-2">
          <TopList
            title="dashboard.top_customers"
            rows={customers.data?.rows}
            money={money}
            name={(row) => row.party_name ?? row.party_code ?? ""}
          />
          <TopList
            title="dashboard.top_items"
            rows={items.data?.rows}
            money={money}
            name={(row) => row.item_name ?? row.item_code ?? t("dashboard.no_item")}
          />
        </div>
      ) : null}

      {analysisReports.length > 0 ? (
        <div className="mt-6">
          <Section title={t("dashboard.reports")}>
            <ul className="flex flex-wrap gap-x-6 gap-y-2 text-sm">
              {analysisReports.map((report) => (
                <li key={report.name}>
                  <Link
                    to={paths.report(code, report.name)}
                    className="underline underline-offset-2 hover:no-underline"
                  >
                    {reportTitle(report)}
                  </Link>
                </li>
              ))}
            </ul>
          </Section>
        </div>
      ) : null}
    </>
  );
}

function TopList({
  title,
  rows,
  money,
  name,
}: {
  title: MessageKey;
  rows: TopRow[] | undefined;
  money: (value: string) => ReactNode;
  name: (row: TopRow) => string;
}) {
  return (
    <Section title={t(title)}>
      {rows === undefined ? (
        <Skeleton className="h-32" />
      ) : rows.length === 0 ? (
        <p className="text-sm text-muted-foreground">{t("dashboard.no_sales")}</p>
      ) : (
        <ol className="divide-y rounded-md border bg-card text-sm">
          {rows.map((row) => (
            <li key={`${row.party_id}|${row.item_id}`} className="flex items-center justify-between gap-4 px-3 py-2">
              <span>{name(row)}</span>
              <span className="tabular-nums">{money(row.net)}</span>
            </li>
          ))}
        </ol>
      )}
    </Section>
  );
}
