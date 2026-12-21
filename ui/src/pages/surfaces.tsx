import { type FormEvent, useState } from "react";
import { Link, useParams } from "react-router";
import { ApiError, api } from "@/api/client";
import type { Json, JsonObject } from "@/api/types";
import { Alert } from "@/components/alert";
import { Button } from "@/components/button";
import { Input } from "@/components/ui/input";
import { Skeleton } from "@/components/ui/skeleton";
import { t } from "@/i18n/t";
import { useAsync } from "@/lib/use-async";

/*
 * Screens a module ships, forms and role home pages: each is a list of
 * blocks the server already cut down to what the reader may use. One small
 * renderer shows them all, outside the admin layout, one column, so a phone
 * or a shared tablet works.
 */

function obj(value: Json | undefined): JsonObject {
  return value && typeof value === "object" && !Array.isArray(value) ? value : {};
}

function str(value: Json | undefined): string {
  return typeof value === "string" ? value : typeof value === "number" ? String(value) : "";
}

function list(value: Json | undefined): Json[] {
  return Array.isArray(value) ? value : [];
}

function message(error: unknown): string {
  return error instanceof ApiError ? error.message : t("error.unexpected");
}

/** Records of an entity or document list, or only how many there are. */
function Records({
  resource,
  filters,
  columns,
  countOnly,
}: {
  resource: string;
  filters: JsonObject;
  columns: string[];
  countOnly: boolean;
}) {
  const rows = useAsync(`records:${resource}:${JSON.stringify(filters)}`, (signal) =>
    api
      .runNamed("entity.list", { entity: resource, filters, limit: countOnly ? 1 : 20 }, { signal })
      .catch(() => api.runNamed("document.list", { doc_type: resource, filters, limit: countOnly ? 1 : 20 })),
  );
  if (rows.loading && !rows.data) return <Skeleton className="h-6 w-full" />;
  if (rows.error) return <Alert>{rows.error.message}</Alert>;
  const page = obj(rows.data);
  if (countOnly) return <p className="text-3xl font-semibold tabular-nums">{str(page.total)}</p>;
  const items = list(page.items).map(obj);
  const shown = columns.length
    ? columns
    : Object.keys(items[0] ?? {})
        .filter((k) => k !== "id")
        .slice(0, 4);
  if (!items.length) return <p className="text-sm text-muted-foreground">{t("grid.empty")}</p>;
  return (
    <ul className="divide-y rounded-md border">
      {items.map((item) => (
        <li key={str(item.id)} className="flex flex-wrap gap-x-4 gap-y-1 px-3 py-2 text-sm">
          {shown.map((column) => (
            <span key={column}>{str(item[column])}</span>
          ))}
        </li>
      ))}
    </ul>
  );
}

/** A command button, or a scan box that sends what is read into one input. */
function Run({ command, label, input, field }: { command: string; label: string; input: JsonObject; field?: string }) {
  const [busy, setBusy] = useState(false);
  const [value, setValue] = useState("");
  const [result, setResult] = useState<{ ok: boolean; text: string } | null>(null);
  const run = async (event?: FormEvent) => {
    event?.preventDefault();
    setBusy(true);
    try {
      await api.runNamed(command, field ? { ...input, [field]: value } : input);
      setResult({ ok: true, text: t("record.saved") });
      setValue("");
    } catch (error) {
      setResult({ ok: false, text: message(error) });
    } finally {
      setBusy(false);
    }
  };
  return (
    <div className="space-y-2">
      {field ? (
        <form onSubmit={run} className="flex gap-2">
          <Input autoFocus value={value} onChange={(e) => setValue(e.target.value)} aria-label={label} />
          <Button type="submit" busy={busy}>
            {label}
          </Button>
        </form>
      ) : (
        <Button size="lg" className="w-full" busy={busy} onClick={() => run()}>
          {label}
        </Button>
      )}
      {result ? <Alert tone={result.ok ? "info" : "destructive"}>{result.text}</Alert> : null}
    </div>
  );
}

/** One block, as the server resolved it for this reader. */
function BlockView({ block }: { block: JsonObject }) {
  const resolved = obj(block.resolved);
  const title = str(block.title) || str(resolved.name) || str(block.resource);
  const kind = str(block.kind);
  let body: React.ReactNode = null;
  if (kind === "text") body = <p className="whitespace-pre-line">{str(block.text)}</p>;
  if (kind === "list")
    body = (
      <Records
        resource={str(block.resource)}
        filters={obj(block.filters)}
        columns={list(block.columns).map(str)}
        countOnly={block.count_only === true}
      />
    );
  if (kind === "view" || kind === "count") {
    const definition = obj(resolved.definition);
    body = (
      <Records
        resource={str(resolved.resource)}
        filters={obj(definition.filters)}
        columns={list(definition.columns).map(str)}
        countOnly={kind === "count"}
      />
    );
  }
  if (kind === "command" || kind === "scan")
    body = (
      <Run
        command={str(block.command)}
        label={str(block.label) || str(resolved.label)}
        input={obj(block.input)}
        field={kind === "scan" ? str(block.field) : undefined}
      />
    );
  if (kind === "form")
    body = (
      <Button asChild size="lg" className="w-full">
        <Link to={`/forms/${encodeURIComponent(str(block.form))}`}>{str(resolved.title)}</Link>
      </Button>
    );
  return (
    <section className="space-y-2">
      {kind !== "text" && kind !== "command" && kind !== "form" && title ? (
        <h2 className="text-sm font-medium text-muted-foreground">{title}</h2>
      ) : null}
      {body}
    </section>
  );
}

