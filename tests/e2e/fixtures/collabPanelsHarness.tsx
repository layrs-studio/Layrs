import { createElement, useState } from "react";
import { createRoot, type Root } from "react-dom/client";
import { ToastProvider } from "../../../packages/ui/src";
import { emptyHistoryFilters } from "../../../packages/ui/src/collab/model";
import { ProjectHistory } from "../../../packages/ui/src/collab/ProjectHistory";
import { ProposalForm } from "../../../packages/ui/src/collab/ProposalForm";
import { Releases } from "../../../packages/ui/src/collab/Releases";
import { ReviewDetail, type ReviewTab } from "../../../packages/ui/src/collab/ReviewDetail";
import { ReviewDiscussion } from "../../../packages/ui/src/collab/ReviewDiscussion";
import type { CollabTransport, ProjectReferences, ReviewDetailData, ReviewProposal } from "../../../packages/ui/src/collab/types";

export type CollabPanel = "review" | "discussion" | "proposal" | "releases" | "history";
/** A request that waits; answered with nothing, it fails. */
export type CollabCall = { command: { request: Record<string, unknown>; [field: string]: unknown }; settle: (value?: unknown) => void };

const id = (letter: string) => `blake3:${letter.repeat(64)}`;
const references: ProjectReferences = { layers: [{ layerId: "layer:main", name: "main", heads: [id("c")] }], markers: [], releases: [], restricted: false };
const proposal = { spaceId: "space:demo", reviewId: "review:1", version: 1, title: "Revue", proposedStepId: id("c"), layerId: "layer:main", authorPrincipalId: "principal:bob", participants: [] } as unknown as ReviewProposal;
const comment = { actionId: "review-action:1", version: 1, action: "comment", body: "Texte initial", actorPrincipalId: "principal:bob", createdAt: "2026-09-01T10:00:00Z" };
const detail = {
  lifecycle: "open", versions: [proposal],
  actions: [comment, { ...comment, actionId: "review-action:2", body: "Réponse", replyTo: comment.actionId }],
  commentCorrections: [{ evidenceObjectId: id("e"), record: {
    schemaVersion: "layrs.review-comment-correction.v1", correctionId: "correction:1", reviewId: "review:1", version: 1, actionId: comment.actionId, revision: 1, body: "Texte corrigé",
    reason: "Précision", actorPrincipalId: "principal:bob", correctedAt: "2026-09-02T10:00:00Z", originalActionObjectId: id("f"), previousCorrectionObjectId: null,
  } }],
} as unknown as ReviewDetailData;

let root: Root | undefined;

/**
 * One collaboration panel over a server that answers when the test says so. A
 * proposal follows this `version` of the review: a second call tells it a newer one.
 * The Desktop changes `scope` when the same person signs in again.
 */
export function mountCollabPanel(host: HTMLElement, panel: CollabPanel, version: number, origin = "https://layrs.example.test", scope = "collab-panels") {
  const calls: CollabCall[] = [];
  const transport: CollabTransport = <T,>(command: object) => new Promise<T>((resolve, reject) => {
    calls.push({ command: command as CollabCall["command"], settle: (value) => (value ? resolve(value as T) : reject(new Error("backend_error"))) });
  });
  const shared = { scope, spaceId: "space:demo", transport, references, people: { currentPrincipalId: "principal:bob" }, draftIdentity: { origin, principalId: "principal:bob" } };
  function History() {
    const [filters, onFiltersChange] = useState({ ...emptyHistoryFilters, path: "docs/guide.md" });
    return createElement(ProjectHistory, { ...shared, filters, onFiltersChange, onOpenCapture: () => {} });
  }
  function Review() {
    const [version, onOpenVersion] = useState<number | null>(null);
    const [tab, onTabChange] = useState<ReviewTab>("discussion");
    return createElement(ReviewDetail, { ...shared, reviewId: proposal.reviewId, version, tab, onTabChange, onOpenVersion, onOpenRun: () => {} });
  }
  const panels = {
    review: () => createElement(Review),
    discussion: () => createElement(ReviewDiscussion, { ...shared, detail, shown: proposal, current: proposal, onChanged: async () => {} }),
    proposal: () => createElement(ProposalForm, { ...shared, review: version ? { ...proposal, version } : undefined, onDone: () => {} }),
    releases: () => createElement(Releases, { ...shared, tab: "releases", onTabChange: () => {} }),
    history: () => createElement(History),
  };
  root ??= createRoot(host);
  root.render(createElement(ToastProvider, null, panels[panel]()));
  return calls;
}
