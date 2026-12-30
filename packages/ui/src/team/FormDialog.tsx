import { useEffect, useState } from "react";
import { Button } from "../components/Button";
import { Banner } from "../components/Feedback";
import { Dialog, type DialogProps } from "../components/Dialog";
import { describeError } from "./errors";

/**
 * Form in a dialog: it cannot be closed while the request runs, and it stays
 * open on failure so the reason is read next to the fields.
 */
export function FormDialog({
  open,
  onClose,
  submitLabel,
  busyLabel,
  cancelLabel = "Annuler",
  danger,
  disabledReason,
  onSubmit,
  failure,
  className = "team-form",
  children,
  ...dialog
}: Omit<DialogProps, "footer" | "dismissible"> & {
  submitLabel: string;
  busyLabel: string;
  cancelLabel?: string;
  danger?: boolean;
  disabledReason?: string;
  /** Sends the form and closes the dialog; throw to keep it open with the error. */
  onSubmit: () => Promise<void>;
  /** What was not done, shown before the reason. */
  failure: string;
  /** Layout of the fields and the error. */
  className?: string;
}) {
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState("");
  useEffect(() => setError(""), [open]);

  async function submit() {
    setBusy(true);
    setError("");
    try {
      await onSubmit();
    } catch (cause) {
      setError(describeError(cause, failure));
    } finally {
      setBusy(false);
    }
  }

  return (
    <Dialog
      {...dialog}
      open={open}
      onClose={() => !busy && onClose()}
      dismissible={!busy}
      footer={
        <>
          <Button onClick={onClose} disabled={busy}>
            {cancelLabel}
          </Button>
          <Button variant={danger ? "danger" : "primary"} busy={busy} busyLabel={busyLabel} disabledReason={disabledReason} onClick={() => void submit()}>
            {submitLabel}
          </Button>
        </>
      }
    >
      <div className={className}>
        {children}
        {error && <Banner tone="danger">{error}</Banner>}
      </div>
    </Dialog>
  );
}
