import { expect, test, type Page } from "@playwright/test";
import { readFileSync } from "node:fs";
import { resolve } from "node:path";
import { hash, installWorkStub, projectPath, remoteActions } from "./fixtures/desktopRendererStub";

const policyModule = `/@fs/${resolve("packages/ui/src/team/PolicyChangeDialog.tsx").replaceAll("\\", "/")}`;
const policyHarnessModule = `/@fs/${resolve("tests/e2e/fixtures/desktopPolicyReplayHarness.tsx").replaceAll("\\", "/")}`;
const teamPanelsHarnessModule = `/@fs/${resolve("tests/e2e/fixtures/teamPanelsHarness.tsx").replaceAll("\\", "/")}`;
const scopedReviewsHarnessModule = `/@fs/${resolve("tests/e2e/fixtures/scopedReviewsHarness.tsx").replaceAll("\\", "/")}`;

declare global {
  interface Window {
    __layrsPolicyReplay?: { remount: () => void; state: () => { committed: boolean; applied: string[]; previews: number }; dispose: () => void; targetPolicy: string };
    __layrsTeamPanels?: { answer: (layer: string) => void };
    __layrsFailedReads?: string[];
    __layrsAccessReplay?: { remount: () => void; state: () => { committed: boolean; acknowledged: boolean; actions: string[]; applied: string[] }; dispose: () => void };
  }
}

test("an instance administrator can open administration after project access is revoked", async ({ page }) => {
  await installWorkStub(page, {
    origin: "https://layrs.example.test",
    signedIn: true,
    bootstrapDenied: true,
    instanceAdmin: true,
  });
  await page.goto(projectPath("team"));
  await expect(page.getByText("Le projet distant n’a pas pu être lu")).toBeVisible();
  await page.getByRole("button", { name: "Administration de l’instance" }).click();
  await expect(page.getByRole("heading", { name: "Administration de l’instance" })).toBeVisible();
  await expect(page.getByText("Alice Démo")).toBeVisible();
  const actions = await remoteActions(page);
  expect(actions.some((action) => action.action === "administration" && (action.command as { action: string }).action === "listAccounts")).toBe(true);
});

test("a non-administrator cannot read instance accounts through the admin route", async ({ page }) => {
  await installWorkStub(page, {
    origin: "https://layrs.example.test",
    signedIn: true,
    bootstrapDenied: true,
    instanceAdmin: false,
  });
  await page.goto(projectPath("admin"));
  await expect(page.getByText("Réservé aux administrateurs de l’instance")).toBeVisible();
  const actions = await remoteActions(page);
  expect(actions.some((action) => action.action === "administration" && ["listAccounts", "createAccount", "listLenses", "installLens", "storageBudget", "metrics"].includes((action.command as { action: string }).action))).toBe(false);
});

test("an external credential rotation cannot dispatch an administrator mutation from the old view", async ({ page }) => {
  await installWorkStub(page, { origin: "https://layrs.example.test", signedIn: true, bootstrapDenied: true, instanceAdmin: true });
  await page.goto(projectPath("admin"));
  await expect(page.getByText("Alice Démo")).toBeVisible();
  await page.evaluate(() => window.__layrsRotatePrincipal?.("principal:bob"));
  await page.getByRole("button", { name: "Créer un compte" }).click();
  const form = page.getByRole("dialog", { name: "Créer un compte" });
  await form.getByRole("textbox", { name: "Nom affiché" }).fill("Compte interdit");
  await form.getByRole("textbox", { name: "Identifiant de connexion" }).fill("blocked@example.test");
  await form.getByRole("textbox", { name: "Mot de passe initial" }).fill("a-secure-test-password");
  await form.getByRole("button", { name: "Créer le compte" }).click();
  await expect(form.getByText(/compte connecté à ce serveur a changé/)).toBeVisible();
  const state = await page.evaluate(() => ({ calls: window.__layrsInvocations, dispatched: window.__layrsDispatched }));
  const attempted = state.calls?.find((call) => call.command === "native_remote" && (call.args?.request as { action?: { action?: string; command?: { action?: string } } })?.action?.command?.action === "createAccount");
  expect((attempted?.args?.request as { expectedPrincipalId?: string })?.expectedPrincipalId).toBe("principal:alice");
  expect(state.dispatched).not.toContain("administration:createAccount");
});

