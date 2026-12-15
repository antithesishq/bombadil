/** The unit of a duration passed to `.within`. */
export type TimeUnit = "milliseconds" | "seconds";

/**
 * Whether a cell is part of the state key:
 *
 * - `excluded`: never in the key, but its snapshot is still recorded.
 * - `default`: available to Quest's key selection. Built-in extractors use
 *   this.
 * - `included`: always in the key, because the user asked for it with
 *   `extract`.
 */
export type StateKeyBehavior = "excluded" | "default" | "included";

/** A value that changes with the state being checked. */
export interface Cell<T> {
  get current(): T;
  update(snapshot: T): void;
  /**
   * Creates a new cell by mapping `f` over the value of this cell.
   */
  map<U extends JSON>(f: (value: T) => U): Cell<U>;
  setStateKeyBehavior(behavior: StateKeyBehavior): this;
}

/** A JSON-serializable value. */
export type JSON =
  | string
  | number
  | boolean
  | null
  | JSON[]
  | { [key: string | number | symbol]: JSON }
  | { toJSON(): JSON };

/** A cell backed by an extractor. Created by `extract`. */
export class ExtractorCell<T extends JSON, S> implements Cell<T> {
  public name: string | null = null;
  public stateKeyBehavior: StateKeyBehavior = "included";
  public readonly index: number;
  private snapshot: T | undefined;

  constructor(
    private runtime: Runtime<S>,
    private extract: (state: S) => T,
  ) {
    this.index = runtime.registerExtractor(this);
  }

  update(snapshot: T): void {
    this.snapshot = snapshot;
  }

  get current(): T {
    this.runtime.checkNotExtracting();
    this.runtime.recordAccess(this.index);
    if (this.snapshot === undefined) {
      throw new Error(
        `snapshot ${this.name} is not set for current state (this is a bug in the runtime)`,
      );
    } else {
      return this.snapshot;
    }
  }

  named(name: string) {
    this.name = name;
    return this;
  }

  setStateKeyBehavior(behavior: StateKeyBehavior): this {
    this.stateKeyBehavior = behavior;
    return this;
  }

  /**
   * Creates a new extractor cell by mapping `f` over this cell's value.
   */
  map<U extends JSON>(f: (value: T) => U): ExtractorCell<U, S> {
    // It reads this cell's snapshot rather than extracting again, because extractors
    // run in the order they were created, meaning the original cell has already run
    // when the mapped cell runs.
    return new ExtractorCell<U, S>(this.runtime, () => f(this.snapshot as T));
  }

  /**
   * Runs the extractor and updates its cached value.
   */
  run(state: S): T {
    const value = this.extract(state);
    this.update(value);
    return value;
  }
}

/** A custom action's name and handler. Created by `registerCustomAction`. */
export class RegisteredCustomAction<Args extends JSON[]> {
  constructor(
    public name: string,
    public run: (...args: Args) => Promise<void>,
  ) {}
}

type RunExtractorResult = {
  index: number;
  name: string | null;
  value: JSON;
  excluded: boolean;
};

/** Holds a specification's extractors and custom actions. */
export class Runtime<S> {
  extractors: ExtractorCell<any, S>[] = [];
  private extractingDepth: number = 0;
  private tracking = false;
  private accesses = new Set<number>();
  private customActions: Record<string, RegisteredCustomAction<any>> = {};

  registerExtractor(cell: ExtractorCell<any, S>): number {
    const index = this.extractors.length;
    this.extractors.push(cell);
    return index;
  }

  /**
   * Names `value` if it is one of this runtime's cells and has no name yet.
   * The bundle calls this with every top-level `const` bound to a call, so
   * it finds the cell by identity and reads nothing from any other value.
   */
  nameExtractor<T>(name: string, value: T): T {
    const cell = this.extractors.find((cell) => cell === value);
    if (cell !== undefined && cell.name === null) {
      cell.named(name);
    }
    return value;
  }

  startTracking(): void {
    this.tracking = true;
    this.accesses.clear();
  }

  stopTracking(): number[] {
    this.tracking = false;
    const result = Array.from(this.accesses);
    this.accesses.clear();
    return result;
  }

  recordAccess(index: number): void {
    if (this.tracking) {
      this.accesses.add(index);
    }
  }

  runExtractors(state: S): RunExtractorResult[] {
    return this.extractors.map((extractor, index) => {
      this.extractingDepth++;
      try {
        return {
          index,
          name: extractor.name,
          value: extractor.run(state),
          excluded: extractor.stateKeyBehavior === "excluded",
        };
      } finally {
        this.extractingDepth--;
      }
    });
  }

  checkNotExtracting(): void {
    if (this.extractingDepth > 0) {
      throw new Error(
        "Cannot access cell.current from within an extractor. " +
          "Extractors must only depend on the 'state' parameter. " +
          "Use shared helper functions to avoid duplication.",
      );
    }
  }

  registerCustomAction<Args extends JSON[]>(
    action: RegisteredCustomAction<Args>,
  ) {
    if (action.name in this.customActions) {
      throw new Error(`Custom action "${action.name}" is already registered.`);
    }
    this.customActions[action.name] = action;
  }

  async runCustomAction(name: string, args: unknown[]): Promise<void> {
    const action = this.customActions[name];
    if (!action) {
      return Promise.reject(
        new Error(`Custom action "${name}" is not registered.`),
      );
    }
    return action.run(...args);
  }
}
