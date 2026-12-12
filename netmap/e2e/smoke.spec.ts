import { expect, test, type Page } from "@playwright/test";

// Smoke tests of the Netmap viewer (Task 19). Env: BASE_URL (playwright
// config), TOP_IP (host page; default: rank 1 of /top-talkers), REPLAY (a
// replay dataset name the picker must list), SHOTS (screenshot folder).
const SHOTS = process.env.SHOTS ?? "test-results/screenshots";
// The generated data ends when it was generated: 24 h always holds data,
// while the default range (1 h) may be empty.
const RANGE = "a=24h";

type Watch = { errors: string[] };

/** Console errors, page errors and CSP violations of one page. */
async function watch(page: Page): Promise<Watch> {
  const w: Watch = { errors: [] };
  await page.addInitScript(() => {
    document.addEventListener("securitypolicyviolation", (e) => {
      const msg = `CSP ${e.violatedDirective} blocked ${e.blockedURI || "inline"} (${e.sourceFile}:${e.lineNumber})`;
      ((window as any).__csp ??= []).push(msg);
      console.error(msg);
    });
  });
  page.on("console", (m) => {
    if (m.type() === "error" || /Content.Security.Policy/i.test(m.text())) {
      w.errors.push(`console.${m.type()}: ${m.text()}`);
    }
  });
  page.on("pageerror", (e) => w.errors.push(`pageerror: ${e.message}`));
  page.on("response", (r) => {
    if (r.url().includes("/netmap/api/") && r.status() >= 400) {
      w.errors.push(`HTTP ${r.status()} ${r.url()}`);
    }
  });
  return w;
}

async function noErrors(page: Page, w: Watch) {
  const csp: string[] = await page.evaluate(() => (window as any).__csp ?? []);
  expect(csp, "CSP violations").toEqual([]);
  expect(w.errors, "console errors").toEqual([]);
}

/** A 2D canvas with real drawing: several distinct colours on a sample grid. */
async function expectCanvasDrawn(page: Page) {
  const canvas = page.locator("canvas").first();
  await expect(canvas).toBeVisible();
  await expect
    .poll(
      () =>
        canvas.evaluate((c: HTMLCanvasElement) => {
          const ctx = c.getContext("2d");
          if (!ctx || c.width === 0 || c.height === 0) return 0;
          const { data } = ctx.getImageData(0, 0, c.width, c.height);
          const colours = new Set<number>();
          const step = Math.max(1, Math.floor(data.length / 4 / 20000));
          for (let i = 0; i < data.length / 4; i += step) {
            const o = i * 4;
            if (data[o + 3] > 0) colours.add((data[o] << 16) | (data[o + 1] << 8) | data[o + 2]);
          }
          return colours.size;
        }),
      { message: "canvas has drawn content", timeout: 30_000 },
    )
    .toBeGreaterThan(3);
}

/** An SVG with drawn shapes. */
async function expectSvgDrawn(page: Page, selector: string, min = 3) {
  const svg = page.locator(selector).first();
  await expect(svg).toBeVisible();
  await expect
    .poll(() => svg.evaluate((s) => s.querySelectorAll("path,rect,line,circle,polyline,polygon").length), {
      message: `${selector} has shapes`,
      timeout: 30_000,
    })
    .toBeGreaterThanOrEqual(min);
}

async function topIp(page: Page): Promise<string> {
  if (process.env.TOP_IP) return process.env.TOP_IP;
  const r = await page.request.get("/netmap/api/top-talkers?limit=1&from=-24h");
  expect(r.ok()).toBeTruthy();
  return (await r.json())[0].ip;
}

/** Lets pending fetches and the layout worker finish before a screenshot. */
async function settle(page: Page) {
  await page.waitForLoadState("networkidle");
  await expect(page.getByText("Calcul de la disposition")).toHaveCount(0, { timeout: 30_000 });
  await page.waitForTimeout(1_500);
}

/** Light then dark screenshots; the switch must set data-theme="dark". */
async function themeAndShots(page: Page, name: string) {
  const html = page.locator("html");
  await settle(page);
  await expect(html).not.toHaveAttribute("data-theme", "dark");
  await page.screenshot({ path: `${SHOTS}/${name}-light.png`, fullPage: true });
  await page.getByRole("switch", { name: "Thème sombre" }).click();
  await expect(html).toHaveAttribute("data-theme", "dark");
  // Let the canvas re-read its colour tokens.
  await settle(page);
  await page.screenshot({ path: `${SHOTS}/${name}-dark.png`, fullPage: true });
}