test("policy failures distinguish refusal, pre-dispatch rejection and earlier uncertain apply", async ({ page }) => {
  await page.goto(projectPath("team"));
  const cases = await page.evaluate(async (moduleUrl) => {
    const { normalizeTeamError } = await import("/src/pages/remoteTeam.ts");
    const { policyApplyFailure } = await import(/* @vite-ignore */ moduleUrl);
    const refused = normalizeTeamError("remote_forbidden: remote HTTP status 403: invalid_capability");
    const changed = normalizeTeamError("remote_principal_changed: Recheck the Desktop session before continuing");
    const lost = normalizeTeamError("remote_transport_failed: remote transport failed");
    return {
      refusedStatus: refused.status,
      refused: policyApplyFailure(refused, false),
      preDispatch: policyApplyFailure(changed, false),
      lost: policyApplyFailure(lost, false),
      afterLost: policyApplyFailure(changed, true),
    };
  }, policyModule);
  expect(cases.refusedStatus).toBe(403);
  expect(cases.refused.uncertain).toBe(false);
  expect(cases.preDispatch.uncertain).toBe(false);
  expect(cases.preDispatch.message).toContain("demande n’a pas été envoyée");
  expect(cases.lost.uncertain).toBe(true);
  expect(cases.afterLost.uncertain).toBe(true);
  expect(cases.afterLost.message).toContain("tentative précédente reste sans réponse");
  const preDispatch = await page.evaluate(async () => {
    const { normalizeTeamError } = await import("/src/pages/remoteTeam.ts");
    return [
      normalizeTeamError("remote_identity_check_failed: Sign in to this server first with remote login").dispatched,
      normalizeTeamError("remote_lock_unavailable: native remote lock is unavailable before dispatch").dispatched,
      normalizeTeamError("native_remote_journal_io: write failed").dispatched,
    ];
  });
  expect(preDispatch).toEqual([false, false, undefined]);
});

test("reading the organisation teams does not wait for a publication in progress", async ({ page }) => {
  await installWorkStub(page, { origin: "https://layrs.example.test", signedIn: true, publish: "hold", bootstrap: true });
  await page.goto(projectPath("sync"));
  await page.getByRole("main").getByRole("button", { name: "Publier", exact: true }).click();
  await expect(page.getByRole("region", { name: "Transfert en cours" })).toBeVisible();
  await page.evaluate((hash) => { window.location.hash = hash; }, projectPath("team/teams").slice(2));
  await expect.poll(() => page.evaluate(() => window.__layrsDispatched)).toContain("administration:listOrganisationTeams");
});

test("a local failure met by a server operation keeps its explanation", async ({ page }) => {
  const failures = [
    ["mod.rs", "stale_capture_base", "Le dossier a changé pendant la capture."],
    ["mod.rs", "worktree_needs_repair", "Une écriture a été interrompue."],
    ["mod.rs", "operation_integration_required", "Des opérations concurrentes doivent d’abord être réunies."],
    ["remote/source.rs", "checkout has edits; capture, resolve or preserve them first", "Des modifications locales empêchent cette opération."],
  ];
  for (const [file, text] of failures)
    expect(readFileSync(`crates/layrs-client-core/src/native_scm/${file}`, "utf8")).toContain(`"${text}"`);
  await page.goto(projectPath("sync"));
  const titles = await page.evaluate(async (texts) => {
    const { explainError } = await import("/src/app/errors.ts");
    return texts.map((text) => explainError(text, "publish").title);
  }, failures.map(([, text]) => text));
  expect(titles).toEqual(failures.map(([, , title]) => title));
});

