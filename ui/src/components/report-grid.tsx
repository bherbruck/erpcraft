// A report's rows on @erpcraft/grid in client mode, shadcn skin: every row is on the page, so the
// grid sorts, filters and searches them itself, and copies a range to Excel. Read-only, apart from
// an optional column of boxes to choose rows by, and a link column.

import { type CellChange, Grid, type GridColumn, localStorageLayout } from "@erpcraft/grid";
import { type ReactNode, useEffect, useMemo, useRef, useState } from "react";
import type { ApiError } from "@/api/client";
import { locale } from "@/i18n/language";
import { t } from "@/i18n/t";
import { Alert } from "./alert";
import { Button } from "./button";
import { type GridCheck, type GridDecorate, gridLabels, shadcnGridSlots } from "./grid-skin";
import { fitWidths } from "./grid-widths";

const GRID_LABELS = gridLabels();
const ROW_HEIGHT = 34;
/** The most rows shown before the grid scrolls inside itself. */
const VISIBLE = 18;

export function ReportGrid<R>({
  id,
  label,
  columns,
  rows,
  loading = false,
  error = null,
  onRetry,
  rowHref,
  linkColumn,
  check,
  decorate,
  empty,
  toolbar,
}: {
  /** Names the saved column layout and the grid's element ids. */
  id: string;
  label: string;
  columns: GridColumn<R>[];
  rows: R[] | undefined;
  loading?: boolean;
  error?: ApiError | null;
  onRetry?: () => void;
  rowHref?: (row: R) => string | undefined;
  linkColumn?: string;
  /** A column of boxes (a boolean column) that chooses rows. */
  check?: GridCheck<R>;
  decorate?: GridDecorate<R>;
  /** Shown instead of the grid when there are no rows. */
  empty?: ReactNode;
  toolbar?: ReactNode;
}) {
  const decorateRef = useRef(decorate);
  decorateRef.current = decorate;
  const checkRef = useRef(check);
  checkRef.current = check;
  const hrefRef = useRef(rowHref);
  hrefRef.current = rowHref;
  // biome-ignore lint/correctness/useExhaustiveDependencies: the callbacks are read through refs
  const slots = useMemo(
    () =>
      shadcnGridSlots<R>({
        link: linkColumn ? { columnId: linkColumn, href: (row) => hrefRef.current?.(row) } : undefined,
        decorate: (columnId, row, text) => decorateRef.current?.(columnId, row, text),
        check: check
          ? {
              columnId: check.columnId,
              label: (row) => checkRef.current?.label(row) ?? "",
              onToggle: (row, on) => checkRef.current?.onToggle(row, on),
            }
          : undefined,
      }),
    [linkColumn, Boolean(check)],
  );
  const onEdit = check
    ? (changes: CellChange<R>[]) => {
        for (const change of changes) {
          if (change.columnId === check.columnId) check.onToggle(change.row, change.newValue === true);
        }
      }
    : undefined;
  const [available, setAvailable] = useState(0);
  const boxRef = useRef<HTMLDivElement | null>(null);
  useEffect(() => {
    const box = boxRef.current;
    if (!box) return;
    const observer = new ResizeObserver(([entry]) => setAvailable(Math.floor((entry?.contentRect.width ?? 0) - 4)));
    observer.observe(box);
    return () => observer.disconnect();
  }, []);
  // Widths fitted to the space and the rows (a width the user dragged is kept).
  const shown = useMemo(() => {
    const widths = available > 0 ? fitWidths(columns, rows ?? [], available) : null;
    return columns.map((column) => ({ ...column, width: widths?.get(column.id) ?? column.width }));
  }, [columns, rows, available]);
  const count = rows?.length ?? 6;
  const height = ROW_HEIGHT * Math.min(Math.max(count, 3), VISIBLE) + 40 + 4;

  return (
    <div ref={boxRef} className="flex flex-col gap-3">
      {error ? (
        <Alert
          title={t("list.load_failed")}
          actions={
            onRetry ? (
              <Button variant="outline" size="sm" onClick={onRetry}>
                {t("action.retry")}
              </Button>
            ) : undefined
          }
        >
          {error.message}
        </Alert>
      ) : null}
      {rows !== undefined && rows.length === 0 && !loading && !error && empty ? (
        <>
          {toolbar}
          <div className="flex flex-col items-center gap-3 rounded-lg border bg-card px-4 py-10 text-center text-sm text-muted-foreground">
            {empty}
          </div>
        </>
      ) : (
        <Grid<R>
          id={id}
          aria-label={label}
          mode="client"
          columns={shown}
          rows={rows ?? []}
          loading={loading && rows === undefined}
          rowHeight={ROW_HEIGHT}
          height={height}
          slots={slots}
          labels={GRID_LABELS}
          locale={locale()}
          layoutStorage={localStorageLayout("erpcraft.grid.")}
          onEdit={onEdit}
          toolbarExtra={toolbar}
        />
      )}
    </div>
  );
}
