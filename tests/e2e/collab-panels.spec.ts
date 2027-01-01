import { resolve } from "node:path";
import { expect, test, type Browser, type BrowserContext, type CDPSession, type Locator, type Page } from "@playwright/test";
import type { CollabCall, CollabPanel } from "./fixtures/collabPanelsHarness";

declare global { interface Window { __collabCalls: CollabCall[] } }

const harness = `/@fs/${resolve("tests/e2e/fixtures/collabPanelsHarness.tsx").replaceAll("\\", "/")}`;

async function open(page: Page, panel: CollabPanel, version?: number, origin?: string) {
  await page.goto("/");
  return show(page, panel, version, origin);
}

async function show(page: Page, panel: CollabPanel, version = 0, origin?: string, scope?: string) {
  await page.evaluate(async ({ harness, panel, version, origin, scope }) => {
    const host = document.getElementById("panel") ?? document.body.appendChild(document.createElement("div"));
    host.id = "panel";
    window.__collabCalls = (await import(/* @vite-ignore */ harness)).mountCollabPanel(host, panel, version, origin, scope);
  }, { harness, panel, version, origin, scope });
  return page.locator("#panel");
}

/** Settles the oldest waiting request that has these fields, and returns it. */
async function settle(page: Page, fields: Record<string, unknown>, answer?: object) {
  const call = await page.waitForFunction((fields) => {
    const index = window.__collabCalls.findIndex(({ command }) => Object.entries(fields).every(([key, value]) => command[key] === value));
    return index >= 0 && window.__collabCalls.splice(index, 1)[0];
  }, fields);
  return call.evaluate((call, answer) => {
    (call as CollabCall).settle(answer);
    return (call as CollabCall).command;
  }, answer);
}

for (const [panel, field] of [["discussion", "Commentaire"], ["proposal", "Titre"]] as const)
  test(`two windows that write at the same moment keep both texts (${panel})`, async ({ page, context }) => {
    const windows = [page, ...(await Promise.all([context.newPage(), context.newPage()]))];
    const panels = await Promise.all(windows.map((window) => open(window, panel)));
    await Promise.all(panels.map((form, index) => form.getByLabel(field, { exact: true }).fill(`Fenêtre ${index}`)));
    await Promise.all(windows.slice(1).map((window) => window.close()));

    const again = await open(page, panel);
    const drafts = again.getByRole("status").filter({ hasText: "Brouillon disponible" });
    await expect(drafts).toHaveCount(3);
    await drafts.filter({ hasText: "Fenêtre 1" }).getByRole("button", { name: "Restaurer le brouillon" }).click();
    await expect(again.getByLabel(field, { exact: true })).toHaveValue("Fenêtre 1");
    await expect(drafts).toHaveCount(2);
  });

const storedDrafts = (page: Page) => page.evaluate(() => Object.keys(localStorage).filter((item) => item.includes("drafts.v1:")));

let gestures = 0;
type Place = [number, number];
/** A finger, a pen or the mouse that goes down, or up, at a time that the browser is told. */
const point = (browser: CDPSession, kind: "finger" | "pen" | "mouse", down: boolean, [x, y]: Place, timestamp: number, clickCount = 1) =>
  kind === "finger"
    ? browser.send("Input.dispatchTouchEvent", { type: down ? "touchStart" : "touchEnd", touchPoints: down ? [{ x, y }] : [], timestamp })
    : browser.send("Input.dispatchMouseEvent", { type: down ? "mousePressed" : "mouseReleased", x, y, button: "left", clickCount, pointerType: kind, timestamp });

/**
 * Taps with a finger, here then there; `before` happens between the moment it lands and the one it is
 * lifted. The browser is told the time: 100 ms from a tap to the next one, and a second at least from one
 * call to another, however long the machine takes.
 */
async function tap(page: Page, places: Place[], before = async () => {}) {
  const browser = await page.context().newCDPSession(page);
  const start = Date.now() / 1000 + ++gestures;
  for (const [taps, place] of places.entries()) {
    await point(browser, "finger", true, place, start + taps / 10);
    await before();
    await point(browser, "finger", false, place, start + taps / 10 + 0.05);
  }
  await browser.detach();
}

async function middle(button: Locator): Promise<Place> {
  const { x, y, width, height } = (await button.boundingBox())!;
  return [x + width / 2, y + height / 2];
}

/** Puts another button in the place of this one, that goes away at this event of its press. Returns where. */
const cover = (button: Locator, goes: "click" | "pointerdown") => button.evaluate((button, goes) => {
  button.scrollIntoView({ block: "center" });
  const { left, top, width, height } = button.getBoundingClientRect();
  const cover = document.createElement("button");
  cover.type = "button";
  cover.popover = "manual";
  Object.assign(cover.style, { margin: 0, inset: `${top}px auto auto ${left}px`, width: `${width}px`, height: `${height}px` });
  cover.addEventListener(goes, () => {
    cover.remove();
    (button as HTMLElement).focus();
  });
  button.after(cover);
  cover.showPopover();
  cover.focus();
  return [left + width / 2, top + height / 2] as Place;
}, goes);

const storedWords = (page: Page) => page.evaluate(() => JSON.stringify(localStorage));

/** The storage of the browser refuses this number of writes, or every one until the function returned is called. */
async function fullStorage(page: Page, refusals = Infinity) {
  const write = await page.evaluateHandle((refusals) => {
    const write = Storage.prototype.setItem;
    Storage.prototype.setItem = function (...item) {
      if (refusals-- > 0) throw new Error("QuotaExceededError");
      write.apply(this, item);
    };
    return write;
  }, refusals);
  return () => write.evaluate((write) => { Storage.prototype.setItem = write; });
}

/** A discussion with an older draft, and a new text that the full storage refused. */
async function openUnstored(page: Page) {
  await (await open(page, "discussion")).getByLabel("Commentaire", { exact: true }).fill("Ancien brouillon");
  const discussion = await open(page, "discussion");
  const free = await fullStorage(page);
  await discussion.getByLabel("Commentaire", { exact: true }).fill("Nouveau texte");
  await expect(discussion.getByText("Brouillon non enregistré", { exact: false })).toBeVisible();
  return { discussion, free };
}

test("without a place of its own on the device, a text is written and sent from this window", async ({ page }) => {
  const [origin, version] = ["http://layrs.example.test", 2];
  const discussion = await open(page, "discussion", version, origin);
  await discussion.getByLabel("Commentaire", { exact: true }).fill("Bonjour");
  await expect(discussion.getByText("Votre saisie reste dans cette fenêtre.", { exact: false })).toBeVisible();
  await discussion.getByRole("button", { name: "Commenter" }).click();
  expect((await settle(page, { action: "decide" }, {})).request.body).toBe("Bonjour");
  await expect(discussion.getByLabel("Commentaire", { exact: true })).toHaveValue("");
  const proposal = await show(page, "proposal", version, origin);
  await proposal.getByLabel("Titre").fill("Suite");
  await expect(proposal.getByLabel("Titre")).toHaveValue("Suite");
});

/** Resumes the draft that is offered. The copies of closed windows give their place once the browser told which are open. */
async function resume(panel: Locator, words = "Première phrase.", field = "Commentaire") {
  const restore = panel.getByRole("button", { name: "Restaurer le brouillon" });
  await expect(restore).toHaveCount(1); // The former words of another window may still be there for a moment.
  await restore.click();
  await expect(panel.getByLabel(field, { exact: true })).toHaveValue(words);
  await panel.page().evaluate(() => navigator.locks?.query().catch(() => null));
}

/** The browser tells this page which windows are open only once the function returned is called. */
async function lateQuery(page: Page) {
  await page.evaluate(() => {
    const query = navigator.locks.query.bind(navigator.locks);
    const answered = new Promise((resolve) => window.addEventListener("answered", resolve, { once: true }));
    navigator.locks.query = async () => {
      const locks = await query();
      await answered;
      return locks;
    };
  });
  return () => page.evaluate(async () => {
    window.dispatchEvent(new Event("answered"));
    // What was waiting for an answer goes on before this one comes.
    await navigator.locks.query();
    await new Promise((resolve) => setTimeout(resolve));
  });
}

const elsewhere = "Votre saisie n’est plus enregistrée : son brouillon a été envoyé ou supprimé.";
const unanswered = "Le stockage de cet appareil ne répond pas";
const gone = "Les brouillons ont changé entre-temps : voici la liste à jour.";

test("the draft of another window neither blocks this one nor is taken unnoticed", async ({ page, context }) => {
  const other = await context.newPage();
  const [first, second] = [await open(page, "discussion"), await open(other, "discussion")];
  const [mine, theirs] = [first, second].map((panel) => panel.getByLabel("Commentaire", { exact: true }));
  await theirs.fill("Texte de l’autre fenêtre");
  const drafts = first.getByRole("status").filter({ hasText: "Brouillon disponible" });
  await expect(drafts).toContainText("Texte de l’autre fenêtre");

  await mine.fill("+1");
  await first.getByRole("button", { name: "Commenter" }).click();
  expect((await settle(page, { action: "decide" }, {})).request.body).toBe("+1");
  await expect(mine).toHaveValue("");
  await first.getByRole("button", { name: "Approuver cette version" }).click();
  await settle(page, { action: "decide" }, {});
  await expect(second.getByText("Brouillon enregistré sur cet appareil.", { exact: true })).toBeVisible();

  // Resumed here, it is a draft of this window too: each one writes in its own.
  await drafts.getByRole("button", { name: "Restaurer le brouillon" }).click();
  await expect(drafts).toHaveCount(0);
  await mine.fill("Texte repris");
  await expect(second.getByRole("status").filter({ hasText: "Brouillon disponible" })).toContainText("Texte repris");
  await expect(theirs).toHaveValue("Texte de l’autre fenêtre");
  await expect(second.getByText("Brouillon enregistré sur cet appareil.", { exact: true })).toBeVisible();
  await other.close();
  await expect(drafts).toContainText("Texte de l’autre fenêtre");
});

/** Two windows on one review: the second one shows the draft of the first, and hears of the rest once it is no longer late. */
async function openTwo(page: Page, context: BrowserContext, versions = [1, 1]) {
  const other = await context.newPage();
  await other.addInitScript(() => {
    const waiting: StorageEvent[] = [];
    window.addEventListener("storage", (event) => {
      if (document.title !== "late") return;
      event.stopImmediatePropagation();
      waiting.push(event);
    });
    window.addEventListener("caught-up", () => { for (const { key, newValue } of waiting.splice(0)) window.dispatchEvent(new StorageEvent("storage", { key, newValue })); });
  });
  const [first, second] = [await open(page, "review"), await open(other, "review")];
  await settle(page, { action: "review" }, review(versions[0]));
  await settle(other, { action: "review" }, review(versions[1]));
  await first.getByLabel("Commentaire", { exact: true }).fill("Première phrase.");
  await expect(second.getByRole("button", { name: "Restaurer le brouillon" })).toBeVisible();
  return { other, first, second, late: (late: boolean) => other.evaluate((late) => {
    document.title = late ? "late" : "";
    if (!late) window.dispatchEvent(new Event("caught-up"));
  }, late) };
}

test("a draft is resumed as it is shown, from another version too, and never taken from its window", async ({ page, context }) => {
  const { first, second, late } = await openTwo(page, context, [1, 2]);
  const [mine, theirs] = [first, second].map((panel) => panel.getByLabel("Commentaire", { exact: true }));
  await late(true);
  await mine.fill("Première phrase. Deuxième phrase.");
  await second.getByRole("button", { name: "Restaurer le brouillon" }).click();
  await expect(second.getByText(gone)).toBeVisible();
  await expect(theirs).toHaveValue("");
  await expect(second.getByRole("status").filter({ hasText: "Brouillon écrit pour la version 1" })).toContainText("Deuxième phrase.");
  await resume(second, "Première phrase. Deuxième phrase.");
  // Each window has these words in an item of its own, and is not offered the other one.
  await expect.poll(() => storedDrafts(page)).toHaveLength(2);
  for (const panel of [first, second]) await expect(panel.getByRole("button", { name: "Restaurer le brouillon" })).toHaveCount(0);
  // Both go on with it, one after the other: neither erases what the other wrote.
  await mine.fill("Première phrase. Suite de la première fenêtre.");
  await theirs.fill("Première phrase. Suite de la seconde.");
  await expect(mine).toHaveValue("Première phrase. Suite de la première fenêtre.");
  await page.close();
  await late(false);
  await resume(second, "Première phrase. Suite de la première fenêtre.");
  await expect(second.getByRole("status").filter({ hasText: "Brouillon disponible" })).toContainText("Suite de la seconde.");
});

test("a text whose draft was deleted elsewhere stays, also when a newer version arrives before that is known", async ({ page, context }) => {
  const { other, first, second, late } = await openTwo(page, context);
  await resume(second);
  await late(true);
  await first.getByRole("button", { name: "Supprimer le brouillon local" }).click();
  await show(other, "releases");
  await show(other, "review");
  await settle(other, { action: "review" }, review(2));
  await expect(second.getByLabel("Commentaire", { exact: true })).toHaveValue("Première phrase.");
  await expect(second.getByText(elsewhere, { exact: false })).toBeVisible();
  await second.getByLabel("Commentaire", { exact: true }).fill("Première phrase, encore.");
  await expect(second.getByText("Brouillon enregistré sur cet appareil.", { exact: true })).toBeVisible();
  await expect(first.getByRole("status").filter({ hasText: "Brouillon écrit pour la version 2" })).toContainText("Première phrase, encore.");
});

test("a text whose draft was just deleted elsewhere neither goes nor comes back when another one is resumed", async ({ page, context }) => {
  const { first, second, late } = await openTwo(page, context);
  const [mine, theirs] = [first, second].map((panel) => panel.getByLabel("Commentaire", { exact: true }));
  await resume(second);
  await theirs.fill("Texte de la seconde");
  await mine.fill("Texte de la première");
  const draft = second.getByRole("status").filter({ hasText: "Brouillon disponible" });
  // It is stored just before the former draft goes: for an instant, both are there.
  await expect(draft.filter({ hasText: "Texte de la première" })).toBeVisible();
  await expect(draft).toHaveCount(1);
  await late(true);
  await first.getByRole("button", { name: "Supprimer le brouillon", exact: true }).click();
  await draft.getByRole("button", { name: "Restaurer le brouillon" }).click();
  await expect(second.getByText(`${elsewhere} Elle reste dans cette fenêtre. Videz-la avant d’en restaurer un autre.`)).toBeVisible();
  await expect(theirs).toHaveValue("Texte de la seconde");
  expect(await storedDrafts(page)).toHaveLength(1);
  await theirs.fill("");
  await resume(second, "Texte de la première");
  expect(await storedWords(page)).not.toContain("Texte de la seconde");
});