test("the name of a file is not the reason of a failure", async ({ page }) => {
  const unstable = "changed while it was read: run the command again, or stop what writes it";
  const special = "neither a file, a folder nor a link";
  const interrupted = "the creation of this Layrs Store was interrupted, and it holds nothing yet: run `layrs init` again (before a new clone, delete its `.layrs` folder)";
  const checkout = "crates/layrs-store-local/src/scm_v1/checkout";
  expect(readFileSync(`${checkout}.rs`, "utf8")).toContain(`"${unstable}"`);
  expect(readFileSync(`${checkout}/streaming/scan.rs`, "utf8")).toContain(`: ${special}"`);
  const format = readFileSync("crates/layrs-store-local/src/scm_v1/format.rs", "utf8");
  expect(format.replace(/\\\r?\n\s*/g, "")).toContain(`"${interrupted}"`);
  await page.goto(projectPath("sync"));
  const failures = [
    ["stale: notes.txt: Permission denied (os error 13)", "L’opération n’a pas abouti."],
    [`changed while it was read: ${special}`, "L’opération n’a pas abouti."],
    [`a: changed while it was read: ${special}`, "L’opération n’a pas abouti."],
    [`a: ${unstable}/b: ${special}`, "L’opération n’a pas abouti."],
    [`stale: notes.txt: ${unstable}`, "Le dossier a changé pendant la capture."],
    [`notes.txt: ${unstable}; ${interrupted}`, "Le dossier a changé pendant la capture."],
    [`a: ${unstable}; ${interrupted}/b: ${special}`, "L’opération n’a pas abouti."],
    ["restore preview is stale", "Le projet a changé depuis l’aperçu."],
  ];
  const shown = await page.evaluate(async (reasons) => {
    const { explainError } = await import("/src/app/errors.ts");
    return reasons.map((reason) => explainError(`checkout_unavailable_or_unstable: ${reason}`));
  }, failures.map(([reason]) => reason));
  expect(shown.map(({ title }) => title)).toEqual(failures.map(([, title]) => title));
  expect(shown[0].detail).toContain("stale: notes.txt");
});

test("a lost policy response stays uncertain for the exact native intent after reopening", async ({ page }) => {
  await page.goto(projectPath("team"));
  const intent = {
    origin: "https://layrs.example.test", principalId: "principal:alice", spaceId: "space:demo", worktreeId: "worktree:demo",
    expectedPolicySetId: hash("a"), expectedAuthorizationEpoch: 3, proposedPolicySetId: hash("b"),
    request: { clientId: "client:demo", idempotencyKey: "policy-intent-1", requestDigest: hash("c") },
  };
  await page.evaluate(async ({ preview, moduleUrl }) => {
    const { rememberPolicyUncertain } = await import(/* @vite-ignore */ moduleUrl);
    rememberPolicyUncertain(preview);
  }, { preview: intent, moduleUrl: policyModule });
  await page.reload();
  const reopened = await page.evaluate(async ({ preview, moduleUrl }) => {
    const { policyWasUncertain, policyApplyFailure, clearPolicyUncertain } = await import(/* @vite-ignore */ moduleUrl);
    const same = policyWasUncertain(preview);
    const other = policyWasUncertain({ ...preview, request: { ...preview.request, idempotencyKey: "policy-intent-2" } });
    const refused = policyApplyFailure({ status: 403, code: "invalid_capability" }, same);
    clearPolicyUncertain(preview);
    return { same, other, refused, cleared: policyWasUncertain(preview) };
  }, { preview: intent, moduleUrl: policyModule });
  expect(reopened.same).toBe(true);
  expect(reopened.other).toBe(false);
  expect(reopened.refused.uncertain).toBe(true);
  expect(reopened.refused.message).toContain("tentative précédente reste sans réponse");
  expect(reopened.cleared).toBe(false);
});

