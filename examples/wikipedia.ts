// The search goes from www.wikipedia.org to en.wikipedia.org, so allow both:
//
//   bombadil browser test https://www.wikipedia.org examples/wikipedia.ts \
//     --allow-url '*://*.wikipedia.org/*'

import { eventually } from "@antithesishq/bombadil";
import {
  actions,
  extract,
  registerCustomAction,
} from "@antithesishq/bombadil/browser";

const title = extract(
  (state) => state.document.querySelector("h1")?.textContent?.trim() ?? "",
);

export const hasReachedResultsPage = eventually(
  () => title.current === "Bombadil",
).within(10, "seconds");

const search = registerCustomAction(
  "search",
  async (document, _window, query: string) => {
    const searchButton = document.querySelector<HTMLButtonElement>(
      "#search-form [type=submit]",
    );
    if (!searchButton) {
      throw new Error("Search button not found");
    }
    const searchInput = document.querySelector<HTMLInputElement>(
      "#search-form [type=search]",
    );
    if (!searchInput) {
      throw new Error("Search input not found");
    }
    searchInput.focus();
    searchInput.value = query;
    searchInput.dispatchEvent(new Event("input", { bubbles: true }));
    searchButton.click();
  },
);

const myWait = registerCustomAction("myWait", async () => {});

export const myActions = actions(() => [search("Bombadil"), myWait()]);
