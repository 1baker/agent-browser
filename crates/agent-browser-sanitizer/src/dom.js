((patterns, key, placeholders = "(?!)", phoneFormat = "(?!)", detect = false, viewportOnly = false, maskResetText = false) => {
    const challengePresent = () => {
        const visibleWidget = (element, view) => {
            if (element.closest('[hidden], [data-size="invisible"], .grecaptcha-badge')
                || !(element.offsetWidth > 0 && element.offsetHeight > 0)) return false;
            const style = typeof view?.getComputedStyle === "function"
                ? view.getComputedStyle(element) : globalThis.getComputedStyle(element);
            return style.display !== "none" && style.visibility === "visible" && style.opacity !== "0"
                && (element.checkVisibility?.({ checkOpacity: true }) ?? true);
        };
        const markers = ".g-recaptcha, .h-captcha, .cf-turnstile, [role='dialog'][data-captcha]";
        // Detect visible challenges in open shadow roots and readable same-origin frames.
        const maxRoots = 32;
        const maxDepth = 4;
        const maxElementVisits = 20_000;
        let remainingElementVisits = maxElementVisits;
        const roots = [{ root: globalThis.document, view: globalThis, depth: 0 }];
        for (const { root, view, depth } of roots) {
            try {
                for (const element of root.querySelectorAll(markers)) {
                    if ((element.localName === "button" || element.localName === "input")
                        && element.classList.contains("g-recaptcha")) continue;
                    if (visibleWidget(element, view)) return true;
                }
                const available = depth < maxDepth ? maxRoots - roots.length : 0;
                const frames = [];
                for (const frame of root.querySelectorAll("iframe, frame")) {
                    if (!visibleWidget(frame, view)) continue;
                    const src = frame.localName === "iframe" ? frame.getAttribute("src") : null;
                    if (src !== null) {
                        try {
                            const url = new URL(src, (root.host?.ownerDocument ?? root).baseURI);
                            if (url.origin === "https://challenges.cloudflare.com"
                                || url.origin === "https://newassets.hcaptcha.com"
                                || ((url.origin === "https://www.google.com" || url.origin === "https://www.recaptcha.net")
                                    && url.pathname.startsWith("/recaptcha/")
                                    && url.searchParams.get("size") !== "invisible")) return true;
                        } catch {
                            // An invalid provider URL does not prevent checking the child document.
                        }
                    }
                    if (frames.length >= available) continue;
                    try {
                        const childDocument = frame.contentDocument;
                        if (childDocument) {
                            frames.push({ element: frame, root: childDocument, view: frame.contentWindow, depth: depth + 1 });
                        }
                    } catch {
                        // Cross-origin frame documents are inaccessible.
                    }
                }
                const shadows = [];
                if (available > 0 && remainingElementVisits > 0) {
                    for (const element of root.querySelectorAll("*")) {
                        if (remainingElementVisits === 0 || shadows.length === available) break;
                        remainingElementVisits--;
                        const shadowRoot = element.shadowRoot;
                        if (shadowRoot) shadows.push({ element, root: shadowRoot, view, depth: depth + 1 });
                    }
                }
                const children = [...frames, ...shadows];
                if (frames.length && shadows.length) {
                    // Only candidates that could fit in the queue need ordering.
                    const following = 4; // Node.DOCUMENT_POSITION_FOLLOWING
                    children.sort((left, right) => left.element === right.element ? 0
                        : left.element.compareDocumentPosition(right.element) & following ? -1 : 1);
                }
                roots.push(...children.slice(0, available));
            } catch {
                // Missing DOM APIs make this root a negative observation.
            }
        }
        return false;
    };
    const humanNeeded = challengePresent();
    const handoff = { human_needed: humanNeeded, human_needed_reason: humanNeeded ? "challenge" : null };
    if (patterns === null) return handoff;

    const getter = (prototype, property) => Object.getOwnPropertyDescriptor(prototype, property).get;
    const ownerDocument = getter(Node.prototype, "ownerDocument");
    const defaultView = getter(Document.prototype, "defaultView");
    const activeElement = getter(Document.prototype, "activeElement");
    const isContentEditable = getter(HTMLElement.prototype, "isContentEditable");
    const contains = Node.prototype.contains;
    const localName = getter(Element.prototype, "localName");
    const inputType = getter(HTMLInputElement.prototype, "type");
    const inputValue = getter(HTMLInputElement.prototype, "value");
    const inputPlaceholder = getter(HTMLInputElement.prototype, "placeholder");
    const textareaValue = getter(HTMLTextAreaElement.prototype, "value");
    const textareaPlaceholder = getter(HTMLTextAreaElement.prototype, "placeholder");
    const getClientRects = Element.prototype.getClientRects;
    const getComputedStyle = globalThis.getComputedStyle;
    const changes = [];
    const masks = [];
    const paintMasks = [];
    const repositionCovers = [];
    const pseudoRoots = new Set();
    const undo = [];
    const checks = [];
    const textUndo = new Map();
    const styleOwnership = [];
    const imageProperties = [
        "background-image", "mask-image", "border-image-source", "list-style-image",
        "-webkit-mask-box-image-source",
    ];
    const expected = new Set();
    const originals = new Set();
    const visibleText = [];
    const maskedTextParents = new Set();
    const roots = [document];
    const expressions = patterns.map(([replacement, source, domain, validator, operator]) => {
        // Approved literals carry Rust's leading case-insensitive flag. The DOM
        // engine already applies it through the JavaScript RegExp flags.
        const pattern = source.startsWith("(?i)") ? source.slice(4) : source;
        return [replacement, new RegExp(pattern, "gi"), domain, validator, operator];
    });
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
    const joinSplitLines = value =>
        value.replace(/\s*\n\s*([@.])/g, "$1").replace(/([@.])\s*\n\s*/g, "$1");
    let pending = true;
    const attempt = action => {
        try {
            return action();
        } catch (_) {
            return false;
        }
    };
    // Keep names closed on both sides of the capture boundary. Custom element
    // names and exception messages can contain page data.
    const undoTags = new Set([
        "a", "article", "body", "button", "canvas", "div", "em", "form", "html",
        "iframe", "img", "input", "label", "li", "main", "p", "section", "span",
        "strong", "style", "svg", "textarea", "video",
    ]);
    const domExceptionNames = new Set(["NotSupportedError", "InvalidStateError", "NoModificationAllowedError",
        "NotFoundError", "SecurityError", "HierarchyRequestError"]);
    const exceptionKind = exception => {
        const constructor = attempt(() => exception?.constructor?.name);
        if (constructor === "DOMException") {
            const name = attempt(() => exception.name);
            return domExceptionNames.has(name) ? "DOMException:" + name : "DOMException";
        }
        return ["Error", "TypeError", "RangeError", "ReferenceError", "SyntaxError"].includes(constructor)
            ? constructor : "other_exception";
    };
    const registerUndo = (kind, target, action) => undo.push({ kind, target, action });
    const registerTextUndo = (node, property, previous, next) => {
        const ownership = () => {
            if (node.isConnected === false) return "undo:disconnected";
            const current = node[property];
            return current !== next && current !== previous ? "undo:page_rewrote" : null;
        };
        textUndo.set(node, {
            property, ownership,
            satisfied: () => node.isConnected === true && node[property] === next,
        });
        registerUndo(property === "value" ? "value" : "text", node, () => {
            const reason = ownership();
            if (reason) return reason;
            if (node[property] !== next) return node[property] === previous;
            node[property] = previous;
            return node[property] === previous;
        });
        return ownership;
    };
    const finishRestore = (captureOriginals) => {
        if (!pending) return { reason: "missing", undo: false };
        pending = false;
        clearTimeout(timer);
        delete globalThis[key];
        // Check before undo, but attempt every undo even on integrity failure.
        const supersedingTextEdit = (ownership, text) => {
            const latest = text && textUndo.get(text.node);
            return latest && latest.property === text.property && latest.ownership !== ownership
                ? latest : null;
        };
        const failed = checks.filter(([reason, check, , ownership, text]) => {
            if (attempt(check)) return false;
            // A still-applied later edit can account for the older rule value.
            // Its own integrity check and reverse undo remain authoritative.
            const latest = reason === "text_check_failed" && supersedingTextEdit(ownership, text);
            return !latest || attempt(latest.satisfied) !== true;
        });
        const rescannable = failed.every(([, , , ownership]) =>
            ownership && typeof attempt(ownership) === "string");
        const textOwnershipLoss = Array.from(textUndo.values())
            .some(({ ownership }) => typeof attempt(ownership) === "string");
        const rewrittenStyles = new Set();
        for (const [node, ownership] of styleOwnership) {
            if (attempt(ownership) === "undo:page_rewrote") rewrittenStyles.add(node);
        }
        const styleOwnershipLoss = rewrittenStyles.size > 0;
        const shouldVerifyScope = rescannable
            && (textOwnershipLoss || styleOwnershipLoss)
            && (!styleOwnershipLoss || failed.length === 0);
        const scope = shouldVerifyScope
            ? attempt(() => verifyReplacementScope(captureOriginals, rewrittenStyles))
            : null;
        const scopeFailure = shouldVerifyScope ? scope?.reason ?? "scan_error" : "not_run";
        const scopeVerified = shouldVerifyScope && scopeFailure === "none";
        const styleScopeRefusal = styleOwnershipLoss && shouldVerifyScope && !scopeVerified
            && scopeFailure !== "scan_error";
        const resetText = failed.filter(([reason]) => reason === "text_check_failed");
        const retry = styleScopeRefusal || (failed.length > 0 && (!resetText.length
            || resetText.every(([, , eligibleReset]) => attempt(() => eligibleReset?.()) === true)));
        const scopeDetail = {
            rescannable, textOwnershipLoss, styleOwnershipLoss, replacementScopeClean: scopeVerified,
            failedChecks: failed.slice(0, 16).map(([reason]) => reason),
            scopeFailure,
            scopeUnderRewrittenStyle: scope?.underRewrittenStyle ?? 0,
            retry,
            textResetToOriginal: Math.min(16, resetText.filter(([, , , , text]) =>
                text && attempt(() => text.node[text.property] === text.previous) === true).length),
            supersededChecks: Math.min(16, failed.filter(([, , , ownership, text]) =>
                supersedingTextEdit(ownership, text)).length),
            duplicateStyleRegistrations: Math.min(16, styleOwnership.length
                - new Set(styleOwnership.map(([node]) => node)).size),
            parentStyleRewritten: Math.min(16, resetText.filter(([, , , , text]) =>
                text && rewrittenStyles.has(attempt(() => text.node.parentElement))).length),
        };
        const failures = [];
        const undoDetails = [];
        let truncated = 0;
        for (let ordinal = undo.length - 1; ordinal >= 0; ordinal--) {
            const { kind, target, action } = undo[ordinal];
            let result;
            let error = "returned_false";
            try {
                result = action();
            } catch (exception) {
                result = false;
                error = exceptionKind(exception);
            }
            if (result === true) continue;
            if (result === "undo:page_rewrote" || result === "undo:style_mismatch"
                || result === "undo:disconnected") error = result;
            failures.push(result);
            if (undoDetails.length === 16) {
                truncated++;
                continue;
            }
            const tag = attempt(() =>
                localName.call(target.nodeType === 3 ? target.parentElement : target).toLowerCase());
            undoDetails.push({
                kind, error, connected: attempt(() => target.isConnected) === true,
                tag: undoTags.has(tag) ? tag : "other", ordinal,
            });
        }
        if (failures.some(reason => reason !== "undo:disconnected" && reason !== "undo:page_rewrote")) {
            return { reason: "undo:failed", undo: false, undoDetails, truncated, scopeDetail: { ...scopeDetail, retry: false } };
        }
        if (failures.length) {
            return {
                reason: failures.includes("undo:disconnected") ? "undo:disconnected" : "undo:page_rewrote",
                undo: false,
                scopeVerified,
                retry,
                scopeDetail,
                undoDetails,
                truncated,
            };
        }
        if (!failed.length) return { reason: "ok", undo: true };
        return {
            reason: `integrity:${resetText.length ? "text_check_failed" : failed[0][0]}`,
            undo: true,
            retry,
            scopeDetail,
        };
    };
    const restore = () => finishRestore().reason === "ok";
    restore.outcome = finishRestore;
    let timer;
    const computed = (node, pseudo) => getComputedStyle.call(globalThis, node, pseudo);
    const viewOf = node => defaultView.call(ownerDocument.call(node));
    const suppressStyle = (node, declarations) => {
        const previous = node.getAttribute("style");
        const originalCss = node.style.cssText;
        const properties = Object.keys(declarations).map(name => [
            name, node.style.getPropertyValue(name), node.style.getPropertyPriority(name),
        ]);
        let applied = previous;
        const ownership = () => node.getAttribute("style") !== applied ? "undo:page_rewrote" : null;
        styleOwnership.push([node, ownership]);
        registerUndo("style", node, () => {
            const reason = ownership();
            if (reason) {
                // Preserve page edits to unrelated declarations.
                for (const [name, value, priority] of properties) {
                    if (node.style.getPropertyValue(name) !== declarations[name]
                        || node.style.getPropertyPriority(name) !== "important") continue;
                    if (value) node.style.setProperty(name, value, priority);
                    else node.style.removeProperty(name);
                }
                return reason;
            }
            // Restore the CSSOM too. A page policy can block style attribute parsing.
            node.style.cssText = originalCss;
            if (previous === null) node.removeAttribute("style");
            else node.setAttribute("style", previous);
            return node.getAttribute("style") === previous && node.style.cssText === originalCss
                ? true : "undo:style_mismatch";
        });
        try {
            for (const [name, value] of Object.entries(declarations)) {
                node.style.setProperty(name, value, "important");
            }
        } finally {
            applied = node.getAttribute("style");
        }
    };
    const appendTemporary = (parent, node) => {
        registerUndo("mask_remove", node, () => {
            node.remove();
            return node.parentNode === null;
        });
        parent.appendChild(node);
    };
    const paintMediaMask = (node, kind, padding = 0) => {
        const owner = ownerDocument.call(node);
        const paintDocument = defaultView.call(owner) ? owner : document;
        const overlay = paintDocument.createElement("div");
        const color = "rgb(128, 128, 128)";
        const properties = {
            all: "initial", display: "block", position: "fixed",
            "z-index": "2147483647", "pointer-events": "none",
            "background-color": color,
        };
        for (const [name, value] of Object.entries(properties)) {
            overlay.style.setProperty(name, value, "important");
        }
        let bounds;
        const reposition = () => {
            const rect = node.getBoundingClientRect();
            // Round outwards so fractional CSS pixels cannot leave exposed edges.
            const left = Math.floor(rect.left - padding);
            const top = Math.floor(rect.top - padding);
            const width = Math.ceil(rect.left + rect.width + padding) - left;
            const height = Math.ceil(rect.top + rect.height + padding) - top;
            bounds = { left, top, width, height };
            for (const [name, value] of Object.entries(bounds)) {
                overlay.style.setProperty(name, `${value}px`, "important");
            }
        };
        reposition();
        repositionCovers.push(reposition);
        appendTemporary(paintDocument.documentElement, overlay);
        const check = () => {
            const style = computed(node);
            const paint = computed(overlay);
            const box = overlay.getBoundingClientRect();
            const { left, top, width, height } = bounds;
            const source = node.getBoundingClientRect();
            return style.visibility === "hidden" && style.opacity === "0"
                && paint.visibility === "visible" && paint.opacity === "1"
                && paint.backgroundColor === color && paint.backgroundImage === "none"
                && !["::before", "::after"].some(pseudo => generated(computed(overlay, pseudo).content))
                && overlay.parentNode === paintDocument.documentElement
                && box.left === left && box.top === top && box.width === width && box.height === height
                && source.left >= box.left && source.top >= box.top
                && source.left + source.width <= box.left + box.width
                && source.top + source.height <= box.top + box.height;
        };
        checks.push([`mask_check_failed:${kind}`, check]);
        return check;
    };
    const imageSources = style => imageProperties.filter(name => {
        const value = style.getPropertyValue(name);
        return value && value !== "none";
    });
    // Empty generated boxes can still paint their own CSS images.
    const generated = content => content && content !== "none" && content !== "normal";
    const suppressPseudo = (node, pseudos) => {
        const attribute = "data-ab-" + key.toLowerCase();
        if (node.hasAttribute(attribute)) throw new Error("mask attribute already present");
        registerUndo("attribute", node, () => {
            node.removeAttribute(attribute);
            return !node.hasAttribute(attribute);
        });
        node.setAttribute(attribute, pseudos.map(pseudo => pseudo.slice(2)).join(" "));
        const root = node.getRootNode();
        if (!pseudoRoots.has(root)) {
            // A constructed sheet is scoped to its document or shadow root.
            const sheet = new (viewOf(node).CSSStyleSheet)();
            sheet.replaceSync(["before", "after"].map(pseudo =>
                `[${attribute}~="${pseudo}"]::${pseudo} { transition: none !important; content: none !important; }`
            ).join("\n"));
            registerUndo("other", root, () => {
                root.adoptedStyleSheets = root.adoptedStyleSheets.filter(current => current !== sheet);
                return !root.adoptedStyleSheets.includes(sheet);
            });
            root.adoptedStyleSheets = [...root.adoptedStyleSheets, sheet];
            pseudoRoots.add(root);
        }
        checks.push(["mask_check_failed:pseudo", () =>
            pseudos.every(pseudo => computed(node, pseudo).content === "none")]);
    };
    const consider = (node, property) => {
        const previous = node[property];
        if (typeof previous !== "string") return;
        let next = previous;
        const replacements = new Set();
        for (const expression of expressions) {
            next = replace(next, expression, (original, replacement) => {
                originals.add(original);
                expected.add(replacement);
                replacements.add(replacement);
            });
        }
        if (next !== previous) changes.push({ node, property, previous, next, replacements });
    };
    const frameOwners = new Map();
    const maskedDocuments = new Set();
    const maskedElements = new Set();
    const maskElement = (node, kind) => {
        maskedElements.add(node);
        masks.push([kind, () => suppressStyle(node, {
            transition: "none", visibility: "hidden", opacity: "0",
        })]);
        paintMasks.push([kind, () => paintMediaMask(node, kind)]);
    };
    const maskedWithoutView = new Set();
    const isFrame = tag => tag === "iframe" || tag === "frame";
    const visible = element => {
        if (!viewOf(element)) {
            if (!maskedWithoutView.has(element)) {
                maskElement(element, isFrame(localName.call(element)) ? "frame" : "media");
                maskedWithoutView.add(element);
            }
            return false;
        }
        const style = computed(element);
        return getClientRects.call(element).length !== 0 && style.visibility === "visible";
    };
    const leafTags = new Set(["span", "p", "div", "strong", "b", "em", "small", "time", "label"]);
    const leafGuard = parent => {
        if (!parent?.isConnected) return "disconnected";
        if (!leafTags.has(localName.call(parent))) return "tag";
        if (!parent.childNodes?.length
            || Array.from(parent.childNodes).some(child => child.nodeType !== Node.TEXT_NODE)
            || parent.shadowRoot) return "multi_child";
        return null;
    };
    const leafPadding = parent => {
        const rect = parent.getBoundingClientRect();
        const padding = parseFloat(computed(parent).fontSize) / 2;
        return visible(parent) && [rect.left, rect.top, rect.width, rect.height, padding]
            .every(Number.isFinite) && rect.width > 0 && rect.height > 0 && padding > 0
            ? padding : null;
    };
    const maskedTextLeaves = new Map();
    const maskTextLeaf = (parent, padding) => {
        const kind = "detector_text";
        suppressStyle(parent, { transition: "none", visibility: "hidden", opacity: "0" });
        maskedTextLeaves.set(parent, paintMediaMask(parent, kind, padding));
        checks.push([`mask_check_failed:${kind}`, () => !leafGuard(parent)]);
    };
    const intersectsViewport = (rect, view, withMargin = false) => {
        const width = view?.innerWidth;
        const height = view?.innerHeight;
        const { left, top, right, bottom } = rect;
        // Uncertain geometry must keep the OCR expectation.
        const visual = view?.visualViewport;
        const x = visual?.offsetLeft ?? 0;
        const y = visual?.offsetTop ?? 0;
        const visualWidth = visual?.width ?? width;
        const visualHeight = visual?.height ?? height;
        if (![width, height, left, top, right, bottom, x, y, visualWidth, visualHeight]
            .every(Number.isFinite)) return true;
        // Keep the obligation if either viewport could contain the label.
        const minX = Math.min(0, x);
        const margin = withMargin ? Math.max(height, visualHeight) : 0;
        const minY = Math.min(0, y) - margin;
        const maxX = Math.max(width, x + visualWidth);
        const maxY = Math.max(height, y + visualHeight) + margin;
        return right > left && bottom > top
            && right > minX && bottom > minY && left < maxX && top < maxY;
    };
    const hiddenFromPaint = element => {
        if (computed(element).visibility !== "visible") return true;
        for (let ancestor = element; ancestor; ancestor = ancestor.assignedSlot
            ?? ancestor.parentElement ?? ancestor.getRootNode?.().host) {
            if (computed(ancestor).opacity === "0") return true;
        }
        return false;
    };
    const labelMayPaintInViewport = (node, label) => {
        if (!node.parentElement) return true;
        if (hiddenFromPaint(node.parentElement)) return false;
        const owner = ownerDocument.call(node.parentElement);
        for (let root = owner; root;) {
            if (maskedDocuments.has(root)) return false;
            const frame = frameOwners.get(root);
            if (!frame) break;
            if (hiddenFromPaint(frame)
                || !intersectsViewport(frame.getBoundingClientRect(), viewOf(frame))) return false;
            root = ownerDocument.call(frame);
        }
        const range = owner.createRange();
        const view = defaultView.call(owner);
        // Measure the label itself, since a text node can span the viewport edge.
        for (let index = node.data.indexOf(label); index !== -1;
            index = node.data.indexOf(label, index + label.length)) {
            range.setStart(node, index);
            range.setEnd(node, index + label.length);
            if (Array.from(range.getClientRects()).some(rect => intersectsViewport(rect, view))) return true;
        }
        return false;
    };
    const detectorTextMayPaint = (node, withMargin) => {
        const parent = node.parentElement;
        const owner = ownerDocument.call(parent);
        for (let root = owner; root;) {
            if (maskedDocuments.has(root)) return false;
            const frame = frameOwners.get(root);
            if (!frame) break;
            if (!intersectsViewport(frame.getBoundingClientRect(), viewOf(frame), withMargin)) return false;
            root = ownerDocument.call(frame);
        }
        const range = owner.createRange();
        range.selectNodeContents(node);
        return Array.from(range.getClientRects()).some(rect =>
            intersectsViewport(rect, defaultView.call(owner), withMargin));
    };
    const detectorProjection = (projectionRoots, viewport, withMargin = true) => {
        const nodes = [];
        const rendered = [];
        const offsets = [];
        const lineBreaks = [];
        let renderedLength = 0;
        const blockContainers = new Map();
        const isBlock = display => display && !display.startsWith("inline")
            && display !== "contents" && display !== "none";
        const blockContainer = element => {
            if (!blockContainers.has(element)) {
                let block = element;
                while (block && !isBlock(computed(block).display)) block = block.parentElement;
                blockContainers.set(element, block);
            }
            return blockContainers.get(element);
        };
        for (const root of projectionRoots) {
            if (maskedDocuments.has(root)) continue;
            const walker = document.createTreeWalker(root, NodeFilter.SHOW_ELEMENT | NodeFilter.SHOW_TEXT);
            let line = "";
            let previousBlock;
            const breakLine = () => {
                if (line) {
                    if (renderedLength) lineBreaks.push(renderedLength - 1);
                    rendered.push(line);
                    renderedLength += line.length + 1;
                }
                line = "";
            };
            for (let node; (node = walker.nextNode());) {
                if (node.nodeType !== Node.TEXT_NODE) {
                    if (line && (localName.call(node) === "br" || isBlock(computed(node).display))) breakLine();
                    continue;
                }
                const parent = node.parentElement;
                if (!parent || parent.closest("script,style,noscript,template")
                    || computed(parent).visibility !== "visible") continue;
                if (viewport ? !detectorTextMayPaint(node, withMargin) : !getClientRects.call(parent).length) {
                    if (node.data.trim()) breakLine();
                    continue;
                }
                const block = blockContainer(parent);
                if (block !== previousBlock) breakLine();
                previousBlock = block;
                nodes.push(node);
                offsets.push(renderedLength + line.length);
                line += node.data;
            }
            breakLine();
        }
        return { nodes, offsets, lineBreaks, rendered: rendered.join("\n") };
    };
    const detectorViewport = (withMargin = true) => detectorProjection(roots, true, withMargin);
    const viewportLabels = () => {
        const labels = new Set();
        for (const { node, replacements } of changes) {
            if (maskedTextParents.has(node.parentElement)) continue;
            for (const label of replacements) {
                if (!labels.has(label) && labelMayPaintInViewport(node, label)) labels.add(label);
            }
        }
        return [...labels].sort();
    };
    const controlMatches = (value, placeholder) => {
        if (typeof value !== "string" || typeof placeholder !== "string") throw new TypeError();
        return hasMatch(value) || hasMatch(placeholder);
    };
    const maskUnavailableFrame = (root, frame) => {
        if (frame.isConnected !== false && frame.contentDocument === root && defaultView.call(root)) return false;
        maskElement(frame, "frame");
        maskedDocuments.add(root);
        return true;
    };
    // Re-read the live scope before undo can put original text back. A known
    // root or protected surface may still be covered by its existing mask.
    const verifyReplacementScope = (detectorOriginals = [], rewrittenStyles) => {
        const tokens = [...originals, ...detectorOriginals].map(value => value.toLowerCase());
        const clean = value => typeof value === "string" && [value, joinSplitLines(value)].every(text => {
            const folded = text.toLowerCase();
            return !hasMatch(text) && tokens.every(token => !folded.includes(token));
        });
        const knownRoots = new Set(roots);
        const scan = report => {
            for (const root of roots) {
                const frame = frameOwners.get(root);
                if (frame && (!frame.isConnected || frame.contentDocument !== root)) {
                    if (report("frame", frame)) return;
                    continue;
                }
                if (maskedDocuments.has(root)) continue;
                if (!reason && root.nodeType === 9 && !clean(root.body?.innerText) && report("body_text")) return;
                const walker = document.createTreeWalker(root, NodeFilter.SHOW_ELEMENT | NodeFilter.SHOW_TEXT);
                let text = "";
                for (let node; (node = walker.nextNode());) {
                    if (node.isConnected === false) continue;
                    if (node.nodeType === Node.TEXT_NODE) {
                        if (node.parentElement?.closest("script,style,noscript,template")) continue;
                        const parent = node.parentElement;
                        const paintCheck = maskedTextLeaves.get(parent);
                        if (paintCheck && leafGuard(parent) === null && parent.childNodes.length === 1
                            && hiddenFromPaint(parent) && paintCheck()) continue;
                        if (!clean(node.data) && report("text_node", node)) return;
                        if (!reason) text += node.data;
                        continue;
                    }
                    const failure = elementScopeFailure(node);
                    if (failure && report(failure, node)) return;
                }
                if (!reason && !clean(text) && report("accumulated_text")) return;
            }
        };
        const elementScopeFailure = node => {
            if (node.shadowRoot && !knownRoots.has(node.shadowRoot)) return "shadow";
            const tag = localName.call(node);
            const type = tag === "input" ? inputType.call(node) : null;
            const covered = maskedElements.has(node) && hiddenFromPaint(node);
            if (isFrame(tag) && !knownRoots.has(node.contentDocument) && !covered) return "frame";
            if (tag === "textarea"
                && (!clean(textareaValue.call(node)) || !clean(textareaPlaceholder.call(node)))) return "textarea";
            if (tag === "input" && type !== "password"
                && (!clean(inputValue.call(node)) || !clean(inputPlaceholder.call(node)))) return "input";
            if (!covered && (["canvas", "img", "image", "video", "object", "embed"].includes(tag)
                || type === "image")) return "media";
            if (imageSources(computed(node)).length) return "css_image";
            if (["::before", "::after"].some(pseudo => generated(computed(node, pseudo).content))) return "pseudo";
            return null;
        };
        let reason;
        const failingNodes = new Set();
        const scanned = attempt(() => {
            scan((failure, node) => {
                // Keep the first refusal authoritative. If style was rewritten,
                // continue only to count failing nodes, with no payload output.
                reason ??= failure;
                if (!rewrittenStyles.size) return true;
                for (let ancestor = node; ancestor; ancestor = ancestor.parentElement) {
                    if (!rewrittenStyles.has(ancestor)) continue;
                    failingNodes.add(node);
                    break;
                }
                return failingNodes.size >= 16;
            });
            return true;
        });
        return { reason: reason ?? (scanned ? "none" : "scan_error"), underRewrittenStyle: failingNodes.size };
    };
    const traversalClasses = ["TypeError", "SecurityError", "InvalidStateError", "NotSupportedError", "RangeError"];
    let reason;
    let phase;
    try {
        for (const root of roots) {
            const frameOwner = frameOwners.get(root);
            phase = "walk_frame";
            if (frameOwner && maskUnavailableFrame(root, frameOwner)) continue;
            phase = "walk_next";
            if (root.nodeType === 9 && !root.body) return { ok: false, reason: "document_without_body" };
            const walker = document.createTreeWalker(root, NodeFilter.SHOW_ELEMENT | NodeFilter.SHOW_TEXT);
            for (;;) {
                phase = "walk_next";
                const node = walker.nextNode();
                phase = "walk_frame";
                if (frameOwner && maskUnavailableFrame(root, frameOwner)) break;
                if (!node) break;
                phase = "walk_text";
                if (node.nodeType === Node.TEXT_NODE) {
                    const parent = node.parentElement;
                    if (parent && !parent.closest("script,style,noscript,template")) {
                        phase = "walk_visible";
                        if (!visible(parent)) continue;
                        phase = "walk_text";
                        visibleText.push(node);
                        consider(node, "data");
                    }
                    continue;
                }
                phase = "walk_visible";
                if (!visible(node)) continue;
                phase = "walk_control";
                const tag = localName.call(node);
                const frame = isFrame(tag);
                phase = "walk_frame";
                const child = frame ? node.contentDocument : null;
                if (frame && (!child || !defaultView.call(child) || node.isConnected === false)) {
                    maskElement(node, "frame");
                    continue;
                }
                phase = "walk_control";
                const type = tag === "input" ? inputType.call(node) : null;
                if (tag === "input" && typeof type !== "string") throw new TypeError();
                const opaque = ["canvas", "img", "image", "video", "object", "embed"].includes(tag)
                    || type === "image";
                // Avoid mutating form values or dispatching input events.
                const protectedControl = tag === "textarea"
                    ? controlMatches(textareaValue.call(node), textareaPlaceholder.call(node))
                    : tag === "input" && type !== "password"
                        && controlMatches(inputValue.call(node), inputPlaceholder.call(node));
                if (opaque || protectedControl) {
                    maskElement(node, protectedControl ? "control" : "media");
                    continue;
                }
                if (child) {
                    frameOwners.set(child, node);
                    roots.push(child);
                }
                phase = "walk_shadow";
                const shadow = node.shadowRoot;
                if (shadow) roots.push(shadow);
                phase = "walk_style";
                const images = imageSources(computed(node));
                if (images.length) {
                    masks.push(["css_image", () => {
                        suppressStyle(node, Object.fromEntries([
                            ["transition", "none"], ...images.map(name => [name, "none"]),
                        ]));
                        checks.push(["mask_check_failed:css_image", () => imageSources(computed(node)).length === 0]);
                    }]);
                }
                const pseudos = ["::before", "::after"]
                    .filter(pseudo => generated(computed(node, pseudo).content));
                if (pseudos.length) masks.push(["pseudo", () => suppressPseudo(node, pseudos)]);
            }
        }
        phase = undefined;
        reason = "key_unset";
        globalThis[key] = restore;
        if (globalThis[key] !== restore) return { ok: false, reason };
        // Backstop restoration if cancellation discards a pending transport call.
        timer = setTimeout(restore, 45000);
        for (const [kind, apply] of masks) {
            reason = `mask_apply_error:${kind}`;
            apply();
        }
        reason = "text_apply_error";
        if (maskResetText) {
            for (const { node } of changes) {
                const parent = node.parentElement;
                if (maskedTextParents.has(parent) || leafGuard(parent)) continue;
                const padding = leafPadding(parent);
                if (padding === null) continue;
                reason = "mask_apply_error:detector_text";
                maskTextLeaf(parent, padding);
                maskedTextParents.add(parent);
            }
            expected.clear();
        }
        reason = "text_apply_error";
        for (const { node, property, previous, next, replacements } of changes) {
            const parent = node.parentElement;
            if (maskedTextParents.has(parent)) {
                checks.push(["mask_check_failed:detector_text", () => !node.isConnected || node.parentElement === parent]);
                continue;
            }
            if (maskResetText) {
                for (const label of replacements) expected.add(label);
            }
            const ownership = registerTextUndo(node, property, previous, next);
            node[property] = next;
            checks.push(["text_check_failed", () => node[property] === next,
                () => node[property] === previous && node.parentElement === parent
                    && !leafGuard(parent) && leafPadding(parent) !== null, ownership, { node, property, previous }]);
        }
        const unmaskedText = maskedTextParents.size
            ? visibleText.filter(node => !maskedTextParents.has(node.parentElement)) : visibleText;
        // Measure the masks after redaction and pseudo suppression settle layout.
        for (const [kind, paint] of paintMasks) {
            reason = `mask_apply_error:${kind}`;
            paint();
        }
        for (const [failure, check] of checks) {
            reason = failure;
            if (!check()) {
                restore();
                return { ok: false, reason };
            }
        }
        phase = "rendered_recheck";
        const rendered = [];
        for (const root of roots) {
            if (root.nodeType !== 9 || maskedDocuments.has(root)) continue;
            const body = root.body;
            // A bodyless document can still paint through a remaining document element.
            if (!body && root.documentElement === null) {
                checks.push(["text_check_failed", () => !root.body && root.documentElement === null]);
                continue;
            }
            const text = body.innerText;
            if (typeof text !== "string") throw new TypeError();
            rendered.push(text);
        }
        // Per-node edits miss values split across adjacent elements or lines.
        // Re-check the rendered, concatenated text, also with line breaks next
        // to '@' or '.' removed, and fail closed if any rule still matches.
        if (rendered.flatMap(value => [value, joinSplitLines(value)]).some(hasMatch)) {
            restore();
            return { ok: false, reason: "rendered_text_match" };
        }
        phase = undefined;
        reason = "viewport_check_failed";
        const viewportExpected = viewportOnly ? viewportLabels() : undefined;
        if (viewportOnly) {
            checks.push(["viewport_check_failed", () =>
                JSON.stringify(viewportLabels()) === JSON.stringify(viewportExpected)]);
        }
        if (detect) {
            const scoped = viewportOnly ? detectorViewport() : null;
            const detectorNodes = scoped?.nodes ?? unmaskedText;
            const initialProjection = viewportOnly ? [scoped.rendered] : rendered;
            const joinedBefore = initialProjection.join("\n");
            const before = detectorNodes.map(node => node.data);
            const sameNodes = (left, right) => left.length === right.length
                && left.every((node, index) => node === right[index]);
            const indexes = new Map(detectorNodes.map((node, index) => [node, index]));
            const masked = new Set();
            const inScannedScope = () => !viewportOnly
                || detectorViewport(false).nodes.every(node => indexes.has(node));
            const refused = reason => ({ reason });
            const applyRefused = guard => ({ reason: "detector_apply_refused", guard });
            const scopeChanged = () => refused("detector_scope_changed");
            const detectorDocuments = roots.filter(root => root.nodeType === 9 && !maskedDocuments.has(root));
            const projections = () => viewportOnly ? [detectorViewport()]
                : detectorDocuments.map(root => detectorProjection([root], false));
            const renderedNow = () => viewportOnly ? [detectorViewport().rendered]
                : detectorDocuments.map(root => root.body.innerText);
            const attributedPositions = (views, baseline) => {
                const positions = new Map();
                for (const [slot, view] of views.entries()) {
                    // innerText can normalize spacing or include text this walk cannot
                    // map, such as text from slotted content. Refuse attribution there.
                    if (view.rendered !== baseline[slot]) continue;
                    for (const [index, node] of view.nodes.entries()) {
                        positions.set(node, { slot, offset: view.offsets[index] });
                    }
                }
                return positions;
            };
            let acceptedViews = scoped ? [scoped] : projections();
            let detectorPositions = attributedPositions(acceptedViews, initialProjection);
            const collapseAdjacent = values => values.filter((value, index) =>
                index === 0 || value !== values[index - 1]);
            const parents = detectorNodes.map(node => node.parentElement);
            const focusedEditor = activeElement.call(document);
            const editorContains = node => contains.call(focusedEditor, node);
            const editorMismatch = () =>
                focusedEditor && focusedEditor === activeElement.call(document)
                && (localName.call(focusedEditor) === "textarea"
                    || attempt(() => isContentEditable.call(focusedEditor) === true))
                && detectorNodes.every((node, index) =>
                    node.isConnected && (node.data === effective[index] || editorContains(node)))
                && inScannedScope()
                && checks.every(([reason, check]) => reason === "text_check_failed" || check());
            let effective = before;
            let after;
            const intact = (node, index) => masked.has(index)
                ? !node.isConnected || node.parentElement === parents[index]
                : node.isConnected && node.data === effective[index];
            const maskDrift = baseline => {
                const drift = new Map();
                for (const [index, node] of detectorNodes.entries()) {
                    if (intact(node, index)) continue;
                    const parent = parents[index];
                    const guard = leafGuard(parent);
                    if (guard) return guard;
                    if ((node.isConnected && node.parentElement !== parent) || masked.has(index)) {
                        return "disconnected";
                    }
                    if (!drift.has(parent)) {
                        const padding = leafPadding(parent);
                        if (padding === null) return "zero_rect";
                        drift.set(parent, { padding, indexes: [] });
                    }
                }
                for (const [index, parent] of parents.entries()) {
                    const leaf = drift.get(parent);
                    if (!leaf) continue;
                    if (detectorNodes[index].isConnected && detectorNodes[index].parentElement !== parent) {
                        return "disconnected";
                    }
                    leaf.indexes.push(index);
                }
                const removals = baseline.map(() => []);
                for (const { indexes: covered } of drift.values()) {
                    if (!covered.some(index => effective[index].length)) return "viewport_projection";
                    for (const index of covered) {
                        const position = detectorPositions.get(detectorNodes[index]);
                        if (!position) return "viewport_projection";
                        const { slot, offset } = position;
                        const text = effective[index];
                        if (baseline[slot].slice(offset, offset + text.length) !== text) {
                            return "viewport_projection";
                        }
                        if (text.length) removals[slot].push([offset, offset + text.length]);
                    }
                }
                const current = projections();
                for (const [slot, view] of current.entries()) {
                    if (!removals[slot].length) continue;
                    const attributed = detectorNodes.filter(node => detectorPositions.get(node)?.slot === slot);
                    const expectedParents = attributed.map(node => parents[indexes.get(node)]);
                    const trackedParents = new Set(expectedParents);
                    const currentParents = collapseAdjacent(view.nodes.map(node => node.parentElement)
                        .filter(parent => trackedParents.has(parent)));
                    const currentNodes = view.nodes.filter(node => detectorPositions.get(node)?.slot === slot);
                    // Text nodes can be replaced under the same connected leaf, but
                    // surviving nodes and their parents must keep their projection order.
                    if (!sameNodes(currentParents, collapseAdjacent(expectedParents))
                        || !sameNodes(currentNodes, attributed.filter(node => node.isConnected))) {
                        return "viewport_projection";
                    }
                }
                const expected = [];
                for (const [slot, ranges] of removals.entries()) {
                    const text = baseline[slot];
                    if (!ranges.length) {
                        expected.push(text);
                        continue;
                    }
                    // Use only generated breaks from the attributed view. A fully
                    // covered line disappears. Newlines within node text do not.
                    const lines = [];
                    let offset = 0;
                    let nextRange = 0;
                    ranges.sort(([a], [b]) => a - b);
                    for (const lineEnd of [...acceptedViews[slot].lineBreaks, text.length]) {
                        let line = "";
                        while (nextRange < ranges.length && ranges[nextRange][0] < lineEnd) {
                            const [start, end] = ranges[nextRange++];
                            if (start < offset || end > lineEnd) return "viewport_projection";
                            line += text.slice(offset, start);
                            offset = end;
                        }
                        line += text.slice(offset, lineEnd);
                        if (line) lines.push(line);
                        offset = lineEnd + 1;
                    }
                    expected.push(lines.join("\n"));
                }
                for (const [parent, { padding, indexes: covered }] of drift) {
                    maskTextLeaf(parent, padding);
                    for (const index of covered) {
                        masked.add(index);
                        indexes.delete(detectorNodes[index]);
                    }
                }
                if (!inScannedScope()) return "detector_scope_changed";
                const actual = renderedNow();
                if (JSON.stringify(actual) !== JSON.stringify(expected)) return "viewport_projection";
                acceptedViews = projections();
                detectorPositions = attributedPositions(acceptedViews, expected);
                return expected;
            };
            let beforeRetry = false;
            restore.beforeDetectorRetry = () => beforeRetry && globalThis[key] === restore
                && finishRestore().undo;
            const preEditDrift = guard => {
                beforeRetry = true;
                return applyRefused(guard);
            };
            const checkApplied = () => {
                if (globalThis[key] !== restore) return "post_apply_check_failed";
                const mismatched = detectorNodes.findIndex((node, index) =>
                    !intact(node, index));
                if (mismatched !== -1) {
                    return detectorNodes[mismatched].isConnected
                        ? "post_apply_edit_mismatch" : "post_apply_node_disconnected";
                }
                if (!inScannedScope()) return "detector_scope_changed";
                if (JSON.stringify(renderedNow()) !== JSON.stringify(after)) {
                    return "post_apply_rendered_text_changed";
                }
                const failed = checks.find(([reason, check]) => reason !== "text_check_failed" && !check());
                if (failed) {
                    const [reason] = failed;
                    const known = [
                        "viewport_check_failed",
                        "mask_check_failed:media",
                        "mask_check_failed:frame",
                        "mask_check_failed:css_image",
                        "mask_check_failed:pseudo",
                        "mask_check_failed:control",
                        "mask_check_failed:detector_text",
                    ];
                    return known.includes(reason) ? `post_apply_check_failed:${reason}` : "post_apply_check_failed";
                }
                return true;
            };
            const postApplyRefused = guard => guard === "detector_scope_changed"
                ? scopeChanged() : applyRefused(guard);
            restore.applyDetector = edits => {
                beforeRetry = false;
                if (!Array.isArray(edits) || edits.length !== before.length) {
                    return applyRefused("edits_length");
                }
                const firstApply = after === undefined;
                if (!firstApply) {
                    const checked = checkApplied();
                    if (checked !== true) return postApplyRefused(checked);
                } else {
                    if (globalThis[key] !== restore) return refused("detector_apply_refused");
                    const failed = checks.find(([, check]) => !check());
                    if (failed) return preEditDrift(`check:${failed[0]}`);
                    if (!detectorNodes.every(intact)) {
                        const drift = attempt(() => maskDrift(initialProjection));
                        if (drift === "detector_scope_changed") return scopeChanged();
                        if (!Array.isArray(drift)) return preEditDrift(drift || "edits_not_intact");
                    } else if (viewportOnly) {
                        const current = detectorViewport();
                        if (!sameNodes(current.nodes, detectorNodes)
                            || current.rendered !== joinedBefore) return scopeChanged();
                    }
                }
                for (let index = 0; index < edits.length; index++) {
                    const next = edits[index];
                    if (next === null || masked.has(index)) continue;
                    const node = detectorNodes[index];
                    const previous = effective[index];
                    registerTextUndo(node, "data", previous, next);
                    node.data = next;
                }
                effective = effective.map((value, index) => edits[index] ?? value);
                // Refresh only for our synchronous text edits. Capture checks
                // still compare against these bounds and refuse later movement.
                for (const reposition of repositionCovers) reposition();
                after = renderedNow();
                const appliedViews = projections();
                acceptedViews = appliedViews;
                detectorPositions = attributedPositions(acceptedViews, after);
                restore.checkDetector = phase => {
                    if (phase === "pre_capture" && globalThis[key] === restore && !detectorNodes.every(intact)) {
                        const drift = attempt(() => maskDrift(after));
                        if (!Array.isArray(drift)) return drift || "post_apply_check_failed";
                        after = drift;
                    }
                    return checkApplied();
                };
                const checked = checkApplied();
                if (checked !== true) {
                    if (firstApply && checked === "post_apply_edit_mismatch" && attempt(editorMismatch)) {
                        beforeRetry = true;
                        return { ...applyRefused(checked), focusedEditorMismatch: true };
                    }
                    return postApplyRefused(checked);
                }
                const scopedAfter = viewportOnly ? appliedViews[0] : null;
                const rendered = scopedAfter ? scopedAfter.rendered : after.join("\n");
                const positions = scopedAfter ? scopedAfter.nodes.flatMap((node, index) => {
                    const nodeIndex = indexes.get(node);
                    return nodeIndex === undefined ? [] : [[nodeIndex, scopedAfter.offsets[index]]];
                }) : null;
                return { rendered, positions, ...(masked.size ? { masked: [...masked] } : {}) };
            };
            return {
                ok: true, ...handoff, expected: [...expected], viewportExpected, originals: [...originals],
                text: rendered.concat(unmaskedText.map(node => node.data)).join("\n"),
                nodes: before, rendered: joinedBefore,
                positions: scoped?.offsets.map((offset, index) => [index, offset]), origin: globalThis.location.href,
            };
        }
        const text = rendered.concat(unmaskedText.map(node => node.data)).join("\n");
        return { ok: true, ...handoff, expected: [...expected], viewportExpected, originals: [...originals], text };
    } catch (error) {
        restore();
        if (phase) {
            let name;
            try { name = error?.name; } catch (_) { /* A thrown object can have a getter. */ }
            const errorClass = traversalClasses.includes(name) ? name : "other";
            return { ok: false, reason: `traversal_error:${phase}:${errorClass}` };
        }
        return { ok: false, reason };
    }
})
