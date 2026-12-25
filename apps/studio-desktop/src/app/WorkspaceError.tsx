import type { ReactNode } from "react";
import { Banner } from "@layrs/ui";
import { explainError } from "./errors";
import { useWorkspace } from "./workspace";

/** Why the last local operation failed. A dialog that starts one shows it too: it covers the page. */
export function WorkspaceError({ actions }: { actions?: ReactNode }) {
  const { error } = useWorkspace();
  if (!error) return null;
  const { title, body, detail } = explainError(error);
  return (
    <Banner tone="danger" title={title} actions={actions}>
      {body}
      <code className="project-error__detail">{detail}</code>
    </Banner>
  );
}
