declare const quiescenceMarker: string;
declare const session: AbortController;
declare function __bombadilRequire(name: string): {
  runtime: import("../../bombadil/src/specification/internal.ts").Runtime<unknown>;
};
interface Window {
  __bombadilBidi?: unknown;
  __bombadilSession?: { matches(marker: string): boolean; stop(): void };
  __bombadil__?: {
    hits: Set<number>;
    hits_cache: Int32Array;
  };
}

function startSession(marker: string) {
  if (window.__bombadilSession?.matches(marker)) return;
  window.__bombadilSession?.stop();
  const controller = new AbortController();
  Object.defineProperty(window, "__bombadilSession", {
    configurable: true,
    value: Object.freeze({
      matches: (next: string) => next === marker,
      stop: () => controller.abort(),
    }),
  });
  const report = console.debug.bind(console);
  // An iframe can traverse history without changing the top-level document.
  const options = { capture: true, signal: controller.signal };
  window.addEventListener(
    "popstate",
    (event) => {
      if (event.isTrusted) report(quiescenceMarker);
    },
    options,
  );
  if (window !== top) {
    window.addEventListener(
      "pageshow",
      (event) => {
        if (!event.isTrusted) return;
        const navigation = performance.getEntriesByType("navigation")[0] as
          | PerformanceNavigationTiming
          | undefined;
        if (event.persisted || navigation?.type === "back_forward")
          report(quiescenceMarker);
      },
      options,
    );
  }
  const markerOnly = navigator.userAgent.includes("Ladybird/");
  const { isError } = Error;
  const { getOwnPropertyDescriptor, hasOwn } = Object;
  window.addEventListener(
    "unhandledrejection",
    (event) => {
      if (!event.isTrusted || event.defaultPrevented) return;
      if (!markerOnly) return report(marker);
      // Ladybird sends no JavaScript log entry for a rejection.
      const reason = event.reason;
      if (typeof reason === "string") return report(marker, reason);
      // Avoid running page getters, proxy traps or string conversions.
      if (isError?.(reason)) {
        const message = getOwnPropertyDescriptor(reason, "message");
        if (
          message &&
          hasOwn(message, "value") &&
          typeof message.value === "string"
        ) {
          return report(marker, `Error: ${message.value}`);
        }
      }
      report(marker, "Unhandled promise rejection");
    },
    { signal: controller.signal },
  );
  return controller;
}

const { parse, stringify } = JSON;
const { create, keys, setPrototypeOf } = Object;
const { isArray, from } = Array;
const frame = requestAnimationFrame.bind(window);
const schedule = setTimeout.bind(window);
const debug = console.debug.bind(console);
const identity = Math.floor(Math.random() * Number.MAX_SAFE_INTEGER);
if (
  !window.__bombadilBidi &&
  navigator.userAgent.includes("Chrome/") &&
  "toWellFormed" in String.prototype
) {
  for (const name of ["log", "debug", "info", "warn", "error"] as const) {
    const write = console[name].bind(console);
    console[name] = function bombadilConsole(...args: unknown[]) {
      write(
        ...args.map((value) =>
          typeof value === "string" ? value.toWellFormed() : value,
        ),
      );
    };
  }
}

function copy(value: unknown, ancestors = new Set<object>()): unknown {
  if (typeof value === "bigint") return String(value);
  if (value === null || typeof value !== "object") return value;
  if (ancestors.has(value)) throw new TypeError("Cyclic extractor result");
  ancestors.add(value);
  if (
    !isArray(value) &&
    "toJSON" in value &&
    typeof value.toJSON === "function" &&
    value.toJSON !== Reflect.get(Object.prototype, "toJSON")
  ) {
    const converted = value.toJSON();
    if (converted !== value) {
      const result = copy(converted, ancestors);
      ancestors.delete(value);
      return result;
    }
  }
  const output: Record<string, unknown> = isArray(value)
    ? setPrototypeOf(new Array(value.length), null)
    : create(null);
  for (const key of keys(value)) {
    const item = Reflect.get(value, key);
    if (typeof item !== "function") output[key] = copy(item, ancestors);
  }
  ancestors.delete(value);
  return output;
}

