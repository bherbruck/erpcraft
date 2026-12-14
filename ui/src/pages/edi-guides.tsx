// A partner's implementation guide, kept as data (`edi_guide` and its messages): tried on a
// sample file before it is trusted (`edi_guide.check`), written to a file to keep or move
// (`edi_guide.export`), read back from one (`edi_guide.import`), and proposed from a partner's
// sample orders (`edi_guide.derive`), which is then saved as a guide through the same import.

import { Download, Upload } from "lucide-react";
import { type FormEvent, useState } from "react";
import { Link, useNavigate } from "react-router";
import { ApiError, api } from "@/api/client";
import type { EdiGuideCheckOutput, EdiGuideDeriveOutput, EdiGuideImportInput } from "@/api/generated";
import type { EntityRecord } from "@/api/types";
import { useApp, useCompany } from "@/app/context";
import { Alert } from "@/components/alert";
import { Badge } from "@/components/badge";
import { Button } from "@/components/button";
import { download } from "@/components/file-action";
import { FormField } from "@/components/form-field";
import { PageHeader, Section } from "@/components/page";
import { Checkbox } from "@/components/ui/checkbox";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import { t } from "@/i18n/t";
import { canRun, findCommand } from "@/lib/meta";
import { paths } from "@/lib/paths";
import { newKey } from "@/lib/text";
import { NotFoundPage } from "./not-found";

export const EDI_GUIDE = "edi_guide";
export const GUIDE_IMPORT = "edi_guide.import";
export const GUIDE_DERIVE = "edi_guide.derive";
const CHECK = "edi_guide.check";
const EXPORT = "edi_guide.export";

type GuideFile = EdiGuideImportInput["file"];

function failed(cause: unknown): ApiError {
  return cause instanceof ApiError ? cause : new ApiError(0, "error", t("error.unexpected"));
}

/** Under a guide's settings: try it on a sample, and write it to a file. */
export function EdiGuidePanel({ guide }: { guide: EntityRecord }) {
  const { meta } = useApp();
  const [file, setFile] = useState<File | null>(null);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<ApiError | null>(null);
  const [checked, setChecked] = useState<EdiGuideCheckOutput | null>(null);

  async function check(event: FormEvent): Promise<void> {
    event.preventDefault();
    if (!file) return;
    setBusy(true);
    setError(null);
    try {
      setChecked(await api.run(CHECK, { guide_id: guide.id, content: await file.text() }));
    } catch (cause) {
      setError(failed(cause));
    }
    setBusy(false);
  }

  async function exportGuide(): Promise<void> {
    setError(null);
    try {
      const written = await api.run(EXPORT, { guide_id: guide.id });
      download(`${written.code}.guide.json`, "application/json", `${JSON.stringify(written, null, 2)}\n`);
    } catch (cause) {
      setError(failed(cause));
    }
  }

  return (
    <Section
      title={t("guide.try")}
      aside={
        canRun(meta, EXPORT) ? (
          <Button variant="outline" size="sm" onClick={() => void exportGuide()}>
            <Download aria-hidden="true" />
            {t("guide.export")}
          </Button>
        ) : null
      }
    >
      {canRun(meta, CHECK) ? (
        <form noValidate onSubmit={(event) => void check(event)} className="flex flex-wrap items-end gap-3">
          <FormField id="guide-sample" label={t("guide.sample")} hint={t("guide.sample_hint")}>
            <Input
              id="guide-sample"
              type="file"
              accept=".x12,.edi,.txt,text/plain"
              onChange={(event) => setFile(event.target.files?.[0] ?? null)}
            />
          </FormField>
          <Button type="submit" variant="outline" busy={busy} disabled={!file}>
            {t("guide.check")}
          </Button>
        </form>
      ) : null}
      {error ? <Alert>{error.message}</Alert> : null}
      {checked ? (
        <ul className="divide-y rounded-md border bg-card text-sm">
          {checked.messages.length === 0 ? (
            <li className="px-3 py-2 text-muted-foreground">{t("guide.no_messages")}</li>
          ) : null}
          {checked.messages.map((message) => (
            <li key={`${message.position}|${message.control}`} className="space-y-1 px-3 py-2">
              <div className="flex flex-wrap items-center gap-3">
                <span className="font-medium">{message.message}</span>
                <span className="text-muted-foreground">{t("guide.control", { control: message.control })}</span>
                {message.violations.length === 0 ? (
                  <Badge tone="success">{t("guide.meets")}</Badge>
                ) : (
                  <Badge tone="warning">{t("guide.breaks", { count: message.violations.length })}</Badge>
                )}
              </div>
              {message.violations.length > 0 ? (
                <ul className="list-disc ps-5 text-muted-foreground">
                  {message.violations.map((violation) => (
                    <li key={violation}>{violation}</li>
                  ))}
                </ul>
              ) : null}
            </li>
          ))}
        </ul>
      ) : null}
    </Section>
  );
}

/** Save a guide file: one written by `edi_guide.export`, or one proposed from samples. */
async function importGuide(companyId: string, file: GuideFile, replace: boolean): Promise<string> {
  const saved = await api.run(GUIDE_IMPORT, { company_id: companyId, file, replace }, { idempotencyKey: newKey() });
  return saved.guide_id;
}

