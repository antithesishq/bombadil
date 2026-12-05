import type { Cell } from "@antithesishq/bombadil";
import type { ActionGenerator } from "@antithesishq/bombadil/actions";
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

const body = extract((state) => {
  return state.document.body
    ? { scrollHeight: state.document.body.scrollHeight }
    : null;
});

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

export const waitOnce: ActionGenerator<ActionTemplate> = actions(() => {
  if (lastAction.current !== "Wait") {
    return ["Wait"];
  } else {
    return [];
  }
});

export const scroll: ActionGenerator<ActionTemplate> = actions(() => {
  if (contentType.current !== "text/html") return [];

  if (!body.current) return [];

  const scrollYMax = body.current.scrollHeight - window.current.inner.height;
  const scrollYMaxDiff = scrollYMax - window.current.scroll.y;

  if (scrollYMaxDiff >= 1) {
    return [
      {
        ScrollDown: {
          origin: {
            x: window.current.inner.width / 2,
            y: window.current.inner.height / 2,
          },
          distance: Math.min(window.current.inner.height / 2, scrollYMaxDiff),
        },
      },
    ];
  } else if (window.current.scroll.y > 0) {
    return [
      {
        ScrollUp: {
          origin: {
            x: window.current.inner.width / 2,
            y: window.current.inner.height / 2,
          },
          distance: window.current.scroll.y,
        },
      },
    ];
  }

  return [];
});

// Clicks

type ClickTarget = {
  fingerprint: Fingerprint;
  point: { x: number; y: number };
};

const CLICKABLE_SELECTOR = [
  "a",
  "button:not(:disabled)",
  "input:not(:disabled)",
  "textarea:not(:disabled)",
  "label[for]",
  "[role=button]",
  "[role=link]",
  "[role=checkbox]",
  "[role=radio]",
  "[role=switch]",
  "[role=tab]",
  "[role=menuitem]",
  "[role=option]",
  "[role=treeitem]",
].join(",");

const clickablePoints = extract((state) => {
  if (!state.document.body) return [];

  const targets: ClickTarget[] = [];
  const points = new ClickablePoints(new Viewport(state.window));
  const activeElement = state.document.activeElement;

  for (const element of queryAll(state.document.body, CLICKABLE_SELECTOR)) {
    const isInput = element instanceof HTMLInputElement;
    if (element instanceof HTMLAnchorElement) {
      if (element.target === "_blank") continue;
    } else if (isInput) {
      if (element.type === "file") continue;
    } else if (element instanceof HTMLLabelElement) {
      const control = element.control;
      if (control && control.matches(":disabled")) continue;
    }

    if (
      element === activeElement &&
      (isInput || element instanceof HTMLTextAreaElement) &&
      element.value
    ) {
      continue;
    }

    const point = points.get(element);
    if (!point) continue;

    // We require visibility except for input elements, which are often hidden and overlayed with custom styling.
    if (!isInput && !isVisible(state.window, element)) continue;

    targets.push({
      fingerprint: getFingerprint(element),
      point,
    });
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
