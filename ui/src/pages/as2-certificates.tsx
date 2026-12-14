// An AS2 transport's certificates of ours (`as2.certificate`): what to give the partner, each in
// PEM with its SHA-256 fingerprint (to read out over the telephone) and when it expires. The
// private keys are the server's and are never shown. Rotate is the record's own action.

import { Copy } from "lucide-react";
import { useState } from "react";
import { api } from "@/api/client";
import { useApp } from "@/app/context";
import { Alert } from "@/components/alert";
import { Badge } from "@/components/badge";
import { Button } from "@/components/button";
import { Section } from "@/components/page";
import { t } from "@/i18n/t";
import { formatCalendarDate, formatTimestamp } from "@/lib/dates";
import { canRun } from "@/lib/meta";
import { useAsync } from "@/lib/use-async";

const CERTIFICATE = "as2.certificate";

export function As2Certificates({ transportId, version }: { transportId: string; version?: string }) {
  const { meta } = useApp();
  const allowed = canRun(meta, CERTIFICATE);
  const list = useAsync(allowed ? `${transportId}|${version ?? ""}` : null, (signal) =>
    api.run(CERTIFICATE, { id: transportId }, { signal }),
  );
  const [copied, setCopied] = useState<string | null>(null);
  if (!allowed) return null;
  return (
    <Section title={t("as2.certificates")}>
      <p className="text-sm text-muted-foreground">{t("as2.certificates_hint")}</p>
      {list.error ? <Alert>{list.error.message}</Alert> : null}
      {list.data?.certificates.map((certificate) => (
        <div key={certificate.id} className="space-y-2 rounded-md border bg-card p-3 text-sm">
          <div className="flex flex-wrap items-center gap-2">
            {certificate.current ? <Badge tone="success">{t("as2.current")}</Badge> : <Badge>{t("as2.older")}</Badge>}
            <span>{t("as2.expires", { date: formatCalendarDate(certificate.not_after.slice(0, 10)) })}</span>
            <span className="text-muted-foreground">
              {t("as2.made", { at: formatTimestamp(certificate.created_at) })}
            </span>
            <Button
              size="sm"
              variant="outline"
              className="ms-auto"
              onClick={() =>
                void navigator.clipboard?.writeText(certificate.certificate).then(() => setCopied(certificate.id))
              }
            >
              <Copy aria-hidden="true" />
              {copied === certificate.id ? t("as2.copied") : t("as2.copy")}
            </Button>
          </div>
          <div>
            <span className="text-muted-foreground">{t("as2.fingerprint")} </span>
            <code className="break-all">{certificate.fingerprint}</code>
          </div>
          <pre className="max-h-40 overflow-auto rounded bg-muted p-2 text-xs">{certificate.certificate}</pre>
        </div>
      ))}
    </Section>
  );
}
