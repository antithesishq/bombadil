import {
  CustomAction,
  type ActionGenerator,
  type Cell,
  type JSON,
  type Tree,
} from "@antithesishq/bombadil";
import * as bombadil from "@antithesishq/bombadil";
import { Range, StringGenerator } from "@antithesishq/bombadil/actions";

/** A point in viewport coordinates. */
export type Point<Number = number> = {
  x: Number;
  y: Number;
};

/** An action the browser driver performs, with concrete values. */
export type Action<Number = number, String = string> =
  | CustomAction<JSON[]>
  | "Back"
  | "Forward"
  | "Reload"
  | "Wait"
  | { Click: { fingerprint: Fingerprint; point: Point<Number> } }
  | {
      DoubleClick: {
        fingerprint: Fingerprint;
        point: Point<Number>;
        /**
         * @deprecated has no effect
         */
        delayMillis?: Range;
      };
    }
  | { Hover: { fingerprint: Fingerprint; point: Point<Number> } }
  | {
      TypeText: {
        text: String;
        /**
         * @deprecated has no effect
         */
        delayMillis?: Range;
      };
    }
  | {
      PressKey: {
        code: number;
        shift?: boolean;
        ctrl?: boolean;
        alt?: boolean;
        meta?: boolean;
      };
    }
  | { Scroll: { origin: Point<Number>; delta: Point<Number> } }
  | { SetFileInputFiles: { selector: string; files: string[] } }
  | {
      MouseDrag: {
        from: Point;
        to: Point;
        steps: Number;
        delayMillis: Number;
      };
    }
  | { SetViewport: { width: Number; height: Number } };

/** An action with ranges and string generators as parameters. */
export type ActionTemplate =
  | Action<Range, StringGenerator>
  | {
      /** @deprecated use `Scroll` with a negative `delta.y` */
      ScrollUp: { origin: Point; distance: Range };
    }
  | {
      /** @deprecated use `Scroll` with a positive `delta.y` */
      ScrollDown: { origin: Point; distance: Range };
    };

/** The page state that extractors read. */
export interface State {
  document: HTMLDocument;
  window: Window;
  navigationHistory: {
    back: NavigationEntry[];
    current: NavigationEntry;
    forward: NavigationEntry[];
  };
  errors: {
    uncaughtExceptions: {
      /** Microseconds since the Unix epoch. */
      timestamp: number | null;
      text: string;
      line: number;
      column: number;
      url: string | null;
      remote_object: {
        type_name: string;
        subtype: string | null;
        class_name: string | null;
        description: string | null;
        value: unknown;
      } | null;
      stacktrace:
        | { name: string; line: number; column: number; url: string }[]
        | null;
    }[];
  };
  console: ConsoleEntry[];
  lastAction: Action | null;
  resources: Resources;
  /**
   * The media queries of the page's stylesheets, one per distinct query text,
   * sorted by text. Includes cross-origin stylesheets.
   */
  mediaQueries: MediaQuery[];
}

/** A media query from the page's stylesheets. */
export interface MediaQuery {
  /** The query as written, like `screen and (min-width: 600px)`. */
  text: string;
  /** Whether the query matches right now. */
  active: boolean;
  /**
   * The features the query compares to a value. For range syntax like
   * `(400px <= width < 2000px)` the browser reports only the last value, and
   * not the comparison.
   */
  expressions: MediaExpression[];
}

/** A media feature comparison in a media query. */
export interface MediaExpression {
  /** The feature name, like `min-width` or `width`. */
  feature: string;
  value: number;
  unit: string;
  /** The value as CSS pixels, when it is a length. */
  pixels: number | null;
}

/**
 * Per-state page metrics from Chrome DevTools `Performance.getMetrics`. Times
 * are floating-point seconds.
 */
export interface Resources {
  js_heap_used: number;
  js_heap_total: number;
  dom_nodes: number;
  documents: number;
  js_event_listeners: number;
  layout_objects: number;
  timestamp: number;
  thread_time: number;
  task_duration: number;
  script_duration: number;
}

/** An entry in the navigation history. */
export type NavigationEntry = {
  id: number;
  title: string;
  url: string;
};

