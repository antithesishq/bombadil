import { always, Formula } from "@antithesishq/bombadil";
import { type ConsoleEntry, extract } from "@antithesishq/bombadil/browser";

const responseStatus = extract((state) => {
  const first = state.window.performance.getEntriesByType("navigation")[0];
  return first && first instanceof PerformanceNavigationTiming
    ? first.responseStatus
    : null;
});

/** The page's response never has an HTTP status of 400 or above. */
export const noHttpErrorCodes: Formula = always(
  () => (responseStatus.current ?? 0) < 400,
);

function formatException(e: {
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
}): string {
  let result = e.text;
  if (e.remote_object?.description) {
    const firstLine = e.remote_object.description.split("\n")[0];
    result = `${e.text} ${firstLine}`;
  } else if (
    e.remote_object?.value !== null &&
    e.remote_object?.value !== undefined
  ) {
    const value = String(e.remote_object.value);
    if (value && value !== e.text) {
      result = `${e.text} ${value}`;
    }
  }
  if (e.stacktrace) {
    for (const frame of e.stacktrace) {
      result += "\n    at ";
      if (frame.name) result += frame.name + " ";
      result += `(${frame.url}:${frame.line}:${frame.column})`;
    }
  } else if (e.url) {
    result += `\n    at ${e.url}:${e.line}:${e.column}`;
  }
  return result;
}

const uncaughtExceptions = extract((state) =>
  state.errors.uncaughtExceptions.map(formatException),
);

/** No uncaught exception occurs in the page. */
export const noUncaughtExceptions: Formula = always(() =>
  uncaughtExceptions.current.every(
    (e) => !e.startsWith("Uncaught") || e.startsWith("Uncaught (in promise)"),
  ),
);

/** No promise rejection goes unhandled in the page. */
export const noUnhandledPromiseRejections: Formula = always(() =>
  uncaughtExceptions.current.every(
    (e) => !e.startsWith("Uncaught (in promise)"),
  ),
);

function firstLine(text: string): string {
  const end = text.indexOf("\n");
  return end === -1 ? text : text.slice(0, end);
}

function consoleMessage(args: ConsoleEntry["args"]): string {
  let message = "";
  for (let index = 0; index < args.length; index++) {
    const arg = args[index]!;
    if (index > 0) message += " ";
    message += typeof arg === "string" ? firstLine(arg) : JSON.stringify(arg);
  }
  return message;
}

// Every `console.error` call since the previous action, with its full
// arguments and its stack trace.
const consoleErrorEntries = extract((state) =>
  state.console.filter((entry) => entry.level === "error"),
).setStateKeyBehavior("excluded");

// Only Quest needs this. It tells states apart by their console errors, and
// the full entries are too detailed for that.
const consoleErrors = consoleErrorEntries
  .map((entries) =>
    entries.map((entry) => ({
      level: "error" as const,
      message: consoleMessage(entry.args),
    })),
  )
  .setStateKeyBehavior("excluded");

/** Nothing is logged to the console at error level. */
export const noConsoleErrors: Formula = always(
  () => consoleErrors.current?.length === 0,
);