test("only a draft that is still as it is shown is deleted", async ({ page, context }) => {
  const { second, first, late } = await openTwo(page, context);
  await late(true);
  await first.getByLabel("Commentaire", { exact: true }).fill("Première phrase. Deuxième phrase.");
  const draft = second.getByRole("status").filter({ hasText: "Brouillon disponible" });
  await draft.getByRole("button", { name: "Supprimer le brouillon" }).click();
  await expect(second.getByText(gone)).toBeVisible();
  await expect(draft).toContainText("Deuxième phrase.");
  // The same words, written again meanwhile, are another draft too.
  const mine = first.getByLabel("Commentaire", { exact: true });
  await mine.fill("");
  await expect(first.getByText(elsewhere, { exact: false })).toHaveCount(0);
  await mine.fill("Première phrase. Deuxième phrase.");
  await draft.getByRole("button", { name: "Supprimer le brouillon" }).click();
  await draft.getByRole("button", { name: "Supprimer le brouillon" }).click();
  await expect(draft).toHaveCount(0);
  await expect(first.getByText(elsewhere, { exact: false })).toBeVisible();
  await expect(mine).toHaveValue("Première phrase. Deuxième phrase.");
  expect(await storedDrafts(page)).toEqual([]);

  // The form says so for as long as it is true, whatever else it says.
  const available = first.getByRole("status").filter({ hasText: "Brouillon disponible" });
  await second.getByLabel("Commentaire", { exact: true }).fill("À supprimer.");
  await available.getByRole("button", { name: "Supprimer le brouillon" }).click();
  await expect(first.getByText(`${elsewhere} Elle reste dans cette fenêtre. Brouillon supprimé.`)).toBeVisible();

});

test("a field emptied in one window leaves the draft that another one holds", async ({ page, context }) => {
  const { first, second } = await openTwo(page, context);
  await resume(second);
  await second.getByLabel("Commentaire", { exact: true }).fill("");
  await expect(second.getByRole("status").filter({ hasText: "Brouillon disponible" })).toContainText("Première phrase.");
  expect(await storedDrafts(page)).toHaveLength(1);
  await expect(first.getByText(elsewhere, { exact: false })).toHaveCount(0);
});

test("a draft that two windows hold is deleted for both, and stays in their forms", async ({ page, context }) => {
  const { first, second } = await openTwo(page, context);
  await resume(second);
  const third = await open(await context.newPage(), "discussion");
  await third.getByRole("button", { name: "Supprimer le brouillon" }).click();
  await expect(third.getByText("Brouillon supprimé.")).toBeVisible();
  expect(await storedDrafts(page)).toEqual([]);
  for (const panel of [first, second]) {
    await expect(panel.getByText(elsewhere, { exact: false })).toBeVisible();
    await expect(panel.getByLabel("Commentaire", { exact: true })).toHaveValue("Première phrase.");
  }
});

for (const button of ["Commenter", "Approuver cette version"])
  test(`words sent from two windows are one request, and leave no draft (${button})`, async ({ page, context }) => {
    const { other, first, second } = await openTwo(page, context);
    const [mine, theirs] = [first, second].map((panel) => panel.getByLabel("Commentaire", { exact: true }));
    await first.getByRole("button", { name: "Répondre" }).click();
    await resume(second);
    await first.getByRole("button", { name: button }).click();
    await second.getByRole("button", { name: button }).click();
    const accepted = await settle(other, { action: "decide" }, {});
    expect(accepted.request).toMatchObject({ body: "Première phrase.", replyTo: button === "Commenter" ? "review-action:1" : null });
    await expect(theirs).toHaveValue("");
    expect(await storedDrafts(page)).toEqual([]);
    // The answer of the first window comes later, and is lost: it can be asked for again.
    expect((await settle(page, { action: "decide" })).request).toEqual(accepted.request);
    await expect(first.getByText("Envoi non confirmé")).toBeVisible();
    await expect(first.getByText(elsewhere, { exact: false })).toBeVisible();
    await expect(mine).toHaveValue("Première phrase.");
    await first.getByRole("button", { name: button }).click();
    expect((await settle(page, { action: "decide" }, {})).request).toEqual(accepted.request);
    await expect(mine).toHaveValue("");
    await expect(first.getByText("Envoi non confirmé")).toHaveCount(0);
  });

test("a text written at the very moment another window has its answer stays", async ({ page, context }) => {
  const { other, first, second } = await openTwo(page, context);
  await resume(second);
  await second.getByRole("button", { name: "Commenter" }).click();
  // A window learns what another one wrote a little later.
  await other.evaluate(() => {
    const seen = new Map(Object.entries(localStorage));
    Object.defineProperties(Storage.prototype, {
      length: { get: () => seen.size },
      key: { value: (index: number) => [...seen.keys()][index] ?? null },
      getItem: { value: (item: string) => seen.get(item) ?? null },
    });
  });
  await first.getByLabel("Commentaire", { exact: true }).fill("Première phrase. Une autre au même moment.");
  await settle(other, { action: "decide" }, {});
  await expect(second.getByLabel("Commentaire", { exact: true })).toHaveValue("");
  await expect((await open(page, "discussion")).getByRole("status").filter({ hasText: "Brouillon disponible" })).toContainText("Une autre au même moment.");
});

for (const room of [true, false])
  test(`a text rewritten and sent from another window is still a draft where it was not rewritten (${room ? "stored" : "not stored"})`, async ({ page, context }) => {
    const { other, second } = await openTwo(page, context);
    await resume(second);
    const theirs = second.getByLabel("Commentaire", { exact: true });
    if (!room) await fullStorage(other);
    await theirs.fill("Réécrite.");
    await second.getByRole("button", { name: "Commenter" }).click();
    await settle(other, { action: "decide" }, {});
    await expect(theirs).toHaveValue("");
    await page.close();
    const again = (await open(await context.newPage(), "discussion")).getByRole("status").filter({ hasText: "Brouillon disponible" });
    await expect(again).toHaveCount(1);
    await expect(again).toContainText("Première phrase.");
  });

test("two texts that began as one draft are deleted and sent each on its own", async ({ page, context }) => {
  const { other, first, second } = await openTwo(page, context);
  await resume(second);
  await second.getByLabel("Commentaire", { exact: true }).fill("Autre suite.");
  const draft = second.getByRole("status").filter({ hasText: "Brouillon disponible" });
  await draft.getByRole("button", { name: "Supprimer le brouillon", exact: true }).click();
  await expect(first.getByText(elsewhere, { exact: false })).toBeVisible();
  await expect(draft).toHaveCount(0);
  // Written again there, then sent from here.
  await first.getByLabel("Commentaire", { exact: true }).fill("Première phrase, encore.");
  await resume(second, "Première phrase, encore.");
  await second.getByRole("button", { name: "Commenter" }).click();
  await settle(other, { action: "decide" }, {});
  await expect(first.getByText(elsewhere, { exact: false })).toBeVisible();
  await expect(draft).toHaveCount(1);
  await expect(draft).toContainText("Autre suite.");
});

test("a draft goes on in the window that resumes it, when it wrote it or when the one that did is closed", async ({ page, context }) => {
  const { second, other } = await openTwo(page, context);
  const text = second.getByLabel("Commentaire", { exact: true });
  await text.fill("Un autre texte.");
  const openWindows = () => other.evaluate(async () => (await navigator.locks.query()).held!.length);
  const before = await openWindows();
  await page.close();
  await expect.poll(openWindows).toBeLessThan(before);
  for (const words of ["Première phrase.", "Un autre texte."]) {
    await resume(second, words);
    await text.fill(`${words} Fin.`);
  }
  expect(await storedDrafts(other)).toHaveLength(2);
});

test("a text stays however long its window is left open", async ({ page, context }) => {
  const { other, first, second } = await openTwo(page, context);
  const later = Date.now() + 366 * 24 * 60 * 60 * 1000;
  for (const window of [page, other]) await window.clock.setFixedTime(later);
  await second.getByLabel("Commentaire", { exact: true }).fill("Un an plus tard.");
  await expect(first.getByRole("status").filter({ hasText: "Brouillon disponible" })).toContainText("Un an plus tard.");
  await expect(first.getByText("Brouillon enregistré sur cet appareil.", { exact: true })).toBeVisible();
  await resume(first, "Un an plus tard.");
  await expect(first.getByRole("status").filter({ hasText: "Brouillon disponible" })).toContainText("Première phrase.");
});

test("a draft that is gone is not resumed, and nothing is stored in its place", async ({ page, context }) => {
  const { other, first, second, late } = await openTwo(page, context);
  const [mine, restore] = [first.getByLabel("Commentaire", { exact: true }), second.getByRole("button", { name: "Restaurer le brouillon" })];
  await resume(second);
  await first.getByRole("button", { name: "Supprimer le brouillon local" }).click();
  await expect(second.getByText(elsewhere, { exact: false })).toBeVisible();
  await mine.fill("Autre texte.");
  await expect(restore).toBeVisible();
  await late(true);
  await mine.fill("Autre texte, suite.");
  await restore.click();
  await expect(second.getByText(gone, { exact: false })).toBeVisible();
  await expect(second.getByLabel("Commentaire", { exact: true })).toHaveValue("Première phrase.");
  expect(await storedDrafts(other)).toHaveLength(1);
});

for (const known of [true, false])
  test(`the words that two closed windows hold go on as one draft${known ? "" : ", or stay when nothing tells which are closed"}`, async ({ page, context }) => {
    const { other, second } = await openTwo(page, context);
    await resume(second);
    expect(await storedDrafts(page)).toHaveLength(2);
    const last = await context.newPage();
    const discussion = await open(last, "discussion");
    await other.close();
    await page.close();
    await expect.poll(() => last.evaluate(async () => (await navigator.locks.query()).held!.length)).toBe(1);
    if (!known) await last.evaluate(() => { navigator.locks.query = () => Promise.reject(new Error("SecurityError")); });
    await resume(discussion);
    await expect.poll(() => storedDrafts(last)).toHaveLength(known ? 1 : 3);
    await expect(discussion.getByText("Brouillon restauré.", { exact: false })).toBeVisible();
  });

test("a draft resumed in a new window stays while another one resumes it", async ({ page, context }) => {
  const { other, second } = await openTwo(page, context);
  const answer = await lateQuery(other);
  await second.getByRole("button", { name: "Restaurer le brouillon" }).click();
  const last = await context.newPage();
  // Its copy looks older, so the second window still shows the draft of the first.
  await last.clock.setFixedTime(Date.now() - 60_000);
  await resume(await open(last, "discussion"));
  await answer();
  await expect(second.getByRole("button", { name: "Supprimer le brouillon local" })).toBeVisible();
  expect(await storedDrafts(page)).toHaveLength(3);
});

test("words written as soon as a draft is resumed are a draft of their own", async ({ page, context }) => {
  const { other, second } = await openTwo(page, context);
  const comment = second.getByLabel("Commentaire", { exact: true });
  await comment.fill("Texte en cours");
  await page.close();
  const answer = await lateQuery(other);
  await second.getByRole("button", { name: "Restaurer le brouillon" }).click();
  await expect(comment).toHaveValue("Première phrase.");
  // What is written before the browser answered is a draft of its own.
  await comment.fill("Première phrase. Suite.");
  await answer();
  await expect(second.getByRole("status").filter({ hasText: "Brouillon disponible" })).toHaveCount(2);
  await expect(comment).toHaveValue("Première phrase. Suite.");
  for (const words of ["Première phrase.", "Première phrase. Suite.", "Texte en cours"]) expect(await storedWords(other)).toContain(`\\"${words}\\"`);
});

test("a draft that two windows resume at the same moment is stored for both", async ({ page, context }) => {
  const { other, second } = await openTwo(page, context);
  const last = await context.newPage();
  const third = await open(last, "discussion");
  await page.close();
  await lateQuery(other);
  await second.getByRole("button", { name: "Restaurer le brouillon" }).click();
  await expect(second.getByLabel("Commentaire", { exact: true })).toHaveValue("Première phrase.");
  await resume(third);
  await third.getByLabel("Commentaire", { exact: true }).fill("Autre texte.");
  await other.close();
  for (const words of ["Première phrase.", "Autre texte."]) expect(await storedWords(last)).toContain(`\\"${words}\\"`);
});

for (const heard of [true, false])
  test(`a draft that is resumed, then deleted elsewhere at once, does not come back (${heard ? "heard of" : "not heard of yet"})`, async ({ page, context }) => {
    const { other, second, late } = await openTwo(page, context);
    const last = await context.newPage();
    const third = await open(last, "discussion");
    await page.close();
    const answer = await lateQuery(other);
    await second.getByRole("button", { name: "Restaurer le brouillon" }).click();
    await expect(second.getByRole("button", { name: "Supprimer le brouillon", exact: true })).toHaveCount(0);
    await late(!heard);
    await third.getByRole("button", { name: "Supprimer le brouillon", exact: true }).click();
    await expect(second.getByText(elsewhere, { exact: false })).toHaveCount(heard ? 1 : 0);
    await answer();
    await late(false);
    await expect(second.getByText(elsewhere, { exact: false })).toBeVisible();
    expect(await storedDrafts(last)).toEqual([]);
  });

for (const refused of [true, false])
  test(`a window ${refused ? "that did not get its lock" : "that is waiting for its lock"} is not taken for a closed one`, async ({ page, context }) => {
    await page.addInitScript((refused) => { navigator.locks.request = () => (refused ? Promise.reject(new Error("AbortError")) : new Promise(() => {})); }, refused);
    const errors: Error[] = [];
    page.on("pageerror", (error) => errors.push(error));
    const { first, second } = await openTwo(page, context);
    await resume(second);
    await second.getByLabel("Commentaire", { exact: true }).fill("Première phrase. Suite.");
    await expect(first.getByRole("status").filter({ hasText: "Brouillon disponible" })).toContainText("Suite.");
    await expect(first.getByText("Brouillon enregistré sur cet appareil.", { exact: true })).toBeVisible();
    expect(errors).toEqual([]);
  });

/** The windows of this browser get their locks when the function returned is called. */
async function lateLocks(context: BrowserContext) {
  await context.addInitScript(() => {
    const request = navigator.locks.request.bind(navigator.locks) as (name: string, hold: () => Promise<unknown>) => Promise<unknown>;
    navigator.locks.request = (name: string, hold: () => Promise<unknown>) => new Promise((done) => window.addEventListener("granted", () => done(request(name, hold))));
  });
  return (page: Page) => page.evaluate(async () => { window.dispatchEvent(new Event("granted")); await navigator.locks.query(); });
}

