import type { Cell } from "@antithesishq/bombadil";
import type { ActionGenerator, Range } from "@antithesishq/bombadil/actions";
import {
  actions,
  weighted,
  extract,
  type Action,
  Fingerprint,
  getFingerprint,
  ActionTemplate,
} from "@antithesishq/bombadil/browser";
import {
  ClickablePoints,
  isVisible,
  queryAll,
  Viewport,
  wheelScrolls,
} from "@antithesishq/bombadil/browser/dom";

const contentType = extract((state) => state.document.contentType);

const canGoBack = extract((state) => state.navigationHistory.back.length > 0);

const canGoForwardSameOrigin = extract((state) => {
  const entry = state.navigationHistory.forward[0];
  if (!entry) return false;
  try {
    const current = new URL(state.navigationHistory.current.url);
    const forward = new URL(entry.url);
    return forward.origin === current.origin;
  } catch {
    return false;
  }
});

/** The most recent action, or `null` if there is none. */
export const lastAction: Cell<Action | null> = extract(
  (state) => state.lastAction,
).setStateKeyBehavior("excluded");

const window = extract((state) => {
  return {
    scroll: {
      x: state.window.scrollX,
      y: state.window.scrollY,
    },
    inner: {
      width: state.window.innerWidth,
      height: state.window.innerHeight,
    },
  };
});

/** Waits, unless the last action was a wait. */
export const waitOnce: ActionGenerator<ActionTemplate> = actions(() => {
  if (lastAction.current !== "Wait") {
    return ["Wait"];
  } else {
    return [];
  }
});

const wheels = extract((state) =>
  wheelScrolls(new Viewport(state.window)),
).setStateKeyBehavior("excluded");

/**
 * Scrolls the page and the scroll containers in it with the mouse wheel. Each
 * one is scrolled forward until its end, and then back to its start in one go.
 */
export const scroll: ActionGenerator<ActionTemplate> = actions(() => {
  if (contentType.current !== "text/html") return [];

  const scrolls: ActionTemplate[] = [];
  for (const wheel of wheels.current) {
    let distance: Range;
    if (wheel.forward >= 1) {
      // We scroll at least half a page, and at most to the end, so that one
      // scroll can get deep into a long list. A container that snaps would
      // snap back from half a page, so there we scroll exactly one page.
      const step = wheel.snaps ? wheel.size : wheel.size / 2;
      distance =
        wheel.snaps || wheel.forward <= step
          ? Math.min(step, wheel.forward)
          : [step, wheel.forward];
    } else if (wheel.backward >= 1) {
      distance = -wheel.backward;
    } else {
      continue;
    }
    scrolls.push({
      Scroll: {
        origin: wheel.origin,
        delta: wheel.horizontal ? { x: distance, y: 0 } : { x: 0, y: distance },
      },
    });
  }
  return scrolls;
});

// Clicks

type ClickTarget = {
  fingerprint: Fingerprint;
  point: { x: number; y: number };
};

const clickablePoints = extract((state) => {
  if (!state.document.body) return [];

  const ARIA_ROLES_CLICKABLE = [
    "button",
    "link",
    "checkbox",
    "radio",
    "switch",
    "tab",
    "menuitem",
    "option",
    "treeitem",
  ];

  const FORM_CONTROL_TAGS = ["button", "input", "textarea"];

  const targets: ClickTarget[] = [];
  const added = new Set<Element>();
  const points = new ClickablePoints(new Viewport(state.window));

  // Anchors
  for (const anchor of queryAll(state.document.body, "a")) {
    if (!(anchor instanceof HTMLAnchorElement)) continue;
    if (added.has(anchor)) continue;

    if (anchor.target === "_blank") continue;
    if (!isVisible(state.window, anchor)) continue;

    const point = points.get(anchor);
    if (!point) continue;

    targets.push({
      fingerprint: getFingerprint(anchor),
      point,
    });
    added.add(anchor);
  }

  // Buttons, inputs, textareas, labels
  const formControlsSelector = FORM_CONTROL_TAGS.map(
    (tag) => `${tag}:not(:disabled)`,
  ).join(",");
  for (const element of queryAll(
    state.document.body,
    `${formControlsSelector},label[for]`,
  )) {
    if (added.has(element)) continue;
    // We require visibility except for input elements, which are often hidden and overlayed with custom styling.
    if (
      !(element instanceof HTMLInputElement) &&
      !isVisible(state.window, element)
    )
      continue;

    if (element instanceof HTMLInputElement && element.type === "file") {
      continue;
    }

    if (element instanceof HTMLLabelElement) {
      const control = element.control;
      if (control && control.matches(":disabled")) continue;
    }

    const point = points.get(element);
    if (!point) continue;

    if (
      element === state.document.activeElement &&
      (element instanceof HTMLInputElement ||
        element instanceof HTMLTextAreaElement) &&
      element.value
    ) {
      continue;
    }

    targets.push({
      fingerprint: getFingerprint(element),
      point,
    });
    added.add(element);
  }

  // ARIA role elements
  const ariaSelector = ARIA_ROLES_CLICKABLE.map(
    (role) => `[role=${role}]`,
  ).join(",");
  for (const element of queryAll(state.document.body, ariaSelector)) {
    if (added.has(element)) continue;
    if (!isVisible(state.window, element)) continue;

    const point = points.get(element);
    if (!point) continue;

    targets.push({
      fingerprint: getFingerprint(element),
      point,
    });
    added.add(element);
  }

  return targets;
}).setStateKeyBehavior("default");