const pages: { name: string; path: (ip: string) => string; title: (ip: string) => string; drawn: (p: Page) => Promise<void> }[] = [
  { name: "graphe", path: () => "/netmap/graphe", title: () => "Graphe", drawn: expectCanvasDrawn },
  { name: "reseaux", path: () => "/netmap/reseaux", title: () => "Réseaux", drawn: expectCanvasDrawn },
  { name: "chemins", path: () => "/netmap/chemins", title: () => "Chemins de flux", drawn: (p) => expectSvgDrawn(p, "svg.sk") },
  { name: "ports", path: () => "/netmap/ports", title: () => "Ports et protocoles", drawn: (p) => expectSvgDrawn(p, "main svg") },
  {
    name: "hote",
    path: (ip) => `/netmap/hotes/${encodeURIComponent(ip)}`,
    title: (ip) => ip,
    drawn: (p) => expectSvgDrawn(p, "main svg"),
  },
];

for (const pg of pages) {
  test(`${pg.name}: loads, draws, French title, dark theme, no console or CSP error`, async ({ page }) => {
    const w = await watch(page);
    const ip = await topIp(page);
    await page.goto(`${pg.path(ip)}?${RANGE}`);
    await expect(page.locator("h1").first()).toHaveText(pg.title(ip));
    await expect(page).toHaveTitle(/Carte réseau/);
    await pg.drawn(page);
    await themeAndShots(page, pg.name);
    await noErrors(page, w);
  });
}

test("reseaux drill-down into a named network draws its hosts", async ({ page }) => {
  const w = await watch(page);
  await page.goto(`/netmap/reseaux?${RANGE}&g=Postes`);
  await expect(page.locator("h1").first()).toHaveText("Réseaux");
  await expectCanvasDrawn(page);
  await settle(page);
  await page.screenshot({ path: `${SHOTS}/reseaux-postes-light.png`, fullPage: true });
  await noErrors(page, w);
});

test("dataset picker lists the datasets", async ({ page }) => {
  const w = await watch(page);
  await page.goto(`/netmap/graphe?${RANGE}`);
  await page.getByRole("button", { name: /Jeu de données/ }).click();
  const list = page.getByRole("listbox", { name: "Jeux de données" });
  await expect(list).toBeVisible();
  await expect(list.getByRole("option", { name: /Direct/ })).toBeVisible();
  if (process.env.REPLAY) {
    await expect(list.getByRole("option", { name: new RegExp(process.env.REPLAY) })).toBeVisible();
  }
  await page.screenshot({ path: `${SHOTS}/datasets-light.png` });
  await noErrors(page, w);
});

test("URL state round-trips on reload", async ({ page }) => {
  const w = await watch(page);
  const want = { a: "7d", proto: "TCP", n: "10" };
  await page.goto(`/netmap/chemins?${new URLSearchParams(want)}`);
  await expect(page.locator("h1").first()).toHaveText("Chemins de flux");
  await expectSvgDrawn(page, "svg.sk");
  await page.reload();
  await expect(page.locator("h1").first()).toHaveText("Chemins de flux");
  await expectSvgDrawn(page, "svg.sk");
  const got = Object.fromEntries(new URL(page.url()).searchParams);
  expect(got).toEqual(want);
  await noErrors(page, w);
});

test("host CSV download link answers text/csv", async ({ page }) => {
  const w = await watch(page);
  const ip = await topIp(page);
  await page.goto(`/netmap/hotes/${encodeURIComponent(ip)}?${RANGE}`);
  const link = page.locator("a.flows-tools__csv");
  await expect(link).toBeVisible();
  const href = await link.getAttribute("href");
  expect(href).toContain("format=csv");
  const r = await page.request.get(new URL(href!, page.url()).toString());
  expect(r.status()).toBe(200);
  expect(r.headers()["content-type"]).toContain("text/csv");
  expect((await r.body()).length).toBeGreaterThan(100);
  // A click checks the session (/health) first, then lets the download go.
  const [download] = await Promise.all([page.waitForEvent("download"), link.click()]);
  expect(download.suggestedFilename()).toMatch(/\.csv$/);
  await noErrors(page, w);
});

test("ingestion chip and dataset import time", async ({ page }) => {
  const w = await watch(page);
  await page.goto(`/netmap/graphe?${RANGE}`);
  // The test data was read in full before the tests started.
  await expect(page.locator(".health-chip")).toHaveText("À jour");
  if (process.env.REPLAY) {
    await page.getByRole("button", { name: /Jeu de données/ }).click();
    const row = page.getByRole("option", { name: new RegExp(process.env.REPLAY) });
    await expect(row).toContainText(/Dernier import : \d{2}\/\d{2}\/\d{4} \d{2}:\d{2}/);
  }
  await noErrors(page, w);
});