for (const answers of [true, false])
  test(`a text whose draft was deleted elsewhere is not stored again when its window has its lock (the storage ${answers ? "answers" : "fails first"})`, async ({ page, context }) => {
    const grant = await lateLocks(context);
    const { other, first, second, late } = await openTwo(page, context);
    await second.getByLabel("Commentaire", { exact: true }).fill("Texte de la seconde");
    await late(true);
    await first.getByRole("button", { name: "Supprimer le brouillon", exact: true }).click();
    if (!answers) await other.evaluate(() => {
      const read = Storage.prototype.getItem;
      Storage.prototype.getItem = () => { Storage.prototype.getItem = read; throw new Error("SecurityError"); };
    });
    await grant(other);
    // It keeps its lock, which tells the others that it is open.
    expect(await other.evaluate(async () => (await navigator.locks.query()).held!.length)).toBe(1);
    if (!answers) await other.evaluate(() => window.dispatchEvent(new Event("focus")));
    await expect(second.getByText(elsewhere, { exact: false })).toBeVisible();
    expect(await storedWords(page)).not.toContain("Texte de la seconde");
  });

test("a draft that cannot be stored again when its window has its lock is not told as refused, and can be deleted elsewhere", async ({ page, context }) => {
  const grant = await lateLocks(context);
  const { other, first, second, late } = await openTwo(page, context);
  await second.getByLabel("Commentaire", { exact: true }).fill("Texte de la seconde");
  await late(true);
  const free = await fullStorage(other);
  await grant(other);
  await expect(second.getByText("Brouillon non enregistré", { exact: false })).toHaveCount(0);
  await first.getByRole("button", { name: "Supprimer le brouillon", exact: true }).click();
  await free();
  await late(false);
  await expect(second.getByText(elsewhere, { exact: false })).toBeVisible();
  expect(await storedWords(page)).not.toContain("Texte de la seconde");
});

test("what a window stored is its own, whether it had its lock or not, and is known again without room", async ({ page, context }) => {
  const grant = await lateLocks(context);
  const comment = (await open(page, "discussion")).getByLabel("Commentaire", { exact: true });
  await comment.fill("Texte");
  const free = await fullStorage(page);
  await grant(page);
  await comment.fill("");
  expect(await storedDrafts(page)).toEqual([]);
  // Words that were refused leave the former ones among the drafts: typed again, these are stored already.
  await free();
  await comment.fill("Texte");
  await fullStorage(page);
  for (const words of ["Autre", "", "Texte"]) await comment.fill(words);
  await expect(page.getByText("Brouillon non enregistré", { exact: false })).toHaveCount(0);
  await expect(page.getByRole("button", { name: "Supprimer le brouillon local" })).toBeVisible();
});

test("a text that finds room when its window has its lock is told as stored, and can be deleted elsewhere", async ({ page, context }) => {
  const grant = await lateLocks(context);
  const { other, first, second } = await openTwo(page, context);
  const [comment, refused] = [second.getByLabel("Commentaire", { exact: true }), second.getByText("Brouillon non enregistré", { exact: false })];
  await comment.fill("Texte de la seconde");
  const free = await fullStorage(other);
  await comment.fill("Texte de la seconde, suite");
  await expect(refused).toBeVisible();
  await free();
  await grant(other);
  await expect(refused).toHaveCount(0);
  await first.getByRole("status").filter({ hasText: "seconde, suite" }).getByRole("button", { name: "Supprimer le brouillon" }).click();
  await expect(second.getByText(elsewhere, { exact: false })).toBeVisible();
  expect(await storedWords(page)).not.toContain("Texte de la seconde");
});

test("a deletion that failed is still told once its window has its lock", async ({ page, context }) => {
  const grant = await lateLocks(context);
  const { other, second } = await openTwo(page, context);
  await second.getByLabel("Commentaire", { exact: true }).fill("Texte de la seconde");
  await other.evaluate(() => { Storage.prototype.removeItem = () => { throw new Error("SecurityError"); }; });
  await second.getByRole("button", { name: "Supprimer le brouillon", exact: true }).click();
  await grant(other);
  await expect(second.getByText(unanswered, { exact: false })).toBeVisible();
});

for (const [deleted, told, left] of [["Un", 0, 1], ["Un deux trois", 1, 3]] as const)
  test(`a former text that the device did not remove goes with the next words, unless ${told ? "the last ones were" : "it was"} deleted elsewhere`, async ({ page }) => {
    const discussion = await open(page, "discussion");
    const comment = discussion.getByLabel("Commentaire", { exact: true });
    const remove = await page.evaluateHandle(() => {
      const remove = Storage.prototype.removeItem;
      Storage.prototype.removeItem = () => { throw new Error("SecurityError"); };
      return remove;
    });
    for (const words of ["Un", "Un deux", "Un deux trois"]) await comment.fill(words);
    expect(await storedDrafts(page)).toHaveLength(3);
    await remove.evaluate((remove, deleted) => {
      Storage.prototype.removeItem = remove;
      localStorage.removeItem(Object.keys(localStorage).find((item) => localStorage[item].includes(`"${deleted}"`))!);
      window.dispatchEvent(new Event("focus"));
    }, deleted);
    await expect(discussion.getByText(elsewhere, { exact: false })).toHaveCount(told);
    await comment.fill("Un deux trois quatre");
    expect(await storedDrafts(page)).toHaveLength(left);
  });

test("a change costs no more once many were stored", async ({ page }) => {
  const comment = (await open(page, "discussion")).getByLabel("Commentaire", { exact: true });
  const reads = await page.evaluateHandle(() => {
    const [reads, read] = [{ count: 0 }, Storage.prototype.getItem];
    Storage.prototype.getItem = function (item) { reads.count++; return read.call(this, item); };
    return reads;
  });
  const counts: number[] = [];
  for (let change = 0; change < 12; change++) {
    await comment.fill(`Texte ${change}`);
    counts.push((await reads.jsonValue()).count);
  }
  expect(counts[11] - counts[10]).toBe(counts[2] - counts[1]);
});

test("a text written before its window had its lock goes on as one draft once that window is closed", async ({ page, context }) => {
  const grant = await lateLocks(context);
  await (await open(page, "discussion")).getByLabel("Commentaire", { exact: true }).fill("Première phrase.");
  await grant(page);
  const last = await context.newPage();
  const discussion = await open(last, "discussion");
  await page.close();
  await resume(discussion);
  expect(await storedDrafts(last)).toHaveLength(1);
});

test("a text whose draft was deleted elsewhere is not replaced while the storage does not answer", async ({ page, context }) => {
  const { other, first, second, late } = await openTwo(page, context);
  const comment = second.getByLabel("Commentaire", { exact: true });
  await comment.fill("Texte de la seconde");
  await expect(first.getByRole("status").filter({ hasText: "Brouillon disponible" })).toBeVisible();
  await late(true);
  await first.getByRole("button", { name: "Supprimer le brouillon", exact: true }).click();
  await other.evaluate(() => Object.defineProperty(window, "localStorage", { get() { throw new Error("SecurityError"); } }));
  await second.getByRole("button", { name: "Restaurer le brouillon" }).click();
  await expect(second.getByText(unanswered, { exact: false })).toBeVisible();
  await expect(comment).toHaveValue("Texte de la seconde");
});

test("a deletion that leaves a copy behind is told, and can be asked for again", async ({ page, context }) => {
  const { first, second } = await openTwo(page, context);
  const [own] = await storedDrafts(page);
  await resume(second);
  const remove = await page.evaluateHandle((own) => {
    // The item of this window is the first one that the storage gives.
    Storage.prototype.key = (index) => [own, ...Object.keys(localStorage).filter((item) => item !== own)][index];
    const remove = Storage.prototype.removeItem;
    Storage.prototype.removeItem = function (item) {
      if (item !== own) throw new Error("SecurityError");
      remove.call(this, item);
    };
    return remove;
  }, own);
  const button = first.getByRole("button", { name: "Supprimer le brouillon local" });
  await button.click();
  await expect(first.getByText(unanswered, { exact: false })).toBeVisible();
  await remove.evaluate((remove) => { Storage.prototype.removeItem = remove; });
  await button.click();
  await expect(first.getByText("Brouillon supprimé.")).toBeVisible();
  expect(await storedDrafts(page)).toEqual([]);
});

test("a draft that the storage does not read is not told as gone", async ({ page }) => {
  await (await open(page, "discussion")).getByLabel("Commentaire", { exact: true }).fill("Brouillon");
  const discussion = await open(page, "discussion");
  await expect(discussion.getByRole("button", { name: "Supprimer le brouillon", exact: true })).toBeVisible();
  await page.evaluate(() => { Storage.prototype.getItem = () => { throw new Error("SecurityError"); }; });
  await discussion.getByRole("button", { name: "Supprimer le brouillon", exact: true }).click();
  await expect(discussion.getByText(unanswered, { exact: false })).toBeVisible();
  await expect(discussion.getByRole("status").filter({ hasText: "Brouillon disponible" })).toBeVisible();
  // Of words that were never stored, there is nothing to delete.
  await page.evaluate(() => Object.defineProperty(window, "localStorage", { get() { throw new Error("SecurityError"); } }));
  const comment = discussion.getByLabel("Commentaire", { exact: true });
  await comment.fill("Refusé");
  await expect(discussion.getByText("Brouillon non enregistré", { exact: false })).toBeVisible();
  await comment.fill("");
  for (const told of ["Brouillon non enregistré", unanswered]) await expect(discussion.getByText(told, { exact: false })).toHaveCount(0);
});

test("a draft is written and resumed in a browser without locks", async ({ page }) => {
  await page.addInitScript(() => Object.defineProperty(navigator, "locks", { value: undefined }));
  await (await open(page, "discussion")).getByLabel("Commentaire", { exact: true }).fill("Texte");
  const discussion = await open(page, "discussion");
  await resume(discussion, "Texte");
  await expect(discussion.getByText("Brouillon restauré.", { exact: false })).toBeVisible();
  expect(await storedDrafts(page)).toHaveLength(2);
});

test("a draft that the device does not delete is not told as deleted", async ({ page }) => {
  await (await open(page, "discussion")).getByLabel("Commentaire", { exact: true }).fill("Ancien brouillon");
  const discussion = await open(page, "discussion");
  await discussion.getByLabel("Commentaire", { exact: true }).fill("Texte");
  const remove = await page.evaluateHandle(() => {
    const remove = Storage.prototype.removeItem;
    Storage.prototype.removeItem = () => { throw new Error("SecurityError"); };
    return remove;
  });
  for (const name of ["Supprimer le brouillon", "Supprimer le brouillon local"]) {
    await discussion.getByRole("button", { name, exact: true }).click();
    await expect(discussion.getByText(unanswered, { exact: false })).toBeVisible();
  }
  const comment = discussion.getByLabel("Commentaire", { exact: true });
  await expect(comment).toHaveValue("Texte");
  await comment.fill("Texte, suite");
  await expect(discussion.getByText("Brouillon enregistré sur cet appareil.", { exact: true })).toBeVisible();
  await comment.fill("");
  await expect(discussion.getByText(unanswered, { exact: false })).toBeVisible();
  // The field is empty: its draft is one of those that are offered.
  await remove.evaluate((remove) => { Storage.prototype.removeItem = remove; });
  await discussion.getByRole("status").filter({ hasText: "Texte, suite" }).getByRole("button", { name: "Supprimer le brouillon" }).click();
  await expect(discussion.getByText("Brouillon supprimé.", { exact: true })).toBeVisible();
  expect(await storedWords(page)).not.toContain("Texte, suite");
});

test("a deletion that failed is told, also when the text being written finds room at that moment", async ({ page }) => {
  const { discussion, free } = await openUnstored(page);
  await free();
  await fullStorage(page, 1);
  await page.evaluate(() => { Storage.prototype.removeItem = () => { throw new Error("SecurityError"); }; });
  await discussion.getByRole("button", { name: "Supprimer le brouillon", exact: true }).click();
  await expect(discussion.getByText(unanswered, { exact: false })).toBeVisible();
  expect(await storedWords(page)).toContain("Nouveau texte");
});

test("a proposal that another window turned to a newer version stays once the first one is accepted", async ({ page, context }) => {
  const other = await context.newPage();
  const [first, second] = [await open(page, "proposal", 1), await open(other, "proposal", 2)];
  await propose(first, "Suite prévue", "Proposer cette nouvelle version");
  await second.getByRole("button", { name: "Restaurer le brouillon" }).click();
  await second.getByRole("button", { name: "Proposer plutôt après la version 2" }).click();
  await expect(second.getByText("Brouillon enregistré sur cet appareil.", { exact: true })).toBeVisible();
  await other.close();
  await settle(page, { action: "propose" }, {});
  await expect(first.getByLabel("Titre")).toHaveValue("");
  await expect((await open(page, "proposal", 2)).getByRole("status").filter({ hasText: "Brouillon disponible" })).toContainText("Suite prévue");
});

for (const broken of ["getItem", "removeItem"] as const)
  test(`an accepted comment is not called refused when the storage fails (${broken})`, async ({ page }) => {
    const discussion = await open(page, "discussion");
    const comment = discussion.getByLabel("Commentaire", { exact: true });
    await comment.fill("Envoyé");
    await discussion.getByRole("button", { name: "Commenter" }).click();
    await page.evaluate((broken) => { Storage.prototype[broken] = () => { throw new Error("SecurityError"); }; }, broken);
    await settle(page, { action: "decide" }, {});
    await expect(comment).toHaveValue("");
    await expect(discussion.getByText("Envoi non confirmé")).toHaveCount(0);
    await expect(discussion.getByText(`Envoi reçu. ${unanswered}`, { exact: false })).toBeVisible();
    // An approval without a text leaves no draft to speak of.
    await discussion.getByRole("button", { name: "Approuver cette version" }).click();
    await settle(page, { action: "decide" }, {});
    await expect(discussion.getByText(unanswered, { exact: false })).toHaveCount(0);
  });

test("a text that cannot be stored is never replaced by a draft", async ({ page }) => {
  const { discussion, free } = await openUnstored(page);
  const [comment, restore] = [discussion.getByLabel("Commentaire", { exact: true }), discussion.getByRole("button", { name: "Restaurer le brouillon" })];
  await restore.click();
  await expect(discussion.getByText("Videz-la avant d’en restaurer un autre.", { exact: false })).toBeVisible();
  await expect(comment).toHaveValue("Nouveau texte");
  await free();
  await restore.click();
  await expect(comment).toHaveValue("Ancien brouillon");
  await expect(discussion.getByRole("status").filter({ hasText: "Brouillon disponible" })).toContainText("Nouveau texte");
});

for (const [name, field] of [["discussion", "Commentaire"], ["proposal", "Titre"]] as const)
  test(`a text that cannot be stored is still there once the page was left (${name})`, async ({ page }) => {
    const panel = await open(page, name);
    const [text, button] = [panel.getByLabel(field, { exact: true }), panel.getByRole("button", { name: "Supprimer le brouillon local" })];
    await text.fill("Enregistré");
    await expect(button).toBeVisible();
    const free = await fullStorage(page);
    await text.fill("Enregistré, puis complété");
    // Only the first words are stored: deleting them must not take the others along.
    await expect(button).toHaveCount(0);
    await show(page, "releases");
    await expect(text).toHaveCount(0);
    // Also for the same person who signed in again.
    await show(page, name, 0, undefined, "signed in again");
    await expect(text).toHaveValue("Enregistré, puis complété");
    // Emptied, it leaves the first words: what was to replace them was never stored.
    await free();
    await text.fill("");
    await open(page, name);
    await expect(text).toHaveValue("");
    await expect(panel.getByRole("status").filter({ hasText: "Brouillon disponible" })).toHaveText(/« Enregistré »/);
  });