function extract(state: object) {
  try {
    const { runtime } = __bombadilRequire("@antithesishq/bombadil");
    const input = { ...state, document, window };
    const result = { snapshots: runtime.runExtractors(input) };
    for (const { index, value } of result.snapshots) {
      if (["undefined", "function", "symbol"].includes(typeof value)) {
        throw new TypeError(`Extractor ${index} returned ${typeof value}`);
      }
    }
    return copy(result);
  } catch (error) {
    let message = "unknown error";
    try {
      message = String(error);
    } catch {}
    let stack = "";
    try {
      stack = error instanceof Error ? (error.stack ?? "") : "";
    } catch {}
    return copy({
      extract_error:
        !stack || stack.startsWith(message)
          ? stack || message
          : `${message}\n${stack}`,
    });
  }
}

function mediaQueries() {
  const texts = new Set<string>();
  const seen = new Set<CSSStyleSheet>();
  function sheet(style: CSSStyleSheet) {
    if (seen.has(style)) return;
    seen.add(style);
    if (style.media.mediaText) texts.add(style.media.mediaText);
    try {
      rules(style.cssRules);
    } catch (error) {
      if (!(error instanceof DOMException && error.name === "SecurityError"))
        throw error;
    }
  }
  function rules(list: CSSRuleList) {
    for (const rule of from(list)) {
      if (rule instanceof CSSMediaRule) texts.add(rule.conditionText);
      if (rule instanceof CSSImportRule && rule.styleSheet)
        sheet(rule.styleSheet);
      if (rule instanceof CSSGroupingRule || rule instanceof CSSStyleRule)
        rules(rule.cssRules);
    }
  }
  for (const style of from(document.styleSheets)) sheet(style);
  for (const style of document.adoptedStyleSheets) sheet(style);
  return from(texts)
    .sort()
    .map((text) => {
      const expressions = [];
      for (const [condition] of text.matchAll(/\([^()]+\)/g)) {
        const feature = condition.match(
          /\b(?:min-|max-)?(?:width|height)\b/,
        )?.[0];
        if (!feature) continue;
        for (const [, number, unit] of condition.matchAll(
          /([\d.]+)(px|r?em)\b/g,
        )) {
          const value = Number(number);
          expressions.push({
            feature,
            value,
            unit,
            pixels: unit === "px" ? value : value * 16,
          });
        }
      }
      return { text, expressions };
    });
}

let previousHistory: string | undefined;
let previousGeneration: number | undefined;

function pageResources(): Record<string, number | undefined> {
  const memory = (
    performance as Performance & {
      memory?: { usedJSHeapSize: number; totalJSHeapSize: number };
    }
  ).memory;
  return {
    js_heap_used: memory?.usedJSHeapSize,
    js_heap_total: memory?.totalJSHeapSize,
    dom_nodes: document.getElementsByTagName("*").length,
    documents: undefined,
    js_event_listeners: undefined,
    layout_objects: undefined,
    timestamp: (performance.timeOrigin + performance.now()) / 1000,
    thread_time: undefined,
    task_duration: undefined,
    script_duration: undefined,
  };
}

function capture(input: string, expected: string, generation: string) {
  const navigation = pageHistory();
  const result = {
    loaded: document.readyState === "complete",
    document: identity,
    history: { ...navigation, title: document.title },
  };
  const history = stringify(copy(navigation));
  const sameHistory = history === previousHistory;
  previousHistory = history;
  const matches = expected
    ? identity === Number(expected)
    : previousGeneration === Number(generation) - 1;
  previousGeneration = undefined;
  if (!input || !result.loaded || !matches || !sameHistory) {
    return stringify(copy(result));
  }
  const state = parse(input);
  state.mediaQueries ??= mediaQueries();
  for (const query of state.mediaQueries)
    query.active = matchMedia(query.text).matches;
  state.navigationHistory.current.title = result.history.title;
  const resources = state.resources ? null : pageResources();
  if (resources) {
    state.resources = { ...resources };
    for (const key of keys(state.resources)) {
      if (state.resources[key] !== undefined) continue;
      Object.defineProperty(state.resources, key, {
        get() {
          throw new Error(`Resource metric '${key}' is unavailable in this browser.`);
        },
      });
      resources[key] = 0;
    }
  }
  const coverage = window.__bombadil__;
  const capture = {
    content_type: document.contentType,
    branches: coverage ? from(coverage.hits) : [],
    resources,
  };
  const response = copy({ ...result, capture }) as {
    capture: { extraction: unknown };
  };
  response.capture.extraction = extract(state);
  const serialized = stringify(response);
  previousGeneration = Number(generation);
  if (coverage) {
    coverage.hits.clear();
    coverage.hits_cache.fill(-1);
  }
  return serialized;
}

