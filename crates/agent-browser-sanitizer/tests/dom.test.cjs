const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const test = require("node:test");
const vm = require("node:vm");
const { domRealm, evaluate, fixtures } = require("./dom-fixture.cjs");

const script = fs.readFileSync(path.join(__dirname, "../src/dom.js"), "utf8");

const legacyEmailPatterns = require("./legacy-config.json").rules
    .filter(rule => rule.replacement === "[email]")
    .flatMap(rule => rule.patterns.map(pattern => [rule.replacement, pattern, false]));

function fixture(parts = ["fixture@example.test and ACS"], configure = () => {}, detect = false, viewportOnly = false, patterns = legacyEmailPatterns) {
    const style = { visibility: "visible", content: "none", getPropertyValue: () => "" };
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
        isConnected: true,
        parentElement: { ...paragraph, localName: "span" },
    }));
    const rendered = () => nodes.map(node => node.data).join("");
    const document = {
        nodeType: 9,
        body: { get innerText() { return rendered(); } },
        defaultView: { getComputedStyle: () => style },
        createTreeWalker() {
            const tree = [paragraph, ...nodes.flatMap(node => [node.parentElement, node])];
            return { nextNode: () => tree.shift() };
        },
    };
    const realm = domRealm();
    realm.back(document);
    realm.back(Object.assign(paragraph, { ownerDocument: document }));
    for (const node of nodes) realm.back(Object.assign(node.parentElement, { ownerDocument: document }));
    let timer;
    const context = vm.createContext({
        document,
        location: { href: "https://archive-fixture.example/page" },
        ...realm,
        getComputedStyle: document.defaultView.getComputedStyle,
        NodeFilter: { SHOW_ELEMENT: 1, SHOW_TEXT: 4 },
        setTimeout: callback => { timer = callback; },
        clearTimeout: () => {},
    });
    configure({ document, nodes, context, back: realm.back });
    const report = vm.runInContext(`${script.trim()}(${JSON.stringify(patterns)}, "restoreFixture", "(?!)", "(?!)", ${detect}, ${viewportOnly})`, context);
    return { report, text: nodes[0], rendered, original, context, restore: () => timer?.() };
}

test("masks an approved literal in DOM capture", () => {
    const approved = [["[person]", "(?i)Example Person", false, "text", true]];
    const { report, rendered } = fixture(["EXAMPLE PERSON at example.test"], () => {}, false, false, approved);
    assert.equal(report.ok, true);
    assert.equal(rendered(), "[person] at example.test");
});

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

test("reports one payload-free detail when a text undo throws", () => {
    const original = "private-text@example.test";
    const attribute = "fixture-private-attribute";
    const url = "https://fixture-private-url.example/path";
    const page = fixture([`${original} at [publication site]`], ({ context, nodes }) => {
        context.location.href = url;
        const target = nodes[0].parentElement;
        target.localName = "fixture-private-custom-tag";
        target.getAttribute = name => name === "title" ? attribute : null;
    });
    assert.equal(page.report.ok, true);
    const masked = page.text.data;
    Object.defineProperty(page.text, "data", {
        get: () => masked,
        set: () => { throw new TypeError([original, attribute, url].join(" ")); },
    });
    const outcome = JSON.stringify(page.context.restoreFixture.outcome());
    assert.deepEqual(JSON.parse(outcome), {
        reason: "undo:failed",
        undo: false,
        scopeDetail: {
            rescannable: true, textOwnershipLoss: false, styleOwnershipLoss: false,
            replacementScopeClean: false, failedChecks: [], scopeFailure: "not_run", scopeUnderRewrittenStyle: 0,
            retry: false, textResetToOriginal: 0, parentStyleRewritten: 0,
            supersededChecks: 0, duplicateStyleRegistrations: 0,
        },
        undoDetails: [{ kind: "text", error: "TypeError", connected: true, tag: "other", ordinal: 0 }],
        truncated: 0,
    });
    for (const payload of [original, attribute, url, "fixture-private-custom-tag"]) {
        assert.equal(outcome.includes(payload), false);
    }
});

test("bounds undo details while attempting every undo in reverse order", () => {
    let nodes;
    const page = fixture(Array.from({ length: 19 }, (_, index) => ` p${index}@example.test`),
        fixture => { nodes = fixture.nodes; });
    assert.equal(page.report.ok, true);
    const attempted = [];
    nodes.forEach((node, ordinal) => {
        const masked = node.data;
        Object.defineProperty(node, "data", {
            get: () => masked,
            set: () => {
                attempted.push(ordinal);
                throw new TypeError("private fixture");
            },
        });
    });
    const outcome = page.context.restoreFixture.outcome();
    const reverseOrdinals = Array.from({ length: 19 }, (_, index) => 18 - index);
    assert.equal(outcome.reason, "undo:failed");
    assert.equal(outcome.undo, false);
    assert.deepEqual(attempted, reverseOrdinals);
    assert.deepEqual(Array.from(outcome.undoDetails, detail => detail.ordinal), reverseOrdinals.slice(0, 16));
    assert.equal(outcome.truncated, 3);
});

test("bounds failed check names in the restore scope detail", () => {
    let nodes;
    const page = fixture(Array.from({ length: 19 }, (_, index) => `p${index}@example.test`),
        fixture => { nodes = fixture.nodes; });
    assert.equal(page.report.ok, true);
    nodes.forEach(node => { node.data = "Page-owned fixture text"; });
    const { scopeDetail } = page.context.restoreFixture.outcome();
    assert.deepEqual(Array.from(scopeDetail.failedChecks), Array(16).fill("text_check_failed"));
});

test("only a clean replacement parent qualifies disconnected undo for capture", () => {
    for (const replacement of ["Fresh synthetic text", "fixture@example.test"]) {
        let replaceParent;
        const page = fixture(["fixture@example.test"], ({ document, nodes, back }) => {
            replaceParent = () => {
                const detached = nodes[0];
                detached.isConnected = false;
                detached.parentElement.isConnected = false;
                const parent = back({ ...detached.parentElement, isConnected: true });
                nodes[0] = { ...detached, data: replacement, isConnected: true, parentElement: parent };
                Object.defineProperty(detached, "data", { value: "[email]", writable: false });
                assert.equal(detached.data, "[email]");
            };
        });
        assert.equal(page.report.ok, true);
        replaceParent();
        const { undoDetails, truncated, scopeDetail, ...outcome } = page.context.restoreFixture.outcome();
        assert.equal(undoDetails[0].connected, false);
        assert.equal(truncated, 0);
        assert.equal(scopeDetail.scopeFailure, replacement === "Fresh synthetic text" ? "none" : "body_text");
        assert.deepEqual(outcome, {
            reason: "undo:disconnected",
            undo: false,
            scopeVerified: replacement === "Fresh synthetic text",
            retry: false,
        });
        assert.equal(page.rendered(), replacement);
    }
});

test("preserves a clean page rewrite but refuses when another restore write fails", () => {
    for (const hardFailure of [false, true]) {
        let rewrite;
        const page = fixture(["fixture@example.test", " other@example.test"], ({ nodes }) => {
            rewrite = () => {
                nodes[0].data = "Page-owned text";
                if (hardFailure) {
                    Object.defineProperty(nodes[1], "data", { value: " [email]", writable: false });
                }
            };
        });
        assert.equal(page.report.ok, true);
        rewrite();
        const { undoDetails, truncated, scopeDetail, ...outcome } = page.context.restoreFixture.outcome();
        assert.equal(undoDetails.length, hardFailure ? 2 : 1);
        assert.equal(truncated, 0);
        assert.equal(scopeDetail.textOwnershipLoss, true);
        assert.deepEqual(outcome, hardFailure
            ? { reason: "undo:failed", undo: false }
            : { reason: "undo:page_rewrote", undo: false, scopeVerified: true, retry: false });
        assert.equal(page.text.data, "Page-owned text");
        assert.equal(page.rendered(), hardFailure ? "Page-owned text [email]" : "Page-owned text other@example.test");
    }
});

test("a replacement cannot qualify when the connected scope contains an original", () => {
    let rewrite;
    const page = fixture(["fixture@example.test", "Initially clean"], ({ nodes }) => {
        rewrite = () => {
            nodes[0].data = "Page-owned text";
            nodes[1].data = "fixture@example.test";
        };
    });
    assert.equal(page.report.ok, true);
    rewrite();
    const { undoDetails, truncated, scopeDetail, ...outcome } = page.context.restoreFixture.outcome();
    assert.equal(undoDetails[0].error, "undo:page_rewrote");
    assert.equal(truncated, 0);
    assert.equal(scopeDetail.scopeFailure, "body_text");
    assert.deepEqual(outcome, {
        reason: "undo:page_rewrote", undo: false, scopeVerified: false, retry: false,
    });
});

test("reports a redacted text reset after the report as integrity drift with successful undo", () => {
    const { report, context, text, original } = fixture();
    assert.equal(report.ok, true);
    text.data = original;
    assert.deepEqual(JSON.parse(JSON.stringify(context.restoreFixture.outcome())), {
        reason: "integrity:text_check_failed",
        undo: true,
        retry: false,
        scopeDetail: {
            rescannable: false, textOwnershipLoss: false, styleOwnershipLoss: false,
            replacementScopeClean: false, failedChecks: ["text_check_failed"], scopeFailure: "not_run", scopeUnderRewrittenStyle: 0,
            retry: false, textResetToOriginal: 1, parentStyleRewritten: 0,
            supersededChecks: 0, duplicateStyleRegistrations: 0,
        },
    });
    assert.equal(text.data, original);
});

test("offers a fresh capture when four styled divs are rewritten and their text resets", () => {
    const parts = Array.from({ length: 4 }, (_, index) => `fixture${index}@example.test`);
    const expression = `${script.trim()}(${JSON.stringify(legacyEmailPatterns)}, "restoreFixture", "(?!)", "(?!)", false, false)`;
    const page = evaluate({ tag: "div", parts, separator: " " }, expression, ({ document }) => {
        const nodes = document.nodes.filter(node => node.nodeType === 3);
        nodes.forEach((node, index) => {
            assert.equal(node.data, "[email]");
            const parent = node.parentElement;
            assert.equal(parent.style.getPropertyValue("background-image"), "none");
            parent.style.setProperty("color", "red", "");
            node.data = parts[index];
        });
    }, ({ document }) => {
        for (const node of document.nodes.filter(node => node.nodeType === 1)) {
            node.localName = "div";
            node.backgroundImage = 'url("fixture.png")';
        }
    });
    assert.equal(page.report.ok, true);
    const outcome = page.context.restoreFixture.outcome();
    assert.equal(outcome.reason, "undo:page_rewrote");
    assert.equal(outcome.undo, false);
    assert.equal(outcome.scopeVerified, false);
    assert.deepEqual(Array.from(outcome.undoDetails, ({ kind, error, connected, tag }) =>
        [kind, error, connected, tag]), Array(4).fill(["style", "undo:page_rewrote", true, "div"]));
    assert.deepEqual(Array.from(outcome.scopeDetail.failedChecks), Array(4).fill("text_check_failed"));
    assert.equal(outcome.retry, true);
    assert.deepEqual(JSON.parse(JSON.stringify(outcome.scopeDetail)), {
        rescannable: false, textOwnershipLoss: false, styleOwnershipLoss: true,
        replacementScopeClean: false, failedChecks: Array(4).fill("text_check_failed"),
        scopeFailure: "not_run", scopeUnderRewrittenStyle: 0, retry: true, textResetToOriginal: 4, parentStyleRewritten: 4,
        supersededChecks: 0, duplicateStyleRegistrations: 0,
    });
});

