// A budget's lines as a grid: an account (and a value of the budget's dimension) per row, a month
// per column, typed and pasted as in a spreadsheet. Saving sends what changed as one CSV to
// `budget.import`, which replaces the lines of the same account, month and value, all or nothing.
// Sums and variances are the server's: "Budget against actual" shows them.

import type { CellChange, GridColumn } from "@erpcraft/grid";
import { Grid, localStorageLayout } from "@erpcraft/grid";
import { useMemo, useState } from "react";
import { Link } from "react-router";
import { ApiError, api } from "@/api/client";
import type { EntityRecord, Json, JsonObject } from "@/api/types";
import { useApp, useCompany } from "@/app/context";
import { Alert } from "@/components/alert";
import { Button } from "@/components/button";
import { gridLabels, shadcnGridSlots } from "@/components/grid-skin";
import { Lookup } from "@/components/lookup";
import { Section } from "@/components/page";
import { locale } from "@/i18n/language";
import { t } from "@/i18n/t";
import { canRun } from "@/lib/meta";
import { paths } from "@/lib/paths";
import { newKey } from "@/lib/text";
import { useAsync } from "@/lib/use-async";

const GRID_LABELS = gridLabels();
const IMPORT = "budget.import";

interface Row {
  key: string;
  account_id: string;
  account: string;
  account_code: string;
  dimension_value_id: string | null;
  dimension_value: string;
  amounts: Record<string, string>;
}

/** The months of a budget, as `YYYY-MM`. */
function monthsBetween(start: string, end: string): string[] {
  const out: string[] = [];
  let year = Number.parseInt(start.slice(0, 4), 10);
  let month = Number.parseInt(start.slice(5, 7), 10);
  const last = end.slice(0, 7);
  for (let guard = 0; guard < 120; guard += 1) {
    const label = `${year}-${String(month).padStart(2, "0")}`;
    if (label > last) break;
    out.push(label);
    month += 1;
    if (month > 12) {
      month = 1;
      year += 1;
    }
  }
  return out;
}

function text(value: Json | undefined): string {
  return typeof value === "string" ? value : "";
}

/** Every record of an entity that matches, page by page. */
async function all(entity: string, filters: Record<string, string>, signal: AbortSignal): Promise<EntityRecord[]> {
  const out: EntityRecord[] = [];
  for (let offset = 0; offset < 20_000; offset += 500) {
    const page = await api.run("entity.list", { entity, filters, limit: 500, offset }, { signal });
    out.push(...page.items);
    if (page.items.length < 500) break;
  }
  return out;
}