let scrollPending = false;
window.addEventListener(
  "scroll",
  () => {
    scrollPending = false;
  },
  { capture: true, signal: session.signal },
);

Object.defineProperty(window, "__bombadilBidi", {
  configurable: true,
  value: Object.freeze({
    identity,
    capture,
    insertText,
    expectScroll() {
      scrollPending = true;
    },
    quiesce(epoch: string) {
      frame(() => {
        // Chromium can dispatch unhandledrejection after the frame callback.
        if (!scrollPending) schedule(() => debug(quiescenceMarker, epoch), 0);
        scrollPending = false;
      });
    },
    async custom(name: string, argumentsJson: string) {
      const args = parse(argumentsJson);
      try {
        await __bombadilRequire(
          "@antithesishq/bombadil",
        ).runtime.runCustomAction(name, args);
      } catch (error) {
        throw new Error(
          `Error executing custom action ${stringify(name)}(${args.join(", ")}): ${error}`,
        );
      }
    },
  }),
});
function pageHistory() {
  // Ladybird's renderer crashes on a `m_current_entry_index != -1`
  // verification failure when reading `navigation.currentEntry`, so skip
  // the Navigation API there and model history without entry keys.
  const navigation = navigator.userAgent.includes("Ladybird/")
    ? undefined
    : globalThis.navigation;
  const current = navigation && navigation.currentEntry;
  const entries = current ? navigation!.entries() : [];
  const loaded = performance.getEntriesByType("navigation")[0] as
    | PerformanceNavigationTiming
    | undefined;
  return {
    length: history.length,
    entries: entries.map((entry) => ({
      key: entry.key,
      url: entry.url ?? "",
    })),
    index:
      current && current.index >= 0 && current.index < entries.length
        ? current.index
        : null,
    url: location.href,
    navigation_type: loaded ? loaded.type : "navigate",
  };
}
function insertText(text: string) {
  let target = document;
  while (target.activeElement?.localName === "iframe") {
    const child = (target.activeElement as HTMLIFrameElement).contentDocument;
    if (!child) return false;
    target = child;
  }
  if (!target.execCommand("insertText", false, text))
    throw new Error("Could not insert text");
  const window = target.defaultView!;
  const field = target.activeElement;
  if (
    !(
      field instanceof window.HTMLInputElement ||
      field instanceof window.HTMLTextAreaElement
    )
  )
    return true;
  const box = field.getBoundingClientRect();
  const style = window.getComputedStyle(field);
  const top =
    box.top + parseFloat(style.borderTopWidth) + parseFloat(style.paddingTop);
  const bottom =
    box.bottom -
    parseFloat(style.borderBottomWidth) -
    parseFloat(style.paddingBottom);
  // The caret is as tall as the font and centered in the field.
  const canvas = target.createElement("canvas").getContext("2d")!;
  canvas.font = style.font;
  const metrics = canvas.measureText("");
  const caret = metrics.fontBoundingBoxAscent + metrics.fontBoundingBoxDescent;
  const inset = Math.max(0, (bottom - top - caret) / 2);
  if (top + inset < 0) {
    window.scrollBy(0, Math.floor(top + inset));
  } else if (bottom - inset > window.innerHeight) {
    window.scrollBy(0, Math.floor(bottom - inset - window.innerHeight));
  }
  return true;
}