test("distinguishes rule-check ownership from the latest detector undo on the same node", () => {
    const original = "fixture@example.test and Sample Person";
    const page = fixture([original], () => {}, true);
    assert.equal(page.report.ok, true);
    const restore = page.context.restoreFixture;
    assert.equal(restore.applyDetector(["[email] and [person]"]).rendered, "[email] and [person]");
    assert.equal(restore.checkDetector(), true);
    const outcome = restore.outcome(["Sample Person"]);
    assert.deepEqual({ ...outcome }, { reason: "ok", undo: true });
    assert.equal(page.rendered(), original);
});

test("restores four overlapping text edits and both style registrations in reverse", () => {
    const parts = Array.from({ length: 4 }, (_, index) => `owner${index}@example.test and Sample Person`);
    const replacements = parts.map(() => "[email] and [person]");
    const expression = `${script.trim()}(${JSON.stringify(legacyEmailPatterns)}, "restoreFixture", "(?!)", "(?!)", true, false)`;
    const page = evaluate({
        parts,
        elements: Array.from({ length: 4 }, () => ({ localName: "div", isConnected: true })),
    }, expression, undefined, ({ document, elements }) => {
        // Visit each standalone style target twice, with a different computed
        // image property each time. Both visits use the real suppression path.
        const styleTargets = new Set(elements.slice(1));
        const walk = document.createTreeWalker;
        document.createTreeWalker = root => {
            const walker = walk(root);
            let repeat;
            return {
                nextNode() {
                    if (repeat) {
                        const node = repeat;
                        repeat = undefined;
                        node.backgroundImage = "none";
                        node.maskImage = 'url("fixture-mask.png")';
                        return node;
                    }
                    const node = walker.nextNode();
                    if (styleTargets.has(node)) {
                        repeat = node;
                        node.backgroundImage = 'url("fixture-background.png")';
                        node.maskImage = "none";
                    }
                    return node;
                },
            };
        };
        const computed = document.defaultView.getComputedStyle;
        document.defaultView.getComputedStyle = (node, pseudo) => {
            const style = computed(node, pseudo);
            if (!styleTargets.has(node) || pseudo) return style;
            return {
                ...style,
                getPropertyValue: name => name === "mask-image"
                    ? node.style.getPropertyValue(name) || node.maskImage
                    : style.getPropertyValue(name),
            };
        };
    });
    assert.equal(page.report.ok, true);
    const restore = page.context.restoreFixture;
    assert.equal(restore.applyDetector(replacements).rendered, replacements.join(""));
    assert.equal(restore.checkDetector("post_capture"), true);
    const firstText = page.document.nodes[1];
    firstText.data = "Unscanned fixture text";
    assert.equal(restore.checkDetector("post_capture"), "post_apply_edit_mismatch");
    firstText.data = replacements[0];
    const outcome = JSON.parse(JSON.stringify(restore.outcome(["Sample Person"])));
    assert.deepEqual(outcome, { reason: "ok", undo: true });
    assert.equal(page.rendered(), parts.join(""));
    assert.ok(page.elements.slice(1).every(node => node.getAttribute("style") === null));
});

for (const [scenario, scopeFailure] of [
    ["clean", "none"],
    ["original in a control", "input"],
    ["latest edit rewritten", "not_run"],
    ["latest edit disconnected", "not_run"],
]) {
    test(`checks replacement scope after four overlapping edits and style rewrites: ${scenario}`, () => {
        const parts = Array.from({ length: 4 }, (_, index) => `owner${index}@example.test and Sample Person`);
        const replacements = parts.map(() => "[email] and [person]");
        const expression = `${script.trim()}(${JSON.stringify(legacyEmailPatterns)}, "restoreFixture", "(?!)", "(?!)", true, false)`;
        const page = evaluate({
            parts,
            elements: [
                ...Array.from({ length: 4 }, () => ({
                    localName: "div", isConnected: true, backgroundImage: 'url("fixture.png")',
                })),
                { localName: "input", isConnected: true },
            ],
        }, expression);
        assert.equal(page.report.ok, true);
        const restore = page.context.restoreFixture;
        assert.equal(restore.applyDetector(replacements).rendered, replacements.join(""));
        const styles = page.elements.slice(1, 5);
        for (const div of styles) {
            assert.equal(div.style.getPropertyValue("background-image"), "none");
            const declarations = JSON.parse(div.getAttribute("style"));
            declarations.push(["color", ["red", ""]]);
            div.setAttribute("style", JSON.stringify(declarations));
        }
        const firstText = page.document.nodes[1];
        if (scenario === "original in a control") page.elements[5].placeholder = "Sample Person";
        if (scenario === "latest edit rewritten") firstText.data = "Page-owned text";
        if (scenario === "latest edit disconnected") firstText.isConnected = false;
        assert.equal(restore.checkDetector("post_capture"), {
            "latest edit rewritten": "post_apply_edit_mismatch",
            "latest edit disconnected": "post_apply_node_disconnected",
        }[scenario] ?? true);
        const outcome = restore.outcome(["Sample Person"]);
        assert.equal(outcome.reason, scenario === "latest edit disconnected"
            ? "undo:disconnected" : "undo:page_rewrote");
        assert.equal(outcome.undo, false);
        assert.equal(outcome.scopeVerified, scopeFailure === "none");
        assert.equal(outcome.scopeDetail.scopeFailure, scopeFailure);
        assert.equal(outcome.scopeDetail.styleOwnershipLoss, true);
        assert.equal(outcome.scopeDetail.duplicateStyleRegistrations, 0);
        assert.equal(outcome.scopeDetail.textOwnershipLoss, scopeFailure === "not_run");
        assert.deepEqual(Array.from(outcome.scopeDetail.failedChecks),
            scopeFailure === "not_run" ? ["text_check_failed"] : []);
        assert.equal(outcome.undoDetails.filter(detail =>
            detail.kind === "style" && detail.error === "undo:page_rewrote" && detail.connected).length, 4);
        assert.ok(styles.every(div => div.style.getPropertyValue("color") === "red"));
        const expectedFirst = {
            "latest edit rewritten": "Page-owned text",
            "latest edit disconnected": replacements[0],
        }[scenario] ?? parts[0];
        assert.equal(page.rendered(), [expectedFirst, ...parts.slice(1)].join(""));
    });
}

test("qualifies a reset text leaf and reuses an opaque overlay on the fresh capture", () => {
    const original = "fixture@example.test";
    const patterns = JSON.stringify(legacyEmailPatterns);
    const expression = maskResetText =>
        `${script.trim()}(${patterns}, "restoreFixture", "(?!)", "(?!)", false, false, ${maskResetText})`;
    const parts = { tag: "strong", parts: [original, "Keep this visible"] };
    const first = evaluate(parts, expression(false));
    first.document.nodes[1].data = original;
    assert.deepEqual(JSON.parse(JSON.stringify(first.context.restoreFixture.outcome())), {
        reason: "integrity:text_check_failed",
        undo: true,
        retry: true,
        scopeDetail: {
            rescannable: false, textOwnershipLoss: false, styleOwnershipLoss: false,
            replacementScopeClean: false, failedChecks: ["text_check_failed"], scopeFailure: "not_run", scopeUnderRewrittenStyle: 0,
            retry: true, textResetToOriginal: 1, parentStyleRewritten: 0,
            supersededChecks: 0, duplicateStyleRegistrations: 0,
        },
    });
    assert.equal(first.context.restoreFixture, undefined);

    const fresh = evaluate(parts, expression(true));
    assert.equal(fresh.report.ok, true);
    assert.equal(fresh.report.text.includes(original), false);
    assert.deepEqual(Array.from(fresh.report.originals), [original]);
    assert.deepEqual(Array.from(fresh.report.expected), []);
    assert.equal(fresh.rendered(), "Keep this visible");
    assert.equal(fresh.overlays.size, 1);
    const [overlay] = fresh.overlays;
    assert.equal(overlay.style.getPropertyValue("background-color"), "rgb(128, 128, 128)");
    assert.deepEqual({ ...fresh.context.restoreFixture.outcome() }, { reason: "ok", undo: true });
    assert.equal(fresh.overlays.size, 0);
    assert.equal(fresh.rendered(), original + "Keep this visible");
});

function viewportFixture(rect, opacity = "1") {
    return fixture(["fixture@example.test"], ({ context, document, nodes }) => {
        document.defaultView.innerWidth = 800;
        document.defaultView.innerHeight = 600;
        context.getComputedStyle = () => ({ visibility: "visible", opacity, getPropertyValue: () => "", content: "none" });
        document.createRange = () => ({
            setStart(node, start) { assert.equal(node, nodes[0]); assert.equal(start, 0); },
            setEnd(node, end) { assert.equal(node, nodes[0]); assert.equal(end, "[email]".length); },
            getClientRects: () => [rect],
        });
    }, false, true);
}

test("keeps below-fold replacements in the DOM check but outside the viewport OCR expectation", () => {
    const { report, restore } = viewportFixture({ left: 5, right: 45, top: 601, bottom: 615 });
    assert.equal(report.ok, true);
    assert.equal(report.expected.join(","), "[email]");
    assert.equal((report.viewportExpected ?? report.expected).join(","), "");
    assert.match(report.text, /\[email\]/);
    restore();
});

test("keeps tiny painted replacements in the viewport OCR expectation", () => {
    const { report, restore } = viewportFixture({ left: 5, right: 8, top: 20, bottom: 21 });
    assert.equal(report.ok, true);
    assert.equal(report.viewportExpected?.join(","), "[email]");
    restore();
});

test("does not require an OCR label for text under a paint mask", () => {
    const { report, restore } = viewportFixture({ left: 5, right: 45, top: 20, bottom: 35 }, "0");
    assert.equal(report.ok, true);
    assert.equal(report.expected.join(","), "[email]");
    assert.equal((report.viewportExpected ?? report.expected).join(","), "");
    restore();
});

test("refuses a capture when a below-fold replacement moves into the viewport", () => {
    const rect = { left: 5, right: 45, top: 601, bottom: 615 };
    const { report, context, text, original } = viewportFixture(rect);
    assert.equal(report.viewportExpected?.join(","), "");
    rect.top = 20;
    rect.bottom = 34;
    assert.equal(context.restoreFixture(), false);
    assert.equal(text.data, original);
});

