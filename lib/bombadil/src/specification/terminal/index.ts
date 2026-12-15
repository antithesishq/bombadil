import {
  type ActionGenerator,
  type Cell,
  type JSON,
  type Tree,
} from "@antithesishq/bombadil";
import * as bombadil from "@antithesishq/bombadil";
import { Range, StringGenerator } from "@antithesishq/bombadil/actions";

/** A terminal size in character cells. */
export type Size<Number = number> = {
  columns: Number;
  rows: Number;
};

/** An action the terminal driver performs, with concrete values. */
export type Action<Number = number, String = string> =
  | { TypeText: String }
  | { Resize: Size<Number> }
  | { Click: { row: Range; column: Range } }
  | { ScrollUp: {} }
  | { ScrollDown: {} }
  | { Wait: {} };

/** An action with ranges and string generators as parameters. */
export type ActionTemplate = Action<Range, StringGenerator>;

/** A grid of character cells: the visible screen or the scrollback. */
export interface Grid {
  size: Size;
  /** @returns the cells of the row at `index`. */
  row(index: number): GridCell[];
  /**
   * @returns the rendered text of the row at `index`. Use {@link row} if you
   * need styling information of the individual grid cells.
   */
  rowText(index: number): string;
}

/** One character cell of a grid. */
export interface GridCell {
  /**
   * The cell's text. A single space for an empty cell, and the empty string
   * for a continuation cell (the trailing half of a wide character).
   * Concatenating `contents` across a row reconstructs `rowText`.
   */
  contents: string;
  wide: boolean;
  style: Style;
}

/** The terminal's cursor. */
export interface Cursor {
  /** Zero-indexed cursor position in the terminal's active screen. */
  position: CursorPosition;
  visible: boolean;
  blinking: boolean;
  visualStyle: CursorVisualStyle;
  color: Color;
}

/** A zero-indexed position in the grid. */
export interface CursorPosition {
  column: number;
  row: number;
}

/** The shape the cursor is drawn with. */
export type CursorVisualStyle =
  | "Bar"
  | "Block"
  | "Underline"
  | "BlockHollow"
  | "Unknown";

/** The terminal's default color, a palette index, or an RGB value. */
export type Color =
  | "None"
  | { Palette: number }
  | { RGB: { r: number; g: number; b: number } };

/** The underline style of a cell. */
export type Underline =
  | "None"
  | "Single"
  | "Double"
  | "Curly"
  | "Dotted"
  | "Dashed";

/**
 * Bit flags packed into {@link Style.attributes}. Use {@link Attributes.has} to
 * test membership rather than the bitwise operators directly.
 */
export enum Attributes {
  Bold = 0b00000001,
  Italic = 0b00000010,
  Blink = 0b00000100,
  Inverse = 0b00001000,
  Strikethrough = 0b00010000,
  Dim = 0b00100000,
  Invisible = 0b01000000,
  Overline = 0b10000000,
}

/** Helpers for the `Attributes` flags. */
export namespace Attributes {
  /** @returns whether `style` has the given `attribute` set. */
  export function has(style: Style, attribute: Attributes): boolean {
    return (style.attributes & attribute) !== 0;
  }
}

/** The colors and text attributes of a cell. */
export interface Style {
  foregroundColor: Color;
  backgroundColor: Color;
  underlineColor: Color;
  underline: Underline;
  /** Bit mask of the {@link Attributes} flags. Query with {@link Attributes.has}. */
  attributes: number;
}

/** The terminal state that extractors read. */
export interface State {
  grid: Grid;
  // Lines scrolled off the top of the screen, oldest first: at most
  // `--scrollback-lines-max`, often fewer as old lines are dropped in blocks.
  // Empty on the alternate screen.
  scrollback: Grid;
  // How many lines the viewport can scroll up and down.
  scroll: { above: number; below: number };
  /** @deprecated Use `scroll.above`. */
  scrollOffset: number;
  cursor: Cursor;
  exitStatus: {
    code: number;
    signal: string | null;
  } | null;
  lastAction: Action | null;
}

/** Creates a cell whose value is extracted from each captured state. */
export function extract<T extends JSON>(query: (state: State) => T): Cell<T> {
  return bombadil.extract<State, T>(query);
}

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
