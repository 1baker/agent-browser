const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const test = require("node:test");
const vm = require("node:vm");

const script = fs.readFileSync(path.join(__dirname, "../src/dom.js"), "utf8");

const legacyEmailPatterns = require("./legacy-config.json").rules
    .filter(rule => rule.replacement === "[email]")
    .flatMap(rule => rule.patterns.map(pattern => [rule.replacement, pattern, false]));

function fixture(opaqueTag, parts = ["fixture@example.test and ACS"]) {
    const style = { visibility: "visible", content: "none" };
    const paragraph = {
        nodeType: 1,
        localName: "p",
        getClientRects: () => [1],
        closest: () => null,
    };
    const original = parts.join("");
    const nodes = parts.map(data => ({
        nodeType: 3,
        data,
        parentElement: { ...paragraph, localName: "span" },
    }));
    const rendered = () => nodes.map(node => node.data).join("");
    const document = {
        nodeType: 9,
        body: { get innerText() { return rendered(); } },
        defaultView: { getComputedStyle: () => style },
        createTreeWalker() {
            const tree = [paragraph, ...nodes.flatMap(node => [node.parentElement, node])];
            if (opaqueTag) tree.push({ ...paragraph, localName: opaqueTag, ownerDocument: document });
            return { nextNode: () => tree.shift() };
        },
    };
    paragraph.ownerDocument = document;
    for (const node of nodes) node.parentElement.ownerDocument = document;
    let timer;
    const context = vm.createContext({
        document,
        Node: { TEXT_NODE: 3 },
        NodeFilter: { SHOW_ELEMENT: 1, SHOW_TEXT: 4 },
        setTimeout: callback => { timer = callback; },
    });
    const patterns = legacyEmailPatterns;
    const report = vm.runInContext(`${script.trim()}(${JSON.stringify(patterns)}, "restoreFixture")`, context);
    return { report, text: nodes[0], rendered, original, restore: () => timer?.() };
}

test("redacts the same node observed by capture and restores it afterwards", () => {
    const { report, text, original, restore } = fixture();
    assert.equal(report.ok, true);
    assert.equal(text.data, "[email] and ACS");
    assert.equal(report.expected.join(","), "[email]");
    assert.equal(report.originals.join(","), original.split(" ")[0]);
    assert.match(report.text, /\[email\] and ACS/);
    assert.doesNotMatch(report.text, /fixture@example\.test/);
    restore();
    assert.equal(text.data, original);
    text.data = "[email] and ACS";
    restore();
    assert.equal(text.data, "[email] and ACS");
});

test("refuses opaque content before modifying any text", () => {
    const { report, text, original } = fixture("canvas");
    assert.equal(report.ok, false);
    assert.equal(text.data, original);
});


test("refuses an inaccessible frame", () => {
    const { report, text, original } = fixture("iframe");
    assert.equal(report.ok, false);
    assert.equal(text.data, original);
});

// Approved disposition (PM, #2057): a split value is blocked, not redacted.
// The original red version of this test is preserved in c3d4d81e.
test("refuses a rendered email split across adjacent elements", () => {
    const { report, rendered, original } = fixture(undefined, ["split@", "example.org"]);
    assert.deepEqual(Object.keys(report), ["ok"], "LEAK: split email reached the DOM observation");
    assert.equal(report.ok, false);
    assert.equal(rendered(), original, "page left unchanged after refusal");
});

test("rolls back node edits when a split email remains after redaction", () => {
    const parts = ["whole@example.org and ", "split@", "example.org"];
    const { report, rendered, original } = fixture(undefined, parts);
    assert.deepEqual(Object.keys(report), ["ok"], "LEAK: split email reached the DOM observation");
    assert.equal(report.ok, false);
    assert.equal(rendered(), original, "per-node redaction rolled back");
});

const { evaluate, fixtures } = require("./dom-fixture.cjs");
const rules = require("./legacy-config.json").rules.flatMap(({ replacement, patterns = [], domains = [] }) => [
    ...patterns.map(pattern => [replacement, pattern, false]),
    ...domains.map(domain => [
        replacement,
        "(^|[^a-z0-9.-])" + domain.replaceAll(".", "\\.") + "(?![a-z0-9.-])",
        true,
    ]),
]);
const expression = `${script.trim()}(${JSON.stringify(rules)}, "restoreFixture")`;

for (const fixture of fixtures) {
    test(`DOM fixture: ${fixture.id}`, t => {
        const { report, rendered, restore } = evaluate(fixture, expression);
        if (fixture.dom === "blocked") {
            assert.deepEqual(Object.keys(report), ["ok"]);
            assert.equal(report.ok, false);
            if (fixture.parts) {
                const original = fixture.parts.join(fixture.separator ?? "");
                assert.equal(rendered(), original, "rollback restores the page");
            }
        } else {
            assert.equal(report.ok, true);
            if (fixture.dom === "clean") {
                assert.equal(rendered(), fixture.text.repeat(fixture.repeat ?? 1));
                assert.equal(report.expected.length, 0);
            } else {
                const reconstructed = report.text.replace(/\s+/g, "");
                assert.ok(!reconstructed.includes(fixture.text.replace(/\s+/g, "")), "LEAK in DOM observation");
                if (fixture.dom === "redacted") assert.ok(report.text.includes(fixture.replacement));
            }
        }
        restore();
        t.diagnostic(`|${fixture.id}| ${fixture.dom} |`);
    });
}