test("applies detector edits to the post-rule screenshot DOM and restores both passes", () => {
    const { report, context, rendered, restore } = fixture(
        ["fixture@example.test and Editorial Fixture"], undefined, true,
    );
    assert.equal(report.ok, true);
    assert.deepEqual(Array.from(report.nodes), ["[email] and Editorial Fixture"]);
    assert.equal(report.origin, "https://archive-fixture.example/page");
    assert.match(context.restoreFixture.applyDetector(["[email] and [pending]"]).rendered, /\[pending\]/);
    assert.equal(context.restoreFixture.checkDetector(), true);
    assert.equal(rendered(), "[email] and [pending]");
    restore();
    assert.equal(rendered(), "fixture@example.test and Editorial Fixture");
});

test("refuses detector edits if screenshot text changes between passes", () => {
    const { report, context, text, rendered, restore } = fixture(["Editorial Fixture"], undefined, true);
    assert.equal(report.ok, true);
    text.data = "Different Fixture";
    const refusal = context.restoreFixture.applyDetector(["[pending]"]);
    assert.equal(refusal.reason, "detector_apply_refused");
    assert.equal(refusal.guard, "disconnected");
    assert.equal(context.restoreFixture.beforeDetectorRetry(), true);
    assert.equal(context.restoreFixture, undefined);
    assert.equal(restore(), false);
    assert.equal(rendered(), "Different Fixture");
});

test("reports detector edit length without enabling retry cleanup", () => {
    const { context, rendered } = fixture(["Editorial Fixture"], undefined, true);
    const restore = context.restoreFixture;
    assert.equal(restore.applyDetector([]).guard, "edits_length");
    assert.equal(restore.beforeDetectorRetry(), false);
    assert.equal(restore(), true);
    assert.equal(rendered(), "Editorial Fixture");
});

test("reports a pre-edit text check and requires successful undo for retry cleanup", () => {
    const { context, text, rendered } = fixture(["fixture@example.test"], undefined, true);
    const restore = context.restoreFixture;
    text.data = "Different Fixture";
    const refusal = restore.applyDetector(["[pending]"]);
    assert.equal(refusal.guard, "check:text_check_failed");
    assert.equal(restore.beforeDetectorRetry(), false);
    assert.equal(context.restoreFixture, undefined);
    assert.equal(rendered(), "Different Fixture");
});

test("reports a pre-edit text check and confirms cleanup if the original is already restored", () => {
    const { context, text, original } = fixture(["fixture@example.test"], undefined, true);
    const restore = context.restoreFixture;
    text.data = original;
    assert.equal(restore.applyDetector(["[pending]"]).guard, "check:text_check_failed");
    assert.equal(restore.beforeDetectorRetry(), true);
    assert.equal(context.restoreFixture, undefined);
    assert.equal(text.data, original);
});

test("a failed post-apply check on the first apply cannot request recapture", () => {
    const { context, rendered } = fixture(["[publication site]"], ({ nodes }) => {
        const node = nodes[0];
        Object.defineProperty(node, "data", {
            get: () => "[publication site]",
            set: () => {},
        });
    }, true);
    const restore = context.restoreFixture;
    assert.equal(restore.applyDetector(["[pending]"]).guard, "post_apply_edit_mismatch");
    assert.equal(restore.beforeDetectorRetry(), false);
    assert.equal(restore(), true);
    assert.equal(rendered(), "[publication site]");
});

// Approved disposition (PM, #2057): a split value is blocked, not redacted.
// The original red version of this test is preserved in c3d4d81e.
test("reports rendered-text drift with intact detector edits and refuses recapture", () => {
    let renderedReadsAfterApply = 0;
    const { context, text } = fixture(["[publication site]"], ({ document, nodes }) => {
        Object.defineProperty(document.body, "innerText", {
            get() {
                const value = nodes[0].data;
                return value === "[pending]" && ++renderedReadsAfterApply > 1
                    ? value + " changed"
                    : value;
            },
        });
    }, true);
    const restore = context.restoreFixture;
    const refusal = restore.applyDetector(["[pending]"]);
    assert.equal(refusal.reason, "detector_apply_refused");
    assert.equal(refusal.guard, "post_apply_rendered_text_changed");
    assert.equal(text.data, "[pending]");
    assert.equal(restore.beforeDetectorRetry(), false);
    assert.equal(restore(), true);
    assert.equal(text.data, "[publication site]");
});

test("refuses a rendered email split across adjacent elements", () => {
    const { report, rendered, original } = fixture(["split@", "example.org"]);
    assert.deepEqual({ ...report }, { ok: false, reason: "rendered_text_match" });
    assert.equal(rendered(), original, "page left unchanged after refusal");
});

test("rolls back node edits when a split email remains after redaction", () => {
    const parts = ["whole@example.org and ", "split@", "example.org"];
    const { report, rendered, original } = fixture(parts);
    assert.deepEqual({ ...report }, { ok: false, reason: "rendered_text_match" });
    assert.equal(rendered(), original, "per-node redaction rolled back");
});

const failFixture = () => { throw new Error("synthetic private payload"); };

for (const [reason, configure] of [
    ["document_without_body", ({ document }) => { document.body = null; }],
    ["traversal_error:walk_next:other", ({ document }) => { document.createTreeWalker = failFixture; }],
    ["traversal_error:rendered_recheck:other", ({ document }) => {
        Object.defineProperty(document.body, "innerText", { get: failFixture });
    }],
    ["key_unset", ({ context }) => {
        Object.defineProperty(context, "restoreFixture", { value: null });
    }],
    ["text_apply_error", ({ nodes }) => {
        Object.defineProperty(nodes[0], "data", {
            get: () => "fixture@example.test and ACS", set: failFixture,
        });
    }],
    ["text_check_failed", ({ nodes }) => {
        Object.defineProperty(nodes[0], "data", { writable: false });
    }],
]) {
    test(`DOM refusal fixture: ${reason}`, () => {
        const { report, rendered, original } = fixture(undefined, configure);
        assert.deepEqual({ ...report }, { ok: false, reason });
        assert.equal(rendered(), original);
    });
}

const rules = require("./legacy-config.json").rules.flatMap(({ replacement, patterns = [], domains = [] }) => [
    ...patterns.map(pattern => [replacement, pattern, false]),
    ...domains.map(domain => [
        replacement,
        "(^|[^a-z0-9.-])" + domain.replaceAll(".", "\\.") + "(?![a-z0-9.-])",
        true,
    ]),
]);
const expression = `${script.trim()}(${JSON.stringify(rules)}, "restoreFixture")`;

test("refuses when visibility methods were overridden before script entry", () => {
    const page = evaluate({ text: "fixture@example.test" }, expression,
        () => assert.fail("capture must not run"), ({ document, elements, realm }) => {
            const fail = () => { throw new TypeError("fixture payload"); };
            document.defaultView.getComputedStyle = fail;
            realm.Element.prototype.getClientRects = fail;
            elements[0].getClientRects = fail;
        });
    assert.deepEqual({ ...page.report }, { ok: false, reason: "traversal_error:walk_visible:TypeError" });
    assert.equal(page.rendered(), "fixture@example.test");
});

test("refuses when a frame loses its body before rendered text can be checked", () => {
    const page = evaluate({ tag: "iframe", text: "fixture@example.test" }, expression, undefined,
        ({ document, elements: [frame] }) => {
            const child = frame.contentDocument;
            child.documentElement = { textContent: "fixture@example.test" };
            const walk = document.createTreeWalker;
            document.createTreeWalker = root => {
                const walker = walk(root);
                return {
                    nextNode() {
                        const node = walker.nextNode();
                        if (!node && root === child) child.body = null;
                        return node;
                    },
                };
            };
        });
    assert.deepEqual({ ...page.report }, {
        ok: false, reason: "traversal_error:rendered_recheck:TypeError",
    });
    assert.equal(page.rendered(), "fixture@example.test");
});

test("keeps visibility natives captured before later overrides", () => {
    const page = evaluate({ text: "fixture@example.test" }, expression, undefined,
        ({ document, context, realm, elements }) => {
            const walk = document.createTreeWalker;
            const fail = () => { throw new TypeError("fixture payload"); };
            document.createTreeWalker = root => {
                context.getComputedStyle = fail;
                document.defaultView.getComputedStyle = fail;
                realm.Element.prototype.getClientRects = fail;
                elements[0].getClientRects = fail;
                return walk(root);
            };
        });
    assert.equal(page.report.ok, true);
    assert.equal(page.rendered(), "[email]");
    assert.equal(page.restore(), true);
});

test("ignores named form controls shadowing DOM properties", () => {
    const page = evaluate({ tag: "form", text: "fixture@example.test" }, expression, undefined,
        ({ elements: [form] }) => {
            const control = { localName: "input", name: "ownerDocument" };
            Object.defineProperty(form, "ownerDocument", { value: control });
            Object.defineProperty(form, "type", { value: { localName: "input", name: "type" } });
        });
    assert.equal(page.report.ok, true);
    assert.equal(page.rendered(), "[email]");
    assert.equal(page.restore(), true);
});

test("masks an element when its owner document loses its view mid-walk", () => {
    const page = evaluate({ tag: "img", text: "" }, expression, ({ elements: [image], overlays }) => {
        assert.equal(image.style.getPropertyValue("visibility"), "hidden");
        assert.equal(overlays.size, 1);
    }, ({ document, elements: [image], realm }) => {
        const walk = document.createTreeWalker;
        const owner = realm.back({ defaultView: document.defaultView });
        image.ownerDocument = owner;
        document.createTreeWalker = root => {
            const walker = walk(root);
            return { nextNode() {
                const node = walker.nextNode();
                if (node === image) owner.defaultView = null;
                return node;
            } };
        };
    });
    assert.equal(page.report.ok, true);
    assert.equal(page.restore(), true);
});

test("fails closed when the captured control getter returns a non-string", () => {
    const page = evaluate({ tag: "input", text: "fixture@example.test" }, expression,
        () => assert.fail("capture must not run"), ({ realm, elements: [input] }) => {
            const get = () => ({ payload: "fixture payload" });
            Object.defineProperty(input, "value", { get });
            Object.defineProperty(realm.HTMLInputElement.prototype, "value", { get });
        });
    assert.deepEqual({ ...page.report }, { ok: false, reason: "traversal_error:walk_control:TypeError" });
});

