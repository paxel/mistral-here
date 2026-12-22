// The browser tests of the documentation site's script, site/assets/site.js. The site is built
// and served by scripts/build-site.js itself; nothing else has to run.
import { defineConfig, devices } from "@playwright/test";

const PORT = 4173;

export default defineConfig({
  testDir: "./tests/ui",
  // Script coverage for SonarQube Cloud when UI_COVERAGE is set (tests/ui/coverage.js).
  globalSetup: "./tests/ui/coverage-setup.js",
  globalTeardown: "./tests/ui/coverage-teardown.js",
  timeout: 60 * 1000,
  forbidOnly: Boolean(process.env.CI),
  retries: process.env.CI ? 2 : 0,
  workers: 1,
  reporter: process.env.CI ? "github" : "list",
  use: {
    baseURL: `http://127.0.0.1:${String(PORT)}`,
    trace: "on-first-retry",
  },
  projects: [{ name: "chromium", use: { ...devices["Desktop Chrome"] } }],
  webServer: {
    command: `node scripts/build-site.js --serve ${String(PORT)}`,
    url: `http://127.0.0.1:${String(PORT)}/index.html`,
    reuseExistingServer: !process.env.CI,
  },
});
