export {
  noHttpErrorCodes,
  noUncaughtExceptions,
  noUnhandledPromiseRejections,
  noConsoleErrors,
} from "@antithesishq/bombadil/browser/defaults/properties";

import {
  scroll,
  clicks,
  hovers,
  inputs,
  navigation,
  viewports,
  waitOnce,
} from "@antithesishq/bombadil/browser/defaults/actions";
import { ActionGenerator } from "@antithesishq/bombadil";
import { ActionTemplate, weighted } from "@antithesishq/bombadil/browser";

/** The default actions: clicks, inputs, scrolling, navigation, and waiting. */
export const defaultActions: ActionGenerator<ActionTemplate> = weighted([
  [100, clicks],
  [100, inputs],
  [10, hovers],
  [50, scroll],
  [10, navigation],
  [5, viewports],
  [1, waitOnce],
]);