for (const [phase, name, failAt] of [
    ["walk_text", "TypeError", ({ nodes }, fail) => {
        Object.defineProperty(nodes[0], "data", { get: fail });
    }],
    ["walk_visible", "RangeError", ({ document }, fail) => {
        document.defaultView.getComputedStyle = fail;
    }],
    ["walk_frame", "SecurityError", ({ document }, fail) => {
        Object.defineProperty(document.nodes[0], "contentDocument", { get: fail });
    }],
    ["walk_shadow", "InvalidStateError", ({ document }, fail) => {
        Object.defineProperty(document.nodes[0], "shadowRoot", { get: fail });
    }],
    ["walk_style", "NotSupportedError", ({ document }, fail) => {
        const computed = document.defaultView.getComputedStyle;
        document.defaultView.getComputedStyle = (node, pseudo) =>
            pseudo ? fail() : computed(node);
    }],
    ["rendered_recheck", "synthetic page text", ({ document }, fail) => {
        Object.defineProperty(document.body, "innerText", { get: fail });
    }],
    ["rendered_recheck", null, ({ document }, fail) => {
        Object.defineProperty(document.body, "innerText", { get: fail });
    }],
]) {
    test(`classifies throws in ${phase} with a bounded name (${name})`, () => {
        const page = evaluate({ tag: "iframe", text: "fixture@example.test" }, expression,
            undefined, state => failAt({ ...state, nodes: state.elements[0].contentDocument.nodes.filter(
                node => node.nodeType === 3,
            ) }, () => {
                if (name === null) throw { get name() { throw new Error("fixture payload"); } };
                throw Object.assign(new Error("fixture payload"), { name });
            }));
        const errorClass = !name || name === "synthetic page text" ? "other" : name;
        assert.deepEqual({ ...page.report }, {
            ok: false, reason: `traversal_error:${phase}:${errorClass}`,
        });
    });
}

for (const detachedDuringWalk of [false, true]) {
    test(detachedDuringWalk ? "masks a frame removed during traversal"
        : "masks a srcdoc frame with a null document view", () => {
        const page = evaluate({ tag: "iframe", text: "fixture@example.test" }, expression,
            ({ elements: [frame], overlays }) => {
                assert.equal(frame.style.getPropertyValue("visibility"), "hidden");
                assert.equal(overlays.size, 1);
            }, ({ document, elements: [frame] }) => {
                const child = frame.contentDocument;
                frame.srcdoc = "<p>fixture@example.test</p>";
                if (!detachedDuringWalk) {
                    child.defaultView = null;
                    return;
                }
                const walk = document.createTreeWalker;
                document.createTreeWalker = root => {
                    if (root === child) {
                        frame.isConnected = false;
                        frame.contentDocument = null;
                        frame.getClientRects = () => [];
                        frame.getBoundingClientRect = () => ({ left: 0, top: 0, width: 0, height: 0 });
                        child.defaultView = null;
                    }
                    return walk(root);
                };
            });
        assert.equal(page.report.ok, true);
        assert.doesNotMatch(page.report.text, /fixture@example\.test/);
        page.restore();
        assert.equal(page.elements[0].style.getPropertyValue("visibility"), "");
        assert.equal(page.overlays.size, 0);
    });
}

test("accepts a frame whose body and document element are removed before recheck", () => {
    const page = evaluate({ tag: "iframe", text: "fixture@example.test" }, expression, undefined,
        ({ document, elements: [frame] }) => {
            const child = frame.contentDocument;
            const walk = document.createTreeWalker;
            document.createTreeWalker = root => {
                const walker = walk(root);
                return { nextNode() {
                    const node = walker.nextNode();
                    if (!node && root === child) {
                        child.body = null;
                        child.documentElement = null;
                    }
                    return node;
                } };
            };
        });
    assert.equal(page.report.ok, true);
    assert.doesNotMatch(page.report.text, /fixture@example\.test/);
});

// Regression-only: the baseline already traverses deep trees and foreign namespaces.
test("redacts through a deep TreeWalker path with SVG foreignObject and MathML", () => {
    const page = evaluate({ text: "fixture@example.test" }, expression, undefined, ({ document, realm }) => {
        const [leaf, text] = document.nodes;
        const prefix = Array.from({ length: 20_000 }, () => ({ ...leaf, localName: "div" }));
        prefix.push(
            { ...leaf, localName: "svg", namespaceURI: "http://www.w3.org/2000/svg" },
            { ...leaf, localName: "foreignObject", namespaceURI: "http://www.w3.org/2000/svg" },
            { ...leaf, localName: "math", namespaceURI: "http://www.w3.org/1998/Math/MathML" },
        );
        leaf.localName = "mtext";
        leaf.namespaceURI = "http://www.w3.org/1998/Math/MathML";
        for (const [index, node] of [...prefix, leaf].entries()) {
            node.parentElement = prefix[index - 1] ?? null;
        }
        document.nodes = [...prefix.map(realm.back), leaf, text];
    });
    assert.equal(page.report.ok, true);
    assert.equal(page.rendered(), "[email]");
    page.restore();
    assert.equal(page.rendered(), "fixture@example.test");
});

const mixedPage = {
    text: "Call +1 202-555-0142",
    elements: [
        { localName: "img" },
        { localName: "iframe", contentDocument: null, rect: { left: 0, top: 65.5, width: 77, height: 60 } },
        { localName: "div", backgroundImage: 'url("fixture.png")', "::before": '"fixture label"' },
        { localName: "input", type: "text", value: "mock@example.test", placeholder: "" },
        { localName: "textarea", value: "", placeholder: "mock@example.test" },
    ],
};
const mixedExpression = `${script.trim()}(${JSON.stringify([
    ...rules, ["[phone]", "\\+1 202-555-0142", false],
])}, "restoreFixture")`;

test("captures redacted text with opaque media and controls, then restores the page", () => {
    let captures = 0;
    const page = evaluate(mixedPage, mixedExpression, ({ document, rendered, elements, overlays }) => {
        captures++;
        assert.equal(rendered(), "Call [phone]");
        const style = document.defaultView.getComputedStyle;
        const [, image, frame, decorated, input, textarea] = elements;
        for (const node of [image, frame, input, textarea]) {
            assert.equal(style(node).visibility, "hidden");
            assert.equal(style(node).opacity, "0");
        }
        assert.equal(overlays.size, 4);
        const expectedRects = [
            image.getBoundingClientRect(), { left: 0, top: 65, width: 77, height: 61 },
            input.getBoundingClientRect(), textarea.getBoundingClientRect(),
        ];
        for (const [index, overlay] of [...overlays].entries()) {
            assert.equal(style(overlay).opacity, "1");
            assert.equal(style(overlay).backgroundColor, "rgb(128, 128, 128)");
            assert.deepEqual(overlay.getBoundingClientRect(), expectedRects[index]);
        }
        assert.equal(style(decorated).backgroundImage, "none");
        assert.equal(style(decorated, "::before").content, "none");
        assert.equal(input.value, "mock@example.test");
        assert.equal(textarea.placeholder, "mock@example.test");
    });
    assert.equal(page.report.ok, true, "DOM redaction must permit the capture");
    assert.equal(captures, 1);
    assert.equal(page.restore(), true);
    assert.equal(page.rendered(), mixedPage.text);
    assert.equal(page.overlays.size, 0);
    assert.equal(page.document.adoptedStyleSheets.length, 0);
    const style = page.document.defaultView.getComputedStyle;
    for (const node of page.elements) {
        assert.equal(style(node).visibility, "visible");
        assert.equal(style(node).opacity, "1");
        assert.equal(node.attributes.size, 0);
    }
    assert.equal(style(page.elements[3]).backgroundImage, 'url("fixture.png")');
    assert.equal(style(page.elements[3], "::before").content, '"fixture label"');
});

test("rolls back applied masks when a later mask cannot be installed", () => {
    const elements = [{ ...mixedPage.elements[0], initialColor: "blue" }, ...mixedPage.elements.slice(1)];
    const page = evaluate({ ...mixedPage, elements, failSheet: true }, mixedExpression, () => {
        assert.fail("capture ran after a partial masking failure");
    });
    assert.deepEqual({ ...page.report }, { ok: false, reason: "mask_apply_error:pseudo" });
    assert.equal(page.overlays.size, 0);
    assert.equal(page.document.adoptedStyleSheets.length, 0);
    assert.equal(page.rendered(), mixedPage.text);
    assert.equal(page.elements[1].getAttribute("style"), '[["color",["blue","important"]]]');
    assert.equal(page.elements[2].getAttribute("style"), null);
    assert.equal(page.elements[3].attributes.size, 0);
});

for (const [kind, element] of [
    ["media", { localName: "img" }],
    ["frame", { localName: "iframe", contentDocument: null }],
    ["control", { localName: "input", type: "text", value: "mock@example.test" }],
    ["css_image", { localName: "div", backgroundImage: 'url("fixture.png")' }],
    ["pseudo", { localName: "div", "::before": '"fixture label"' }],
]) {
    for (const operation of ["apply_error", "check_failed"]) {
        test(`DOM refusal fixture: mask_${operation}:${kind}`, () => {
            const elements = [{
                ...element,
                ...(operation === "apply_error"
                    ? { setAttribute: failFixture, hasAttribute: failFixture, getAttribute: failFixture }
                    : kind === "pseudo" ? { getRootNode: () => ({ adoptedStyleSheets: [] }) }
                    : { style: {
                        getPropertyValue: () => "", getPropertyPriority: () => "",
                        setProperty: () => {}, cssText: "",
                    } }),
            }];
            const { report, overlays, rendered } = evaluate(
                { ...mixedPage, elements }, mixedExpression, () => assert.fail("capture ran"),
            );
            assert.deepEqual({ ...report }, { ok: false, reason: `mask_${operation}:${kind}` });
            assert.equal(overlays.size, 0);
            assert.equal(rendered(), mixedPage.text);
        });
    }
}

for (const [keepSuppression, rewriteText, scopeVerified] of [
    [true, false, true],
    [false, false, false],
    [true, true, false],
]) {
    test(`qualifies style rewrite scope=${scopeVerified} with suppression=${keepSuppression}, text rewrite=${rewriteText}`, () => {
        const page = evaluate({
            text: rewriteText ? "fixture@example.test" : "Clean fixture text",
            elements: [{ localName: "div", backgroundImage: 'url("fixture.png")' }],
        }, expression);
        assert.equal(page.report.ok, true);
        const div = page.elements[1];
        div.isConnected = true;
        const declarations = keepSuppression ? JSON.parse(div.getAttribute("style")) : [];
        declarations.push(["color", ["red", ""]]);
        div.setAttribute("style", JSON.stringify(declarations));
        if (rewriteText) page.document.nodes.find(node => node.nodeType === 3).data = "Page-owned text";
        const outcome = page.context.restoreFixture.outcome();
        assert.equal(outcome.reason, "undo:page_rewrote");
        assert.equal(outcome.undo, false);
        assert.equal(outcome.scopeVerified, scopeVerified);
        const detail = outcome.undoDetails.find(item => item.kind === "style");
        assert.deepEqual({ ...detail }, {
            kind: "style", error: "undo:page_rewrote", connected: true, tag: "div", ordinal: 0,
        });
        assert.equal(outcome.truncated, 0);
        assert.equal(div.style.getPropertyValue("background-image"), "");
        assert.equal(div.style.getPropertyValue("color"), "red");
        if (rewriteText) {
            assert.equal(page.rendered(), "Page-owned text");
            assert.equal(outcome.undoDetails.find(item => item.kind === "text").error, "undo:page_rewrote");
        }
    });
}

