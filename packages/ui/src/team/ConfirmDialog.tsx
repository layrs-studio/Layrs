import type { ReactNode } from "react";
import { FormDialog } from "./FormDialog";

export type Confirmation = {
  title: string;
  /** Names the object and its scope, e.g. "Bob Martin · projet Atelier". */
  subject: ReactNode;
  /** What will happen, including effects on others. */
  effects: ReactNode[];
  confirmLabel: string;
  busyLabel?: string;
  danger?: boolean;
  /** Runs on confirmation; throw to keep the dialog open with the error. */
  run: () => Promise<void>;
};

/**
 * Sensitive action confirmation: object, scope and effects are spelled out;
 * the dialog stays open on failure so the reason is read in context.
 */
export function ConfirmDialog({ value, onClose }: { value: Confirmation | null; onClose: () => void }) {
  return (
    <FormDialog
      open={value !== null}
      onClose={onClose}
      title={value?.title ?? ""}
      submitLabel={value?.confirmLabel ?? ""}
      busyLabel={value?.busyLabel ?? "Envoi…"}
      danger={value?.danger}
      onSubmit={async () => {
        await value?.run();
        onClose();
      }}
      failure="Rien n’a été modifié."
      className="team-confirm"
    >
      <p className="team-confirm__subject">{value?.subject}</p>
      <ul className="team-confirm__effects">
        {value?.effects.map((effect, index) => (
          <li key={index}>{effect}</li>
        ))}
      </ul>
    </FormDialog>
  );
}