/** Clicks visible links, form controls, labels, and clickable ARIA roles. */
export const clicks: ActionGenerator<ActionTemplate> = actions(() => {
  if (contentType.current !== "text/html") return [];
  return (clickablePoints.current ?? []).map(({ fingerprint, point }) => ({
    Click: { fingerprint, point },
  }));
});

// Hovers

const COMBINATORS = " >+~";

// For a rule like `.menu:hover > .items`, hovering `.menu` shows something
// new, so we collect `.menu`. A plain `a:hover` only restyles the link and is
// skipped.
function hoverTargets(selectors: string, targets: Set<string>): void {
  let depth = 0;
  let start = 0;
  let hover = -1;
  let end = -1;
  for (let index = 0; index <= selectors.length; index++) {
    const character = selectors[index];
    if (character === "(" || character === "[") {
      depth++;
    } else if (character === ")" || character === "]") {
      depth--;
    } else if (depth > 0) {
      continue;
    } else if (character === undefined || character === ",") {
      if (end !== -1) {
        const before = selectors.slice(start, hover).trimStart();
        const after = selectors.slice(hover + ":hover".length, end);
        const alone =
          after === "" &&
          (before === "" || COMBINATORS.includes(before[before.length - 1]!));
        if (!before.includes("&")) {
          targets.add(before + (alone ? "*" : "") + after);
        }
      }
      start = index + 1;
      hover = -1;
      end = -1;
    } else if (hover === -1) {
      if (selectors.startsWith(":hover", index)) hover = index;
    } else if (end === -1 && COMBINATORS.includes(character)) {
      end = index;
    }
  }
}

interface SheetHovers {
  ruleCount: number;
  targets: Set<string>;
}

interface DocumentHovers {
  sheets: SheetHovers[];
  selector: string;
}

// A sheet is read again only when its number of top-level rules changes.
const hoversBySheet = new WeakMap<CSSStyleSheet, SheetHovers>();
const hoversByDocument = new WeakMap<Document, DocumentHovers>();

function rulesOf(sheet: CSSStyleSheet): CSSRuleList | null {
  try {
    return sheet.cssRules;
  } catch {
    return null;
  }
}

function sheetHovers(sheet: CSSStyleSheet): SheetHovers {
  const rules = rulesOf(sheet);
  const ruleCount = rules?.length ?? -1;
  let cached = hoversBySheet.get(sheet);
  if (cached !== undefined && cached.ruleCount === ruleCount) return cached;

  cached = { ruleCount, targets: new Set() };
  const pending: CSSRuleList[] = rules ? [rules] : [];
  while (pending.length > 0) {
    const list = pending.pop()!;
    for (let index = 0; index < list.length; index++) {
      const rule = list[index]!;
      if (rule instanceof CSSStyleRule) {
        hoverTargets(rule.selectorText, cached.targets);
      } else if (rule instanceof CSSGroupingRule) {
        pending.push(rule.cssRules);
      } else if (rule instanceof CSSImportRule && rule.styleSheet) {
        const imported = rulesOf(rule.styleSheet);
        if (imported) pending.push(imported);
      }
    }
  }
  hoversBySheet.set(sheet, cached);
  return cached;
}

const HOVER_ARIA = '[aria-haspopup]:not([aria-haspopup="false"])';

function hoverSelector(document: Document): string {
  const sheets = document.styleSheets;
  const cached = hoversByDocument.get(document);
  const current: SheetHovers[] = [];
  let stale = cached === undefined || cached.sheets.length !== sheets.length;
  for (let index = 0; index < sheets.length; index++) {
    const sheet = sheetHovers(sheets[index]!);
    current.push(sheet);
    if (sheet !== cached?.sheets[index]) stale = true;
  }
  if (!stale) return cached!.selector;

  const targets = new Set([HOVER_ARIA]);
  for (const sheet of current) {
    for (const target of sheet.targets) {
      try {
        document.querySelector(target);
        targets.add(target);
      } catch {
        // Not a selector on its own, e.g. it relied on nesting.
      }
    }
  }
  const selector = [...targets].join(",");
  hoversByDocument.set(document, { sheets: current, selector });
  return selector;
}

const hoverablePoints = extract((state) => {
  if (!state.document.body) return [];

  const targets: ClickTarget[] = [];
  const points = new ClickablePoints(new Viewport(state.window));
  for (const element of queryAll(
    state.document.body,
    hoverSelector(state.document),
  )) {
    if (element.matches(":hover")) continue;
    if (!isVisible(state.window, element)) continue;

    const point = points.get(element);
    if (!point) continue;

    targets.push({ fingerprint: getFingerprint(element), point });
  }
  return targets;
});