for (const [scenario, change, expectedFailure] of [
    ["covered", () => {}, "none"],
    ["visible", ({ elements: [leaf] }) => {
        leaf.style.setProperty("visibility", "visible", "important");
        leaf.style.setProperty("opacity", "1", "important");
    }, "mask_check_failed:detector_text"],
    ["missing mask", ({ overlays }) => [...overlays][0].remove(), "mask_check_failed:detector_text"],
    ["incomplete coverage", ({ elements: [leaf] }) => {
        const rect = leaf.getBoundingClientRect();
        leaf.getBoundingClientRect = () => ({ ...rect, width: rect.width + 50 });
    }, "mask_check_failed:detector_text"],
    ["two text children", ({ elements: [leaf], document }) => {
        const node = { nodeType: 3, data: "Added text", isConnected: true, parentElement: leaf };
        leaf.childNodes.push(node);
        document.nodes.splice(2, 0, node);
    }, "text_node"],
    ["unmasked copy", ({ document }, original) => {
        document.nodes[3].data = original;
    }, "body_text"],
    ["hidden unmasked copy", ({ document }, original) => {
        const copy = document.nodes[3];
        copy.data = original;
        copy.parentElement.style.setProperty("visibility", "hidden", "important");
    }, "text_node"],
]) {
    test(`checks detector leaf replacement scope after a style rewrite: ${scenario}`, () => {
        const original = "Synthetic detector original";
        const detectorExpression = `${script.trim()}([], "restoreFixture", "(?!)", "(?!)", true, false)`;
        const page = evaluate({ parts: [original, "Stable fixture text"] }, detectorExpression);
        const restore = page.context.restoreFixture;
        const leaf = page.elements[0];
        page.document.nodes[1].data = original + " after animation";
        assert.deepEqual(Array.from(restore.applyDetector([null, null]).masked), [0]);
        assert.equal(restore.checkDetector(), true);
        assert.equal(page.rendered(), "Stable fixture text");
        assert.equal(page.overlays.size, 1);
        const declarations = JSON.parse(leaf.getAttribute("style"));
        declarations.push(["color", ["red", ""]]);
        leaf.setAttribute("style", JSON.stringify(declarations));
        change(page, original);
        const outcome = restore.outcome([original]);
        assert.equal(outcome.reason, "undo:page_rewrote");
        assert.equal(outcome.scopeVerified, scenario === "covered");
        const { scopeDetail } = outcome;
        assert.equal(scopeDetail.replacementScopeClean, scenario === "covered");
        assert.equal(scopeDetail.styleOwnershipLoss, true);
        if (expectedFailure.startsWith("mask_check_failed:")) {
            assert.ok(scopeDetail.failedChecks.includes(expectedFailure));
            assert.equal(scopeDetail.scopeFailure, "not_run");
        } else {
            assert.equal(scopeDetail.scopeFailure, expectedFailure);
        }
    });
}

test("rescans after style ownership loss and a real scope refusal", () => {
    for (const underRewrittenStyle of [0, 4]) {
        const original = "Synthetic scope original";
        const expression = `${script.trim()}([], "restoreFixture", "(?!)", "(?!)", true, false)`;
        const page = evaluate({ parts: [original, "Stable fixture text"] }, expression);
        const restore = page.context.restoreFixture;
        const [leaf] = page.elements;
        const other = page.document.nodes[3].parentElement;
        page.document.nodes[1].data += " after animation";
        assert.deepEqual(Array.from(restore.applyDetector([null, null]).masked), [0]);
        leaf.style.setProperty("color", "red", "");
        const parent = underRewrittenStyle ? leaf : other;
        for (let index = 0; index < (underRewrittenStyle ? underRewrittenStyle - 1 : 1); index++) {
            // A previously scanned leaf gains new text outside the detector's edit set.
            const node = { nodeType: 3, data: original, isConnected: true, parentElement: parent };
            parent.childNodes.push(node);
            page.document.nodes.push(node);
        }
        const outcome = restore.outcome([original]);
        assert.equal(outcome.reason, "undo:page_rewrote");
        assert.equal(outcome.scopeVerified, false);
        assert.equal(outcome.scopeDetail.failedChecks.length, 0);
        assert.equal(outcome.scopeDetail.styleOwnershipLoss, true);
        assert.equal(outcome.scopeDetail.scopeFailure, "text_node");
        assert.equal(outcome.retry, true);
        assert.equal(outcome.scopeDetail.retry, true);
        assert.equal(outcome.scopeDetail.scopeUnderRewrittenStyle, underRewrittenStyle);
        assert.ok(!JSON.stringify(outcome).includes(original));
    }
});

test("a CSSOM restore mismatch is a hard failure", () => {
    const page = evaluate({
        text: "Clean fixture text",
        elements: [{ localName: "div", backgroundImage: 'url("fixture.png")' }],
    }, expression);
    assert.equal(page.report.ok, true);
    const div = page.elements[1];
    div.isConnected = true;
    const removeAttribute = div.removeAttribute;
    div.removeAttribute = name => {
        if (name !== "style") return removeAttribute(name);
        div.style.setProperty("color", "red", "");
        div.attributes.delete(name);
    };
    assert.deepEqual(JSON.parse(JSON.stringify(page.context.restoreFixture.outcome())), {
        reason: "undo:failed", undo: false,
        scopeDetail: {
            rescannable: true, textOwnershipLoss: false, styleOwnershipLoss: false,
            replacementScopeClean: false, failedChecks: [], scopeFailure: "not_run", scopeUnderRewrittenStyle: 0,
            retry: false, textResetToOriginal: 0, parentStyleRewritten: 0,
            supersededChecks: 0, duplicateStyleRegistrations: 0,
        },
        undoDetails: [{ kind: "style", error: "undo:style_mismatch", connected: true, tag: "div", ordinal: 0 }],
        truncated: 0,
    });
});

test("reports changed masks as a restore failure and preserves unrelated page edits", () => {
    const page = evaluate(mixedPage, mixedExpression, ({ elements }) => {
        elements[1].style.setProperty("color", "red", "");
        elements[1].style.setProperty("opacity", "1", "");
    });
    assert.equal(page.report.ok, true);
    assert.deepEqual(JSON.parse(JSON.stringify(page.context.restoreFixture.outcome())), {
        reason: "undo:page_rewrote", undo: false, scopeVerified: false, retry: true,
        scopeDetail: {
            rescannable: false, textOwnershipLoss: false, styleOwnershipLoss: true,
            replacementScopeClean: false, failedChecks: ["mask_check_failed:media"], scopeFailure: "not_run", scopeUnderRewrittenStyle: 0,
            retry: true, textResetToOriginal: 0, parentStyleRewritten: 0,
            supersededChecks: 0, duplicateStyleRegistrations: 0,
        },
        undoDetails: [{ kind: "style", error: "undo:page_rewrote", connected: false, tag: "img", ordinal: 0 }],
        truncated: 0,
    });
    assert.equal(page.overlays.size, 0);
    assert.equal(page.document.adoptedStyleSheets.length, 0);
    assert.equal(page.rendered(), mixedPage.text);
    assert.equal(page.elements[1].style.getPropertyValue("visibility"), "");
    assert.equal(page.elements[1].style.getPropertyValue("color"), "red");
});

