// E2E: `imagecropper crop --serve` — the web crop UI must behave like the
// native crop app: auto-enter on load, drag selections, Enter saves in
// place (same manifest slot), Space/Backspace navigate with history,
// Escape returns to the album grid.

const { test, expect } = require("@playwright/test");
const fs = require("fs");
const path = require("path");

const PORT_CROP = 8792;
const FIXTURE_DIR = path.join(__dirname, "..", ".fixtures-crop");
const ORIGINALS_DIR = path.join(FIXTURE_DIR, ".imagecropper-originals");

// Filename sort = manifest order for these fixtures.
const SORTED = ["blue", "cyan", "gray", "green", "orange", "purple", "red", "yellow"];

async function openCrop(page) {
  await page.goto(`http://127.0.0.1:${PORT_CROP}/`);
  await page.waitForFunction(() => view === "crop", null, { timeout: 30_000 });
}

const statusText = (page) =>
  page.evaluate(() => document.getElementById("status").textContent);

const centerPixel = (page, x, y) =>
  page.evaluate(
    ([px, py]) =>
      Array.from(
        document.getElementById("c").getContext("2d").getImageData(px, py, 1, 1).data,
      ),
    [Math.round(x), Math.round(y)],
  );

test.describe("crop mode", () => {
  test("auto-enters crop view and loads the first image", async ({ page }) => {
    await openCrop(page);
    await page.waitForFunction(() => crop && crop.state === "ready", null, {
      timeout: 30_000,
    });
    const st = await statusText(page);
    expect(st).toContain(`${SORTED[0]}.png (1/${SORTED.length})`);
    // The fitted image is centered — its middle must be the fixture colour.
    const px = await centerPixel(page, 640, 400);
    // blue fixture ≈ rgb(30,60,220); JPEG re-encode keeps it recognisable.
    expect(px[2]).toBeGreaterThan(140);
    expect(px[0]).toBeLessThan(120);
    expect(px[1]).toBeLessThan(140);
  });

  test("space advances, backspace returns via history", async ({ page }) => {
    await openCrop(page);
    await page.waitForFunction(() => crop && crop.state === "ready", null, {
      timeout: 30_000,
    });
    await page.keyboard.press(" ");
    await page.waitForFunction(
      () => crop && crop.state === "ready" && /cyan\.png \(2\//.test(statusEl.textContent),
      null,
      { timeout: 30_000 },
    );
    await page.keyboard.press("Backspace");
    await page.waitForFunction(
      () => crop && crop.state === "ready" && /blue\.png \(1\//.test(statusEl.textContent),
      null,
      { timeout: 30_000 },
    );
  });

  test("drag selection + Enter saves in place and advances", async ({ page }) => {
    await openCrop(page);
    await page.waitForFunction(() => crop && crop.state === "ready", null, {
      timeout: 30_000,
    });
    // Drag a rectangle inside the fitted image (blue: 180x160 @5x → 900x800 at x=190).
    await page.mouse.move(500, 300);
    await page.mouse.down();
    await page.mouse.move(700, 450, { steps: 5 });
    await page.mouse.up();
    await page.waitForFunction(() => crop && crop.sels.length === 1, null, {
      timeout: 10_000,
    });
    await page.keyboard.press("Enter");
    // The saver rewrites blue.png → blue.jpg *in the same manifest slot*.
    await page.waitForFunction(
      () => items[0] && items[0].name === "blue.jpg",
      null,
      { timeout: 30_000 },
    );
    expect(fs.existsSync(path.join(FIXTURE_DIR, "blue.jpg"))).toBeTruthy();
    expect(fs.existsSync(path.join(ORIGINALS_DIR, "blue.png"))).toBeTruthy();
    // Space-equivalent advance already happened — the next image loads.
    await page.waitForFunction(
      () => crop && crop.state === "ready" && /cyan\.png \(2\//.test(statusEl.textContent),
      null,
      { timeout: 30_000 },
    );
  });

  test("escape with no pending work returns to the album grid", async ({ page }) => {
    await openCrop(page);
    await page.waitForFunction(() => crop && crop.state === "ready", null, {
      timeout: 30_000,
    });
    await page.waitForFunction(() => pendingActions.size === 0, null, {
      timeout: 30_000,
    });
    await page.keyboard.press("Escape");
    await page.waitForFunction(() => view === "album", null, { timeout: 10_000 });
    await expect(page.locator("#top")).toContainText(`${SORTED.length} images`);
  });
});
