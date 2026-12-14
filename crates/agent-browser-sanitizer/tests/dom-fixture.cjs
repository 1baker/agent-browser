const fs = require("node:fs");
const vm = require("node:vm");
const fixtures = require("./fixtures.json");

function makePage(fixture) {
    const overlays = new Set();
    let sheets = [];
    const document = {
        nodeType: 9,
        get adoptedStyleSheets() { return sheets; },
        set adoptedStyleSheets(value) {
            sheets = value;
            if (fixture.failSheet && sheets.length) throw new Error("fixture sheet adoption failure");
        },
        defaultView: {
            CSSStyleSheet: class {
                replaceSync(text) { this.text = text; }
            },
            getComputedStyle(node, pseudo) {
                const style = node.style;
                const value = name => style.getPropertyValue(name);
                const suppressed = pseudo && sheets.some(sheet =>
                    [...node.attributes].some(([name, value]) =>
                        value.split(" ").includes(pseudo.slice(2))
                        && sheet.text.includes(`[${name}~="${pseudo.slice(2)}"]${pseudo}`)));
                return {
                    visibility: value("visibility") || "visible",
                    opacity: value("opacity") || "1",
                    backgroundColor: value("background-color") || "rgba(0, 0, 0, 0)",
                    backgroundImage: pseudo ? "none" : value("background-image") || node.backgroundImage || "none",
                    getPropertyValue: name => name === "background-image" && !pseudo
                        ? value(name) || node.backgroundImage || "none" : value(name) || "none",
                    content: pseudo && !suppressed ? node[pseudo] || "none" : "none",
                };
            },
        },
        createTreeWalker(root) {
            let index = 0;
            return { nextNode: () => root.nodes[index++] };
        },
    };
    const makeElement = localName => {
        const attributes = new Map();
        const properties = new Map();
        const saveStyle = () => attributes.set("style", JSON.stringify([...properties]));
        const loadStyle = text => {
            properties.clear();
            for (const [name, declaration] of JSON.parse(text)) properties.set(name, declaration);
        };
        const style = {
            get cssText() { return JSON.stringify([...properties]); },
            set cssText(value) {
                loadStyle(value);
                saveStyle();
            },
            setProperty(name, value, priority) {
                properties.set(name, [value, priority]);
                saveStyle();
            },
            getPropertyValue: name => properties.get(name)?.[0] ?? "",
            getPropertyPriority: name => properties.get(name)?.[1] ?? "",
            removeProperty(name) {
                properties.delete(name);
                saveStyle();
            },
        };
        const node = {
            nodeType: 1,
            attributes,
            style,
            ownerDocument: document,
            localName,
            parentNode: null,
            closest: () => null,
            getClientRects: () => fixture.displayNone ? [] : [1],
            getBoundingClientRect: () => ({ left: 20, top: 10, width: 120, height: 40 }),
            getRootNode: () => document,
            hasAttribute: name => attributes.has(name),
            getAttribute: name => attributes.get(name) ?? null,
            setAttribute(name, value) {
                attributes.set(name, value);
                if (name === "style") loadStyle(value);
            },
            removeAttribute(name) {
                attributes.delete(name);
                if (name === "style") properties.clear();
            },
            appendChild(child) {
                overlays.add(child);
                child.parentNode = node;
                child.remove = () => {
                    overlays.delete(child);
                    child.parentNode = null;
                };
            },
        };
        if (localName === "div") {
            node.getBoundingClientRect = () => {
                const pixel = (name, fallback) => style.getPropertyValue(name)
                    ? parseFloat(style.getPropertyValue(name)) : fallback;
                return {
                    left: pixel("left", 20), top: pixel("top", 10),
                    width: pixel("width", 120), height: pixel("height", 40),
                };
            };
        }
        return node;
    };
    document.createElement = makeElement;
    document.documentElement = makeElement("html");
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
    const extra = (fixture.elements ?? []).map(spec => {
        const node = Object.assign(makeElement(spec.localName), spec);
        if (spec.rect) node.getBoundingClientRect = () => spec.rect;
        if (spec.initialColor) node.style.setProperty("color", spec.initialColor, "important");
        return node;
    });
    nodes.push(...extra);
    if (tag === "iframe") {
        element.contentDocument = {
            nodeType: 9,
            defaultView: document.defaultView,
            body: { get innerText() { return rendered(); } },
            nodes,
        };
        for (const node of nodes) {
            if (node.nodeType === 1) node.ownerDocument = element.contentDocument;
        }
        document.nodes = [element];
    } else {
        document.nodes = nodes;
    }
    document.body = { get innerText() { return tag === "iframe" ? "" : rendered(); } };
    return { document, rendered, elements: [element, ...extra], overlays };
}

function evaluate(fixture, expression, duringCapture, configure) {
    const page = makePage(fixture);
    configure?.(page);
    let restore;
    const context = vm.createContext({
        document: page.document,
        Node: { TEXT_NODE: 3 },
        NodeFilter: { SHOW_ELEMENT: 1, SHOW_TEXT: 4 },
        setTimeout: callback => { restore = callback; },
        clearTimeout: () => {},
    });
    const report = vm.runInContext(expression, context);
    if (report.ok) duringCapture?.(page);
    return { ...page, report, restore: () => restore?.() };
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
