import { extract } from "@antithesishq/bombadil/browser";
export {
  clicks,
  inputs,
  scroll,
  back,
  forward,
  reload,
} from "@antithesishq/bombadil/browser/defaults/actions";

// What a page looks like to a specification, without what differs between
// two runs of the same actions, like times.
const page = extract((state) => ({
  url: state.window.location.href,
  title: state.document.title,
  body: state.document.body.innerText,
  text: state.document.querySelector("#text")?.value ?? null,
  scrollY: state.window.scrollY,
  historyLength: state.window.history.length,
  back: state.navigationHistory.back.map((entry) => entry.url),
  forward: state.navigationHistory.forward.map((entry) => entry.url),
  console: state.console.map((entry) => ({
    level: entry.level,
    args: entry.args,
  })),
  exceptions: state.errors.uncaughtExceptions.length,
}));