/** `/run/edi_guide.import`: a guide file, read in the browser and saved for the company. */
export function GuideImportPage() {
  const { meta } = useApp();
  const { code, company } = useCompany();
  const navigate = useNavigate();
  const command = findCommand(meta, GUIDE_IMPORT);
  const [file, setFile] = useState<File | null>(null);
  const [replace, setReplace] = useState(false);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<ApiError | null>(null);
  if (!command || !canRun(meta, GUIDE_IMPORT)) return <NotFoundPage />;

  async function submit(event: FormEvent): Promise<void> {
    event.preventDefault();
    if (!file || !company) return;
    setBusy(true);
    setError(null);
    try {
      const parsed: unknown = JSON.parse(await file.text());
      const id = await importGuide(company.id, parsed as GuideFile, replace);
      navigate(paths.entityRecord(code, EDI_GUIDE, id));
    } catch (cause) {
      setError(cause instanceof SyntaxError ? new ApiError(0, "error", t("guide.not_json")) : failed(cause));
      setBusy(false);
    }
  }

  return (
    <>
      <PageHeader
        crumbs={[{ label: t("guide.guides"), to: paths.entityList(code, EDI_GUIDE) }]}
        title={command.label}
      />
      <p className="mb-4 max-w-form text-sm text-muted-foreground">{command.description}</p>
      <form noValidate onSubmit={(event) => void submit(event)} className="max-w-form space-y-4">
        {error ? <Alert>{error.message}</Alert> : null}
        <FormField id="guide-file" label={t("guide.file")}>
          <Input
            id="guide-file"
            type="file"
            accept=".json,application/json"
            onChange={(event) => setFile(event.target.files?.[0] ?? null)}
          />
        </FormField>
        <Label className="flex items-center gap-2">
          <Checkbox checked={replace} onCheckedChange={(on) => setReplace(on === true)} />
          {t("guide.replace")}
        </Label>
        <Button type="submit" busy={busy} disabled={!file}>
          <Upload aria-hidden="true" />
          {command.label}
        </Button>
      </form>
    </>
  );
}

/** `/run/edi_guide.derive`: a partner's sample files, read, and what they share proposed as a guide. */
export function GuideDerivePage() {
  const { meta } = useApp();
  const { code, company } = useCompany();
  const navigate = useNavigate();
  const command = findCommand(meta, GUIDE_DERIVE);
  const [files, setFiles] = useState<File[]>([]);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<ApiError | null>(null);
  const [derived, setDerived] = useState<EdiGuideDeriveOutput | null>(null);
  const [guideCode, setGuideCode] = useState("");
  const [name, setName] = useState("");
  if (!command || !canRun(meta, GUIDE_DERIVE)) return <NotFoundPage />;

  async function derive(event: FormEvent): Promise<void> {
    event.preventDefault();
    setBusy(true);
    setError(null);
    try {
      const content = await Promise.all(files.map((file) => file.text()));
      setDerived(await api.run(GUIDE_DERIVE, { content }));
    } catch (cause) {
      setError(failed(cause));
    }
    setBusy(false);
  }

  async function save(): Promise<void> {
    if (!derived || !company) return;
    setBusy(true);
    setError(null);
    try {
      const id = await importGuide(
        company.id,
        {
          format: "erpcraft-edi-guide",
          code: guideCode,
          name,
          syntax: derived.syntax,
          version: derived.version,
          messages: derived.messages,
        },
        false,
      );
      navigate(paths.entityRecord(code, EDI_GUIDE, id));
    } catch (cause) {
      setError(failed(cause));
      setBusy(false);
    }
  }

  return (
    <>
      <PageHeader
        crumbs={[{ label: t("guide.guides"), to: paths.entityList(code, EDI_GUIDE) }]}
        title={command.label}
      />
      <p className="mb-4 max-w-form text-sm text-muted-foreground">{command.description}</p>
      <form noValidate onSubmit={(event) => void derive(event)} className="max-w-form space-y-4">
        {error ? <Alert>{error.message}</Alert> : null}
        <FormField id="guide-samples" label={t("guide.samples")} hint={t("guide.samples_hint")}>
          <Input
            id="guide-samples"
            type="file"
            multiple
            accept=".x12,.edi,.txt,text/plain"
            onChange={(event) => setFiles([...(event.target.files ?? [])])}
          />
        </FormField>
        <Button type="submit" busy={busy && !derived} disabled={files.length === 0}>
          {command.label}
        </Button>
      </form>
      {derived ? (
        <div className="mt-6 max-w-form space-y-4">
          <Section title={t("guide.proposed", { syntax: derived.syntax, version: derived.version })}>
            <ul className="divide-y rounded-md border bg-card text-sm">
              {derived.messages.map((message) => (
                <li key={`${message.message}|${message.direction}`} className="flex gap-3 px-3 py-2">
                  <span className="font-medium">{message.message}</span>
                  <span className="text-muted-foreground">
                    {t("guide.from_samples", { count: derived.samples[message.message] ?? 0 })}
                  </span>
                </li>
              ))}
            </ul>
            {derived.unknown_qualifiers.length > 0 ? (
              <Alert tone="warning">{t("guide.unknown", { list: derived.unknown_qualifiers.join(", ") })}</Alert>
            ) : null}
          </Section>
          <div className="grid gap-4 sm:grid-cols-2">
            <FormField id="guide-code" label={t("guide.code")} required>
              <Input id="guide-code" value={guideCode} onChange={(event) => setGuideCode(event.target.value)} />
            </FormField>
            <FormField id="guide-name" label={t("guide.name")} required>
              <Input id="guide-name" value={name} onChange={(event) => setName(event.target.value)} />
            </FormField>
          </div>
          <Button busy={busy} disabled={!guideCode || !name} onClick={() => void save()}>
            {t("guide.save")}
          </Button>
          <p className="text-sm text-muted-foreground">
            <Link to={paths.entityList(code, EDI_GUIDE)} className="underline underline-offset-2">
              {t("guide.guides")}
            </Link>
          </p>
        </div>
      ) : null}
    </>
  );
}