function csvField(value: string): string {
  return /[",\n\r]/.test(value) ? `"${value.replaceAll('"', '""')}"` : value;
}

export function BudgetLines({ budget }: { budget: EntityRecord }) {
  const { meta } = useApp();
  const { code } = useCompany();
  const budgetId = budget.id;
  const companyId = text(budget.company_id);
  const dimensionId = text(budget.dimension_id) || null;
  const locked = budget.locked === true;
  const months = useMemo(
    () => monthsBetween(text(budget.starts_on), text(budget.ends_on)),
    [budget.starts_on, budget.ends_on],
  );
  const canSave = canRun(meta, IMPORT) && !locked;

  const loaded = useAsync(`${budgetId}|${companyId}|${dimensionId}`, async (signal) => {
    const [lines, accounts, values] = await Promise.all([
      all("budget_line", { budget_id: budgetId }, signal),
      all("account", { company_id: companyId }, signal),
      dimensionId ? all("dimension_value", { dimension_id: dimensionId }, signal) : Promise.resolve([]),
    ]);
    return { lines, accounts, values };
  });
  const [edits, setEdits] = useState<Map<string, string>>(new Map());
  const [added, setAdded] = useState<string[]>([]);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<ApiError | null>(null);

  const accountOf = useMemo(() => {
    const map = new Map<string, JsonObject>();
    for (const account of loaded.data?.accounts ?? []) map.set(account.id, account);
    return map;
  }, [loaded.data]);
  const dimensionValueOf = useMemo(() => {
    const map = new Map<string, JsonObject>();
    for (const value of loaded.data?.values ?? []) map.set(value.id, value);
    return map;
  }, [loaded.data]);

  const rows = useMemo<Row[] | undefined>(() => {
    if (!loaded.data) return undefined;
    const byKey = new Map<string, Row>();
    const row = (accountId: string, valueId: string | null): Row => {
      const key = `${accountId}|${valueId ?? ""}`;
      let found = byKey.get(key);
      if (!found) {
        const account = accountOf.get(accountId);
        const value = valueId ? dimensionValueOf.get(valueId) : undefined;
        found = {
          key,
          account_id: accountId,
          account: account ? `${text(account.code)}${t("value.separator")}${text(account.name)}` : accountId,
          account_code: text(account?.code),
          dimension_value_id: valueId,
          dimension_value: value ? text(value.code) : "",
          amounts: {},
        };
        byKey.set(key, found);
      }
      return found;
    };
    for (const line of loaded.data.lines) {
      const target = row(text(line.account_id), text(line.dimension_value_id) || null);
      target.amounts[text(line.month).slice(0, 7)] = text(line.amount);
    }
    for (const key of added) {
      const [accountId = "", valueId = ""] = key.split("|");
      row(accountId, valueId || null);
    }
    return [...byKey.values()].sort((a, b) =>
      a.account_code === b.account_code
        ? a.dimension_value.localeCompare(b.dimension_value)
        : a.account_code.localeCompare(b.account_code),
    );
  }, [loaded.data, accountOf, dimensionValueOf, added]);

  const columns = useMemo<GridColumn<Row>[]>(
    () => [
      { id: "account", header: t("budget.account"), type: "text", pin: "left", width: 240, hideable: false },
      ...(dimensionId
        ? [{ id: "dimension_value", header: t("budget.dimension_value"), type: "text", width: 120 } as GridColumn<Row>]
        : []),
      ...months.map(
        (month): GridColumn<Row> => ({
          id: month,
          header: month,
          type: "money",
          minFraction: 2,
          width: 110,
          editable: canSave,
          value: (row) => edits.get(`${row.key}|${month}`) ?? row.amounts[month] ?? null,
        }),
      ),
    ],
    [months, dimensionId, edits, canSave],
  );

  const onEdit = (changes: CellChange<Row>[]) =>
    setEdits((previous) => {
      const next = new Map(previous);
      for (const change of changes) {
        if (!months.includes(change.columnId)) continue;
        const value = typeof change.newValue === "string" ? change.newValue : "";
        next.set(`${change.row.key}|${change.columnId}`, value);
      }
      return next;
    });

  async function save(): Promise<void> {
    if (!rows) return;
    const lines = ["account,month,amount,dimension_value"];
    for (const [cell, amount] of edits) {
      const [accountId = "", valueId = "", month = ""] = cell.split("|");
      const row = rows.find((candidate) => candidate.key === `${accountId}|${valueId}`);
      if (!row) continue;
      lines.push(
        [csvField(row.account_code), month, amount === "" ? "0" : amount, csvField(row.dimension_value)].join(","),
      );
    }
    setBusy(true);
    setError(null);
    try {
      await api.run(IMPORT, { id: budgetId, csv: `${lines.join("\n")}\n` }, { idempotencyKey: newKey() });
      setEdits(new Map());
      setAdded([]);
      loaded.reload();
    } catch (cause) {
      setError(cause instanceof ApiError ? cause : new ApiError(0, "error", t("error.unexpected")));
    } finally {
      setBusy(false);
    }
  }

  const slots = useMemo(() => shadcnGridSlots<Row>(), []);
  const [adding, setAdding] = useState<string | null>(null);
  const [addingValue, setAddingValue] = useState<string | null>(null);

  return (
    <Section
      title={t("budget.lines")}
      aside={
        <Link
          to={`${paths.report(code, "budget.report")}?${new URLSearchParams({ budget: budgetId })}`}
          className="text-sm underline underline-offset-2 hover:no-underline"
        >
          {t("budget.against_actual")}
        </Link>
      }
    >
      {locked ? <p className="mb-2 text-sm text-muted-foreground">{t("budget.locked")}</p> : null}
      {loaded.error ? <Alert>{loaded.error.message}</Alert> : null}
      {error ? <Alert>{error.message}</Alert> : null}
      {rows ? (
        <Grid<Row>
          id="budget-lines"
          aria-label={t("budget.lines")}
          mode="client"
          columns={columns}
          rows={rows}
          rowId={(row) => row.key}
          rowHeight={34}
          height={34 * Math.min(Math.max(rows.length, 3), 18) + 44}
          slots={slots}
          labels={GRID_LABELS}
          locale={locale()}
          layoutStorage={localStorageLayout("erpcraft.grid.")}
          onEdit={canSave ? onEdit : undefined}
        />
      ) : (
        <p className="text-sm text-muted-foreground">{t("app.loading")}</p>
      )}
      {canSave ? (
        <div className="mt-3 flex flex-wrap items-end gap-3">
          <div className="w-72">
            <Lookup
              entity="account"
              keyField="id"
              companyId={companyId}
              value={adding}
              onChange={(next) => setAdding(next)}
              allowCreate={false}
              aria-label={t("budget.add_account")}
              placeholder={t("budget.add_account")}
            />
          </div>
          {dimensionId ? (
            <div className="w-56">
              <Lookup
                entity="dimension_value"
                keyField="id"
                filters={{ dimension_id: dimensionId }}
                value={addingValue}
                onChange={(next) => setAddingValue(next)}
                allowCreate={false}
                aria-label={t("budget.dimension_value")}
                placeholder={t("budget.dimension_value")}
              />
            </div>
          ) : null}
          <Button
            variant="outline"
            disabled={!adding}
            onClick={() => {
              if (!adding) return;
              setAdded((previous) => [...previous, `${adding}|${addingValue ?? ""}`]);
              setAdding(null);
            }}
          >
            {t("budget.add_row")}
          </Button>
          <span className="ms-auto text-sm text-muted-foreground">
            {edits.size > 0 ? t("budget.changed", { count: edits.size }) : null}
          </span>
          <Button variant="outline" disabled={edits.size === 0 || busy} onClick={() => setEdits(new Map())}>
            {t("budget.discard")}
          </Button>
          <Button busy={busy} disabled={edits.size === 0} onClick={() => void save()}>
            {t("budget.save")}
          </Button>
        </div>
      ) : null}
    </Section>
  );
}