test("a committed policy with a lost answer reopens the exact pending preview against newer rules", async ({ page }) => {
  await page.goto(projectPath("team"));
  await page.evaluate(async (moduleUrl) => {
    const { mountPolicyReplayHarness } = await import(/* @vite-ignore */ moduleUrl);
    const host = document.createElement("div");
    host.id = "policy-replay-harness";
    document.body.append(host);
    window.__layrsPolicyReplay = mountPolicyReplayHarness(host);
  }, policyHarnessModule);
  const host = page.locator("#policy-replay-harness");
  const card = host.locator(".settings-card").filter({ hasText: "Appliquer une politique enregistrée" });
  const target = await page.evaluate(() => window.__layrsPolicyReplay?.targetPolicy);
  await card.getByRole("textbox", { name: "Référence de la politique" }).fill(target!);
  await card.getByRole("button", { name: "Prévisualiser" }).click();
  let dialog = host.getByRole("dialog", { name: "Appliquer une politique enregistrée" });
  await dialog.getByRole("button", { name: "Appliquer cette politique" }).click();
  await expect(dialog.getByText(/La réponse du serveur n’est pas arrivée/)).toBeVisible();
  await page.evaluate(() => window.__layrsPolicyReplay?.remount());
  await card.getByRole("textbox", { name: "Référence de la politique" }).fill(target!);
  await card.getByRole("button", { name: "Prévisualiser" }).click();
  dialog = host.getByRole("dialog", { name: "Appliquer une politique enregistrée" });
  await expect(dialog.getByText(/Une demande identique a déjà été envoyée/)).toBeVisible();
  await expect(dialog.getByRole("button", { name: "Réessayer ce même aperçu" })).toBeVisible();
  await dialog.getByRole("button", { name: "Réessayer ce même aperçu" }).click();
  await expect(host.getByText("Politique appliquée")).toBeVisible();
  const state = await page.evaluate(() => window.__layrsPolicyReplay?.state());
  expect(state?.committed).toBe(true);
  expect(state?.previews).toBe(2);
  expect(state?.applied).toHaveLength(2);
  expect(state?.applied[1]).toBe(state?.applied[0]);
  await page.evaluate(() => window.__layrsPolicyReplay?.dispose());
});

/** Loses the answer of a file-policy change, remounts, then reopens the pending change. */
async function reopenLostAccessChange(page: Page, outcome?: "rejected") {
  await page.goto(projectPath("team"));
  await page.evaluate(async ({ moduleUrl, outcome }) => {
    const { mountAccessReplayHarness } = await import(/* @vite-ignore */ moduleUrl);
    const host = document.createElement("div");
    host.id = "access-replay-harness";
    document.body.append(host);
    window.__layrsAccessReplay = mountAccessReplayHarness(host, outcome);
  }, { moduleUrl: policyHarnessModule, outcome });
  const host = page.locator("#access-replay-harness");
  await host.getByRole("button", { name: "readme.txt" }).click();
  await host.getByRole("button", { name: "Prévisualiser le changement" }).click();
  const lost = host.getByRole("dialog", { name: "Confirmer le changement d’accès" });
  await lost.getByRole("button", { name: "Appliquer ce changement" }).click();
  await expect(lost.getByText(/La réponse du serveur n’est pas arrivée/)).toBeVisible();
  await page.evaluate(() => window.__layrsAccessReplay?.remount());
  await host.getByRole("button", { name: "Reprendre la modification en attente" }).click();
  return { host, dialog: host.getByRole("dialog", { name: "Reprendre la modification en attente" }) };
}

