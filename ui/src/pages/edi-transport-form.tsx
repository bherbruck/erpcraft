// An EDI transport, created or changed through `edi_transport.create` and `.update`: the form asks
// only for what its kind uses (an SFTP mailbox, or an AS2 connection), with the inputs' labels and
// help from the commands' schemas. A secret (the mailbox's password or key) is write-only: it is
// sent when typed and never shown. On an update, what is left alone is kept by the server.

import { type FormEvent, useMemo, useRef, useState } from "react";
import { useNavigate, useParams } from "react-router";
import { ApiError, api } from "@/api/client";
import type { Json, JsonObject } from "@/api/types";
import { useApp, useCompany } from "@/app/context";
import { Alert } from "@/components/alert";
import { Button } from "@/components/button";
import { CommandInput } from "@/components/command-input";
import { FormField } from "@/components/form-field";
import { PageHeader } from "@/components/page";
import { NativeSelect } from "@/components/ui/native-select";
import { Textarea } from "@/components/ui/textarea";
import { UnsavedDialog, useUnsavedGuard } from "@/components/unsaved-guard";
import { type MessageKey, t } from "@/i18n/t";
import { canRun, commandInputs, findCommand, findEntity, type InputProperty } from "@/lib/meta";
import { paths } from "@/lib/paths";
import { newKey } from "@/lib/text";
import { useAsync } from "@/lib/use-async";
import { NotFoundPage } from "./not-found";

export const EDI_TRANSPORT = "edi_transport";
const ENTITY = EDI_TRANSPORT;
const CREATE = "edi_transport.create";
const UPDATE = "edi_transport.update";

const COMMON = ["code", "name", "run_as_user_id", "active"];
const BY_KIND: Record<string, string[]> = {
  sftp: [
    "host",
    "port",
    "username",
    "host_key_sha256",
    "auth_method",
    "secret",
    "inbound_dir",
    "inbound_pattern",
    "after_read",
    "poll_minutes",
    "outbound_dir",
    "outbound_name",
  ],
  as2: [
    "as2_url",
    "our_as2_id",
    "their_as2_id",
    "their_certificate",
    "sign_algorithm",
    "encrypt_algorithm",
    "compress",
    "mdn",
    "mdn_url",
    "allow_legacy",
  ],
  manual: [],
};

/** The choices of inputs the schemas give as text, with words for each. */
const CHOICES: Record<string, { value: string; label: MessageKey }[]> = {
  kind: [
    { value: "sftp", label: "transport.kind.sftp" },
    { value: "as2", label: "transport.kind.as2" },
    { value: "manual", label: "transport.kind.manual" },
  ],
  after_read: [
    { value: "delete", label: "transport.after_read.delete" },
    { value: "rename", label: "transport.after_read.rename" },
    { value: "leave", label: "transport.after_read.leave" },
  ],
  auth_method: [
    { value: "password", label: "transport.auth.password" },
    { value: "key", label: "transport.auth.key" },
  ],
  sign_algorithm: [
    { value: "sha256", label: "transport.sign.sha256" },
    { value: "sha384", label: "transport.sign.sha384" },
    { value: "sha512", label: "transport.sign.sha512" },
    { value: "sha1", label: "transport.sign.sha1" },
    { value: "none", label: "transport.sign.none" },
  ],
  encrypt_algorithm: [
    { value: "aes256-cbc", label: "transport.encrypt.aes256" },
    { value: "aes192-cbc", label: "transport.encrypt.aes192" },
    { value: "aes128-cbc", label: "transport.encrypt.aes128" },
    { value: "none", label: "transport.encrypt.none" },
  ],
  mdn: [
    { value: "sync", label: "transport.mdn.sync" },
    { value: "async", label: "transport.mdn.async" },
    { value: "none", label: "transport.mdn.none" },
  ],
};

/** Inputs that are long text: a certificate in PEM, or a private key. */
const LONG = new Set(["their_certificate"]);

export function EdiTransportFormPage() {
  const { meta } = useApp();
  const { id } = useParams();
  const creating = id === undefined;
  const command = findCommand(meta, creating ? CREATE : UPDATE);
  const entity = findEntity(meta, ENTITY);
  const existing = useAsync(id ? id : null, (signal) =>
    api.run("entity.get", { entity: ENTITY, id: id ?? "" }, { signal }),
  );
  if (!command || !entity || !canRun(meta, command.name)) return <NotFoundPage />;
  if (!creating && !existing.data) {
    return existing.error ? <Alert>{existing.error.message}</Alert> : <p>{t("app.loading")}</p>;
  }
  return <TransportForm key={id ?? "new"} commandName={command.name} existing={existing.data ?? null} />;
}

