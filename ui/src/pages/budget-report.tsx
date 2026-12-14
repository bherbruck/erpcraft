// Budget against actual (`budget.report`): per account (and value of the budget's dimension, and
// month), the budget, what was posted, the variance and whether it is favourable, with the
// server's income, expense and result totals.

import type { GridColumn } from "@erpcraft/grid";
import { useMemo } from "react";
import { api } from "@/api/client";
import type { BudgetReportOutput } from "@/api/generated";
import { useApp, useCompany } from "@/app/context";
import { Badge } from "@/components/badge";
import { Amount } from "@/components/field-value";
import { Lookup } from "@/components/lookup";
import { PageHeader, Section } from "@/components/page";
import { ReportGrid } from "@/components/report-grid";
import { Checkbox } from "@/components/ui/checkbox";
import { Label } from "@/components/ui/label";
import { Table, TableBody, TableCell, TableHead, TableHeader, TableRow } from "@/components/ui/table";
import { t } from "@/i18n/t";
import { formatCalendarDate } from "@/lib/dates";
import { roundDecimal } from "@/lib/decimal";
import { canRun, findCommand, reportTitle } from "@/lib/meta";
import { paths } from "@/lib/paths";
import { useUrlState } from "@/lib/url-state";
import { useAsync } from "@/lib/use-async";
import { NotFoundPage } from "./not-found";

const REPORT = "budget.report";
type Row = BudgetReportOutput["rows"][number];

export function BudgetReportPage() {
  const { meta, currencyDecimals } = useApp();
  const { code, company } = useCompany();
  const url = useUrlState();
  const command = findCommand(meta, REPORT);
  const allowed = command !== undefined && canRun(meta, REPORT);
  const budget = url.get("budget") || url.get("id");
  const byMonth = url.get("by_month") === "1";

  const report = useAsync(allowed && budget ? `${budget}|${byMonth}` : null, (signal) =>
    api.run(REPORT, { id: budget, by_month: byMonth }, { signal }),
  );
  const data = report.data;
  const decimals = currencyDecimals[data?.currency ?? company?.base_currency ?? ""] ?? 2;
  const hasDimension = (data?.rows ?? []).some((row) => row.dimension_value_code !== null);

  const columns = useMemo<GridColumn<Row>[]>(
    () => [
      {
        id: "account",
        header: t("budget.account"),
        type: "text",
        value: (row) => `${row.code}${t("value.separator")}${row.name}`,
        width: 240,
      },
      ...(hasDimension
        ? [
            {
              id: "dimension_value",
              header: t("budget.dimension_value"),
              type: "text",
              value: (row: Row) => row.dimension_value_code ?? "",
            } as GridColumn<Row>,
          ]
        : []),
      ...(byMonth
        ? [{ id: "month", header: t("budget.month"), type: "date", value: (row: Row) => row.month } as GridColumn<Row>]
        : []),
      { id: "budget", header: t("budget.budget"), type: "money", minFraction: decimals, value: (row) => row.budget },
      { id: "actual", header: t("budget.actual"), type: "money", minFraction: decimals, value: (row) => row.actual },
      {
        id: "variance",
        header: t("budget.variance"),
        type: "money",
        minFraction: decimals,
        value: (row) => row.variance,
      },
      {
        id: "variance_percent",
        header: t("budget.variance_percent"),
        type: "number",
        value: (row) => (row.variance_percent === null ? null : roundDecimal(row.variance_percent, 1)),
      },
      {
        id: "favourable",
        header: t("budget.favourable"),
        type: "text",
        value: (row) => (row.favourable ? t("budget.favourable_yes") : t("budget.favourable_no")),
      },
    ],
    [byMonth, hasDimension, decimals],
  );

  if (!allowed || !command) return <NotFoundPage />;
  return (
    <>
      <PageHeader
        title={reportTitle(command)}
        meta={
          data
            ? t("budget.range", {
                from: formatCalendarDate(data.from),
                to: formatCalendarDate(data.to),
                currency: data.currency,
              })
            : undefined
        }
      />
      <div className="mb-3 flex flex-wrap items-end gap-4">
        <div className="w-72 space-y-1">
          <Label htmlFor="budget-pick">{t("budget.budget")}</Label>
          <Lookup
            id="budget-pick"
            entity="budget"
            keyField="id"
            companyId={company?.id ?? null}
            value={budget || null}
            onChange={(next) => url.set({ budget: next ?? "" })}
            allowCreate={false}
          />
        </div>
        <Label className="flex items-center gap-2 pb-2">
          <Checkbox checked={byMonth} onCheckedChange={(on) => url.set({ by_month: on === true ? "1" : "" })} />
          {t("budget.by_month")}
        </Label>
      </div>
      {!budget ? (
        <p className="text-sm text-muted-foreground">{t("budget.choose")}</p>
      ) : (
        <>
          <ReportGrid<Row>
            id={byMonth ? "budget-report-months" : "budget-report"}
            label={reportTitle(command)}
            columns={columns}
            rows={data?.rows}
            loading={report.loading}
            error={report.error}
            onRetry={report.reload}
            linkColumn="account"
            rowHref={(row) => `${paths.report(code, "gl.account_ledger")}?account=${row.account_id}`}
            decorate={(columnId, row, text) =>
              columnId === "favourable" ? (
                <Badge tone={row.favourable ? "success" : "warning"}>{text}</Badge>
              ) : undefined
            }
            empty={<p>{t("budget.empty")}</p>}
          />
          {data && data.totals.length > 0 ? (
            <div className="mt-5">
              <Section title={t("budget.totals")}>
                <Table>
                  <TableHeader>
                    <TableRow>
                      <TableHead>{t("budget.period")}</TableHead>
                      <TableHead />
                      <TableHead className="text-end">{t("budget.budget")}</TableHead>
                      <TableHead className="text-end">{t("budget.actual")}</TableHead>
                      <TableHead className="text-end">{t("budget.variance")}</TableHead>
                    </TableRow>
                  </TableHeader>
                  <TableBody>
                    {data.totals.flatMap((period) =>
                      (
                        [
                          ["income", t("budget.income"), period.income],
                          ["expense", t("budget.expense"), period.expense],
                          ["result", t("budget.result"), period.result],
                        ] as const
                      ).map(([kind, label, totals]) => (
                        <TableRow key={`${period.month ?? "all"}|${kind}`}>
                          <TableCell>
                            {kind === "income"
                              ? period.month
                                ? formatCalendarDate(period.month)
                                : t("budget.whole_range")
                              : null}
                          </TableCell>
                          <TableCell className={kind === "result" ? "font-semibold" : undefined}>{label}</TableCell>
                          <TableCell className="text-end">
                            <Amount value={totals.budget} decimals={decimals} />
                          </TableCell>
                          <TableCell className="text-end">
                            <Amount value={totals.actual} decimals={decimals} />
                          </TableCell>
                          <TableCell className="text-end">
                            <Amount value={totals.variance} decimals={decimals} />
                          </TableCell>
                        </TableRow>
                      )),
                    )}
                  </TableBody>
                </Table>
              </Section>
            </div>
          ) : null}
          {data ? <p className="mt-2 text-sm text-muted-foreground">{t("budget.variance_note")}</p> : null}
        </>
      )}
    </>
  );
}
