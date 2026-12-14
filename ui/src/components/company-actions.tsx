// Actions on a whole list for the current company, such as running the recurring invoices that
// are due or issuing a statement to every customer: commands about the list's resource that take
// the company and no record. Each runs through the preview dialog, which asks for the rest of its
// input; the list is loaded again when it is done.

import { useState } from "react";
import type { Json } from "@/api/types";
import { useApp, useCompany } from "@/app/context";
import { Button } from "@/components/button";
import { ActionDialog } from "@/components/command-action";
import { canRun, commandInputs, type ResourceAction, toAction } from "@/lib/meta";
import { hasCommandPage } from "@/pages/command-page";

/** Commands about `resource` that run for the whole company. */
export function companyActions(meta: ReturnType<typeof useApp>["meta"], resource: string): ResourceAction[] {
  return meta.commands
    .filter((command) => {
      if (command.resource !== resource || command.read_only || command.creates !== null) return false;
      if (hasCommandPage(command.name) || !canRun(meta, command.name)) return false;
      const inputs = commandInputs(command);
      return (
        !inputs.some((input) => input.name === "id") &&
        inputs.some((input) => input.name === "company_id" && input.required)
      );
    })
    .map(toAction);
}

export function CompanyActions({ resource, onDone }: { resource: string; onDone: (result: Json) => void }) {
  const { meta } = useApp();
  const { company } = useCompany();
  const [running, setRunning] = useState<ResourceAction | null>(null);
  const actions = companyActions(meta, resource);
  if (!company || actions.length === 0) return null;
  return (
    <>
      {actions.map((action) => (
        <Button key={action.command.name} variant="outline" onClick={() => setRunning(action)}>
          {action.label}
        </Button>
      ))}
      {running ? (
        <ActionDialog
          action={running}
          input={{ company_id: company.id }}
          subject={company.name}
          current={{}}
          fields={[]}
          onClose={() => setRunning(null)}
          onDone={(result) => {
            setRunning(null);
            onDone(result);
          }}
        />
      ) : null}
    </>
  );
}