test("a text without room is still told as not stored once a draft is deleted", async ({ page }) => {
  const { discussion } = await openUnstored(page);
  await discussion.getByRole("button", { name: "Supprimer le brouillon", exact: true }).click();
  await expect(discussion.getByRole("status").filter({ hasText: "Brouillon disponible" })).toHaveCount(0);
  await expect(discussion.getByText("Brouillon non enregistré", { exact: false })).toBeVisible();
});

for (const way of ["written", "erased", "sent"])
  test(`a text that was waiting for room is stored once another one is ${way}`, async ({ page }) => {
    await (await open(page, "discussion")).getByLabel("Commentaire", { exact: true }).fill("Ancien commentaire");
    const proposal = await show(page, "proposal");
    const free = await fullStorage(page);
    await proposal.getByLabel("Titre").fill("Nouveau texte");
    const discussion = await show(page, "discussion");
    await free();
    if (way === "written") await discussion.getByLabel("Commentaire", { exact: true }).fill("Plus court");
    else if (way === "erased") await discussion.getByRole("button", { name: "Supprimer le brouillon local" }).click();
    else {
      await discussion.getByRole("button", { name: "Commenter" }).click();
      expect(await storedWords(page)).not.toContain("Nouveau texte");
      await settle(page, { action: "decide" }, {});
    }
    await expect.poll(() => storedWords(page)).toContain("Nouveau texte");
  });

for (const [way, its, button] of [["resumed", "left", "Restaurer"], ["deleted in another window", "left", "Supprimer"], ["deleted in another window", "open", "Supprimer"]])
  test(`a text that was waiting for room is stored once a draft is ${way}, its page ${its}`, async ({ page, context }) => {
    await (await open(page, "proposal")).getByLabel("Titre").fill("Ancienne proposition");
    const { discussion, free } = await openUnstored(page);
    if (its === "left") await show(page, "releases");
    let drafts = discussion;
    if (way.endsWith("another window")) drafts = await open(await context.newPage(), "proposal");
    else if (its === "left") drafts = await show(page, "proposal");
    await free();
    await drafts.getByRole("button", { name: `${button} le brouillon`, exact: true }).click();
    await expect.poll(() => storedWords(page)).toContain("Nouveau texte");
  });

/** Four drafts of closed windows, that leave room for some 20 KB. */
async function fillRoom(page: Page) {
  const saved = page.getByText("Brouillon enregistré sur cet appareil.", { exact: true });
  const comment = page.locator("#panel").getByLabel("Commentaire", { exact: true });
  for (const letter of "abcd") {
    await open(page, "discussion");
    await comment.fill(letter.repeat(60_000));
    await expect(saved).toBeVisible();
  }
  return { saved, comment };
}

test("a text that was waiting for room takes the one that another text leaves, stored at last", async ({ page }) => {
  const { saved, comment } = await fillRoom(page);
  await open(page, "discussion");
  await show(page, "discussion", 0, "https://other.example.test");
  await comment.fill("e".repeat(18_000));
  await expect(saved).toBeVisible();
  const free = await fullStorage(page);
  await comment.fill("Texte court");
  await show(page, "discussion");
  await comment.fill("f".repeat(15_000));
  await free();
  await page.evaluate(() => window.dispatchEvent(new Event("focus")));
  for (const words of ["Texte court", "f".repeat(15_000)]) expect(await storedWords(page)).toContain(words);
});

test("a draft that a closed window and an open one hold is resumed in the place of the closed one", async ({ page, context }) => {
  const { saved, comment } = await fillRoom(page);
  const words = "x".repeat(8_000);
  await open(page, "discussion");
  await comment.fill(words);
  await expect(saved).toBeVisible();
  const [other, last] = [await context.newPage(), await context.newPage()];
  const resumeWords = async (window: Page) => {
    const discussion = await open(window, "discussion");
    await discussion.getByRole("status").filter({ hasText: "xxx" }).getByRole("button", { name: "Restaurer le brouillon" }).click();
    await expect(discussion.getByText("Brouillon restauré.", { exact: false })).toBeVisible();
    await expect(discussion.getByText("Brouillon non enregistré", { exact: false })).toHaveCount(0);
  };
  await resumeWords(other);
  await page.close();
  // There is no room for a third copy.
  await expect.poll(() => other.evaluate(async () => (await navigator.locks.query()).held!.length)).toBe(1);
  await resumeWords(last);
  expect(await storedDrafts(last)).toHaveLength(6);
});

test("a text that was waiting for room is stored once the deletion of a draft makes some", async ({ page }) => {
  const { saved, comment } = await fillRoom(page);
  const discussion = await open(page, "discussion");
  // A long word stays beside the buttons, or above them on a narrow screen.
  for (const width of [1280, 480, 390]) {
    await page.setViewportSize({ width, height: 844 });
    const banner = discussion.getByRole("status").first();
    expect(await banner.evaluate((banner) => banner.scrollWidth - banner.clientWidth)).toBe(0);
    expect((await banner.locator(".layrs-banner__body").boundingBox())!.width).toBeGreaterThan(180);
  }
  await comment.fill("e".repeat(30_000));
  await expect(discussion.getByText("Brouillon non enregistré", { exact: false })).toBeVisible();
  await discussion.getByRole("button", { name: "Supprimer le brouillon", exact: true }).first().click();
  await expect(saved).toBeVisible();
  // There is no room for a copy: the draft of a closed window goes on in its own place.
  await discussion.getByRole("button", { name: "Restaurer le brouillon" }).first().click();
  await expect(comment).toHaveValue("c".repeat(60_000));
  await expect(discussion.getByText("Brouillon restauré.", { exact: false })).toBeVisible();
  await expect(discussion.getByText("Brouillon non enregistré", { exact: false })).toHaveCount(0);
});

for (const closed of [0, 1, 2])
  test(`a draft resumed without room removes no copy of it (${closed} of its 2 windows closed)`, async ({ page, context }) => {
    const { other, second } = await openTwo(page, context);
    await resume(second);
    const last = await context.newPage();
    const discussion = await open(last, "discussion");
    // The draft that is offered is the last one written: the one of the other window.
    for (const window of [page, other].slice(0, closed)) await window.close();
    await expect.poll(() => last.evaluate(async () => (await navigator.locks.query()).held!.length)).toBe(3 - closed);
    const free = await fullStorage(last);
    await resume(discussion);
    // The copy of a closed window holds it: only that one can be deleted from here.
    await expect(discussion.getByText("Brouillon non enregistré", { exact: false })).toHaveCount(closed ? 0 : 1);
    await expect(discussion.getByRole("button", { name: "Supprimer le brouillon local" })).toHaveCount(closed ? 1 : 0);
    expect(await storedDrafts(last)).toHaveLength(2);
    // Once there is room, this window stores its own copy, in the place of those whose window is closed.
    await free();
    await last.evaluate(() => window.dispatchEvent(new Event("focus")));
    await discussion.getByLabel("Commentaire", { exact: true }).fill("Première phrase. Suite.");
    await expect(discussion.getByText("Brouillon enregistré sur cet appareil.", { exact: true })).toBeVisible();
    expect(await storedDrafts(last)).toHaveLength(3 - closed);
  });

test("a draft that two windows resumed without room stays stored for one when the field is emptied in the other", async ({ page, context }) => {
  await (await open(page, "discussion")).getByLabel("Commentaire", { exact: true }).fill("Texte");
  const [discussion, other] = [await open(page, "discussion"), await context.newPage()];
  const second = await open(other, "discussion");
  for (const window of [page, other]) await fullStorage(window);
  await resume(discussion, "Texte");
  await resume(second, "Texte");
  await discussion.getByLabel("Commentaire", { exact: true }).fill("");
  expect(await storedDrafts(page)).toHaveLength(1);
});

test("a draft resumed without room, then deleted elsewhere, does not come back with the room", async ({ page, context }) => {
  await (await open(page, "discussion")).getByLabel("Commentaire", { exact: true }).fill("Texte");
  const [discussion, other] = [await open(page, "discussion"), await context.newPage()];
  const listed = await open(other, "discussion");
  const free = await fullStorage(page);
  await resume(discussion, "Texte");
  await listed.getByRole("button", { name: "Supprimer le brouillon", exact: true }).click();
  await expect(discussion.getByText(elsewhere, { exact: false })).toBeVisible();
  await free();
  await page.evaluate(() => window.dispatchEvent(new Event("focus")));
  expect(await storedDrafts(page)).toEqual([]);
});

test("a draft resumed twice without room, before the browser told which windows are open, stays stored", async ({ page }) => {
  await (await open(page, "discussion")).getByLabel("Commentaire", { exact: true }).fill("Texte");
  const discussion = await open(page, "discussion");
  await fullStorage(page);
  const answer = await lateQuery(page);
  for (const words of ["", "Texte"]) {
    await discussion.getByRole("button", { name: "Restaurer le brouillon" }).click();
    await discussion.getByLabel("Commentaire", { exact: true }).fill(words);
  }
  await answer();
  expect(await storedDrafts(page)).toHaveLength(1);
});

test("a draft resumed twice without room, and by another window in between, stays stored", async ({ page, context }) => {
  await (await open(page, "discussion")).getByLabel("Commentaire", { exact: true }).fill("Texte");
  const discussion = await open(page, "discussion");
  const [former] = await storedDrafts(page);
  await fullStorage(page);
  const answer = await lateQuery(page);
  const restore = discussion.getByRole("button", { name: "Restaurer le brouillon" });
  await restore.click();
  await discussion.getByLabel("Commentaire", { exact: true }).fill("");
  const other = await context.newPage();
  await resume(await open(other, "discussion"), "Texte");
  await other.close();
  await page.waitForFunction(async (former) => !localStorage.getItem(former) && (await LockManager.prototype.query.call(navigator.locks)).held!.length === 1, former);
  await page.evaluate(() => window.dispatchEvent(new Event("focus")));
  await restore.click();
  await answer();
  expect(await storedDrafts(page)).toHaveLength(1);
});

test("a draft typed again without room, before the browser told which windows are open, stays stored", async ({ page }) => {
  await (await open(page, "discussion")).getByLabel("Commentaire", { exact: true }).fill("Texte");
  const discussion = await open(page, "discussion");
  const comment = discussion.getByLabel("Commentaire", { exact: true });
  const answer = await lateQuery(page);
  await discussion.getByRole("button", { name: "Restaurer le brouillon" }).click();
  await comment.fill("Autre");
  await fullStorage(page);
  await comment.fill("Texte");
  await answer();
  // Only what is shown is deleted: the words written in between are a draft of their own.
  await expect(discussion.getByRole("status").filter({ hasText: "Brouillon disponible" })).toContainText("Autre");
  expect(await storedDrafts(page)).toHaveLength(2);
  await discussion.getByRole("button", { name: "Supprimer le brouillon local" }).click();
  expect(await storedWords(page)).toContain("Autre");
  expect(await storedDrafts(page)).toHaveLength(1);
});

test("a draft resumed without room, then deleted elsewhere before the browser told which windows are open, is not told as stored", async ({ page, context }) => {
  await (await open(page, "discussion")).getByLabel("Commentaire", { exact: true }).fill("Texte");
  const [discussion, other] = [await open(page, "discussion"), await context.newPage()];
  const listed = await open(other, "discussion");
  await fullStorage(page);
  const answer = await lateQuery(page);
  await discussion.getByRole("button", { name: "Restaurer le brouillon" }).click();
  await listed.getByRole("button", { name: "Supprimer le brouillon", exact: true }).click();
  await page.waitForFunction(() => !Object.keys(localStorage).some((item) => item.includes("drafts.v1:")));
  await answer();
  await expect(discussion.getByText("Brouillon non enregistré", { exact: false })).toBeVisible();
  await expect(discussion.getByRole("button", { name: "Supprimer le brouillon local" })).toHaveCount(0);
});

test("a draft resumed without room is stored for its window once there is some, its page left, even if another one goes on with it", async ({ page, context }) => {
  await (await open(page, "discussion")).getByLabel("Commentaire", { exact: true }).fill("Texte");
  const discussion = await open(page, "discussion");
  const free = await fullStorage(page);
  await resume(discussion, "Texte");
  await show(page, "releases");
  await free();
  await page.evaluate(() => window.dispatchEvent(new Event("focus")));
  const other = await open(await context.newPage(), "discussion");
  await resume(other, "Texte");
  await other.getByLabel("Commentaire", { exact: true }).fill("Texte, suite");
  expect(await storedDrafts(page)).toHaveLength(2);
  await show(page, "discussion");
  await expect(discussion.getByText("Brouillon restauré.", { exact: false })).toBeVisible();
  await expect(discussion.getByText(elsewhere, { exact: false })).toHaveCount(0);
});

test("a page that was left reads the drafts again only when its words wait for room", async ({ page }) => {
  await (await open(page, "discussion")).getByLabel("Commentaire", { exact: true }).fill("Texte");
  await resume(await open(page, "discussion"), "Texte");
  await expect((await show(page, "releases")).getByLabel("Commentaire", { exact: true })).toHaveCount(0);
  const reads = await page.evaluate(() => {
    let reads = 0;
    const read = Storage.prototype.getItem;
    Storage.prototype.getItem = function (item) { reads++; return read.call(this, item); };
    window.dispatchEvent(new Event("focus"));
    return reads;
  });
  expect(reads).toBe(0);
});

test("a draft resumed without being stored is offered again once its rewriting, not stored either, is emptied", async ({ page }) => {
  await (await open(page, "discussion")).getByLabel("Commentaire", { exact: true }).fill("Texte d’avant");
  const discussion = await open(page, "discussion");
  await fullStorage(page);
  await resume(discussion, "Texte d’avant");
  const comment = discussion.getByLabel("Commentaire", { exact: true });
  await comment.fill("Réécriture");
  await expect(discussion.getByText("Brouillon non enregistré", { exact: false })).toBeVisible();
  await comment.fill("");
  await resume(discussion, "Texte d’avant");
});

test("a text that was waiting for room is stored once its window is used again, had it not heard of the room", async ({ page }) => {
  const { free } = await openUnstored(page);
  await free();
  await page.evaluate(() => window.dispatchEvent(new Event("focus")));
  expect(await storedWords(page)).toContain("Nouveau texte");
});

test("a text that was waiting for room is tried a last time when its window is closed", async ({ page }) => {
  const { free } = await openUnstored(page);
  await free();
  await expect((await open(page, "discussion")).getByRole("status").filter({ hasText: "Nouveau texte" })).toBeVisible();
});

