// V8 coverage of the documentation site's script, collected only when UI_COVERAGE is set (the
// ui job of CI sets it). It is part `ui` of the coverage ratchet (coverage-floors.toml) and
// what SonarQube Cloud reads. The fixture in fixtures.js adds each test's coverage;
// coverage-setup.js and coverage-teardown.js clear and write the report, coverage/ui.lcov,
// with paths relative to the repository root.
export const uiCoverageEnabled = Boolean(process.env.UI_COVERAGE);

// The report generator clears its output directory, so it gets one of its own and
// coverage-teardown.js copies the report next to the other parts.
export const uiCoverageReport = "coverage/ui/lcov.info";
export const uiCoverageLcov = "coverage/ui.lcov";

/** @type {import("monocart-coverage-reports").CoverageReportOptions} */
export const uiCoverageOptions = {
  name: "mistral_here site tests",
  outputDir: "coverage/ui",
  reports: ["lcovonly"],
  entryFilter: (entry) => /\/assets\/site\.js(\?|$)/.test(entry.url),
  // Served from the built site, kept in the repository under site/assets/.
  sourcePath: () => "site/assets/site.js",
};
