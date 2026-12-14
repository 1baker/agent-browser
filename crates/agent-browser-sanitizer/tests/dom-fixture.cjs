const fs = require("node:fs");
const vm = require("node:vm");
const fixtures = require("./fixtures.json");

function makePage(fixture) {
    const document = {
        nodeType: 9,
        defaultView: {
            getComputedStyle: () => ({ visibility: "visible", content: "none" }),
        },
        createTreeWalker(root) {
            let index = 0;
            return { nextNode: () => root.nodes[index++] };
        },
    };
    const makeElement = localName => ({
        nodeType: 1,
        ownerDocument: document,
        localName,
        closest: () => null,
        getClientRects: () => fixture.displayNone ? [] : [1],
    });
    const tag = fixture.tag ?? "span";
    const element = makeElement(tag);
    const parts = fixture.parts ?? [fixture.text.repeat(fixture.repeat ?? 1)];
    const textNodes = parts.map((data, index) => ({
        nodeType: 3,
        data,
        parentElement: index === 0 && tag !== "iframe" ? element : makeElement("span"),
    }));
    if (tag === "input" || tag === "textarea") {
        Object.assign(element, { type: "text", value: fixture.text, placeholder: "" });
    }
    if (fixture.attribute) element[fixture.attribute] = fixture.text;

    const rendersText = !fixture.displayNone && !fixture.attribute
        && !["img", "canvas", "input", "textarea"].includes(tag);
    const nodes = rendersText
        ? textNodes.flatMap(text => [text.parentElement, text])
        : [element];
    const rendered = () => rendersText ? textNodes.map(node => node.data).join(fixture.separator ?? "") : "";
    if (tag === "iframe") {
        element.contentDocument = {
            nodeType: 9,
            body: { get innerText() { return rendered(); } },
            nodes,
        };
        document.nodes = [element];
    } else {
        document.nodes = nodes;
    }
    document.body = { get innerText() { return tag === "iframe" ? "" : rendered(); } };
    return { document, rendered };
}

function evaluate(fixture, expression) {
    const page = makePage(fixture);
    let restore;
    const context = vm.createContext({
        document: page.document,
        Node: { TEXT_NODE: 3 },
        NodeFilter: { SHOW_ELEMENT: 1, SHOW_TEXT: 4 },
        setTimeout: callback => { restore = callback; },
    });
    const report = vm.runInContext(expression, context);
    return { report, rendered: page.rendered, restore: () => restore?.() };
}

if (require.main === module) {
    const input = fs.readFileSync(0, "utf8");
    if (process.argv[2] === "--vectors") {
        const { expression, inputs } = JSON.parse(input);
        const results = inputs.map(text => {
            const page = evaluate({ text }, expression);
            const rendered = page.rendered();
            page.restore();
            return { report: page.report, rendered, restored: page.rendered() };
        });
        process.stdout.write(JSON.stringify(results));
    } else {
        const fixture = process.argv[2] === "numeric-baseline"
            ? require("./numeric-page.json")
            : fixtures.find(fixture => fixture.id === process.argv[2]);
        if (!fixture) throw new Error("Unknown Sanitizer fixture");
        const { report } = evaluate(fixture, input);
        process.stdout.write(JSON.stringify(report));
    }
}

module.exports = { evaluate, fixtures };