/**
 * One frame of a JavaScript call stack. `line` and `column` start at 0 and
 * point into the script as the browser loaded it. That is the instrumented
 * script, unless instrumentation is off.
 */
export type CallFrame = {
  name: string;
  line: number;
  column: number;
  url: string;
};

/**
 * A `console.warn` or `console.error` call. `timestamp` is in microseconds
 * since the Unix epoch. `stackTrace` starts at the innermost frame and holds at
 * most 32 frames. A state keeps at most 256 frames per level, and entries
 * logged after that have no stack trace.
 */
export type ConsoleEntry = {
  timestamp: number;
  level: "warning" | "error";
  args: JSON[];
  stackTrace: CallFrame[] | null;
};

// Specifically-typed wrappers over the generic factory functions in
// `@antithesishq/bombadil`.

/** Creates a cell whose value is extracted from each captured state. */
export function extract<T extends JSON>(query: (state: State) => T): Cell<T> {
  return bombadil.extract<State, T>(query);
}

// Per-session analytics and campaign parameters (`_gl`, `utm_*`, ad click ids),
// which would make every page a new location.
const TRACKING_PARAMETERS = new Set([
  "_gl",
  "gclid",
  "dclid",
  "gbraid",
  "wbraid",
  "fbclid",
  "msclkid",
  "twclid",
  "yclid",
  "igshid",
  "mc_cid",
  "mc_eid",
  "hsCtaTracking",
]);

function isTrackingParameter(key: string): boolean {
  return (
    TRACKING_PARAMETERS.has(key) ||
    key.startsWith("utm_") ||
    key.startsWith("_ga") ||
    key.startsWith("_hs")
  );
}

const DIGITS = /^[0-9]+$/;
const UUID = /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/i;

// All digits or a UUID becomes `#id`, so that `/posts/42` and `/posts/43` are
// one place to the key.
function maskId(value: string): string {
  return DIGITS.test(value) || UUID.test(value) ? "#id" : value;
}

function decode(part: string): string {
  try {
    return decodeURIComponent(part.replace(/\+/g, " "));
  } catch {
    return part;
  }
}

function compare(a: string, b: string): number {
  return a < b ? -1 : a > b ? 1 : 0;
}

// The abstract page location for the state key. The path and the fragment have
// ID segments masked, and the query part is sorted with tracking parameters and
// values masked. No host component. It is registered here, and not exported,
// so that every browser specification has it automatically.
bombadil
  .extract((state: State) => {
    const location = state.window.location;
    const pathname =
      "/" +
      location.pathname
        .split("/")
        .filter((segment) => segment.length > 0)
        .map(maskId)
        .join("/");
    const hash = location.hash.split("/").map(maskId).join("/");
    const query: [string, string][] = [];
    for (const pair of location.search.replace(/^\?/, "").split("&")) {
      if (!pair) continue;
      const eq = pair.indexOf("=");
      const key = decode(eq < 0 ? pair : pair.slice(0, eq));
      if (isTrackingParameter(key)) continue;
      query.push([key, eq < 0 ? "" : maskId(decode(pair.slice(eq + 1)))]);
    }
    query.sort(
      ([keyA, valueA], [keyB, valueB]) =>
        compare(keyA, keyB) || compare(valueA, valueB),
    );
    return { pathname, hash, query };
  })
  .named("abstractLocation");

/**
 * Creates an action generator from the templates possible in the current state.
 */
export function actions(
  generate: () => Tree<ActionTemplate> | ActionTemplate[],
): ActionGenerator<ActionTemplate> {
  return bombadil.actions<ActionTemplate>(generate);
}

/** Combines actions and generators, each with a relative weight. */
export function weighted(
  value: [number, ActionTemplate | ActionGenerator<ActionTemplate>][],
): ActionGenerator<ActionTemplate> {
  return bombadil.weighted<ActionTemplate>(value);
}

/**
 * Register a new custom action, returning a function used to create
 * action templates in generators. Name must be unique.
 *
 * The first two parameters to the handler are `Document` and `Window`, and then
 * any arguments passed to the function.
 */
export function registerCustomAction<Args extends JSON[]>(
  name: string,
  handler: (document: Document, window: Window, ...args: Args) => Promise<void>,
): (...args: Args) => ActionTemplate {
  return bombadil.registerCustomAction(name, (...args) =>
    handler(document, window, ...args),
  );
}

