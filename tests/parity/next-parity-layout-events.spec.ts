// @ts-nocheck
// An event row is one line inside the list, whatever its label's length. Why: #3773.
const { test, expect } = require("@playwright/test");
const { VIEWPORTS, installLayoutRoutes } = require("./lib/layout-fixture.js");

for (const [name, viewport] of Object.entries(VIEWPORTS)) {
  test(`a failed utility job shows by default, on a row no wider than the list (${name})`, async ({ browser }) => {
    const page = await (await browser.newContext({ viewport, timezoneId: "UTC", locale: "en-US" })).newPage();
    await installLayoutRoutes(page, { machineSpecs: true });
    const record = {
      ts: new Date(Date.now() - 60_000).toISOString(), action: "utility.error", category: "machinery", level: "warn", source: "utility",
      handle: "compaction", session_id: "utility-compactor-20270101-0001", machine_id: "a-workstation", machine_uid: "U1",
    };
    // A row names its machine and session only where the list holds more than one.
    const other = { ...record, action: "operator.note", category: "work", source: "operator", session_id: "another-session", machine_id: "b-workstation", machine_uid: "U2" };
    await page.route(/\/flow\/\d{4}-\d{2}-\d{2}(\?|$)/, (route) => route.fulfill({ status: 200, contentType: "application/json", body: JSON.stringify([other, record]) }));
    await page.goto("/index.html");
    if (viewport.width < 600) await page.getByText(/^Events ·/).first().click();
    const row = page.locator(".eventlog__rec--lean", { hasText: "utility error" }).first();
    await expect(row).toBeVisible();
    await expect(row.locator(".eventlog__recsession"), "the long part is there to shorten").toBeVisible();
    const { scroll, client } = await row.evaluate((el) => ({ scroll: el.scrollWidth, client: el.clientWidth }));
    expect(scroll).toBeLessThanOrEqual(client);
  });
}