function TransportForm({ commandName, existing }: { commandName: string; existing: JsonObject | null }) {
  const { meta } = useApp();
  const { code, company } = useCompany();
  const navigate = useNavigate();
  const command = findCommand(meta, commandName);
  const entity = findEntity(meta, ENTITY);
  const inputs = useMemo(() => (command ? commandInputs(command) : []), [command]);
  const byName = useMemo(() => new Map(inputs.map((input) => [input.name, input])), [inputs]);
  // An update starts from the record; secrets are never part of it.
  const initial = useMemo<Record<string, Json>>(() => {
    const out: Record<string, Json> = { kind: "sftp", active: true };
    if (existing) {
      for (const input of inputs) {
        const value = existing[input.name];
        if (value !== undefined && value !== null && !input.secret) out[input.name] = value;
      }
      if (existing.kind === "as2") {
        out.sign_algorithm = existing.sign_algorithm ?? "none";
        out.encrypt_algorithm = existing.encrypt_algorithm ?? "none";
      }
    }
    return out;
  }, [existing, inputs]);
  const [values, setValues] = useState<Record<string, Json>>(initial);
  const [error, setError] = useState<ApiError | null>(null);
  const [saving, setSaving] = useState(false);
  const key = useRef({ input: "", key: newKey() });
  const dirty = JSON.stringify(values) !== JSON.stringify(initial);
  const { blocker, allowNext } = useUnsavedGuard(dirty);
  const kind = typeof values.kind === "string" ? values.kind : "sftp";
  const shown = [...COMMON, ...(BY_KIND[kind] ?? [])].filter(
    (name) => byName.has(name) && !(name === "mdn_url" && values.mdn !== "async"),
  );

  async function submit(event: FormEvent): Promise<void> {
    event.preventDefault();
    if (saving || !company || !command) return;
    const input: JsonObject = existing ? { id: String(existing.id) } : { company_id: company.id };
    input.kind = kind;
    for (const name of shown) {
      const value = values[name];
      if (value === undefined || value === null || value === "") continue;
      const property = byName.get(name);
      input[name] = property?.type === "integer" && typeof value === "string" ? Number.parseInt(value, 10) : value;
    }
    const text = JSON.stringify(input);
    if (key.current.input !== text) key.current = { input: text, key: newKey() };
    setSaving(true);
    setError(null);
    try {
      const result = await api.runNamed(command.name, input, { idempotencyKey: key.current.key });
      allowNext();
      const saved = result && typeof result === "object" && !Array.isArray(result) ? result.id : null;
      navigate(typeof saved === "string" ? paths.entityRecord(code, ENTITY, saved) : paths.entityList(code, ENTITY), {
        replace: true,
      });
    } catch (cause) {
      setError(cause instanceof ApiError ? cause : new ApiError(0, "error", t("error.unexpected")));
      setSaving(false);
    }
  }

  const field = (property: InputProperty) => {
    const id = `transport-${property.name}`;
    const fieldError = error?.field === property.name ? error.message : null;
    const value = values[property.name];
    const change = (next: Json) => setValues((previous) => ({ ...previous, [property.name]: next }));
    const choices = CHOICES[property.name];
    const label = entity?.fields.find((candidate) => candidate.name === property.name)?.label ?? property.label;
    return (
      <FormField
        key={property.name}
        id={id}
        label={label}
        required={property.required || (property.name === "code" && !existing)}
        error={fieldError}
        hint={property.description}
        hintId={`${id}-help`}
        className={LONG.has(property.name) || property.name === "secret" ? "sm:col-span-2" : undefined}
      >
        {choices ? (
          <NativeSelect
            id={id}
            className="w-full"
            value={typeof value === "string" ? value : ""}
            onChange={(event) => change(event.target.value)}
          >
            {property.name === "kind" || property.name === "auth_method" ? null : (
              <option value="">{t("value.none")}</option>
            )}
            {choices.map((choice) => (
              <option key={choice.value} value={choice.value}>
                {t(choice.label)}
              </option>
            ))}
          </NativeSelect>
        ) : LONG.has(property.name) || (property.name === "secret" && values.auth_method === "key") ? (
          <Textarea
            id={id}
            rows={6}
            className="font-mono text-xs"
            autoComplete="off"
            spellCheck={false}
            value={typeof value === "string" ? value : ""}
            onChange={(event) => change(event.target.value)}
          />
        ) : (
          <CommandInput
            property={property}
            id={id}
            value={value}
            companyId={company?.id ?? null}
            onChange={change}
            describedBy={fieldError ? `${id}-error` : `${id}-help`}
          />
        )}
      </FormField>
    );
  };
  const kindInput = byName.get("kind");

  return (
    <>
      <PageHeader
        sticky
        crumbs={[
          { label: entity?.plural ?? ENTITY, to: paths.entityList(code, ENTITY) },
          ...(existing
            ? [{ label: String(existing.code ?? ""), to: paths.entityRecord(code, ENTITY, String(existing.id)) }]
            : []),
        ]}
        title={existing ? t("transport.edit", { code: String(existing.code ?? "") }) : t("transport.new")}
        actions={
          <Button type="submit" form="transport-form" busy={saving}>
            {command?.label ?? t("action.save")}
          </Button>
        }
      />
      <form
        id="transport-form"
        noValidate
        onSubmit={(event) => void submit(event)}
        className="w-full max-w-form space-y-4"
      >
        {error && !shown.includes(error.field ?? "") ? (
          <Alert title={t("record.save_failed")}>{error.message}</Alert>
        ) : null}
        {kind === "as2" ? <Alert tone="info">{t("transport.as2_note")}</Alert> : null}
        <div className="grid gap-x-4 gap-y-4 rounded-lg border bg-card p-4 sm:grid-cols-2">
          {kindInput && !existing ? field(kindInput) : null}
          {shown.map((name) => {
            const property = byName.get(name);
            return property ? field(property) : null;
          })}
        </div>
      </form>
      <UnsavedDialog blocker={blocker} />
    </>
  );
}