test("a lost file-policy addition recovers its native intent after the current rules become a replacement", async ({ page }) => {
  const { host, dialog } = await reopenLostAccessChange(page);
  await expect(dialog.getByText(/aucune nouvelle règle n’est préparée/)).toBeVisible();
  await dialog.getByRole("button", { name: "Réessayer ce même aperçu" }).click();
  await expect(host.getByText("Politique appliquée")).toBeVisible();
  const state = await page.evaluate(() => window.__layrsAccessReplay?.state());
  expect(state?.committed).toBe(true);
  expect(state?.acknowledged).toBe(true);
  expect(state?.actions).toContain("previewPolicyRules");
  expect(state?.actions.filter((action) => action === "readPendingPolicy")).toHaveLength(2);
  expect(state?.actions).not.toContain("previewReplacePolicyRules");
  expect(state?.applied).toHaveLength(2);
  expect(state?.applied[1]).toBe(state?.applied[0]);
  await page.evaluate(() => window.__layrsAccessReplay?.dispose());
});

test("a rejected recovery releases the pending file policy and permits a fresh edit without remount", async ({ page }) => {
  const { host, dialog } = await reopenLostAccessChange(page, "rejected");
  await dialog.getByRole("button", { name: "Réessayer ce même aperçu" }).click();
  await expect(dialog.getByText(/Le serveur a refusé la modification/)).toBeVisible();
  await dialog.getByRole("button", { name: "Annuler" }).click();
  await host.getByRole("button", { name: "readme.txt" }).click();
  await host.getByRole("button", { name: "Prévisualiser le changement" }).click();
  await expect(host.getByRole("dialog", { name: "Confirmer le changement d’accès" })).toBeVisible();
  const state = await page.evaluate(() => window.__layrsAccessReplay?.state());
  expect(state?.actions).toContain("previewReplacePolicyRules");
  await page.evaluate(() => window.__layrsAccessReplay?.dispose());
});

async function mountScopedReviews(page: Page) {
  await page.goto("/");
  await page.evaluate(async (moduleUrl) => {
    const { mountScopedReviewsHarness } = await import(/* @vite-ignore */ moduleUrl);
    const host = document.createElement("div");
    document.body.append(host);
    mountScopedReviewsHarness(host);
  }, scopedReviewsHarnessModule);
  const reviews = page.getByRole("region", { name: "Revues des fichiers autorisés" });
  await reviews.getByRole("button", { name: "Charger les revues accessibles" }).click();
  return reviews;
}

async function reviewActs(page: Page) {
  return (await remoteActions(page))
    .filter((action) => action.action === "scopedReview")
    .map((action) => action.command as { action: string; reviewId?: string; request?: { action: string; body: string } })
    .filter((command) => command.action === "act");
}

test("a scoped review comment draft stays with its review and never accompanies another review's approval", async ({ page }) => {
  await installWorkStub(page, {});
  const reviews = await mountScopedReviews(page);
  await reviews.getByRole("button", { name: "Revue a · open" }).click();
  await reviews.getByLabel("Commentaire").fill("Texte pour A");
  await reviews.getByRole("button", { name: "Revue b · open" }).click();
  await expect(reviews.getByRole("heading", { name: "Revue b" })).toBeVisible();
  await expect(reviews.getByLabel("Commentaire")).toHaveValue("");
  await reviews.getByRole("button", { name: "Approuver ce candidat" }).click();
  await expect(reviews.getByRole("status")).toHaveText("Action enregistrée.");
  expect((await reviewActs(page)).map((command) => [command.reviewId, command.request?.action, command.request?.body])).toEqual([["b", "approve", ""]]);

  await reviews.getByRole("button", { name: "Revue a · open" }).click();
  await expect(reviews.getByRole("heading", { name: "Revue a" })).toBeVisible();
  await expect(reviews.getByLabel("Commentaire")).toHaveValue("Texte pour A");
});

