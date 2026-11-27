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

export const lastAction: Cell<Action | null> = extract(
  (state) => state.lastAction,
);

export const waitOnce: ActionGenerator<ActionTemplate> = actions(() => {
  if (lastAction.current !== "Wait") {
    return ["Wait"];
  } else {
    return [];
  }
});

const wheels = extract((state) => wheelScrolls(new Viewport(state.window)));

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
});

export const clicks: ActionGenerator<ActionTemplate> = actions(() => {
  if (contentType.current !== "text/html") return [];
  return (clickablePoints.current ?? []).map(({ fingerprint, point }) => ({
    Click: { fingerprint, point },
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

// Navigation

export const back: ActionGenerator<ActionTemplate> = actions(() => {
  if (canGoBack.current) return ["Back"];
  return [];
});

export const forward: ActionGenerator<ActionTemplate> = actions(() => {
  if (canGoForwardSameOrigin.current) return ["Forward"];
  return [];
});

export const reload: ActionGenerator<ActionTemplate> = actions(() => {
  if (lastAction.current !== "Reload" && lastAction.current !== "Wait")
    return ["Reload"];
  return [];
});

export const navigation: ActionGenerator<ActionTemplate> = weighted([
  [10, back],
  [1, forward],
  [1, reload],
]);