test("the same words can be sent as a second comment", async ({ page }) => {
  const discussion = await open(page, "discussion");
  const keys = new Set<unknown>();
  for (let count = 0; count < 2; count++) {
    await discussion.getByLabel("Commentaire", { exact: true }).fill("+1");
    await discussion.getByRole("button", { name: "Commenter" }).click();
    keys.add((await settle(page, { action: "decide" }, {})).request.idempotencyKey);
    await expect(discussion.getByLabel("Commentaire", { exact: true })).toHaveValue("");
  }
  expect(keys.size).toBe(2);
});

test("a proposal sent again after a lost answer keeps its key and leaves no draft behind", async ({ page }) => {
  const form = await open(page, "proposal");
  const free = await fullStorage(page);
  await form.getByLabel("Titre").fill("Proposition");
  await form.getByLabel("Layer cible").selectOption({ label: "main" });
  await form.getByLabel("Capture proposée").selectOption({ index: 1 });
  await form.getByRole("button", { name: "Créer la revue" }).click();
  const lost = await settle(page, { action: "propose" });
  await expect(form.getByText("Proposition non envoyée")).toBeVisible();
  await free();
  // Neither an input refused here nor a space changes what is sent.
  const [title, participants] = [form.getByLabel("Titre"), form.getByLabel("Références des comptes participants")];
  await title.fill("Autre titre");
  await title.fill("Proposition");
  await form.getByText("Participants (facultatif)").click();
  await participants.fill("alice");
  await form.getByRole("button", { name: "Créer la revue" }).click();
  await expect(form.getByText("Vérifiez le titre", { exact: false })).toBeVisible();
  await participants.fill(" , ");
  await form.getByRole("button", { name: "Créer la revue" }).click();
  const again = await settle(page, { action: "propose" }, {});
  expect(again.request).toEqual(lost.request);
  await expect(form.getByLabel("Titre")).toHaveValue("");
  expect(await storedDrafts(page)).toEqual([]);
});

test("a comment resumed after a lost answer keeps its key", async ({ page }) => {
  const write = async () => {
    const discussion = await open(page, "discussion");
    return [discussion, discussion.getByLabel("Commentaire", { exact: true })] as const;
  };
  const [before, comment] = await write();
  const send = async (text: string, answer?: object) => {
    await comment.fill(text);
    await before.getByRole("button", { name: "Commenter" }).click();
    return (await settle(page, { action: "decide" }, answer)).request;
  };
  await send("Autre commentaire", {});
  await expect(comment).toHaveValue("");
  const lost = await send("Bonjour");
  await send("Autre commentaire sans réponse");
  expect(await send("Bonjour")).toEqual(lost);
  // A line without its file is not sent.
  await before.getByText("Ancrer à un fichier (facultatif)").click();
  await before.getByLabel("Ligne").fill("12");

  const [after, resumed] = await write();
  await resume(after, "Bonjour");
  await resumed.fill("Bonjour !");
  await resumed.fill("Bonjour");
  await after.getByRole("button", { name: "Commenter" }).click();
  expect((await settle(page, { action: "decide" }, {})).request).toEqual(lost);
});

/** Writes a whole proposal. */
async function fillProposal(form: Locator, title: string) {
  await form.getByLabel("Titre").fill(title);
  await form.getByLabel("Layer cible").selectOption({ label: "main" });
  await form.getByLabel("Capture proposée").selectOption({ index: 1 });
}
async function propose(form: Locator, title: string, button: string) {
  await fillProposal(form, title);
  await form.getByRole("button", { name: button }).click();
}
const follows = "Cette proposition suit la version 1";

test("the draft of a proposal is sent again as it was, or for the last version", async ({ page }) => {
  await propose(await open(page, "proposal", 1), "Suite", "Proposer cette nouvelle version");
  const lost = await settle(page, { action: "propose" });

  const form = await open(page, "proposal", 2);
  await expect(form.getByText(follows, { exact: false })).toHaveCount(0);
  await expect(form.getByRole("status").filter({ hasText: "Brouillon qui suit la version 1" })).toBeVisible();
  await resume(form, "Suite", "Titre");
  // It stays the same one when a field is emptied, then written again.
  for (const title of ["", "Suite"]) await form.getByLabel("Titre").fill(title);
  await expect(form.getByText(follows, { exact: false })).toBeVisible();
  await form.getByRole("button", { name: "Reprendre l’envoi de la proposition" }).click();
  expect((await settle(page, { action: "propose" })).request).toEqual(lost.request);

  await form.getByRole("button", { name: "Proposer plutôt après la version 2" }).click();
  await expect(form.getByText(follows, { exact: false })).toHaveCount(0);
  await form.getByRole("button", { name: "Proposer cette nouvelle version" }).click();
  const { request } = await settle(page, { action: "propose" }, {});
  expect(request).toMatchObject({ title: "Suite", expectedVersion: 2 });
  expect(request.idempotencyKey).not.toBe(lost.request.idempotencyKey);
  await expect(form.getByLabel("Titre")).toHaveValue("");
  expect(await storedDrafts(page)).toEqual([]);
});

test("a proposal emptied by hand after a newer version arrived begins again from the last one", async ({ page }) => {
  const form = await open(page, "proposal", 1);
  await form.getByLabel("Titre").fill("Suite");
  await show(page, "proposal", 2);
  await expect(form.getByText(follows, { exact: false })).toBeVisible();
  await form.getByLabel("Titre").fill("");
  await expect(form.getByText(follows, { exact: false })).toHaveCount(0);
});

test("a proposal being written keeps its text and its version when a newer one arrives, stored or not", async ({ page }) => {
  const form = await open(page, "proposal", 1);
  await fullStorage(page);
  await propose(form, "Suite", "Proposer cette nouvelle version");
  const lost = await settle(page, { action: "propose" });
  for (const leave of [false, true]) {
    if (leave) await show(page, "releases");
    await show(page, "proposal", 2);
    await expect(form.getByText(follows, { exact: false })).toBeVisible();
    await expect(form.getByLabel("Titre")).toHaveValue("Suite");
  }
  await form.getByRole("button", { name: "Reprendre l’envoi de la proposition" }).click();
  expect((await settle(page, { action: "propose" }, {})).request).toEqual(lost.request);
  // The next ones follow the last version, also when it arrives before they are begun.
  for (const version of [2, 3]) {
    await show(page, "proposal", version);
    await propose(form, "Encore une suite", "Proposer cette nouvelle version");
    expect((await settle(page, { action: "propose" }, {})).request.expectedVersion).toBe(version);
  }
  // Emptied, a proposal begun for an earlier version takes the title and the place of the last one.
  await form.getByLabel("Titre").fill("Abandonnée");
  await show(page, "proposal", 4);
  await expect(form.getByText("Cette proposition suit la version 3", { exact: false })).toBeVisible();
  await form.getByLabel("Titre").fill("");
  await form.getByRole("button", { name: "Reprendre le titre et le Layer de la version 4" }).click();
  await expect(form.getByLabel("Titre")).toHaveValue("Revue");
  await expect(form.getByText("Cette proposition suit la version 3", { exact: false })).toHaveCount(0);
});

/** What the server answers for a review that has this many versions, with one comment on each. */
const review = (count: number) => {
  const versions = Array.from({ length: count }, (_, index) => ({ spaceId: "space:demo", reviewId: "review:1", version: index + 1, title: "Revue", proposedStepId: `blake3:${"c".repeat(64)}`, layerId: "layer:main", authorPrincipalId: "principal:bob", participants: [] }));
  return { lifecycle: "open", versions, actions: versions.map(({ version }) => ({ actionId: `review-action:${version}`, version, action: "comment", body: `Avis ${version}`, actorPrincipalId: "principal:bob", createdAt: "2026-09-01T10:00:00Z" })) };
};

test("a comment that cannot be stored stays whichever version is shown, and when a newer one arrives", async ({ page }) => {
  const panel = await open(page, "review");
  await settle(page, { action: "review" }, review(2));
  await fullStorage(page);
  const comment = panel.getByLabel("Commentaire", { exact: true });
  await comment.fill("Texte en cours");
  await panel.getByLabel("Version affichée").selectOption("1");
  await expect(panel.getByText("Version 1 affichée en lecture seule")).toBeVisible();
  await expect(comment).toHaveCount(0);
  await panel.getByRole("button", { name: "Ouvrir la version actuelle" }).click();
  await expect(comment).toHaveValue("Texte en cours");
  await settle(page, { action: "review" });
  await settle(page, { action: "review" }, review(3));
  await expect(panel.getByLabel("Version affichée")).toHaveValue("3");
  await expect(comment).toHaveValue("Texte en cours");
  await panel.getByRole("button", { name: "Commenter" }).click();
  expect((await settle(page, { action: "decide" }, {})).request).toMatchObject({ version: 3, body: "Texte en cours" });
});

for (const end of ["sent", "emptied"])
  test(`the first words of a text that was not stored ${end === "sent" ? "go away with it once it is sent" : "are offered again once it is emptied"}, also after a newer version arrived`, async ({ page }) => {
    const panel = await open(page, "review");
    const comment = panel.getByLabel("Commentaire", { exact: true });
    await settle(page, { action: "review" }, review(1));
    await comment.fill("Début");
    const free = await fullStorage(page);
    await comment.fill("Début, puis fin");
    await expect(panel.getByText("Brouillon non enregistré", { exact: false })).toBeVisible();
    await expect(panel.getByText("Brouillon enregistré sur cet appareil.", { exact: false })).toHaveCount(0);
    await show(page, "releases");
    await show(page, "review");
    await settle(page, { action: "review" }, review(2));
    await expect(comment).toHaveValue("Début, puis fin");
    await expect(panel.getByText("Brouillon non enregistré", { exact: false })).toBeVisible();
    await expect(panel.getByRole("button", { name: "Restaurer le brouillon" })).toHaveCount(0);
    if (end === "sent") {
      await panel.getByRole("button", { name: "Commenter" }).click();
      await settle(page, { action: "decide" }, {});
    } else {
      await free();
      await comment.fill("");
    }
    await expect(panel.getByText("« Début »")).toHaveCount(end === "sent" ? 0 : 1);
    await expect.poll(() => storedDrafts(page)).toHaveLength(end === "sent" ? 0 : 1);
  });

for (const [body, late] of [["", false], ["", true], ["Convient", false], ["Convient", true]] as const)
  test(`a decision without an answer is told for its own version (${body ? "with" : "without"} a text${late ? ", known late" : ""})`, async ({ page }) => {
    const panel = await open(page, "review");
    await settle(page, { action: "review" }, review(1));
    await panel.getByLabel("Commentaire", { exact: true }).fill(body);
    await panel.getByRole("button", { name: "Approuver cette version" }).click();
    const sent = await page.waitForFunction(() => window.__collabCalls.find(({ command }) => command.action === "decide"));
    const lose = () => sent.evaluate((call) => (call as CollabCall).settle());
    if (!late) {
      await lose();
      await expect(panel.getByText("Réessayer ne crée pas de doublon.", { exact: false })).toBeVisible();
    }
    await show(page, "releases");
    await show(page, "review");
    await settle(page, { action: "review" }, review(2));
    await expect(panel.getByLabel("Commentaire", { exact: true })).toHaveValue(body);
    if (late) await lose();
    await expect(panel.getByText("Envoi non confirmé")).toHaveCount(body ? 1 : 0);
    await expect(panel.getByText("Il a pu être reçu pour la version 1", { exact: false })).toHaveCount(body ? 1 : 0);
  });

test("a correction being written is neither shown nor lost while an earlier version is read", async ({ page }) => {
  const panel = await open(page, "review");
  await settle(page, { action: "review" }, review(2));
  const correction = panel.getByLabel("Commentaire corrigé");
  await panel.getByRole("button", { name: "Corriger mon commentaire" }).first().click();
  await correction.fill("Avis corrigé");
  await panel.getByLabel("Version affichée").selectOption("1");
  await expect(panel.getByText("Version 1 affichée en lecture seule")).toBeVisible();
  await expect(correction).toHaveCount(0);
  await panel.getByRole("button", { name: "Ouvrir la version actuelle" }).click();
  await expect(correction).toHaveValue("Avis corrigé");
});

test("an approval sent again after a lost answer is the same request, also when it was begun as a reply", async ({ page }) => {
  const discussion = await open(page, "discussion");
  await discussion.getByRole("button", { name: "Répondre" }).first().click();
  await discussion.getByLabel("Commentaire", { exact: true }).fill("Convient");
  await discussion.getByRole("button", { name: "Approuver cette version" }).click();
  const lost = await settle(page, { action: "decide" });
  expect(lost.request).toMatchObject({ body: "Convient", replyTo: null });
  // A decision answers no comment: cancelling the reply changes nothing to it.
  await discussion.getByRole("button", { name: "Annuler la réponse" }).click();
  await discussion.getByRole("button", { name: "Approuver cette version" }).click();
  expect((await settle(page, { action: "decide" }, {})).request).toEqual(lost.request);
});

test("a decision pressed again before its answer is taken once", async ({ page }) => {
  const discussion = await open(page, "discussion");
  for (const button of ["Approuver cette version", "Fermer la revue"]) await discussion.getByRole("button", { name: button }).click();
  expect((await settle(page, { action: "decide" }, {})).request).toMatchObject({ action: "approve" });
  expect(await page.evaluate(() => window.__collabCalls.length)).toBe(0);
});

test("a review that cannot be read again stays on screen, until it is", async ({ page }) => {
  const panel = await open(page, "review");
  await settle(page, { action: "review" }, review(1));
  await panel.getByRole("button", { name: "Approuver cette version" }).click();
  await settle(page, { action: "decide" }, {});
  await settle(page, { action: "review" });
  await expect(panel.getByText("Revue non actualisée")).toBeVisible();
  await expect(panel.getByText("Avis 1")).toBeVisible();
  await panel.getByRole("button", { name: "Réessayer" }).click();
  await settle(page, { action: "review" }, review(1));
  await expect(panel.getByText("Revue non actualisée")).toHaveCount(0);
});

test("the files of another version are compared with the parent of that version", async ({ page }) => {
  const step = (letter: string) => `blake3:${letter.repeat(64)}`;
  const panel = await open(page, "review");
  const { versions, ...rest } = review(2);
  await settle(page, { action: "review" }, { ...rest, versions: versions.map((item) => ({ ...item, proposedStepId: step(`${item.version}`) })) });
  await panel.getByRole("tab", { name: "Fichiers" }).click();
  for (const [version, parent] of [["2", "b"], ["1", "a"]]) {
    await panel.getByLabel("Version affichée").selectOption(version);
    await settle(page, { action: "stepHistory", anchor: step(version) }, { steps: [{ stepId: step(version), parentStepIds: [step(parent)] }] });
    await expect(panel.getByLabel("Comparer avec")).toHaveValue(step(parent));
    await settle(page, { action: "compare", before: step(parent), after: step(version) }, { changes: [] });
  }
});