for (const fixture of fixtures) {
    test(`DOM fixture: ${fixture.id}`, t => {
        const { report, rendered, restore } = evaluate(fixture, expression);
        if (fixture.dom === "blocked") {
            assert.deepEqual({ ...report }, { ok: false, reason: "rendered_text_match" });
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

test("viewport detector includes only text inside the expanded viewport", () => {
    const parts = Array.from({ length: 300 }, (_, index) => `fixture ${index} `);
    parts.splice(0, 2, "[publication ", "site] ");
    let scrolled = false;
    const { report, context } = fixture(parts, ({ document, nodes }) => {
        Object.assign(document.defaultView, { innerWidth: 100, innerHeight: 100 });
        document.createRange = () => {
            let index;
            return {
                selectNodeContents(node) { index = nodes.indexOf(node); },
                getClientRects() {
                    const top = scrolled && index === 20 ? 50
                        : index < 20 ? -100 + index * 15 : 300 + index * 15;
                    return [{ left: 0, right: 10, top, bottom: top + 10 }];
                },
            };
        };
    }, true, true);
    assert.equal(report.ok, true);
    assert.deepEqual(Array.from(report.nodes), parts.slice(0, 20));
    assert.ok(report.rendered.startsWith("[publication site] "));
    assert.ok(report.rendered.includes("fixture 19 "));
    assert.ok(!report.rendered.includes("fixture 20 "));
    const final = context.restoreFixture.applyDetector(Array(20).fill(null));
    assert.ok(final.rendered.includes("fixture 19 "));
    assert.ok(!final.rendered.includes("fixture 20 "));
    assert.equal(context.restoreFixture.checkDetector(), true);
    scrolled = true;
    assert.equal(context.restoreFixture.checkDetector(), "detector_scope_changed");
});

test("detector margin applies in both iframe and embedding viewport coordinates", () => {
    const detectorExpression = `${script.trim()}([], "restoreFixture", "(?!)", "(?!)", true, true)`;
    for (const [frameTop, textTop, expected] of [
        [680, 110, true],
        [680, 210, false],
        [1201, 110, false],
    ]) {
        const page = evaluate({ tag: "iframe", text: "[publication site]" }, detectorExpression,
            undefined, ({ document, elements: [frame], context }) => {
                context.location = { href: "https://fixture.example/" };
                const child = frame.contentDocument;
                child.defaultView = { ...document.defaultView, innerHeight: 100 };
                frame.getBoundingClientRect = () => ({ left: 0, right: 200, top: frameTop, bottom: frameTop + 100 });
                child.createRange = () => ({
                    selectNodeContents() {},
                    getClientRects: () => [{ left: 0, right: 100, top: textTop, bottom: textTop + 10 }],
                });
            });
        assert.equal(page.report.ok, true, page.report.reason);
        assert.deepEqual(Array.from(page.report.nodes), expected ? ["[publication site]"] : []);
    }
});

test("viewport joined text preserves the boundary when leaving a block", () => {
    const { report } = fixture(["Publication", "Site"], ({ document, nodes, context }) => {
        const styleFor = document.defaultView.getComputedStyle;
        const style = node => ({ ...styleFor(node), display: node.fixtureDisplay ?? "inline" });
        nodes[0].parentElement.fixtureDisplay = "block";
        document.defaultView.getComputedStyle = style;
        context.getComputedStyle = style;
        Object.assign(document.defaultView, { innerWidth: 100, innerHeight: 100 });
        document.createRange = () => ({
            selectNodeContents() {},
            getClientRects: () => [{ left: 0, right: 10, top: 0, bottom: 10 }],
        });
    }, true, true);
    assert.equal(report.ok, true);
    assert.equal(report.rendered, "Publication\nSite");
});


function detectorMarginFixture(movedTop, originalTop = 195) {
    return fixture(["Tiv", "Margin fixture"], ({ document, nodes }) => {
        Object.assign(document.defaultView, { innerWidth: 100, innerHeight: 100 });
        document.createRange = () => {
            let selected;
            return {
                selectNodeContents(node) { selected = node; },
                getClientRects() {
                    const top = selected === nodes[0] ? 10
                        : nodes[0].data === "Tiv" ? originalTop : movedTop;
                    return [{ left: 0, right: 10, top, bottom: top + 4 }];
                },
            };
        };
    }, true, true, []);
}

test("detector capture allows a scanned node to leave the viewport margin", () => {
    const { report, context, rendered } = detectorMarginFixture(201);
    assert.deepEqual(Array.from(report.nodes), ["Tiv", "Margin fixture"]);
    const projection = context.restoreFixture.applyDetector(["[pending]", null]);
    assert.equal(projection.rendered, "[pending]");
    assert.equal(context.restoreFixture.checkDetector(), true);
    assert.equal(context.restoreFixture(), true);
    assert.equal(rendered(), "TivMargin fixture");
});

test("detector capture refuses an unscanned node entering the viewport", () => {
    const { report, context, rendered } = detectorMarginFixture(20, 201);
    assert.deepEqual(Array.from(report.nodes), ["Tiv"]);
    assert.equal(context.restoreFixture.applyDetector(["[pending]"]).reason, "detector_scope_changed");
    assert.equal(context.restoreFixture(), true);
    assert.equal(rendered(), "TivMargin fixture");
});

test("successive detector edits are checked and restored in reverse order", () => {
    const { context, text, rendered } = fixture(["Tiv and Nel"], undefined, true);
    assert.equal(context.restoreFixture.applyDetector(["[pending] and Nel"]).rendered, "[pending] and Nel");
    assert.equal(context.restoreFixture.applyDetector(["[pending] and [pending]"]).rendered, "[pending] and [pending]");
    assert.equal(context.restoreFixture.checkDetector(), true);
    text.data = "Unscanned fixture";
    assert.equal(context.restoreFixture.checkDetector(), "post_apply_edit_mismatch");
    assert.equal(context.restoreFixture.applyDetector([null]).guard, "post_apply_edit_mismatch");
    assert.equal(context.restoreFixture.beforeDetectorRetry(), false);
    text.data = "[pending] and [pending]";
    assert.equal(context.restoreFixture(), true);
    assert.equal(rendered(), "Tiv and Nel");
});

test("recaptures a focused editor after verified rollback and refuses persistent drift", () => {
    for (const outcome of ["recovers", "persistent", "uncertain", "unfocused", "mixed"]) {
        let text = "Initial synthetic editor value";
        let screenshots = 0;
        for (let pass = 0; pass < 2; pass++) {
            const originalOutside = " synthetic outside value";
            const capture = fixture([text, originalOutside], ({ document, nodes, back }) => {
                const editor = nodes[0].parentElement;
                editor.isContentEditable = true;
                back(editor);
                if (outcome !== "unfocused") {
                    document.activeElement = editor;
                    back(document);
                }
                if (pass === 0 || outcome === "persistent") {
                    Object.defineProperty(nodes[0], "data", {
                        get: () => text,
                        set() {
                            if (outcome === "uncertain") text = "Unverified synthetic mutation";
                            if (outcome === "mixed") nodes[1].data = " outside drift";
                        },
                    });
                }
            }, true);
            const apply = capture.context.restoreFixture.applyDetector([
                "[pending]", outcome === "mixed" ? null : " [pending]",
            ]);
            if (apply.reason) {
                assert.equal(apply.guard, "post_apply_edit_mismatch");
                assert.equal(apply.focusedEditorMismatch,
                    ["unfocused", "mixed"].includes(outcome) ? undefined : true);
                if (pass === 0 && apply.focusedEditorMismatch) {
                    const restored = capture.context.restoreFixture.beforeDetectorRetry();
                    assert.equal(restored, outcome !== "uncertain");
                    if (restored) {
                        assert.equal(capture.rendered(), text + originalOutside);
                        text = "New synthetic editor value";
                        continue;
                    }
                }
                capture.context.restoreFixture?.();
                break;
            }
            assert.equal(capture.context.restoreFixture.checkDetector(), true);
            assert.equal(capture.rendered(), "[pending] [pending]");
            screenshots++;
            assert.equal(capture.context.restoreFixture(), true);
            break;
        }
        assert.equal(screenshots, outcome === "recovers" ? 1 : 0, outcome);
    }
});

test("continuous detector animation is masked and the capture window is restored", t => {
    t.mock.timers.enable({ apis: ["setInterval"] });
    for (const viewportOnly of [false, true]) {
        for (const outcome of ["capture", "outside drift", "geometry drift"]) {
            const captureScript = `${script.trim()}([], "restoreFixture", "(?!)", "(?!)", true, ${viewportOnly})`;
            const page = evaluate({ parts: ["Timer 0", "Placeholder 0", "Stable"] }, captureScript, undefined,
                ({ document, realm }) => {
                    const [, , , placeholder, , stable] = document.nodes;
                    const editor = placeholder.parentElement;
                    realm.back(Object.assign(editor, { isContentEditable: true }));
                    realm.back(Object.assign(document, { activeElement: editor }));
                    if (outcome === "outside drift") stable.parentElement.childNodes.push({ nodeType: 8 });
                });
            assert.equal(page.report.ok, true);
            const [, timerNode, , placeholder, , stable] = page.document.nodes;
            const timerParent = timerNode.parentElement;
            const editor = placeholder.parentElement;
            // The page's 4 ms interval keeps running independently of the sanitizer.
            let tick = 0;
            const timer = setInterval(() => {
                timerNode.data = `Timer ${++tick}`;
                placeholder.data = `Placeholder ${tick % 2}`;
                if (outcome === "outside drift") stable.data = `Outside ${tick}`;
            }, 4);
            t.mock.timers.tick(4);
            const restore = page.context.restoreFixture;
            const result = restore.applyDetector([null, null, null]);
            if (outcome === "geometry drift") {
                const originalRect = timerParent.getBoundingClientRect();
                timerParent.getBoundingClientRect = () => ({ ...originalRect, width: originalRect.width + 9 });
            }
            t.mock.timers.tick(4);
            clearInterval(timer);
            let captures = 0;
            if (!result.reason && restore.checkDetector() === true) {
                captures++;
                assert.equal(page.rendered(), "Stable");
                assert.equal(timerParent.style.getPropertyValue("opacity"), "0");
                assert.equal(editor.style.getPropertyValue("opacity"), "0");
                assert.equal(page.overlays.size, 2);
                for (const overlay of page.overlays) {
                    assert.equal(overlay.style.getPropertyValue("background-color"), "rgb(128, 128, 128)");
                }
            }
            assert.equal(captures, outcome === "capture" ? 1 : 0, result.guard);
            if (outcome === "outside drift") assert.equal(result.guard, "multi_child");
            else assert.deepEqual(Array.from(result.masked), [0, 1]);
            assert.equal(restore(), outcome !== "geometry drift");
            assert.equal(page.overlays.size, 0);
            assert.equal(timerParent.getAttribute("style"), null);
            assert.equal(editor.getAttribute("style"), null);
            assert.equal(page.document.activeElement, editor);
            assert.match(page.rendered(), /Timer [12]Placeholder [01]/);
        }
    }
});

test("attributes a countdown tick in its own projected line during apply", () => {
    for (const viewportOnly of [false, true]) {
        const expression = `${script.trim()}([], "restoreFixture", "(?!)", "(?!)", true, ${viewportOnly})`;
        const scan = parts => evaluate({ parts, separator: "\n" }, expression, undefined,
            ({ document, context }) => {
                const getStyle = document.defaultView.getComputedStyle;
                context.getComputedStyle = (node, pseudo) => ({
                    ...getStyle(node, pseudo),
                    display: "block",
                });
            });

        const first = scan(["Stable heading\n\nDetails", "Countdown 59", "Stable footer"]);
        assert.equal(first.report.rendered, "Stable heading\n\nDetails\nCountdown 59\nStable footer");
        const [heading, headingText, , countdown] = first.document.nodes;
        countdown.data = "Countdown 58";
        // Moving an unrelated node changes the confirmed projection.
        first.document.nodes.splice(0, 2);
        first.document.nodes.push(heading, headingText);
        const restore = first.context.restoreFixture;
        assert.equal(restore.applyDetector([null, null, null]).guard, "viewport_projection");
        assert.equal(restore.beforeDetectorRetry(), true);

        const second = scan(["Stable heading\n\nDetails", "Countdown 58", "Stable footer"]);
        assert.equal(second.report.rendered, "Stable heading\n\nDetails\nCountdown 58\nStable footer");
        second.document.nodes[3].data = "Countdown 57";
        const fresh = second.context.restoreFixture;
        const applied = fresh.applyDetector([null, null, null]);
        assert.equal(applied.rendered, "Stable heading\n\nDetails\nStable footer", applied.guard);
        assert.deepEqual(Array.from(applied.masked), [1]);
        assert.equal(fresh.checkDetector("pre_capture"), true);
        assert.equal(fresh(), true);
        assert.equal(second.rendered(), "Stable heading\n\nDetails\nCountdown 57\nStable footer");
    }
});

test("apply refuses unrelated text entering the confirmed viewport", () => {
    const expression = `${script.trim()}([], "restoreFixture", "(?!)", "(?!)", true, true)`;
    const page = evaluate({ parts: ["Countdown 59", "Unrelated"] }, expression, undefined,
        ({ document }) => {
            document.nodes[2].getBoundingClientRect = () => ({
                left: 20, top: 2000, width: 120, height: 40,
            });
        });
    assert.equal(page.report.rendered, "Countdown 59");
    page.document.nodes[2].getBoundingClientRect = () => ({
        left: 20, top: 90, width: 120, height: 40,
    });
    const restore = page.context.restoreFixture;
    assert.equal(restore.applyDetector([null]).reason, "detector_scope_changed");
    assert.equal(restore.beforeDetectorRetry(), false);
    assert.equal(restore(), true);
});

test("covers a ticking strong countdown before capture and restores the leaf", () => {
    for (const viewportOnly of [false, true]) {
        const expression = `${script.trim()}([], "restoreFixture", "(?!)", "(?!)", true, ${viewportOnly})`;
        const page = evaluate({ tag: "strong", parts: ["Sale ends 0", ":", "59"] }, expression,
            undefined, ({ document, elements: [parent] }) => {
                const siblings = document.nodes.filter(node => node.nodeType === 3);
                for (const node of siblings) node.parentElement = parent;
                parent.childNodes = siblings;
                document.nodes = [parent, ...siblings];
            });
        assert.equal(page.report.ok, true);
        const [parent, , , seconds] = page.document.nodes;
        const restore = page.context.restoreFixture;
        assert.equal(restore.applyDetector([null, null, null]).rendered, "Sale ends 0:59");
        seconds.data = "58";
        const box = parent.getBoundingClientRect();
        parent.getBoundingClientRect = () => ({ ...box, width: box.width + 1 });
        assert.equal(restore.checkDetector("pre_capture"), true);
        assert.equal(parent.style.getPropertyValue("opacity"), "0");
        assert.equal(page.overlays.size, 1);
        const [overlay] = page.overlays;
        assert.deepEqual(overlay.getBoundingClientRect(), {
            left: 12, top: 2, width: 137, height: 56,
        });
        parent.getBoundingClientRect = () => ({ ...box, width: box.width + 2 });
        assert.equal(restore.checkDetector(), true);
        assert.equal(restore(), true);
        assert.equal(page.rendered(), "Sale ends 0:58");
    }
});

test("masks ticking strong units with identical text and restores them", () => {
    for (const viewportOnly of [true, false]) {
        const expression = `${script.trim()}([], "restoreFixture", "(?!)", "(?!)", true, ${viewportOnly})`;
        const page = evaluate({ tag: "strong", parts: ["05", ":", "05", " remaining"] }, expression,
            undefined, ({ document, realm }) => {
                realm.back(Object.assign(document.nodes[4], { localName: "strong" }));
            });
        const [minutesParent, minutes, , , secondsParent, seconds] = page.document.nodes;
        const restore = page.context.restoreFixture;
        assert.equal(restore.applyDetector([null, null, null, null]).rendered, "05:05 remaining");
        minutes.data = "04";
        seconds.data = "59";
        assert.equal(restore.checkDetector("pre_capture"), true, `viewportOnly=${viewportOnly}`);
        assert.equal(minutesParent.style.getPropertyValue("opacity"), "0");
        assert.equal(secondsParent.style.getPropertyValue("opacity"), "0");
        assert.equal(page.overlays.size, 2);
        assert.equal(restore(), true);
        assert.equal(page.rendered(), "04:59 remaining");
        assert.equal(page.overlays.size, 0);
    }
});

test("refuses unrelated text changes, reordered units, and replaced countdown parents", () => {
    for (const viewportOnly of [true, false]) {
        const expression = `${script.trim()}([], "restoreFixture", "(?!)", "(?!)", true, ${viewportOnly})`;
        for (const [change, guard] of [
            ["unrelated", "multi_child"],
            ["reordered", "viewport_projection"],
            ["replaced", "disconnected"],
        ]) {
            const page = evaluate({ tag: "strong", parts: ["05", ":", "05", " remaining"] }, expression,
                undefined, ({ document, realm }) => {
                    realm.back(Object.assign(document.nodes[4], { localName: "strong" }));
                    document.nodes[6].childNodes.push({ nodeType: 8 });
                });
            const [minutesParent, minutes, separatorParent, separator, secondsParent, seconds, , outside] =
                page.document.nodes;
            const restore = page.context.restoreFixture;
            assert.equal(restore.applyDetector([null, null, null, null]).rendered, "05:05 remaining");
            minutes.data = "04";
            seconds.data = "59";
            if (change === "unrelated") outside.data = " elapsed";
            if (change === "reordered") {
                page.document.nodes.splice(0, 6, secondsParent, seconds, separatorParent, separator,
                    minutesParent, minutes);
            }
            if (change === "replaced") {
                minutesParent.isConnected = false;
                minutes.isConnected = false;
                const parent = page.document.createElement("strong");
                const replacement = { nodeType: 3, data: "04", isConnected: true, parentElement: parent };
                parent.childNodes = [replacement];
                parent.isConnected = true;
                page.document.nodes.splice(0, 2, parent, replacement);
            }
            assert.equal(restore.checkDetector("pre_capture"), guard, `${change}, viewportOnly=${viewportOnly}`);
            assert.equal(page.overlays.size, 0);
            assert.equal(restore(), true);
        }
    }
});

test("covers a replacement text node under the original connected leaf", () => {
    for (const viewportOnly of [false, true]) {
        const expression = `${script.trim()}([], "restoreFixture", "(?!)", "(?!)", true, ${viewportOnly})`;
        const page = evaluate({ tag: "label", text: "Rotating placeholder" }, expression,
            undefined, ({ document, elements: [parent] }) => {
                Object.defineProperty(document.body, "innerText", {
                    get: () => parent.style.getPropertyValue("visibility") === "hidden"
                        ? "" : parent.childNodes[0].data,
                });
            });
        const [parent, original] = page.document.nodes;
        const restore = page.context.restoreFixture;
        assert.equal(restore.applyDetector([null]).rendered, "Rotating placeholder");
        original.isConnected = false;
        original.parentElement = null;
        const replacement = { nodeType: 3, data: "New placeholder", isConnected: true, parentElement: parent };
        parent.childNodes = [replacement];
        page.document.nodes[1] = replacement;
        assert.equal(restore.checkDetector("pre_capture"), true);
        assert.equal(restore.checkDetector(), true);
        assert.equal(page.overlays.size, 1);
        assert.equal(restore(), true);
        assert.equal(page.document.body.innerText, "New placeholder");
    }
});

test("refuses disallowed leaves before capture and unmasked drift after capture", () => {
    const expression = `${script.trim()}([], "restoreFixture", "(?!)", "(?!)", true, false)`;
    for (const [tag, phase, expected] of [
        ["a", "pre_capture", "tag"],
        ["strong", "pre_capture", "multi_child"],
        ["strong", undefined, "post_apply_edit_mismatch"],
    ]) {
        const page = evaluate({ tag, text: "Changing fixture" }, expression, undefined,
            ({ document, elements: [parent] }) => {
                parent.childNodes.push(document.createElement("em"));
            });
        const restore = page.context.restoreFixture;
        assert.equal(restore.applyDetector([null]).rendered, "Changing fixture");
        page.document.nodes[1].data = "Changed fixture";
        assert.equal(restore.checkDetector(phase), expected);
        assert.equal(page.overlays.size, 0);
        assert.equal(restore(), true);
    }
});

test("checks viewport text without adopting unrelated visible text changes", () => {
    const expression = `${script.trim()}([], "restoreFixture", "(?!)", "(?!)", true, true)`;
    const page = evaluate({ parts: ["Countdown 59", "Offscreen fixture"] }, expression,
        undefined, ({ document }) => {
            document.nodes[2].getBoundingClientRect = () => ({
                left: 20, top: 2000, width: 120, height: 40,
            });
        });
    const [, countdown, offscreenParent, offscreen] = page.document.nodes;
    const restore = page.context.restoreFixture;
    assert.equal(restore.applyDetector([null]).rendered, "Countdown 59");
    offscreen.data = "Updated outside viewport";
    assert.equal(restore.checkDetector(), true);
    countdown.data = "Countdown 58";
    offscreenParent.getBoundingClientRect = () => ({ left: 20, top: 90, width: 120, height: 40 });
    assert.equal(restore.checkDetector("pre_capture"), "detector_scope_changed");
    assert.equal(restore(), true);
});

test("does not rebaseline unrelated full-page rendered text while masking drift", () => {
    const expression = `${script.trim()}([], "restoreFixture", "(?!)", "(?!)", true, false)`;
    let unrelated = "";
    const page = evaluate({ text: "Countdown 59" }, expression, undefined, ({ document, rendered }) => {
        Object.defineProperty(document.body, "innerText", { get: () => rendered() + unrelated });
    });
    const restore = page.context.restoreFixture;
    assert.equal(restore.applyDetector([null]).rendered, "Countdown 59");
    page.document.nodes[1].data = "Countdown 58";
    unrelated = "Unscanned rendered text";
    assert.equal(restore.checkDetector("pre_capture"), "viewport_projection");
    assert.equal(restore(), true);
});

test("flags a structural challenge for human handoff and preserves the sanitized text", () => {
    const input = ["fixture@example.test at [publication site]"];
    const run = hasWidget => fixture(input, ({ document, context }) => {
        const widget = handoffElement({ className: "cf-turnstile" });
        document.querySelectorAll = handoffDocument(hasWidget ? [widget] : [], []).querySelectorAll;
        const getComputedStyle = context.getComputedStyle;
        context.getComputedStyle = element => element.style ?? getComputedStyle(element);
    });
    const widget = run(true);
    const clean = run(false);

    assert.equal(widget.report.human_needed, true);
    assert.equal(widget.report.human_needed_reason, "challenge");
    assert.equal(clean.report.human_needed, false);
    assert.equal(clean.report.human_needed_reason, null);
    assert.equal(widget.report.text, clean.report.text);
    assert.equal(widget.rendered(), clean.rendered());
    widget.restore();
    clean.restore();
    assert.equal(widget.rendered(), widget.original);
    assert.equal(clean.rendered(), clean.original);
});

test("checks the exact provider iframe origin without reading page text", () => {
    const observe = src => observeHandoff([], [handoffElement({
        localName: "iframe", attributes: { src },
    })]);
    for (const [src, expected] of [
        ["https://challenges.cloudflare.com/fixture", true],
        ["https://challenges.cloudflare.com.example/fixture", false],
        ["https://www.google.com/maps/fixture", false],
        ["https://www.google.com/recaptcha/fixture", true],
    ]) {
        const result = observe(src);
        assert.deepEqual(Object.keys(result).sort(), ["human_needed", "human_needed_reason"]);
        assert.equal(result.human_needed, expected);
        assert.equal(result.human_needed_reason, expected ? "challenge" : null);
    }
});

function handoffElement({
    localName = "div", className = "", attributes = {}, parent = null,
    style = {}, width = 100, height = 50,
} = {}) {
    return {
        localName,
        style: { display: "block", visibility: "visible", opacity: "1", ...style },
        offsetWidth: width,
        offsetHeight: height,
        getAttribute: name => attributes[name] ?? null,
        classList: { contains: name => className.split(" ").includes(name) },
        closest(selector) {
            const matches = selector.split(", ").some(part => (
                part === "[hidden]" && Object.hasOwn(attributes, "hidden")
                || part === '[data-size="invisible"]' && attributes["data-size"] === "invisible"
                || part === ".grecaptcha-badge" && this.classList.contains("grecaptcha-badge")
            ));
            return matches ? this : parent?.closest(selector) ?? null;
        },
    };
}

function handoffDocument(markers, frames, elements = [...markers, ...frames]) {
    return {
        baseURI: "https://publication.example/",
        get body() { throw new Error("a structural check must not read the body"); },
        querySelectorAll(selector) {
            if (selector === "*") return elements;
            if (selector === "iframe, frame") {
                return elements.filter(element => element.localName === "iframe" || element.localName === "frame");
            }
            return selector === "iframe[src]" ? frames : markers;
        },
    };
}

function observeHandoff(markers, frames, elements) {
    return vm.runInNewContext(`${script.trim()}(null)`, {
        URL,
        document: handoffDocument(markers, frames, elements),
        getComputedStyle: element => element.style,
    });
}

for (const [description, markers, frames] of [
    ["submit button", [
        handoffElement({ localName: "button", className: "g-recaptcha", attributes: { type: "submit" } }),
    ], []],
    ["invisible widget and its badge", [
        handoffElement({ className: "g-recaptcha", attributes: { "data-size": "invisible" } }),
    ], [
        handoffElement({
            localName: "iframe",
            attributes: { src: "https://www.google.com/recaptcha/api2/anchor?size=invisible" },
            parent: handoffElement({ className: "grecaptcha-badge" }),
        }),
    ]],
    ["hidden Turnstile widget", [
        handoffElement({ className: "cf-turnstile", attributes: { hidden: "" } }),
    ], []],
]) {
    test(`does not request handoff for a [publication site] ${description}`, () => {
        const result = observeHandoff(markers, frames);
        assert.equal(result.human_needed, false);
        assert.equal(result.human_needed_reason, null);
    });
}

test("a [publication site] iframe with a size of invisible is excluded outside a badge", () => {
    const frame = handoffElement({
        localName: "iframe",
        attributes: { src: "https://www.google.com/recaptcha/api2/anchor?size=invisible" },
    });
    const result = observeHandoff([], [frame]);
    assert.equal(result.human_needed, false);
    assert.equal(result.human_needed_reason, null);
});

test("requires a rendered box for a [publication site] widget", () => {
    for (const options of [
        { width: 0 }, { height: 0 }, { style: { display: "none" } },
        { style: { visibility: "hidden" } }, { style: { opacity: "0" } },
    ]) {
        const widget = handoffElement({ className: "cf-turnstile", ...options });
        const result = observeHandoff([widget], []);
        assert.equal(result.human_needed, false);
        assert.equal(result.human_needed_reason, null);
    }
});

test("a visible [publication site] widget still flags alongside an invisible marker", () => {
    const invisible = handoffElement({
        className: "g-recaptcha", attributes: { "data-size": "invisible" },
    });
    const visible = handoffElement({ className: "cf-turnstile" });
    const result = observeHandoff([invisible, visible], []);
    assert.equal(result.human_needed, true);
    assert.equal(result.human_needed_reason, "challenge");
});

test("requests handoff for a visible widget in an open shadow root", () => {
    const host = handoffElement();
    const widget = handoffElement({ className: "cf-turnstile" });
    host.shadowRoot = handoffDocument([widget], []);
    const result = observeHandoff([], [], [host]);
    assert.equal(result.human_needed, true);
    assert.equal(result.human_needed_reason, "challenge");
});

function handoffFrame(childDocument, options = {}) {
    return Object.assign(handoffElement({ localName: "iframe", ...options }), {
        contentDocument: childDocument,
    });
}

function handoffShadow(root) {
    return Object.assign(handoffElement(), { shadowRoot: root });
}

test("checks a visible same-origin child frame using its own computed style", () => {
    const widget = handoffElement({
        className: "cf-turnstile",
        style: { visibility: "hidden" },
    });
    const frame = handoffFrame(handoffDocument([widget], []));
    frame.contentWindow = {
        getComputedStyle(element) {
            assert.equal(this, frame.contentWindow);
            assert.equal(element, widget);
            return { display: "block", visibility: "visible", opacity: "1" };
        },
    };
    const result = observeHandoff([], [], [frame]);
    assert.equal(result.human_needed, true);
    assert.equal(result.human_needed_reason, "challenge");
});

test("skips inaccessible and hidden child documents", () => {
    const unreadable = handoffElement({ localName: "iframe" });
    Object.defineProperty(unreadable, "contentDocument", {
        get() { throw new Error("cross-origin frame"); },
    });
    const missing = handoffFrame(null, { localName: "frame" });
    const widget = handoffElement({ className: "cf-turnstile" });
    const hidden = handoffFrame(handoffDocument([widget], []), { style: { display: "none" } });
    const roots = [unreadable, missing, hidden];
    const result = observeHandoff([], [], roots);
    assert.equal(result.human_needed, false);
    assert.equal(result.human_needed_reason, null);
    assert.equal(observeHandoff([], [], [...roots, handoffFrame(handoffDocument([widget], []))]).human_needed, true);
});

test("preserves marker exclusions in open shadow roots and child frames", () => {
    for (const options of [
        { attributes: { hidden: "" } },
        { attributes: { "data-size": "invisible" } },
        { parent: handoffElement({ className: "grecaptcha-badge" }) },
        { width: 0 },
        { height: 0 },
        { style: { display: "none" } },
        { style: { visibility: "hidden" } },
        { style: { opacity: "0" } },
        { localName: "button", className: "g-recaptcha" },
        { localName: "input", className: "g-recaptcha" },
    ]) {
        const widget = handoffElement({ className: "cf-turnstile", ...options });
        const root = handoffDocument([widget], []);
        for (const element of [handoffShadow(root), handoffFrame(root)]) {
            const result = observeHandoff([], [], [element]);
            assert.equal(result.human_needed, false, JSON.stringify(options));
            assert.equal(result.human_needed_reason, null);
        }
    }
});

test("resolves a relative provider iframe URL against the nested document", () => {
    const provider = handoffElement({ localName: "iframe", attributes: { src: "anchor" } });
    const child = handoffDocument([], [provider]);
    child.baseURI = "https://www.google.com/recaptcha/api2/";
    assert.equal(observeHandoff([], [], [handoffFrame(child)]).human_needed, true);

    const shadow = handoffDocument([], [provider]);
    const host = handoffShadow(shadow);
    host.ownerDocument = child;
    shadow.host = host;
    assert.equal(observeHandoff([], [], [host]).human_needed, true);
});

test("checks roots at depth four and stops before deeper shadow roots", () => {
    const widget = handoffElement({ className: "cf-turnstile" });
    let element = handoffShadow(handoffDocument([widget], []));
    for (let depth = 1; depth < 34; depth++) {
        if (depth === 4) assert.equal(observeHandoff([], [], [element]).human_needed, true);
        element = handoffShadow(handoffDocument([], [], [element]));
    }
    assert.equal(observeHandoff([], [], [element]).human_needed, false);
});

test("counts the top document toward the 32-root limit", () => {
    const emptyHosts = Array.from({ length: 31 }, () => handoffShadow(handoffDocument([], [])));
    const widget = handoffElement({ className: "cf-turnstile" });
    const challengeHost = handoffShadow(handoffDocument([widget], []));
    assert.equal(observeHandoff([], [], [...emptyHosts.slice(1), challengeHost]).human_needed, true);
    assert.equal(observeHandoff([], [], [...emptyHosts, challengeHost]).human_needed, false);
});

test("continues with sibling roots when a nested DOM API is unavailable", () => {
    const missingApi = handoffShadow(handoffDocument([], []));
    missingApi.shadowRoot.querySelectorAll = undefined;
    const widget = handoffElement({ className: "cf-turnstile" });
    const visible = handoffShadow(handoffDocument([widget], []));
    assert.equal(observeHandoff([], [], [missingApi]).human_needed, false);
    assert.equal(observeHandoff([], [], [missingApi, visible]).human_needed, true);
});

test("bounds shadow host discovery to 20,000 element visits", () => {
    let reads = 0;
    const element = {
        get shadowRoot() {
            reads++;
            return null;
        },
    };
    const result = observeHandoff([], [], Array(50_001).fill(element));
    assert.equal(result.human_needed, false);
    assert.ok(reads <= 20_000, `shadowRoot reads ${reads}`);
});

test("checks a visible same-origin iframe's computed style once", () => {
    const frame = handoffFrame(handoffDocument([], []), {
        attributes: { src: "/fixture" },
    });
    let reads = 0;
    const result = vm.runInNewContext(`${script.trim()}(null)`, {
        URL,
        document: handoffDocument([], [frame]),
        getComputedStyle(element) {
            if (element === frame) reads++;
            return element.style;
        },
    });
    assert.equal(result.human_needed, false);
    assert.equal(reads, 1);
});

test("discovers a child frame beyond the shadow host visit budget", () => {
    const widget = handoffElement({ className: "cf-turnstile" });
    const frame = handoffFrame(handoffDocument([widget], []));
    const elements = [...Array(25_000).fill(handoffElement()), frame];
    assert.equal(observeHandoff([], [], elements).human_needed, true);
});

test("checks provider frame origins in already queued roots when the root cap is full", () => {
    const provider = handoffElement({
        localName: "iframe", attributes: { src: "https://challenges.cloudflare.com/fixture" },
    });
    const emptyHosts = Array.from({ length: 30 }, () => handoffShadow(handoffDocument([], [])));
    const providerHost = handoffShadow(handoffDocument([], [provider]));
    assert.equal(observeHandoff([], [], [...emptyHosts, providerHost]).human_needed, true);
});

test("admits the first child in document order when only one root slot remains", () => {
    const emptyHosts = Array.from({ length: 30 }, () => handoffShadow(handoffDocument([], [])));
    const widget = handoffElement({ className: "cf-turnstile" });
    const shadow = handoffShadow(handoffDocument([widget], []));
    const frame = handoffFrame(handoffDocument([], []));
    for (const [children, expected] of [[[shadow, frame], true], [[frame, shadow], false]]) {
        const elements = [...emptyHosts, ...children];
        for (const [index, element] of elements.entries()) {
            element.compareDocumentPosition = other => index < elements.indexOf(other) ? 4 : 2;
        }
        assert.equal(observeHandoff([], [], elements).human_needed, expected);
    }
});

for (const moveAfterApply of [false, true]) {
    test(moveAfterApply ? "media movement after detector edits refuses capture"
        : "detector edits that reflow media move its cover", () => {
        const text = "[publication site] Sample Person";
        const replacement = "[publication site] [person]";
        const expression = `${script.trim()}([], "restoreFixture", "(?!)", "(?!)", true, false)`;
        let offset = 0;
        const page = evaluate({
            text, elements: [{ localName: "img", initialColor: "blue" }],
        }, expression, undefined, ({ elements: [, image], rendered }) => {
            image.getBoundingClientRect = () => ({
                left: 20 + rendered().length * 8 + offset, top: 10, width: 120, height: 40,
            });
        });
        assert.equal(page.report.ok, true);
        const restore = page.context.restoreFixture;
        const result = restore.applyDetector([replacement]);
        assert.equal(result.rendered, replacement, result.guard);
        assert.equal(page.overlays.size, 1);
        if (moveAfterApply) offset = 30;
        assert.equal(restore.checkDetector("pre_capture"),
            moveAfterApply ? "post_apply_check_failed:mask_check_failed:media" : true);
        const outcome = restore.outcome();
        assert.equal(outcome.undo, true);
        assert.equal(outcome.reason, moveAfterApply ? "integrity:mask_check_failed:media" : "ok");
        assert.equal(page.rendered(), text);
        assert.equal(page.overlays.size, 0);
        const image = page.elements[1];
        assert.equal(image.style.getPropertyValue("visibility"), "");
        assert.equal(image.style.getPropertyValue("opacity"), "");
        assert.equal(image.style.getPropertyValue("color"), "blue");
    });
}