function Blocks({ blocks }: { blocks: Json[] }) {
  return (
    <div className="space-y-6">
      {blocks.map(obj).map((block, index) => (
        // Blocks have no id of their own; their place is stable for a page.
        // biome-ignore lint/suspicious/noArrayIndexKey: see above
        <BlockView key={index} block={block} />
      ))}
    </div>
  );
}

function Frame({ title, children }: { title: string; children: React.ReactNode }) {
  return (
    <main className="mx-auto max-w-form space-y-6 p-4">
      <h1 className="text-xl font-semibold">{title}</h1>
      {children}
    </main>
  );
}

/** `/screens/:module/:id`: a module's touch screen. */
export function ScreenPage() {
  const { module = "", id = "" } = useParams();
  const screen = useAsync(`screen:${module}:${id}`, (signal) =>
    api.runNamed("screen.open", { module, id }, { signal }),
  );
  if (screen.error) return <Frame title={t("not_found.title")}>{<Alert>{screen.error.message}</Alert>}</Frame>;
  if (!screen.data) return <Skeleton className="m-4 h-40" />;
  const data = obj(screen.data);
  return (
    <Frame title={str(data.title)}>
      <Blocks blocks={list(data.blocks)} />
    </Frame>
  );
}

/** `/home`: the home pages of the reader's roles. */
export function RoleHomePage() {
  const home = useAsync("home", (signal) => api.runNamed("home.get", {}, { signal }));
  if (home.error) return <Alert>{home.error.message}</Alert>;
  if (!home.data) return <Skeleton className="m-4 h-40" />;
  return (
    <>
      {list(obj(home.data).pages)
        .map(obj)
        .map((page) => (
          <Frame key={str(page.role_id)} title={str(page.title)}>
            <Blocks blocks={list(page.blocks)} />
          </Frame>
        ))}
    </>
  );
}

/** Whether a field shows: the server works conditions out; here only equality is mirrored. */
function shows(field: JsonObject, values: JsonObject): boolean {
  const condition = str(field.visible_when);
  if (!condition) return true;
  const match = /^values\.([\w.]+)\s*==\s*'([^']*)'$/.exec(condition.trim());
  return match ? str(values[match[1] ?? ""]) === match[2] : true;
}

/** `/forms/:name`: a form that runs one command. */
export function FormRunPage() {
  const { name = "" } = useParams();
  const form = useAsync(`form:${name}`, (signal) => api.runNamed("form.get", { name }, { signal }));
  const [values, setValues] = useState<JsonObject | null>(null);
  const [busy, setBusy] = useState(false);
  const [result, setResult] = useState<{ ok: boolean; text: string } | null>(null);
  if (form.error) return <Frame title={t("not_found.title")}>{<Alert>{form.error.message}</Alert>}</Frame>;
  if (!form.data) return <Skeleton className="m-4 h-40" />;
  const data = obj(form.data);
  const fields = list(data.fields).map(obj);
  const opening: JsonObject = Object.fromEntries(
    list(data.opening)
      .map(obj)
      .map((f) => [str(f.name), f.value ?? ""]),
  );
  const current = values ?? opening;
  const send = async (event: FormEvent) => {
    event.preventDefault();
    setBusy(true);
    try {
      await api.runNamed("form.submit", { name, values: current });
      setResult({ ok: true, text: t("record.saved") });
      setValues(opening);
    } catch (error) {
      setResult({ ok: false, text: message(error) });
    } finally {
      setBusy(false);
    }
  };
  return (
    <Frame title={str(data.title)}>
      <form onSubmit={send} className="space-y-4">
        {fields
          .filter((field) => shows(field, current))
          .map((field) => {
            const key = str(field.name);
            const kind = str(field.kind);
            const set = (value: Json) => setValues({ ...current, [key]: value });
            return (
              <div key={key} className="space-y-1">
                <label htmlFor={`field-${key}`} className="block text-sm font-medium">
                  {str(field.label)}
                </label>
                {kind === "choice" ? (
                  <select
                    id={`field-${key}`}
                    className="w-full rounded-md border bg-background px-3 py-2"
                    value={str(current[key])}
                    onChange={(e) => set(e.target.value)}
                  >
                    <option value="" />
                    {list(field.options).map((option) => (
                      <option key={str(option)} value={str(option)}>
                        {str(option)}
                      </option>
                    ))}
                  </select>
                ) : kind === "yes_no" ? (
                  <input
                    id={`field-${key}`}
                    type="checkbox"
                    checked={current[key] === true}
                    onChange={(e) => set(e.target.checked)}
                  />
                ) : (
                  <Input
                    id={`field-${key}`}
                    type={kind === "date" ? "date" : "text"}
                    inputMode={kind === "number" ? "decimal" : undefined}
                    autoFocus={kind === "scan"}
                    required={field.required === true}
                    value={str(current[key])}
                    onChange={(e) => set(e.target.value)}
                  />
                )}
                {field.help ? <span className="text-xs text-muted-foreground">{str(field.help)}</span> : null}
              </div>
            );
          })}
        <Button type="submit" size="lg" className="w-full" busy={busy}>
          {str(data.submit_label)}
        </Button>
        {result ? <Alert tone={result.ok ? "info" : "destructive"}>{result.text}</Alert> : null}
      </form>
    </Frame>
  );
}
