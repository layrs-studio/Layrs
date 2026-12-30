import { expect, test } from "@playwright/test";

test("renders the sign-in page and refuses a non-HTTPS origin", async ({ page }) => {
  await page.goto("/");

  await expect(page.getByRole("heading", { name: "Retrouvez votre équipe" })).toBeVisible();
  const signIn = page.getByRole("button", { name: "Se connecter", exact: true });
  await expect(signIn).toBeDisabled();
  await page.getByLabel("Identifiant", { exact: true }).fill("alice");
  await page.getByLabel("Mot de passe", { exact: true }).fill("not-sent");
  await signIn.click();

  await expect(page.getByRole("alert")).toContainText("Ouvrez Studio sur l’adresse HTTPS");
  await expect(page.getByLabel("Référence du projet")).toHaveCount(0);
});

test("the sign-in page does not load the pages behind it", async ({ page }) => {
  const loaded: string[] = [];
  page.on("request", (request) => loaded.push(new URL(request.url()).pathname));
  await page.goto("/");
  await expect(page.getByRole("heading", { name: "Retrouvez votre équipe" })).toBeVisible();
  await page.waitForLoadState("networkidle");
  expect(loaded.filter((path) => path.startsWith("/src/pages/")).sort()).toEqual(["/src/pages/LoginPage.tsx", "/src/pages/ProjectsPage.tsx"]);
});

test("applies the stored theme before the first paint", async ({ page }) => {
  await page.addInitScript(() => localStorage.setItem("layrs.appearance.v1", JSON.stringify({ theme: "light" })));
  await page.goto("/");
  await expect(page.locator("html")).toHaveAttribute("data-theme", "light");
});

test("a server that is briefly unavailable is told in words, not by its error code", async ({ page, baseURL }) => {
  // Signing in needs an HTTPS origin: the pages of the local server are shown under one.
  await page.route("https://studio.test/**", async (route) => {
    const path = route.request().url().replace("https://studio.test", "");
    if (path === "/v3/auth/login") return route.fulfill({ json: { principal_id: "principal:alice", access_token: "token" } });
    if (path === "/v3/auth/whoami") return route.fulfill({ json: { principal_id: "principal:alice", display_name: "Alice", kind: "account", instance_administrator: false } });
    if (path.startsWith("/v3/")) return route.fulfill({ status: 503, json: { error: { code: "backend_error" } } });
    return route.fulfill({ response: await route.fetch({ url: `${baseURL}${path}` }) });
  });
  await page.goto("https://studio.test/");
  await page.getByLabel("Identifiant", { exact: true }).fill("alice");
  await page.getByLabel("Mot de passe", { exact: true }).fill("password");
  await page.getByRole("button", { name: "Se connecter", exact: true }).click();
  await expect(page.getByRole("alert")).toContainText("Le serveur est momentanément indisponible");
});
