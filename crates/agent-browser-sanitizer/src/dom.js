((patterns, key, placeholders = "(?!)", phoneFormat = "(?!)") => {
    const changes = [];
    const expected = new Set();
    const originals = new Set();
    const visibleText = [];
    const roots = [document];
    const expressions = patterns.map(([replacement, source, domain, validator, operator]) =>
        [replacement, new RegExp(source, "gi"), domain, validator, operator]
    );
    const protectedPlaceholders = new RegExp(placeholders, "gi");
    const phone = new RegExp(phoneFormat);
    const valid = (validator, value, start, text) => {
        if (validator !== "phone" && validator !== "card") return value.length !== 0;
        const end = start + value.length;
        const before = text.slice(0, start);
        const after = text.slice(end);
        if (/[\p{Alphabetic}\p{Number}/$+\-]$|[0-9]:$/u.test(before)
            || /^[\p{Alphabetic}\p{Number}/$+\-]|^:[0-9]/u.test(after)) return false;
        const digits = value.replace(/[^0-9]/g, "");
        if (validator === "phone") {
            return digits.length >= 10 && digits.length <= 15 && phone.test(value);
        }
        if (digits.length < 13 || digits.length > 19 || /[^0-9 -]/.test(value)) return false;
        let sum = 0;
        for (let index = digits.length - 1; index >= 0; index--) {
            const digit = Number(digits[index]);
            const doubled = digit * 2;
            sum += (digits.length - 1 - index) % 2 === 0
                ? digit
                : Math.floor(doubled / 10) + doubled % 10;
        }
        return sum % 10 === 0;
    };
    const replace = (text, expression, onMatch) => {
        const [replacement, pattern, domain, validator, operator] = expression;
        const ranges = operator && text.includes("[") ? text.matchAll(protectedPlaceholders) : [];
        const protectedMatches = ranges[Symbol.iterator]();
        let protectedMatch = protectedMatches.next().value;
        return text.replace(pattern, (match, ...groups) => {
            const delimiter = domain ? groups[0] : "";
            let start = groups.at(-2) + delimiter.length;
            const original = match.slice(delimiter.length);
            if (!valid(validator, original, start, text)) return match;
            const end = start + original.length;
            let output = delimiter;
            const emit = stop => {
                if (start < stop) {
                    onMatch(text.slice(start, stop), replacement);
                    output += replacement;
                }
            };
            while (protectedMatch && protectedMatch.index < end) {
                const protectedEnd = protectedMatch.index + protectedMatch[0].length;
                if (protectedEnd > start) {
                    emit(protectedMatch.index);
                    output += text.slice(Math.max(start, protectedMatch.index), Math.min(end, protectedEnd));
                    start = protectedEnd;
                }
                if (protectedEnd > end) break;
                protectedMatch = protectedMatches.next().value;
            }
            emit(end);
            return output;
        });
    };
    const hasMatch = value => expressions.some(expression => {
        let found = false;
        replace(value, expression, () => { found = true; });
        return found;
    });
    let pending = true;
    const restore = () => {
        if (!pending) return;
        pending = false;
        delete globalThis[key];
        for (const { node, property, previous, next } of changes) {
            if (node[property] === next) node[property] = previous;
        }
    };
    const consider = (node, property) => {
        const previous = node[property];
        if (typeof previous !== "string") return;
        let next = previous;
        for (const expression of expressions) {
            next = replace(next, expression, (original, replacement) => {
                originals.add(original);
                expected.add(replacement);
            });
        }
        if (next !== previous) changes.push({ node, property, previous, next });
    };
    const visible = element => {
        const style = element.ownerDocument.defaultView.getComputedStyle(element);
        return element.getClientRects().length !== 0 && style.visibility === "visible";
    };
    try {
        for (const root of roots) {
            if (root.nodeType === 9 && !root.body) return { ok: false };
            const walker = document.createTreeWalker(root, NodeFilter.SHOW_ELEMENT | NodeFilter.SHOW_TEXT);
            for (let node = walker.nextNode(); node; node = walker.nextNode()) {
                if (node.nodeType === Node.TEXT_NODE) {
                    const parent = node.parentElement;
                    if (parent && !parent.closest("script,style,noscript,template") && visible(parent)) {
                        visibleText.push(node);
                        consider(node, "data");
                    }
                    continue;
                }
                if (!visible(node)) continue;
                const tag = node.localName;
                if (["canvas", "img", "image", "video", "object", "embed"].includes(tag)
                    || (tag === "input" && node.type === "image")) return { ok: false };
                if (["iframe", "frame"].includes(tag)) {
                    if (!node.contentDocument) return { ok: false };
                    roots.push(node.contentDocument);
                }
                if (node.shadowRoot) roots.push(node.shadowRoot);
                const view = node.ownerDocument.defaultView;
                const style = view.getComputedStyle(node);
                if ([style.backgroundImage, style.maskImage, style.borderImageSource, style.listStyleImage]
                    .some(value => value && /url\(/i.test(value))) return { ok: false };
                for (const pseudo of ["::before", "::after"]) {
                    const content = view.getComputedStyle(node, pseudo).content;
                    if (content && !["none", "normal", '""', "''"].includes(content)) return { ok: false };
                }
                if (tag === "input" && node.type !== "password") {
                    // Programmatic edits to form values can affect a running page.
                    if ([node.value, node.placeholder].some(hasMatch)) return { ok: false };
                }
                if (tag === "textarea" && [node.value, node.placeholder].some(hasMatch)) {
                    return { ok: false };
                }
            }
        }
        globalThis[key] = restore;
        // Backstop restoration if cancellation discards a pending transport call.
        setTimeout(restore, 45000);
        for (const { node, property, next } of changes) node[property] = next;
        const rendered = roots.filter(root => root.nodeType === 9).map(root => root.body.innerText);
        // Per-node edits miss values split across adjacent elements or lines.
        // Re-check the rendered, concatenated text, also with line breaks next
        // to '@' or '.' removed, and fail closed if any rule still matches.
        const joinSplitLines = value =>
            value.replace(/\s*\n\s*([@.])/g, "$1").replace(/([@.])\s*\n\s*/g, "$1");
        if (rendered.flatMap(value => [value, joinSplitLines(value)]).some(hasMatch)) {
            restore();
            return { ok: false };
        }
        const text = rendered.concat(visibleText.map(node => node.data)).join("\n");
        return { ok: true, expected: [...expected], originals: [...originals], text };
    } catch (_) {
        restore();
        return { ok: false };
    }
})
