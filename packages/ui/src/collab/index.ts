// Shared collaboration pages. Transport-agnostic: Web and Desktop
// supply their own command transport and projection loaders.
export { ProjectFiles } from "./ProjectFiles";
export { ProjectHistory, CaptureDetail } from "./ProjectHistory";
export { ReviewList } from "./ReviewList";
export type { ReviewFilter } from "./ReviewList";
export { ReviewDetail } from "./ReviewDetail";
export type { ReviewTab } from "./ReviewDetail";
export { RunDetail } from "./ReviewRuns";
export { Releases } from "./Releases";
export type { ReleasesTab } from "./Releases";
export { emptyReferences, projectReferences } from "./model";
export type { HistoryFilters } from "./model";
export type { CollabCapabilities, PeopleDirectory } from "./types";