test("a confirmed scoped review comment is not offered again when rereading the review fails", async ({ page }) => {
  await installWorkStub(page, { reviewRereadFails: true });
  const reviews = await mountScopedReviews(page);
  await reviews.getByRole("button", { name: "Revue a · open" }).click();
  await reviews.getByLabel("Commentaire").fill("Relu");
  await reviews.getByRole("button", { name: "Commenter" }).click();

  await expect(reviews.getByRole("status")).toContainText("Action enregistrée, mais la revue n’a pas pu être relue");
  await expect(reviews.getByLabel("Commentaire")).toHaveValue("");
  await expect(reviews.getByRole("button", { name: "Commenter" })).toBeDisabled();
  expect((await reviewActs(page)).map((command) => command.request?.body)).toEqual(["Relu"]);
});

test("a panel whose read failed says so and asks again, without loading for ever or claiming to be empty", async ({ page }) => {
  await page.goto(projectPath("team"));
  await page.evaluate(async (moduleUrl) => {
    const host = document.body.appendChild(document.createElement("div"));
    host.id = "team-panels";
    window.__layrsFailedReads = (await import(/* @vite-ignore */ moduleUrl)).mountFailingPanels(host);
  }, teamPanelsHarnessModule);
  const host = page.locator("#team-panels");
  const failures = host.getByRole("alert").filter({ hasText: /n’ont pas pu être lue?s|n’a pas pu être lue/ });
  await expect(failures).toHaveCount(12);
  await expect(host.getByText(/^(Lecture|Chargement) de|^Aucun chemin|^Aucune (équipe|protection)/)).toHaveCount(0);
  const reads = () => page.evaluate(() => window.__layrsFailedReads!.splice(0).sort());
  const first = await reads();
  const retries = host.getByRole("button", { name: "Réessayer" });
  await expect(retries).toHaveCount(12);
  for (let index = 0; index < 12; index++) await retries.nth(index).click();
  await expect(failures).toHaveCount(12);
  expect(await reads()).toEqual([...first, "directory"].sort());
});

test("a Layer chosen while another is read shows its own protection and paths", async ({ page }) => {
  await page.goto(projectPath("team"));
  await page.evaluate(async (moduleUrl) => {
    const host = document.body.appendChild(document.createElement("div"));
    host.id = "team-panels";
    window.__layrsTeamPanels = (await import(/* @vite-ignore */ moduleUrl)).mountLayerPanels(host);
  }, teamPanelsHarnessModule);
  const host = page.locator("#team-panels");
  for (const layer of await host.getByRole("combobox", { name: "Layer" }).all()) await layer.selectOption({ label: "draft" });
  await page.evaluate(() => window.__layrsTeamPanels?.answer("layer:main"));
  await page.evaluate(() => window.__layrsTeamPanels?.answer("layer:draft"));
  await expect(host.getByLabel("Approbations humaines requises")).toHaveValue("1");
  await expect(host.getByRole("button", { name: "draft.txt" })).toBeVisible();
});

test("the reason of an unavailable button at the right edge does not widen the page", async ({ page }) => {
  await page.goto(projectPath("team"));
  await page.evaluate(async (moduleUrl) => {
    const host = document.querySelector("#layrs-main")!.appendChild(document.createElement("div"));
    host.className = "layrs-page";
    (await import(/* @vite-ignore */ moduleUrl)).mountOwnMembership(host);
  }, teamPanelsHarnessModule);
  await expect(page.getByRole("button", { name: "Changer le rôle" })).toHaveAttribute("aria-disabled", "true");
  expect(await page.locator("#layrs-main").evaluate((main) => main.scrollWidth - main.clientWidth)).toBe(0);
});

test("a review that could not be read appears once it is read again", async ({ page }) => {
  await page.goto(projectPath("team"));
  await page.evaluate(async (moduleUrl) => {
    const host = document.body.appendChild(document.createElement("div"));
    (await import(/* @vite-ignore */ moduleUrl)).mountReview(host);
  }, teamPanelsHarnessModule);
  await expect(page.getByText("Revue non chargée")).toBeVisible();
  await page.getByRole("button", { name: "Réessayer" }).click();
  await expect(page.getByRole("heading", { name: "Revue relue" })).toBeVisible();
});