test("an approval asked again after another decision is a new request", async ({ page }) => {
  const discussion = await open(page, "discussion");
  const decide = async (name: string, answer?: object) => {
    await discussion.getByRole("button", { name }).click();
    const { request } = await settle(page, { action: "decide" }, answer);
    await expect(discussion.getByRole("button", { name: "Commenter" })).not.toHaveAttribute("aria-busy", "true");
    return request.idempotencyKey;
  };
  const lost = await decide("Approuver cette version");
  // A text that was erased is not told as sent.
  await discussion.getByLabel("Commentaire", { exact: true }).fill("Faute");
  await discussion.getByLabel("Commentaire", { exact: true }).fill("");
  await decide("Demander des modifications", {});
  await expect(discussion.getByText("Ce brouillon a été envoyé.")).toHaveCount(0);
  await discussion.getByLabel("Commentaire", { exact: true }).fill("À revoir");
  await decide("Demander des modifications", {});
  await expect(discussion.getByLabel("Commentaire", { exact: true })).toHaveValue("");
  expect(await decide("Approuver cette version", {})).not.toBe(lost);
});

test("a reply without text is no draft, and its comment is not answered from another version", async ({ page }) => {
  const panel = await open(page, "review");
  await settle(page, { action: "review" }, review(1));
  await panel.getByRole("button", { name: "Répondre" }).click();
  await expect(panel.getByText(/^Réponse à/)).toBeVisible();
  expect(await storedDrafts(page)).toEqual([]);
  for (const version of [1, 2]) {
    await show(page, "releases");
    await show(page, "review");
    await expect(panel.getByText(/^Réponse à/)).toHaveCount(0);
    await settle(page, { action: "review" }, review(version));
    if (version === 1) await expect(panel.getByText(/^Réponse à/)).toBeVisible();
  }
  await expect(panel.getByText(/^Réponse à/)).toHaveCount(0);
  await panel.getByLabel("Commentaire", { exact: true }).fill("Bien");
  await panel.getByRole("button", { name: "Commenter" }).click();
  expect((await settle(page, { action: "decide" }, {})).request).toMatchObject({ version: 2, replyTo: null });
});

test("a comment written for an earlier version is offered for the current one, as another request", async ({ page }) => {
  const former = await open(page, "review");
  await settle(page, { action: "review" }, review(1));
  await former.getByRole("button", { name: "Répondre" }).click();
  await former.getByLabel("Commentaire", { exact: true }).fill("D’accord avec l’avis");
  await former.getByRole("button", { name: "Commenter" }).click();
  const lost = await settle(page, { action: "decide" });
  expect(lost.request).toMatchObject({ version: 1, replyTo: "review-action:1" });

  const panel = await open(page, "review");
  await settle(page, { action: "review" }, { ...review(2), actions: [] });
  await expect(panel.getByLabel("Commentaire", { exact: true })).toHaveValue("");
  const older = panel.getByRole("status").filter({ hasText: "Brouillon écrit pour la version 1" });
  await older.getByRole("button", { name: "Restaurer le brouillon" }).click();
  await expect(older).toHaveCount(0);
  await expect(panel.getByText(/^Réponse à/)).toHaveCount(0);
  // It is sent for the version that is shown, and so is its failure told.
  await panel.getByRole("button", { name: "Commenter" }).click();
  await settle(page, { action: "decide" });
  await expect(panel.getByText("Réessayer ne crée pas de doublon.", { exact: false })).toBeVisible();
  // Nothing of the answer stays once its text is erased.
  await panel.getByLabel("Commentaire", { exact: true }).fill("");
  await expect(panel.getByRole("button", { name: "Supprimer le brouillon local" })).toHaveCount(0);
  await panel.getByLabel("Commentaire", { exact: true }).fill("D’accord avec l’avis");
  await panel.getByRole("button", { name: "Commenter" }).click();
  const sent = await settle(page, { action: "decide" }, {});
  expect(sent.request).toMatchObject({ version: 2, replyTo: null, body: "D’accord avec l’avis" });
  expect(sent.request.idempotencyKey).not.toBe(lost.request.idempotencyKey);
  expect(await storedDrafts(page)).toEqual([]);
});

test("a reply resumed where its comment is not loaded yet is the same request", async ({ page }) => {
  const former = await open(page, "review");
  await settle(page, { action: "review" }, review(1));
  await former.getByRole("button", { name: "Répondre" }).click();
  await former.getByLabel("Commentaire", { exact: true }).fill("D’accord avec l’avis");
  await former.getByRole("button", { name: "Commenter" }).click();
  const lost = await settle(page, { action: "decide" });

  const panel = await open(page, "review");
  await settle(page, { action: "review" }, { ...review(1), actions: [] });
  await panel.getByRole("button", { name: "Restaurer le brouillon" }).click();
  await expect(panel.getByText("Réponse à un commentaire pas encore affiché ici")).toBeVisible();
  await panel.getByRole("button", { name: "Commenter" }).click();
  expect((await settle(page, { action: "decide" }, {})).request).toEqual(lost.request);
});

test("a comment accepted while a newer version arrives is not offered again", async ({ page }) => {
  const panel = await open(page, "review");
  const comment = panel.getByLabel("Commentaire", { exact: true });
  await settle(page, { action: "review" }, review(2));
  for (const version of [2, 3]) {
    if (version === 3) await fullStorage(page);
    await comment.fill("Envoyé");
    await panel.getByRole("button", { name: "Commenter" }).click();
    await panel.getByLabel("Version affichée").selectOption("1");
    await settle(page, { action: "review" }, review(version + 1));
    await panel.getByRole("button", { name: "Ouvrir la version actuelle" }).click();
    // Nothing else is written meanwhile: its answer may still be the one of this text.
    await expect(comment).toBeDisabled();
    await expect(comment).toHaveValue("Envoyé");
    await settle(page, { action: "review" }, review(version + 1));
    await settle(page, { action: "decide" }, {});
    await expect(comment).toHaveValue("");
    await expect(panel.getByRole("button", { name: "Restaurer le brouillon" })).toHaveCount(0);
    await settle(page, { action: "review" }, review(version + 1));
    await expect(comment).toBeEnabled();
  }
});

test("the page can be left and opened again while a comment is sent", async ({ page }) => {
  const discussion = await open(page, "discussion");
  const comment = discussion.getByLabel("Commentaire", { exact: true });
  /** Sends these words and leaves the page. Its answer comes when the function returned is called. */
  const sendAndLeave = async (words: string, leave = () => show(page, "releases")) => {
    await comment.fill(words);
    await discussion.getByRole("button", { name: "Commenter" }).click();
    await page.waitForFunction(() => window.__collabCalls.length === 1);
    const calls = await page.evaluateHandle(() => window.__collabCalls);
    await leave();
    return () => calls.evaluate(([call]) => call.settle({}));
  };
  const answer = await sendAndLeave("Envoyé");
  await show(page, "discussion");
  await expect(comment).toHaveValue("Envoyé");
  await answer();
  await expect(comment).toHaveValue("");

  // The person signs in again: the page no longer waits for a request of before, but still hears of its answer.
  const accept = await sendAndLeave("Envoyé", () => show(page, "discussion", 0, undefined, "signed in again"));
  await expect(comment).toBeEnabled();
  await expect(comment).toHaveValue("Envoyé");
  await discussion.getByRole("button", { name: "Commenter" }).click();
  await settle(page, { action: "decide" });
  await expect(discussion.getByText("Envoi non confirmé")).toBeVisible();
  await accept();
  await expect(comment).toHaveValue("");

  // What was written since stays, stored or not, also when the page is left again before the answer.
  for (const words of ["Écrit depuis", "Écrit depuis, sans place"]) {
    const answer = await sendAndLeave("Envoyé");
    await show(page, "discussion");
    if (words.endsWith("place")) await fullStorage(page);
    await comment.fill(words);
    await show(page, "releases");
    await answer();
    await show(page, "discussion");
    await expect(comment).toHaveValue(words);
  }
});

test("a draft that stays once its text was accepted is told, also when another text is written since", async ({ page }) => {
  const discussion = await open(page, "discussion");
  const comment = discussion.getByLabel("Commentaire", { exact: true });
  await comment.fill("Envoyé");
  await discussion.getByRole("button", { name: "Commenter" }).click();
  await page.waitForFunction(() => window.__collabCalls.length === 1);
  const calls = await page.evaluateHandle(() => window.__collabCalls);
  await show(page, "releases");
  await show(page, "discussion");
  await page.evaluate(() => { Storage.prototype.removeItem = () => { throw new Error("SecurityError"); }; });
  await comment.fill("Écrit depuis");
  await calls.evaluate(([call]) => call.settle({}));
  await expect(discussion.getByText(`Envoi reçu. ${unanswered}`, { exact: false })).toBeVisible();
  await expect(comment).toHaveValue("Écrit depuis");
});

test("an answer that comes late only concerns its own request", async ({ page }) => {
  const discussion = await open(page, "discussion");
  const comment = discussion.getByLabel("Commentaire", { exact: true });
  await comment.fill("Mis de côté");
  await open(page, "discussion");
  /** Clicks and leaves the page. Its answer comes when the function returned is called. */
  const askAndLeave = async (button: string) => {
    await discussion.getByRole("button", { name: button }).click();
    await page.waitForFunction(() => window.__collabCalls.length === 1);
    const calls = await page.evaluateHandle(() => window.__collabCalls);
    await show(page, "releases");
    await show(page, "discussion");
    return (answer?: object) => calls.evaluate(([call], answer) => call.settle(answer), answer);
  };
  // Asked meanwhile, and lost, the next decision is still the same request.
  const approved = await askAndLeave("Approuver cette version");
  const change = async (answer?: object) => {
    await discussion.getByRole("button", { name: "Demander des modifications" }).click();
    return (await settle(page, { action: "decide" }, answer)).request;
  };
  const lost = await change();
  await expect(discussion.getByText("Envoi non confirmé")).toBeVisible();
  await approved({});
  await expect(discussion.getByText("Envoi non confirmé")).toBeVisible();
  expect(await change({})).toEqual(lost);

  // Another draft was resumed meanwhile: the one that was sent is not offered again.
  await comment.fill("Envoyé");
  const accepted = await askAndLeave("Commenter");
  await resume(discussion, "Mis de côté");
  await expect(discussion.getByRole("status").filter({ hasText: "Brouillon disponible" })).toContainText("Envoyé");
  await accepted({});
  await expect(discussion.getByRole("button", { name: "Restaurer le brouillon" })).toHaveCount(0);
  await expect(comment).toHaveValue("Mis de côté");
  expect(await storedDrafts(page)).toHaveLength(1);

  // Asked again without an answer, it went through the first time.
  const answered = await askAndLeave("Commenter");
  await discussion.getByRole("button", { name: "Commenter" }).click();
  await settle(page, { action: "decide" });
  await expect(discussion.getByText("Envoi non confirmé")).toBeVisible();
  await answered({});
  await expect(discussion.getByText("Envoi non confirmé")).toHaveCount(0);
  await expect(comment).toHaveValue("");

  // The words sent since go away with their own answer.
  await comment.fill("Envoyé avant");
  const failed = await askAndLeave("Commenter");
  await comment.fill("Envoyé depuis");
  await discussion.getByRole("button", { name: "Commenter" }).click();
  await failed();
  await settle(page, { action: "decide" }, {});
  await expect(comment).toHaveValue("");
});

test("a reply quotes the corrected text of a comment", async ({ page }) => {
  const discussion = await open(page, "discussion");
  await expect(discussion.getByText("En réponse à")).toContainText("« Texte corrigé »");
  await discussion.getByRole("button", { name: "Répondre" }).first().click();
  await expect(discussion.getByText(/^Réponse à/)).toContainText("« Texte corrigé »");
});

const releases = { releases: ["A", "B"].map((name) => ({ record: { releaseId: `release:${name}`, version: `Version ${name}`, targetStepId: `blake3:${"c".repeat(64)}` } })) };
const never = (name: string) => ({ releaseId: `release:${name}`, lastEventObjectId: null, activePublicationId: null, events: [] });
const published = (name: string) => ({
  releaseId: `release:${name}`, lastEventObjectId: "event:1", activePublicationId: "publication:1",
  events: [{ eventObjectId: "event:1", event: { kind: "published", occurredAt: "2026-09-02T10:00:00Z", actorId: "principal:bob" } }],
});

/** The versions, with these publications of the first one shown. */
async function openReleases(page: Page, history: object) {
  const panel = await open(page, "releases");
  await settle(page, { action: "listReleases" }, releases);
  await settle(page, { action: "releasePublications" }, history);
  return panel;
}

test("a version chosen while another is read shows its own publications", async ({ page }) => {
  const panel = await open(page, "releases");
  await settle(page, { action: "listReleases" }, releases);
  await panel.getByRole("button", { name: "Version B" }).click();
  await settle(page, { action: "releasePublications", release: "release:B" }, never("B"));
  await settle(page, { action: "releasePublications", release: "release:A" }, published("A"));
  const detail = panel.getByRole("region", { name: "Publication de la version" });
  await expect(detail.getByRole("heading", { name: "Version B" })).toBeVisible();
  await expect(detail.getByText("Non publiée")).toBeVisible();
  await expect(detail.getByRole("button", { name: "Publier cette version" })).toBeVisible();
});

test("a publication that succeeded is not called refused when its history cannot be read again", async ({ page }) => {
  const panel = await openReleases(page, never("A"));
  await panel.getByRole("button", { name: "Publier cette version" }).click();
  await settle(page, { action: "publishRelease" });
  await expect(panel.getByText("Publication non confirmée")).toBeVisible();
  await panel.getByRole("button", { name: "Publier cette version" }).click();
  await settle(page, { action: "publishRelease" }, {});
  await expect(page.getByText("Version Version A publiée")).toBeVisible();
  await expect(panel.getByText("Non publiée")).toHaveCount(0);
  await expect(panel.getByRole("button", { name: "Publier cette version" })).toHaveAttribute("aria-disabled", "true");
  await settle(page, { action: "listReleases" }, releases);
  await settle(page, { action: "releasePublications" });
  await expect(panel.getByText("Publication non confirmée")).toHaveCount(0);
  await expect(panel.getByText("Publications non chargées")).toBeVisible();
  await expect(panel.getByRole("button", { name: "Publier cette version" })).toHaveCount(0);

  // Refreshing reads the publications too, not only the list of versions.
  await panel.getByRole("button", { name: "Actualiser" }).click();
  await settle(page, { action: "listReleases" }, releases);
  await settle(page, { action: "releasePublications" }, published("A"));
  await expect(panel.getByText("Publication active")).toBeVisible();
  await expect(panel.getByText("Publications non chargées")).toHaveCount(0);
});