/**
 * Hovers elements that reveal something when hovered: those a stylesheet
 * rule shows other elements for (`.menu:hover .items`), and those with
 * `aria-haspopup`. Elements already under the pointer are left out.
 */
export const hovers: ActionGenerator<ActionTemplate> = actions(() => {
  if (contentType.current !== "text/html") return [];
  return (hoverablePoints.current ?? []).map(({ fingerprint, point }) => ({
    Hover: { fingerprint, point },
  }));
});

// Inputs

const activeInput = extract((state) => {
  const element = state.document.activeElement;
  if (!element || element === state.document.body) return null;

  if (element instanceof HTMLTextAreaElement) {
    return "textarea";
  }

  if (element instanceof HTMLInputElement) {
    return element.type;
  }

  return null;
});

/** Types generated text or presses a key in the focused input or text area. */
export const inputs: ActionGenerator<ActionTemplate> = actions(() => {
  if (contentType.current !== "text/html") return [];
  const type = activeInput.current;
  if (!type) return [];

  if (type === "file") return [];

  const keycodes = weighted([
    [1, { PressKey: { code: 8 } }],
    [1, { PressKey: { code: 9 } }],
    [1, { PressKey: { code: 13 } }],
    [1, { PressKey: { code: 27 } }],
  ]);

  if (type === "textarea") {
    return weighted([
      [1, keycodes],
      [4, { TypeText: { text: { Text: [1, 100] } } }],
    ]).generate();
  }

  switch (type) {
    case "text":
      return weighted([
        [1, keycodes],
        [3, { TypeText: { text: { Text: [1, 100] } } }],
      ]).generate();
    case "email":
      return weighted([
        [1, keycodes],
        [3, { TypeText: { text: "Email" } }],
      ]).generate();
    case "number":
      return weighted([
        [1, keycodes],
        [
          3,
          {
            TypeText: {
              text: {
                Regexp: "[0-9]{1,5}",
              },
            },
          },
        ],
      ]).generate();
    default:
      return [];
  }
});

// Viewport

/**
 * The texts of the page's media queries that match right now, sorted. It
 * changes when the page switches between its responsive layouts.
 */
export const mediaQueriesActive = extract((state) => {
  const active: string[] = [];
  for (const query of state.mediaQueries) {
    if (query.active) active.push(query.text);
  }
  return active;
}).setStateKeyBehavior("default");

const VIEWPORT_MIN = 200;
const VIEWPORT_MAX = 4000;

function addEdges(pixels: number, edges: Set<number>): void {
  for (const edge of [
    Math.ceil(pixels) - 1,
    Math.floor(pixels),
    Math.floor(pixels) + 1,
  ]) {
    if (edge >= VIEWPORT_MIN && edge <= VIEWPORT_MAX) edges.add(edge);
  }
}

const WIDTH_FEATURES = ["width", "min-width", "max-width"];
const HEIGHT_FEATURES = ["height", "min-height", "max-height"];

const viewportEdges = extract((state) => {
  const widths = new Set<number>();
  const heights = new Set<number>();
  for (const query of state.mediaQueries) {
    for (const { feature, pixels } of query.expressions) {
      if (pixels === null) continue;
      if (WIDTH_FEATURES.includes(feature)) addEdges(pixels, widths);
      else if (HEIGHT_FEATURES.includes(feature)) addEdges(pixels, heights);
    }
  }
  return { widths: [...widths], heights: [...heights] };
}).setStateKeyBehavior("excluded");

/**
 * Resizes the viewport to the sizes right around the lengths in the page's
 * own media queries, where its layout may change. Generates nothing for a
 * page without such media queries.
 */
export const viewports: ActionGenerator<ActionTemplate> = actions(() => {
  if (contentType.current !== "text/html") return [];
  const { width, height } = window.current.inner;
  const resizes: ActionTemplate[] = [];
  for (const edge of viewportEdges.current.widths) {
    if (edge !== width) {
      resizes.push({ SetViewport: { width: edge, height } });
    }
  }
  for (const edge of viewportEdges.current.heights) {
    if (edge !== height) {
      resizes.push({ SetViewport: { width, height: edge } });
    }
  }
  return resizes;
});

// Navigation

/** Goes back in the navigation history. */
export const back: ActionGenerator<ActionTemplate> = actions(() => {
  if (canGoBack.current) return ["Back"];
  return [];
});

/** Goes forward in the navigation history, staying on the same origin. */
export const forward: ActionGenerator<ActionTemplate> = actions(() => {
  if (canGoForwardSameOrigin.current) return ["Forward"];
  return [];
});

/** Reloads the page, unless the last action was a reload or a wait. */
export const reload: ActionGenerator<ActionTemplate> = actions(() => {
  if (lastAction.current !== "Reload" && lastAction.current !== "Wait")
    return ["Reload"];
  return [];
});

/** Goes back, forward, or reloads. */
export const navigation: ActionGenerator<ActionTemplate> = weighted([
  [10, back],
  [1, forward],
  [1, reload],
]);
