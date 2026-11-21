import {
  RegisteredCustomAction,
  ExtractorCell,
  Runtime,
  type JSON,
  type TimeUnit,
} from "@antithesishq/bombadil/internal";

import * as bombadilActions from "@antithesishq/bombadil/actions";
import {
  type Tree,
  type ActionGenerator,
} from "@antithesishq/bombadil/actions";

export {
  type Cell,
  type JSON,
  type StateKeyBehavior,
  type TimeUnit,
} from "@antithesishq/bombadil/internal";
export { ActionGenerator, type Tree } from "@antithesishq/bombadil/actions";

/**
 * The runtime singleton that all `extract` calls register into and that
 * is used from the Rust-side verifier.
 *
 * @internal
 */
export const runtime = new Runtime<unknown>();

/**
 * Creates a cell whose value is extracted from each captured state. Prefer the
 * driver module's export.
 */
export function extract<S, T extends JSON>(
  query: (state: S) => T,
): ExtractorCell<T, S> {
  return new ExtractorCell<T, unknown>(runtime, query as (state: unknown) => T);
}

/**
 * Creates an action generator from the templates possible in the current state.
 * Prefer the driver module's export.
 */
export function actions<A>(generate: () => Tree<A> | A[]): ActionGenerator<A> {
  return bombadilActions.actions(generate);
}

/**
 * Identifies a custom action and provides it with its arguments.
 * This base action might not be supported by all drivers.
 */
export type CustomAction<Args> = {
  Custom: { name: string; args: Args };
};

/**
 * Register a new custom action, returning a function used to create
 * action templates in generators. Name must be unique. Prefer using
 * the export from the driver module, which has more a specific type.
 */
export function registerCustomAction<Args extends JSON[]>(
  name: string,
  handler: (...args: Args) => Promise<void>,
): (...args: Args) => CustomAction<Args> {
  runtime.registerCustomAction(new RegisteredCustomAction(name, handler));
  return (...args) => ({ Custom: { name, args } });
}

/**
 * Combines actions and generators, each with a relative weight. Prefer the
 * driver module's export.
 */
export function weighted<A>(
  value: [number, A | ActionGenerator<A>][],
): ActionGenerator<A> {
  return bombadilActions.weighted(value);
}

/**
 * A temporal logic formula. Bombadil checks exported formulas as properties.
 */
export class Formula {
  /** Negates this formula. */
  not(): Formula {
    return new Not(this);
  }
  /** Holds when both this formula and `that` hold. */
  and(that: IntoFormula): Formula {
    return new And(this, now(that));
  }
  /** Holds when this formula or `that` holds. */
  or(that: IntoFormula): Formula {
    return new Or(this, now(that));
  }
  /** Holds when this formula does not hold, or `that` holds. */
  implies(that: IntoFormula): Formula {
    return new Implies(this, now(that));
  }
}

/** The result of a condition in one state. Created by `now`. */
export class Pure extends Formula {
  constructor(
    private pretty: string,
    public value: boolean,
  ) {
    super();
  }

  override toString() {
    return this.pretty;
  }
}

/** The conjunction of two formulas. Created by `Formula.and`. */
export class And extends Formula {
  constructor(
    public left: Formula,
    public right: Formula,
  ) {
    super();
  }

  override toString() {
    return `(${this.left}) && (${this.right})`;
  }
}

/** The disjunction of two formulas. Created by `Formula.or`. */
export class Or extends Formula {
  constructor(
    public left: Formula,
    public right: Formula,
  ) {
    super();
  }
}

/** An implication between two formulas. Created by `Formula.implies`. */
export class Implies extends Formula {
  constructor(
    public left: Formula,
    public right: Formula,
  ) {
    super();
  }

  override toString() {
    return `${this.left}.implies(${this.right})`;
  }
}

/** The negation of a formula. Created by `not` and `Formula.not`. */
export class Not extends Formula {
  constructor(public subformula: Formula) {
    super();
  }
  override toString() {
    return `!(${this.subformula.toString()})`;
  }
}

/** A formula about the next captured state. Created by `next`. */
export class Next extends Formula {
  constructor(public subformula: Formula) {
    super();
  }

  override toString() {
    return `next(${this.subformula})`;
  }
}

/** A formula about this state and every future state. Created by `always`. */
export class Always extends Formula {
  constructor(
    public boundMillis: number | null,
    public subformula: Formula,
  ) {
    super();
  }

  /** Limits the formula to the given duration. */
  within(n: number, unit: TimeUnit): Formula {
    if (this.boundMillis !== null) {
      throw new Error("time bound is already set for `always`");
    }
    let durationMillis: number;
    switch (unit) {
      case "milliseconds":
        durationMillis = n;
        break;
      case "seconds":
        durationMillis = n * 1000;
        break;
    }
    return new Always(durationMillis, this.subformula);
  }

  override toString() {
    return this.boundMillis === null
      ? `always(${this.subformula})`
      : `always(${this.subformula}).within(${this.boundMillis}, "milliseconds")`;
  }
}

/** A formula about this state or some future state. Created by `eventually`. */
export class Eventually extends Formula {
  constructor(
    public boundMillis: number | null,
    public subformula: Formula,
  ) {
    super();
  }

  /** Sets the deadline for the subformula to hold. */
  within(n: number, unit: TimeUnit): Formula {
    if (this.boundMillis !== null) {
      throw new Error("time bound is already set for `eventually`");
    }
    let durationMillis: number;
    switch (unit) {
      case "milliseconds":
        durationMillis = n;
        break;
      case "seconds":
        durationMillis = n * 1000;
        break;
    }
    return new Eventually(durationMillis, this.subformula);
  }

  override toString() {
    return this.boundMillis === null
      ? `eventually(${this.subformula})`
      : `eventually(${this.subformula}).within(${this.boundMillis}, "milliseconds")`;
  }
}

/** A lazily evaluated formula. Created by `now`. */
export class Thunk extends Formula {
  constructor(
    private pretty: string,
    public apply: () => Formula,
  ) {
    super();
  }

  override toString() {
    return this.pretty;
  }
}

/** A formula, or a function that returns a boolean or a formula. */
export type IntoFormula = (() => Formula | boolean) | Formula;

/** Negates a formula or a condition. */
export function not(value: IntoFormula) {
  return new Not(now(value));
}

/** Lifts a condition into a formula about the current state. */
export function now(x: IntoFormula): Formula {
  if (typeof x === "function") {
    const pretty = x
      .toString()
      .replaceAll(/\t/g, "  ")
      .replaceAll(/(\|\||&&)/g, (_, operator) => "\n  " + operator);

    function liftResult(result: Formula | boolean): Formula {
      return typeof result === "boolean" ? new Pure(pretty, result) : result;
    }

    return new Thunk(pretty, () => liftResult(x()));
  }

  return x;
}

/** The next captured state must satisfy `x`. */
export function next(x: IntoFormula): Formula {
  return new Next(now(x));
}

/** This state and every future state must satisfy `x`. */
export function always(x: IntoFormula): Always {
  return new Always(null, now(x));
}

/** This state or a future state must satisfy `x`. */
export function eventually(x: IntoFormula): Eventually {
  return new Eventually(null, now(x));
}
