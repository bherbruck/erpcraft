// What an EDI partner's page shows below its settings: its numbers for our items and places (the
// cross-references its files are read and written with), and its message log, newest first. Each
// list is the entity's own, filtered by the partner; a row opens its record, and "New" starts one
// for this partner.

import type { GridColumn } from "@erpcraft/grid";
import { Plus } from "lucide-react";
import { useMemo } from "react";
import { Link } from "react-router";
import { api } from "@/api/client";
import type { EntityRecord } from "@/api/types";
import { useApp, useCompany } from "@/app/context";
import { Button } from "@/components/button";
import { fieldColumn } from "@/components/list-grid";
import { Section } from "@/components/page";
import { ReportGrid } from "@/components/report-grid";
import { t } from "@/i18n/t";
import { useLinkLabelsVersion } from "@/lib/link-labels";
import { canEntity, findEntity } from "@/lib/meta";
import { paths } from "@/lib/paths";
import { useAsync } from "@/lib/use-async";

export const EDI_PARTNER = "edi_partner";

const LISTS: { entity: string; fields: string[]; sort: string[]; limit: number }[] = [
  {
    entity: "edi_item_xref",
    fields: ["item_id", "kind", "value", "partner_uom", "units_per"],
    sort: ["value"],
    limit: 500,
  },
  {
    entity: "edi_location_xref",
    fields: ["qualifier", "code", "address_id", "warehouse_id"],
    sort: ["code"],
    limit: 500,
  },
  {
    entity: "edi_message",
    fields: ["created_at", "direction", "message", "business_key", "state", "ack_status", "ack_due_at"],
    sort: ["-created_at"],
    limit: 50,
  },
];

export function EdiPartnerPanel({ partner }: { partner: EntityRecord }) {
  return (
    <>
      {LISTS.map((list) => (
        <PartnerList key={list.entity} partner={partner} {...list} />
      ))}
    </>
  );
}

function PartnerList({
  partner,
  entity: name,
  fields: names,
  sort,
  limit,
}: {
  partner: EntityRecord;
  entity: string;
  fields: string[];
  sort: string[];
  limit: number;
}) {
  const { meta } = useApp();
  const { code } = useCompany();
  const entity = findEntity(meta, name);
  const readable = entity !== undefined && canEntity(meta, name, "read");
  const labels = useLinkLabelsVersion();
  const rows = useAsync(readable ? `${name}|${partner.id}` : null, (signal) =>
    api.run("entity.list", { entity: name, filters: { partner_id: partner.id }, sort, limit }, { signal }),
  );
  // biome-ignore lint/correctness/useExhaustiveDependencies: labels that arrive name the links
  const columns = useMemo<GridColumn<EntityRecord>[]>(
    () =>
      (entity?.fields ?? [])
        .filter((field) => names.includes(field.name))
        .sort((a, b) => names.indexOf(a.name) - names.indexOf(b.name))
        .map((field) => fieldColumn<EntityRecord>(field, (row) => row[field.name], { sortField: null })),
    [entity, names, labels],
  );
  if (!entity || !readable) return null;
  const canCreate = canEntity(meta, name, "create") && !entity.read_only;
  const linkColumn = names[0] ?? "id";
  return (
    <Section
      title={t("partner.list", { label: entity.plural })}
      aside={
        canCreate ? (
          <Button asChild variant="outline" size="sm">
            <Link
              to={`${paths.entityNew(code, name)}?${new URLSearchParams({
                partner_id: partner.id,
                company_id: String(partner.company_id ?? ""),
              })}`}
            >
              <Plus aria-hidden="true" />
              {t("record.new", { label: entity.label })}
            </Link>
          </Button>
        ) : null
      }
    >
      <ReportGrid<EntityRecord>
        id={`partner-${name}`}
        label={entity.plural}
        columns={columns}
        rows={rows.data?.items}
        loading={rows.loading}
        error={rows.error}
        onRetry={rows.reload}
        linkColumn={linkColumn}
        rowHref={(row) => paths.entityRecord(code, name, row.id)}
        empty={<p>{t("partner.none", { label: entity.plural })}</p>}
      />
      {rows.data && rows.data.total > rows.data.items.length ? (
        <p className="text-sm text-muted-foreground">
          {t("partner.more", { shown: rows.data.items.length, total: rows.data.total })}
        </p>
      ) : null}
    </Section>
  );
}