test("a version left and shown again is still being published", async ({ page }) => {
  const panel = await openReleases(page, never("A"));
  await panel.getByRole("button", { name: "Publier cette version" }).click();
  await panel.getByRole("button", { name: "Version B" }).click();
  await settle(page, { action: "releasePublications", release: "release:B" }, never("B"));
  await panel.getByRole("button", { name: "Version A" }).click();
  await expect(panel.getByText("Opération en cours")).toBeVisible();
  await settle(page, { action: "releasePublications", release: "release:A" }, never("A"));
  await expect(panel.getByRole("button", { name: "Publication…" })).toBeVisible();
  await settle(page, { action: "publishRelease" }, {});
  await settle(page, { action: "releasePublications", release: "release:A" }, published("A"));
  await expect(panel.getByText("Publication active")).toBeVisible();
});

test("a publication without an answer is told wherever it is, until the version is read again", async ({ page }) => {
  const panel = await openReleases(page, never("A"));
  const publish = panel.getByRole("button", { name: "Publier cette version" });
  await publish.click();
  const lost = await settle(page, { action: "publishRelease" });
  await expect(panel.getByText("Publication non confirmée")).toBeVisible();
  await expect(page.getByText("Publication de Version A non confirmée")).toBeVisible();
  await publish.click();
  await panel.getByRole("button", { name: "Version B" }).click();
  expect((await settle(page, { action: "publishRelease" })).request).toEqual(lost.request);

  await panel.getByRole("button", { name: "Version A" }).click();
  await panel.getByRole("button", { name: "Actualiser" }).click();
  await settle(page, { action: "listReleases" }, releases);
  for (let reads = 0; reads < 2; reads++) await settle(page, { action: "releasePublications", release: "release:A" }, published("A"));
  await expect(panel.getByText("Publication active")).toBeVisible();
  await expect(panel.getByText("Publication non confirmée")).toHaveCount(0);
});

test("two publications without an answer are each told under their own version", async ({ page }) => {
  const panel = await openReleases(page, never("A"));
  const publish = panel.getByRole("button", { name: "Publier cette version" });
  const show = async (name: string, history: object) => {
    await panel.getByRole("button", { name: `Version ${name}` }).click();
    await settle(page, { action: "releasePublications", release: `release:${name}` }, history);
  };
  await publish.click();
  await show("B", never("B"));
  await publish.click();
  for (const name of ["B", "A"]) await settle(page, { action: "publishRelease", release: `release:${name}` });
  await expect(page.getByText("Publication de Version A non confirmée")).toBeVisible();
  await expect(panel.getByText("Publication non confirmée")).toBeVisible();
  // What the server says of one version tells nothing of the other.
  await panel.getByRole("button", { name: "Actualiser" }).click();
  await settle(page, { action: "listReleases" }, releases);
  await settle(page, { action: "releasePublications", release: "release:B" }, never("B"));
  await expect(panel.getByText("Publication non confirmée")).toHaveCount(0);
  await panel.getByRole("button", { name: "Version A" }).click();
  await expect(panel.getByText("Publication non confirmée")).toBeVisible();
  await settle(page, { action: "releasePublications", release: "release:A" }, published("A"));
  await expect(panel.getByText("Publication active")).toBeVisible();
  await expect(panel.getByText("Publication non confirmée")).toHaveCount(0);
});

test("a revocation only concerns the publication that was shown when it was asked for", async ({ page }) => {
  const panel = await openReleases(page, never("A"));
  await panel.getByRole("button", { name: "Publier cette version" }).click();
  await panel.getByRole("button", { name: "Version B" }).click();
  await settle(page, { action: "releasePublications", release: "release:B" }, published("B"));
  await panel.getByRole("button", { name: "Révoquer la publication…" }).click();
  const dialog = page.getByRole("dialog");
  await dialog.getByLabel("Motif de révocation").fill("Erreur");
  // Publishing the other version ends: the publications of this one are read again, and have changed.
  await settle(page, { action: "publishRelease", release: "release:A" }, {});
  await settle(page, { action: "listReleases" });
  await expect(panel.getByText("Versions non actualisées")).toBeVisible();
  await expect(dialog.getByRole("button", { name: "Révoquer Version B" })).toBeDisabled();
  await settle(page, { action: "releasePublications", release: "release:B" }, { ...published("B"), lastEventObjectId: "event:3", activePublicationId: "publication:2" });
  await dialog.getByRole("button", { name: "Révoquer Version B" }).click();
  // Until the answer, no other revocation is asked for: that answer would close it.
  await dialog.getByRole("button", { name: "Conserver la publication" }).click();
  await expect(panel.getByRole("button", { name: "Révoquer la publication…" })).toHaveAttribute("aria-disabled", "true");
  const revocation = await settle(page, { action: "revokeRelease" });
  expect([revocation.publication, revocation.request.expectedLastEventId]).toEqual(["publication:1", "event:1"]);
  await expect(panel.getByText("Révocation non confirmée")).toBeVisible();
  // The other publication, that came since, was not asked to go.
  await panel.getByRole("button", { name: "Révoquer la publication…" }).click();
  await expect(dialog.getByLabel("Motif de révocation")).toHaveValue("Erreur");
  const told = async (inDialog: boolean) => {
    await expect(dialog.getByText("Révocation non confirmée")).toHaveCount(inDialog ? 1 : 0);
    await expect(panel.locator(".collab-release > .layrs-banner")).toHaveCount(inDialog ? 0 : 1);
  };
  await told(false);
  await dialog.getByRole("button", { name: "Révoquer Version B" }).click();
  expect((await settle(page, { action: "revokeRelease" })).publication).toBe("publication:2");
  await told(true);
});

for (const answer of [{}, undefined])
  test(`the page that follows is not told of a publication ${answer ? "that is done" : "without an answer"}`, async ({ page }) => {
    await (await openReleases(page, never("A"))).getByRole("button", { name: "Publier cette version" }).click();
    const publication = await page.evaluateHandle(() => window.__collabCalls.find(({ command }) => command.action === "publishRelease")!);
    await (await show(page, "discussion")).getByLabel("Commentaire", { exact: true }).waitFor();
    await publication.evaluate(({ settle }, answer) => settle(answer), answer);
    await expect(page.getByText("Version A", { exact: false })).toHaveCount(0);
  });

test("filters changed while the history is read replace that reading", async ({ page }) => {
  const panel = await open(page, "history");
  const step = (letter: string) => ({ stepId: `blake3:${letter.repeat(64)}`, parentStepIds: [] });
  const answer = (path: string | null, letters: string[]) =>
    settle(page, { action: "stepHistory", path }, { anchor: `blake3:${"c".repeat(64)}`, path, filter: {}, next: null, steps: letters.map(step), observations: {} });
  const captures = panel.getByRole("list", { name: "Captures publiées" }).getByRole("listitem");
  await page.waitForFunction(() => window.__collabCalls.length === 1);
  await panel.getByLabel("Chemin exact").fill("README.md");
  await panel.getByLabel("Chemin exact").press("Enter");
  await answer("README.md", ["c", "d"]);
  await answer("docs/guide.md", ["c"]);
  await expect(captures).toHaveCount(2);

  await panel.getByRole("button", { name: "Afficher l’historique" }).click();
  await panel.getByRole("button", { name: "Effacer les filtres" }).click();
  await answer(null, ["c", "d", "e"]);
  await answer("README.md", ["c", "d"]);
  await expect(captures).toHaveCount(3);
});

test("the title taken from a new version is written for that version, however soon", async ({ page }) => {
  const form = await open(page, "proposal", 1);
  await page.evaluate(() => {
    // On a slow device, React shows the page first and runs its effects later.
    let now = performance.now();
    performance.now = () => (now += 10);
    new MutationObserver((_, watch) => {
      const take = [...document.querySelectorAll("button")].find(({ innerText }) => innerText.endsWith("de la version 2"));
      if (!take) return;
      watch.disconnect();
      take.click();
    }).observe(document.body, { childList: true, subtree: true, characterData: true });
  });
  await show(page, "proposal", 2);
  await expect(form.getByLabel("Titre")).not.toHaveValue("");
  await expect(form.getByText("suit la version 1", { exact: false })).toHaveCount(0);
});

/** The proposal that follows version 2 of the review. */
async function openProposal(page: Page) {
  const panel = await open(page, "review");
  await settle(page, { action: "review" }, review(2));
  await panel.getByRole("button", { name: "Nouvelle proposition" }).click();
  return panel.locator(".collab-form");
}

/** Every button that acts at once, by state of the panels: how to reach it, then the buttons in their order. */
const states: Record<string, [(page: Page) => Promise<Locator>, string[]]> = {
  "a review being answered": [async (page) => {
    for (const words of ["Texte un", "Texte deux"]) await (await open(page, "discussion")).getByLabel("Commentaire", { exact: true }).fill(words);
    const discussion = await open(page, "discussion");
    await discussion.getByRole("button", { name: "Corriger mon commentaire" }).first().click();
    await discussion.getByLabel("Motif de correction").fill("Précision");
    await discussion.getByRole("button", { name: "Répondre" }).first().click();
    await discussion.getByLabel("Commentaire", { exact: true }).fill("Texte en cours");
    return discussion;
  }, [
    "Répondre", "Abandonner la correction", "Enregistrer la correction", "Répondre", "Corriger mon commentaire",
    "Restaurer le brouillon", "Supprimer le brouillon", "Restaurer le brouillon", "Supprimer le brouillon", "Annuler la réponse",
    "Fermer la revue", "Supprimer le brouillon local", "Demander des modifications", "Approuver cette version", "Commenter",
  ]],
  "a closed review": [async (page) => {
    const panel = await open(page, "review");
    await settle(page, { action: "review" }, { ...review(1), lifecycle: "closed" });
    return panel.locator(".collab-composer");
  }, ["Rouvrir la revue"]],
  "a proposal for an earlier version": [async (page) => {
    for (const title of ["Titre un", "Titre deux"]) await fillProposal(await open(page, "proposal", 1), title);
    const form = await openProposal(page);
    await form.getByRole("button", { name: "Restaurer le brouillon" }).first().click();
    await expect(form.getByLabel("Titre", { exact: true })).toHaveValue("Titre deux");
    return form;
  }, [
    "Proposer plutôt après la version 2", "Restaurer le brouillon", "Supprimer le brouillon",
    "Supprimer le brouillon local", "Fermer", "Reprendre l’envoi de la proposition",
  ]],
  "a blank proposal": [openProposal, ["Reprendre le titre et le Layer de la version 2", "Fermer"]],
  "a version": [(page) => openReleases(page, never("A")), ["Versions publiables", "Repères", "Actualiser", "Version A", "Version B", "Publier cette version"]],
  "a published version": [(page) => openReleases(page, published("A")), ["Versions publiables", "Repères", "Actualiser", "Version A", "Version B", "Révoquer la publication…"]],
  "a revocation": [async (page) => {
    await (await openReleases(page, published("A"))).getByRole("button", { name: "Révoquer la publication…" }).click();
    const dialog = page.getByRole("dialog");
    await dialog.getByLabel("Motif de révocation").fill("Erreur");
    return dialog;
  }, ["Fermer", "Conserver la publication", "Révoquer Version A"]],
  "versions that were not read": [async (page) => {
    const panel = await open(page, "releases");
    await settle(page, { action: "listReleases" });
    return panel.getByRole("alert");
  }, ["Réessayer"]],
};

test.describe(() => {
  test.use({ hasTouch: true });
  for (const [name, [reach, names]] of Object.entries(states))
    test(`what follows a first press goes to no button (${name})`, async ({ page }) => {
      test.slow(); // Four gestures on up to fifteen buttons.
      const part = await reach(page);
      const buttons = part.locator("button:visible:enabled:not([aria-disabled=true])");
      await expect.poll(() => buttons.evaluateAll((all) => all.map((button) => button.getAttribute("aria-label") ?? button.innerText.replace(/\s*\n.*/s, "")))).toEqual(names);
      for (const [index, button] of (await buttons.all()).entries()) {
        /** What reaches this button, or its form. */
        const acts = await button.evaluateHandle((button) => {
          const acts: string[] = [];
          button.addEventListener("click", () => acts.push("click"));
          (button as HTMLButtonElement).form?.addEventListener("submit", () => acts.push("submit"));
          return acts;
        });
        for (const [gesture, press] of Object.entries({
          "double click": async () => page.mouse.dblclick(...(await cover(button, "click"))),
          "double tap": async () => tap(page, Array(2).fill(await cover(button, "click"))),
          "finger lifted once the button is there": async () => tap(page, [await cover(button, "pointerdown")]),
          "Enter held down": async () => {
            await cover(button, "click");
            for (let repeats = 0; repeats < 3; repeats++) await page.keyboard.down("Enter");
            await page.keyboard.up("Enter");
          },
        })) {
          await press();
          await expect(button).toBeFocused();
          expect(await acts.jsonValue(), `${names[index]}, ${gesture}`).toEqual([]);
        }
      }
      // Tab held down still goes from the first one to the last.
      await buttons.first().focus();
      await expect(async () => {
        await page.keyboard.down("Tab");
        await expect(buttons.last()).toBeFocused({ timeout: 1 });
      }).toPass({ intervals: [0], timeout: 5000 });
    });

  test("a press goes to its button when nothing of it began elsewhere, however soon it follows another one", async ({ page }) => {
    const panel = await openReleases(page, never("A"));
    const [a, b] = ["Version A", "Version B"].map((name) => panel.getByRole("button", { name }));
    const pressed = await panel.evaluateHandle((panel) => {
      const pressed: string[] = [];
      panel.addEventListener("click", ({ target }) => (target as Element).closest("button") && pressed.push((target as HTMLElement).closest("button")!.innerText.split("\n")[0]));
      return pressed;
    });
    await b.scrollIntoViewIfNeeded();
    await tap(page, [await middle(a), await middle(b)]);
    // The keyboard, while the mouse is held down elsewhere; then a reading aid, that only tells of the click.
    await page.mouse.move(1, 1);
    await page.mouse.down();
    await a.press("Enter");
    await page.mouse.up();
    await b.dispatchEvent("click", { detail: 1 });
    // The same one, after a finger that went on to scroll.
    await a.dispatchEvent("pointerdown", { pointerType: "touch" });
    await a.dispatchEvent("pointercancel");
    await b.dispatchEvent("click", { detail: 1 });
    // After the buttons of the mouse that make no click.
    for (const button of ["middle", "right"] as const) {
      await a.click({ button });
      await b.dispatchEvent("click");
    }
    // After the space bar, and after the one that is typed in a text.
    await a.press("Space");
    await b.dispatchEvent("click");
    await a.blur();
    await page.keyboard.press("Space");
    await b.dispatchEvent("click");
    expect(await pressed.jsonValue()).toEqual(["Version A", "Version B", "Version A", ...Array(4).fill("Version B"), "Version A", "Version B", "Version B"]);
  });
});

