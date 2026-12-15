const assert = require("node:assert/strict");
const { readFileSync } = require("node:fs");
const { createRequire } = require("node:module");
const { resolve } = require("node:path");

const dashboard = resolve(__dirname, "../packages/dashboard");
const requireFromDashboard = createRequire(resolve(dashboard, "package.json"));
const ts = requireFromDashboard("typescript");
const React = requireFromDashboard("react");
const { renderToStaticMarkup } = requireFromDashboard("react-dom/server");
const source = readFileSync(resolve(dashboard, "src/app/sanitizer/sanitizer-tables.tsx"), "utf8");
const { outputText } = ts.transpileModule(source, {
  compilerOptions: { module: ts.ModuleKind.CommonJS, jsx: ts.JsxEmit.ReactJSX },
});
const compiled = { exports: {} };
new Function("module", "exports", "require", outputText)(compiled, compiled.exports, requireFromDashboard);
const { ConfiguredRulesTable, SanitizerTables } = compiled.exports;

const markup = renderToStaticMarkup(React.createElement(SanitizerTables, {
  stats: {
    since_unix_ms: 0,
    rules: [
      { index: 0, placeholder: "[email]", pattern_count: 1, scope: "all sites", source: "baseline" },
      { index: 1, placeholder: "[email]", pattern_count: 2, scope: "1 domains", source: "operator" },
    ],
    counts: [3, 7],
    unattributed: 0,
    refusals: [],
    suggestions: [{
      id: "synthetic-id", site: "archive-fixture.example", kind: "person", count: 2,
      last_ts: 1, value: "Editorial Fixture",
    }],
  },
}));
assert.match(markup, />Source<\/th>/);
assert.match(markup, />baseline<\/td><td[^>]*>3<\/td>/);
assert.match(markup, />operator<\/td><td[^>]*>7<\/td>/);
assert.match(markup, />Suggested rules<\/h2>/);
assert.match(markup, />archive-fixture\.example<\/th><td[^>]*>person<\/td><td[^>]*>2<\/td>/);
assert.doesNotMatch(markup, /Editorial Fixture/);

const configuredMarkup = renderToStaticMarkup(React.createElement(ConfiguredRulesTable, {
  rules: [
    {
      id: "21a245b573ef", placeholder: "[publication site]", pattern_count: 2,
      domain_count: 1, enabled: false, patterns: ["synthetic-rule-term"],
      domains: ["configured-rule.example"],
    },
    { id: "1020304050fa", placeholder: "[publication site]", pattern_count: 1, domain_count: 0, enabled: true },
  ],
  actions: (rule) => rule.enabled ? "Disable" : "Enable",
}));
assert.match(configuredMarkup, /21a245b573ef.*\[publication site\].*>2<.*>1<.*Disabled.*Enable/);
assert.match(configuredMarkup, /1020304050fa.*0 \(global\).*Enabled.*Disable/);
assert.doesNotMatch(configuredMarkup, /synthetic-rule-term|configured-rule\.example/);