// Baseline alerts (Alertes, Paramètres). The CI job appends a behaviour
// change (evegen --behaviour-change-after 0) to the live data once learning
// is complete, so the API holds open alerts by then.
async function firstAlert(page: Page): Promise<{ id: number; host: string }> {
  const r = await page.request.get("/netmap/api/alerts?status=nouvelle,vue&limit=1");
  expect(r.ok()).toBeTruthy();
  const items = (await r.json()).items;
  expect(items.length, "open alerts seeded by the job").toBeGreaterThan(0);
  return items[0];
}

test("alertes: list, nav badge, row opens the panel", async ({ page }) => {
  const w = await watch(page);
  await firstAlert(page);
  await page.goto("/netmap/alertes?a=7d");
  await expect(page.locator("h1").first()).toHaveText("Alertes");
  await expect(page).toHaveTitle(/Carte réseau/);
  const rows = page.locator(".tbl-wrap--alerts [data-open]");
  await expect(rows.first()).toBeVisible();
  // The nav badge counts the new alerts.
  await expect(page.getByRole("img", { name: /nouvelles? alertes?/ })).toBeVisible();
  await settle(page);
  await page.screenshot({ path: `${SHOTS}/alertes-light.png`, fullPage: true });
  const id = await rows.first().getAttribute("data-open");
  await rows.first().click();
  await expect(page).toHaveURL(new RegExp(`/netmap/alertes/${id}\\b`));
  const panel = page.getByRole("complementary", { name: "Détail de l'alerte" });
  await expect(panel).toBeVisible();
  await expect(panel.locator("h2")).not.toBeEmpty();
  // Escape closes it and goes back to the list URL.
  await panel.press("Escape");
  await expect(panel).toHaveCount(0);
  await expect(page).toHaveURL(/\/netmap\/alertes\?/);
  await noErrors(page, w);
});

test("alertes/<id>: a deep link opens the alert's panel", async ({ page }) => {
  const w = await watch(page);
  const alert = await firstAlert(page);
  await page.goto(`/netmap/alertes/${alert.id}?a=7d`);
  await expect(page.locator("h1").first()).toHaveText("Alertes");
  const panel = page.getByRole("complementary", { name: "Détail de l'alerte" });
  await expect(panel).toBeVisible();
  await expect(panel.locator("h2")).not.toBeEmpty();
  await expect(panel).toContainText(alert.host);
  await expect(panel.getByRole("button", { name: "Fermer" })).toBeVisible();
  await settle(page);
  await page.screenshot({ path: `${SHOTS}/alerte-panel-light.png`, fullPage: true });
  await noErrors(page, w);
});

test("parametres: save a value, then reset to the defaults (confirmed)", async ({ page }) => {
  const w = await watch(page);
  const settings = async () => (await (await page.request.get("/netmap/api/settings")).json()).values;
  expect((await settings()).spike_factor).toBe(3);
  await page.goto("/netmap/parametres");
  await expect(page.locator("h1").first()).toHaveText("Paramètres");
  const form = page.getByRole("form", { name: "Paramètres de la détection" });
  const save = form.getByRole("button", { name: "Enregistrer" });
  await expect(save).toBeDisabled();

  const field = form.getByLabel("Sensibilité des pics (facteur)");
  await field.fill("4,5");
  await expect(save).toBeEnabled();
  const [put] = await Promise.all([
    page.waitForResponse((r) => r.url().endsWith("/netmap/api/settings") && r.request().method() === "PUT"),
    save.click(),
  ]);
  expect(put.status()).toBe(200);
  expect(put.request().headers()["content-type"]).toContain("application/json");
  await expect(form.getByRole("status")).toHaveText(/Paramètres enregistrés/);
  expect((await settings()).spike_factor).toBe(4.5);
  await page.screenshot({ path: `${SHOTS}/parametres-saved-light.png`, fullPage: true });

  await form.getByRole("button", { name: "Rétablir les valeurs par défaut" }).click();
  const confirm = page.getByRole("alertdialog", { name: "Confirmer le retour aux valeurs par défaut" });
  await expect(confirm).toBeVisible();
  await expect(confirm.getByRole("button", { name: "Confirmer" })).toBeFocused();
  const [del] = await Promise.all([
    page.waitForResponse((r) => r.url().endsWith("/netmap/api/settings") && r.request().method() === "DELETE"),
    confirm.getByRole("button", { name: "Confirmer" }).click(),
  ]);
  expect(del.status()).toBe(200);
  await expect(confirm).toHaveCount(0);
  await expect(form.getByRole("status")).toHaveText("Valeurs par défaut rétablies.");
  await expect(field).toHaveValue("3");
  expect((await settings()).spike_factor).toBe(3);
  await noErrors(page, w);
});