/** The drafts of a phone, whose browser counts every click of a double press, or, as Safari does, those of the mouse only. */
async function openPhone(browser: Browser, counted = true) {
  const context = await browser.newContext({ baseURL: test.info().project.use.baseURL, hasTouch: true, viewport: { width: 390, height: 844 } });
  const page = await context.newPage();
  if (!counted) await page.addInitScript(() => {
    const { get } = Object.getOwnPropertyDescriptor(UIEvent.prototype, "detail")!;
    Object.defineProperty(UIEvent.prototype, "detail", { get() { return ["touch", "pen"].includes(this.pointerType) ? Math.min(get!.call(this), 1) : get!.call(this); } });
  });
  await (await open(page, "discussion")).getByLabel("Commentaire", { exact: true }).fill("1");
  const discussion = await open(page, "discussion");
  const remove = discussion.getByRole("button", { name: "Supprimer le brouillon", exact: true });
  await expect(remove).toHaveCount(1);
  // With room below, and what comes before in sight, the page does not move when a draft goes: the next one slides under the finger.
  await page.addStyleTag({ content: "body { padding-bottom: 100vh }" });
  /** Where the buttons of the first two are. */
  const places = async () => {
    await remove.first().evaluate((button) => button.scrollIntoView({ block: "center" }));
    return Promise.all([middle(remove.first()), middle(remove.nth(1))]);
  };
  return { page, discussion, remove, places, async deal() {
    await page.evaluate(() => {
      const draft = JSON.parse(Object.entries(localStorage).find(([item]) => item.includes("drafts.v1:"))![1]);
      localStorage.clear();
      for (const body of ["1", "2", "3", "4"])
        localStorage.setItem(`layrs.review-comment-drafts.v1:${crypto.randomUUID()}`, JSON.stringify({ ...draft, key: crypto.randomUUID(), updatedAt: draft.updatedAt - +body, input: { ...draft.input, body } }));
      window.dispatchEvent(new Event("focus"));
    });
    await expect(remove).toHaveCount(4);
  } };
}

const kinds = ["finger", "pen", "mouse", "Enter", "Space"] as const;
type Kind = (typeof kinds)[number];
const isKey = (kind: Kind): kind is "Enter" | "Space" => kind === "Enter" || kind === "Space";
/** Whether the second press, less than half a second after the first one and at the same place, is the same one again. A mouse counts its own clicks. */
const isAgain = (first: Kind, second: Kind) => !isKey(first) && !isKey(second) && (second !== "mouse" || first === "mouse");

/** The moments of two presses, A and B: each goes down, then up. */
for (const [order, steps] of Object.entries({ "one after the other": "AaBb", "one over the other": "ABab", "one within the other": "ABba" })) for (const counted of [true, false])
  test(`two presses, ${order}, only delete the drafts that they began on, whatever they are made with (clicks counted ${counted ? "always" : "for the mouse only"})`, async ({ browser }) => {
    test.slow(); // Up to a hundred pairs.
    const { page, remove, places, deal } = await openPhone(browser, counted);
    const session = await page.context().newCDPSession(page);
    const all = ["1", "2", "3", "4"], apart = steps === "AaBb";
    const stored = () => page.evaluate(() => Object.values(localStorage).map((item) => JSON.parse(item).input?.body));
    let time = Date.now() / 1000;
    /** One press on the button of the first draft, then one on the button of the first or of the second one that is there, so many seconds later. */
    const play = async (first: Kind, second: Kind, at: number, gap: number) => {
      await deal();
      const [[x, y], [, below]] = await places();
      const began: Record<string, string> = {};
      let left = all, either: string[] = [];
      time += 2;
      for (const step of steps) {
        const press = step.toUpperCase(), down = step === press;
        const [kind, index, place] = press === "A" ? [first, 0, [x, y] as Place] : [second, at, [x + 40, at ? below : y] as Place];
        const again = press === "B" && apart && gap < 0.5 && !at && isAgain(first, second);
        if (down) began[press] = left[index];
        if (!isKey(kind)) await point(session, kind, down, place, time, again && first === second ? 2 : 1);
        else {
          if (down) await remove.nth(index).focus();
          await page.keyboard[down ? "down" : "up"](kind);
        }
        time += step === "a" ? gap : 0.05;
        if (down === (kind === "Enter") && !again) {
          // Of two presses at once on two buttons, the browser may make a click of one only. Enter clicks at once.
          if (!apart && at && first !== "Enter") either = [...either, began[press]];
          // A key acts where the focus is, a pointer where it is.
          else if ((isKey(kind) ? left : [left[index]]).includes(began[press])) left = left.filter((body) => body !== began[press]);
        }
        await page.waitForTimeout(20);
        await expect.poll(async () => [...new Set([...(await stored()), ...either])].sort(), `${first} then ${second}, ${gap} s, draft ${at + 1}, step ${step}`).toEqual([...new Set([...left, ...either])].sort());
      }
    };
    // There is one mouse, one pen and one key of each; two fingers at once make no click.
    for (const first of kinds) for (const second of kinds) if (apart || first !== second)
      for (const at of [0, 1]) for (const gap of apart ? [0.1, 1] : [0.1]) await play(first, second, at, gap);
    await page.context().close();
  });

test("of three presses at once, each one only acts on the button where it began", async ({ browser }) => {
  const { page, remove, places, deal } = await openPhone(browser);
  const session = await page.context().newCDPSession(page), time = Date.now() / 1000 + 1;
  await deal();
  const [place] = await places();
  // Enter deletes the draft under the finger, and a pen lands on the next one, which the finger then leaves alone.
  await point(session, "finger", true, place, time);
  await remove.first().press("Enter");
  await point(session, "pen", true, place, time);
  await point(session, "finger", false, place, time);
  await point(session, "pen", false, [1, 1], time);
  await expect(remove).toHaveCount(3);
  // The pen deletes the draft where the space bar went down, and the finger lands on the button of the next one.
  for (const kind of ["pen", "finger"] as const) await point(session, kind, true, place, time + 1);
  await remove.first().focus();
  await page.keyboard.down("Space");
  for (const kind of ["pen", "finger"] as const) await point(session, kind, false, place, time + 1);
  await expect(remove).toHaveCount(2);
  await expect(remove.first()).toBeFocused();
  await page.keyboard.down("Space"); // Held down, it repeats.
  await page.keyboard.up("Space");
  await expect(remove).toHaveCount(2);
  // By itself, it still does what it says.
  await remove.first().press("Space");
  await expect(remove).toHaveCount(1);
  await page.context().close();
});

/** A discussion, or a proposal, with this text, and the other one among the drafts. */
async function openResumable(page: Page, panel: "discussion" | "proposal") {
  for (const words of ["Autre texte", "Texte affiché"]) {
    const form = await open(page, panel);
    await (panel === "proposal" ? fillProposal(form, words) : form.getByLabel("Commentaire", { exact: true }).fill(words));
  }
  return page.locator("#panel");
}
async function resumeOther(page: Page, panel: Locator) {
  await panel.getByRole("button", { name: "Restaurer le brouillon" }).press("Enter");
  await expect(panel.getByLabel(/^(Commentaire|Titre)$/)).toHaveValue("Autre texte");
}
/** A review with a text being written, that is read again. */
async function openReading(page: Page, answer: object) {
  const panel = await open(page, "review");
  await settle(page, { action: "review" }, answer);
  await panel.getByRole("button", { name: /^(Fermer|Rouvrir) la revue$/ }).click();
  await settle(page, { action: "decide" }, {});
  await settle(page, { action: "review" });
  await panel.getByRole("button", { name: "Réessayer" }).click();
  await panel.getByLabel("Commentaire", { exact: true }).fill("Texte affiché");
  return panel;
}
const closed = { ...review(1), lifecycle: "closed" };
const openProposed = async (page: Page, versions: number[]) => {
  await fillProposal(await open(page, "proposal", 1), "Suite");
  for (const version of versions) await show(page, "proposal", version);
  return page.locator("#panel");
};

/** What changes without a click on it under a button that is held: how to reach the panel, the change, and the buttons that act on something else, or do something else, from then on. */
const changes: Record<string, [(page: Page) => Promise<Locator>, (page: Page, panel: Locator) => Promise<unknown>, string[]]> = {
  "another comment is resumed": [(page) => openResumable(page, "discussion"), resumeOther, ["Fermer la revue", "Supprimer le brouillon local", "Demander des modifications", "Approuver cette version", "Commenter"]],
  "another proposal is resumed": [(page) => openResumable(page, "proposal"), resumeOther, ["Supprimer le brouillon local", "Créer la revue"]],
  "another comment is answered": [async (page) => {
    const panel = await open(page, "discussion");
    await panel.getByRole("button", { name: "Répondre" }).first().click();
    await panel.getByLabel("Commentaire", { exact: true }).fill("Texte affiché");
    return panel;
  }, async (_, panel) => {
    await panel.getByRole("button", { name: "Répondre" }).nth(1).press("Enter");
    await expect(panel.getByText("« Réponse »")).toBeVisible();
  }, ["Annuler la réponse", "Commenter"]],
  "the text is sent from the keyboard": [async (page) => {
    const panel = await open(page, "discussion");
    await panel.getByLabel("Commentaire", { exact: true }).fill("Texte affiché");
    return panel;
  }, async (page, panel) => {
    await panel.getByLabel("Commentaire", { exact: true }).press("Control+Enter");
    await settle(page, { action: "decide" }, {});
    await expect(panel.getByText("Ce brouillon a été envoyé.")).toBeVisible();
  }, ["Fermer la revue", "Demander des modifications", "Approuver cette version"]],
  "a new version of the review arrives": [(page) => openReading(page, review(1)), async (page, panel) => {
    await settle(page, { action: "review" }, review(2));
    await expect(panel.getByText("Avis 2")).toBeVisible();
  }, ["Fermer la revue", "Supprimer le brouillon local", "Demander des modifications", "Approuver cette version", "Commenter"]],
  "the review is closed elsewhere": [(page) => openReading(page, review(1)), async (page, panel) => {
    await settle(page, { action: "review" }, closed);
    await expect(panel.getByRole("button", { name: "Rouvrir la revue" })).toBeVisible();
  }, ["Fermer la revue"]],
  "the review is opened again elsewhere": [(page) => openReading(page, closed), async (page, panel) => {
    await settle(page, { action: "review" }, review(1));
    await expect(panel.getByRole("button", { name: "Fermer la revue" })).toBeVisible();
  }, ["Rouvrir la revue"]],
  "a new version arrives before the one that is written": [(page) => openProposed(page, []), async (page, panel) => {
    await show(page, "proposal", 2);
    await expect(panel.getByText(follows, { exact: false })).toBeVisible();
  }, ["Supprimer le brouillon local", "Proposer cette nouvelle version"]],
  "a new version arrives before the one that begins": [(page) => open(page, "proposal", 1), (page) => show(page, "proposal", 2), ["Reprendre le titre et le Layer de la version 1"]],
  "one more version arrives before the one that is written": [(page) => openProposed(page, [2]), (page) => show(page, "proposal", 3), ["Proposer plutôt après la version 2"]],
  "the proposal is moved after the last version": [(page) => openProposed(page, [2]), async (_, panel) => {
    await panel.getByRole("button", { name: "Proposer plutôt après la version 2" }).press("Enter");
    await expect(panel.getByText(follows, { exact: false })).toHaveCount(0);
  }, ["Supprimer le brouillon local", "Reprendre l’envoi de la proposition"]],
  "the publication is revoked elsewhere": [async (page) => {
    const panel = await openReleases(page, published("A"));
    await panel.getByRole("button", { name: "Actualiser" }).click();
    await settle(page, { action: "listReleases" }, releases);
    return panel;
  }, async (page, panel) => {
    await settle(page, { action: "releasePublications" }, { ...never("A"), lastEventObjectId: "event:2" });
    await expect(panel.getByRole("button", { name: "Publier cette version" })).toBeEnabled();
  }, ["Révoquer la publication…"]],
};
for (const [change, [reach, happen, names]] of Object.entries(changes)) for (const name of names)
  test(`a button that is held does nothing once what it acts on has changed (${name}, ${change})`, async ({ page }) => {
    const session = await page.context().newCDPSession(page);
    for (const kind of ["mouse", "Space"] as const) {
      await page.goto("/");
      await page.evaluate(() => localStorage.clear());
      const panel = await reach(page);
      const button = (await panel.getByRole("button", { name, exact: true }).last().elementHandle())!;
      const press = async (down: boolean) => {
        if (kind === "Space") return page.keyboard[down ? "down" : "up"](kind);
        await button.scrollIntoViewIfNeeded();
        const { x, y, width, height } = (await button.boundingBox())!;
        await point(session, kind, down, [x + width / 2, y + height / 2], Date.now() / 1000 + ++gestures);
      };
      await button.focus();
      await press(true);
      await happen(page, panel);
      // The same button is still there.
      const clicked = await button.evaluateHandle((button) => {
        const clicked: string[] = [];
        button.addEventListener("click", () => clicked.push(button.textContent!));
        return clicked;
      });
      await press(false);
      expect(await clicked.jsonValue(), kind).toEqual([]);
    }
  });

test("a button that is held does what it said when only the rest of the page has changed", async ({ page, context }) => {
  const discussion = await open(page, "discussion"), other = await open(await context.newPage(), "discussion");
  await discussion.getByLabel("Commentaire", { exact: true }).fill("Texte affiché");
  await discussion.getByRole("button", { name: "Commenter" }).focus();
  await page.keyboard.down("Space");
  await other.getByLabel("Commentaire", { exact: true }).fill("Autre texte");
  await expect(discussion.getByRole("status").filter({ hasText: "Autre texte" })).toBeVisible();
  await page.keyboard.up("Space");
  expect((await settle(page, { action: "decide" }, {})).request).toMatchObject({ action: "comment", body: "Texte affiché" });
});

test("a finger lifted once the list has moved never deletes the next draft", async ({ browser }) => {
  const { page, discussion, remove, places, deal } = await openPhone(browser);
  const other = await page.context().newPage();
  const listed = (await open(other, "discussion")).getByRole("button", { name: "Supprimer le brouillon", exact: true });
  await deal();
  await discussion.getByLabel("Commentaire", { exact: true }).fill("Texte en cours");
  await tap(page, [(await places())[0]], async () => {
    // The first one of the other window is the text being written in this one.
    await listed.nth(1).click();
    await expect(remove).toHaveCount(3);
  });
  await expect(remove).toHaveCount(3);
  expect(await storedDrafts(page)).toHaveLength(4);
  // A tap by itself still does what it says.
  await tap(page, [(await places())[0]]);
  await expect(remove).toHaveCount(2);
  await expect(discussion.getByLabel("Commentaire", { exact: true })).toHaveValue("Texte en cours");
  await page.context().close();
});

test("Enter held down in a text goes to a new line each time", async ({ page }) => {
  const comment = (await open(page, "discussion")).getByLabel("Commentaire", { exact: true });
  await comment.focus();
  for (let repeats = 0; repeats < 3; repeats++) await page.keyboard.down("Enter");
  await expect(comment).toHaveValue("\n\n\n");
});
