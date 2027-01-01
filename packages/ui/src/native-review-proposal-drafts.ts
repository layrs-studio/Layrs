import { createDraftStore } from "./native-draft-storage";
import { draftIdentityScope, type ReviewDraftIdentity } from "./native-review-drafts";
export type ProposalTarget = { reviewId: string | null; expectedVersion: number };
type ProposalDraftScope = ReviewDraftIdentity & ProposalTarget & { spaceId: string };
type ProposalDraftInput = { title: string; layerId: string; stepId: string; participants: string };
function proposalDraftScope(value: ProposalDraftScope): ProposalDraftScope {
  if ((value.reviewId === null && value.expectedVersion !== 0) || (value.reviewId !== null && (typeof value.reviewId !== "string" || value.reviewId.length > 256 || !/^review:[A-Za-z0-9:._-]+$/.test(value.reviewId) || !Number.isSafeInteger(value.expectedVersion) || value.expectedVersion < 1 || value.expectedVersion > 10000))) throw new Error("Cible de proposition invalide.");
  const identity = draftIdentityScope(value);
  return { origin: identity.origin, principalId: identity.principalId, spaceId: identity.spaceId, reviewId: value.reviewId, expectedVersion: value.expectedVersion };
}
function input(value: ProposalDraftInput): ProposalDraftInput {
  for (const [field, maximum] of [["title", 1024], ["layerId", 256], ["stepId", 256], ["participants", 32768]] as const) {
    if (typeof value[field] !== "string" || value[field].length > maximum || value[field].includes("\0")) throw new Error("Brouillon de proposition invalide ou trop volumineux.");
  }
  const participants = value.participants.split(",").map((item) => item.trim()).filter(Boolean).join(",");
  return { title: value.title, layerId: value.layerId, stepId: value.stepId, participants };
}
export const proposalDrafts = createDraftStore("layrs.review-proposal-drafts.v1", "expectedVersion", { title: "", layerId: "", stepId: "", participants: "" }, proposalDraftScope, input);
/** Throws while the proposal cannot be sent. Saving partial IDs remains possible. */
export function proposalRequest(target: ProposalTarget, value: ProposalDraftInput) {
  const clean = input(value);
  const participants = clean.participants ? clean.participants.split(",") : [];
  if (!clean.title.trim() || new TextEncoder().encode(clean.title).byteLength > 1024
    || !/^layer:[A-Za-z0-9:._-]+$/.test(clean.layerId) || !/^blake3:[a-f0-9]{64}$/.test(clean.stepId)
    || participants.length > 100 || participants.some(id => id.length > 256 || !/^principal:[A-Za-z0-9:._-]+$/.test(id))
    || !Number.isSafeInteger(target.expectedVersion) || (target.reviewId === null ? target.expectedVersion !== 0 : target.expectedVersion < 1 || target.expectedVersion > 10000 || !/^review:[A-Za-z0-9:._-]+$/.test(target.reviewId))) throw new Error("Vérifiez le titre, les identifiants et les participants de la proposition.");
  return { layerId: clean.layerId, proposedStepId: clean.stepId, title: clean.title, participants, expectedVersion: target.expectedVersion };
}
