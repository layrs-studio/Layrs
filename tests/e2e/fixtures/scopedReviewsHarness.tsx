import { createElement } from "react";
import { createRoot } from "react-dom/client";
import { NativeScopedReviews } from "../../../apps/studio-desktop/src/NativeScopedReviews";

/** Scoped reviews of a limited-access folder, over the stubbed native remote (desktopRendererStub). */
export function mountScopedReviewsHarness(host: HTMLElement) {
  createRoot(host).render(
    createElement(NativeScopedReviews, { root: "C:/projects/demo", origin: "https://layrs.example.test", ca: "", disabled: false, candidateId: "" }),
  );
}