// Fingerprints

/**
 * DOM element fingerprint. String fields are either non-blank or `null`, and
 * `structuralPath` is set iff all other nullable fields are `null`. Ids
 * generated by React's `useId` are left out (`null`).
 */
export type Fingerprint = {
  testId: string | null;
  /** The `id` attribute, or `null` when it looks generated by a framework. */
  id: string | null;
  role: string | null;
  accessibleName: string | null;
  tag: string;
  href: string | null;
  nameAttr: string | null;
  placeholder: string | null;
  inputType: string | null;
  textContent: string | null;
  structuralPath: string | null;
};

function nonBlank(value: string | null | undefined): string | null {
  return value && value.trim().length > 0 ? value : null;
}

// Ids from React's `useId` change between page loads, so they can't identify
// an element.
const ID_GENERATED_REACT =
  /(?:^|[^0-9A-Za-z])(?::[rRS][0-9a-v]+(?:H[0-9a-v]+)?:|«[rRS][0-9a-v]+(?:H[0-9a-v]+)?»|_[rRS]_[0-9a-v]+(?:H[0-9a-v]+)?_)/;

// The counters MUI, radix and headlessui used before `useId`.
const ID_GENERATED_COUNTER =
  /^(?:mui|radix)-\d+(?:-|$)|^headlessui-[a-z-]+-\d+$/;

// A nanoid of the default length. It is told apart from a hand-written id by
// letter case that doesn't read as words: a capital after a lowercase letter
// that doesn't start a word (`xQ7`), or capitals running into lowercase
// (`QKm`).
const ID_GENERATED_NANOID =
  /^(?=[\w-]{21}$).*(?:[a-z][A-Z](?![a-z])|[A-Z]{2}[a-z])/;

function idIsGenerated(id: string): boolean {
  return (
    ID_GENERATED_REACT.test(id) ||
    ID_GENERATED_COUNTER.test(id) ||
    ID_GENERATED_NANOID.test(id)
  );
}

/** Computes an element's fingerprint. */
export function getFingerprint(element: Element): Fingerprint {
  const attribute = (name: string) => nonBlank(element.getAttribute(name));

  const tag = element.tagName.toLowerCase();

  const testId =
    attribute("data-testid") ??
    attribute("data-test-id") ??
    attribute("data-cy") ??
    attribute("data-test");

  const idRaw = attribute("id");
  const id = idRaw !== null && idIsGenerated(idRaw) ? null : idRaw;
  const role = attribute("role");

  const labelledBy = attribute("aria-labelledby");
  const accessibleName =
    attribute("aria-label") ??
    (labelledBy
      ? nonBlank(document.getElementById(labelledBy)?.textContent?.trim())
      : null) ??
    attribute("title");

  const href = attribute("href");
  const nameAttr = attribute("name");
  const placeholder = attribute("placeholder");
  const inputType = attribute("type");

  const rawText = nonBlank(element.textContent?.trim());
  const textContent = rawText && rawText.length <= 200 ? rawText : null;

  const hasIdentifier = [
    testId,
    id,
    role,
    accessibleName,
    href,
    nameAttr,
    placeholder,
    inputType,
    textContent,
  ].some((value) => value !== null);

  const structuralPath = hasIdentifier
    ? null
    : (nonBlank(getStructuralPath(element)) ?? tag);

  return {
    tag,
    testId,
    id,
    role,
    accessibleName,
    href,
    nameAttr,
    placeholder,
    inputType,
    textContent,
    structuralPath,
  };
}

function getStructuralPath(el: Element): string {
  const parts: string[] = [];
  let current: Element | null = el;

  while (current && current !== document.documentElement) {
    const parent: HTMLElement | null = current.parentElement;
    if (!parent) break;

    const siblings = Array.from(parent.children).filter(
      (c) => c.tagName === current!.tagName,
    );
    const index = siblings.indexOf(current as HTMLElement);
    const suffix = siblings.length > 1 ? `[${index}]` : "";
    parts.unshift(`${current.tagName.toLowerCase()}${suffix}`);
    current = parent;
  }

  return parts.join(" > ");
}
