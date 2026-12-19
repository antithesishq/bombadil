/**
 * Like `querySelectorAll`, but searches the page as it's rendered: into
 * shadow roots, through slots to the elements assigned to them (or to their
 * fallback content), and into same-origin iframes. The light-DOM children of
 * a shadow host are only reached through the slots they're assigned to.
 *
 * The native `querySelectorAll` does the matching, as it's much faster than
 * matching one element at a time, but it doesn't cross any of these
 * boundaries. We find them in a walk of our own, leave out the matches past
 * them, and search past each boundary separately.
 */
export function queryAll(root: Element, selector: string): Element[] {
  const results: Element[] = [];

  const visit = (element: Element) => {
    if (element.matches(selector)) results.push(element);
    if (!cross(element)) search(element);
  };

  // Searches what's past a boundary, returning false for other elements.
  const cross = (element: Element): boolean => {
    if (element.shadowRoot) {
      search(element.shadowRoot);
    } else if (element.localName === "slot") {
      for (const assigned of (element as HTMLSlotElement).assignedElements({
        flatten: true,
      })) {
        visit(assigned);
      }
    } else if (
      element.localName === "iframe" &&
      (element as HTMLIFrameElement).contentDocument?.body
    ) {
      visit((element as HTMLIFrameElement).contentDocument!.body);
    } else {
      return false;
    }
    return true;
  };

  // Searches the descendants of `container`.
  const search = (container: Element | ShadowRoot) => {
    const boundaries = new Set<Element>();
    const stack: Element[] = [];
    for (let child = container.firstElementChild; child; ) {
      stack.push(child);
      child = child.nextElementSibling;
    }
    while (stack.length > 0) {
      const element = stack.pop()!;
      if (isBoundary(element)) {
        boundaries.add(element);
        continue;
      }
      for (let child = element.firstElementChild; child; ) {
        stack.push(child);
        child = child.nextElementSibling;
      }
    }

    const matches = container.querySelectorAll(selector);
    for (let i = 0; i < matches.length; i++) {
      const element = matches[i]!;
      if (!isPast(element, container, boundaries)) results.push(element);
    }
    for (const boundary of boundaries) cross(boundary);
  };

  visit(root);
  return results;
}

function isBoundary(element: Element): boolean {
  return (
    element.shadowRoot !== null ||
    element.localName === "slot" ||
    (element.localName === "iframe" &&
      !!(element as HTMLIFrameElement).contentDocument?.body)
  );
}

// Whether a descendant of `container` is past one of its boundaries.
function isPast(
  element: Element,
  container: Element | ShadowRoot,
  boundaries: Set<Element>,
): boolean {
  for (
    let ancestor = element.parentElement;
    ancestor && ancestor !== container;
    ancestor = ancestor.parentElement
  ) {
    if (boundaries.has(ancestor)) return true;
  }
  return false;
}

/** Whether the element's computed style displays it. */
export function isVisible(window: Window, element: Element): boolean {
  const style = window.getComputedStyle(element);
  return (
    style.display !== "none" &&
    style.visibility !== "hidden" &&
    parseFloat(style.opacity || "1") > 0.0
  );
}

type Point = { x: number; y: number };

/**
 * The top viewport of the page. It knows what's at a point, also inside
 * shadow roots and same-origin iframes. Create a new one for every
 * extraction, because it caches layout.
 */
export class Viewport {
  window: Window;
  width: number;
  height: number;
  private frames = new Map<Element, Point | null>();

  constructor(window: Window) {
    this.window = window;
    this.width = window.innerWidth;
    this.height = window.innerHeight;
  }

  // Returns the innermost element at a point in the top viewport, looking
  // into shadow roots and iframes. Returns null if there's no element there
  // or if it's in an iframe that we can't look into.
  elementAt(x: number, y: number): Element | null {
    if (!(x >= 0 && x < this.width && y >= 0 && y < this.height)) return null;

    let root: DocumentOrShadowRoot = this.window.document;
    let hit: Element | null = null;
    for (;;) {
      const inner = root.elementFromPoint(x, y);
      if (!inner || inner === hit) return hit;
      hit = inner;
      if (hit.shadowRoot) {
        root = hit.shadowRoot;
      } else if (hit.localName === "iframe") {
        const document = (hit as HTMLIFrameElement).contentDocument;
        const origin = document && this.frameOrigin(hit);
        if (!document || !origin) return null;
        x -= origin.x;
        y -= origin.y;
        root = document;
      } else {
        return hit;
      }
    }
  }

  // Returns the top left corner of an iframe's content in its parent's
  // viewport, or null if the iframe is transformed.
  frameOrigin(frame: Element): Point | null {
    let origin = this.frames.get(frame);
    if (origin === undefined) {
      const view = frame.ownerDocument.defaultView!;
      // An offset is all we use to translate points into the iframe. That
      // isn't enough if the iframe or one of its ancestors is scaled,
      // rotated or flipped, so we give up on those. A transform that only
      // moves the iframe is fine.
      let transformed = false;
      let node: Node | null = frame;
      while (node && !transformed) {
        if (node.nodeType === Node.ELEMENT_NODE) {
          const style = view.getComputedStyle(node as Element);
          transformed =
            (style.scale ?? "none") !== "none" ||
            (style.rotate ?? "none") !== "none" ||
            !/^(none|matrix\(1, 0, 0, 1, .*\))$/.test(style.transform);
        }
        node =
          (node as Element).assignedSlot ??
          node.parentNode ??
          (node as ShadowRoot).host ??
          null;
      }
      if (transformed) {
        origin = null;
      } else {
        const rect = frame.getBoundingClientRect();
        const style = view.getComputedStyle(frame);
        origin = {
          x:
            rect.left +
            parseFloat(style.borderLeftWidth) +
            parseFloat(style.paddingLeft),
          y:
            rect.top +
            parseFloat(style.borderTopWidth) +
            parseFloat(style.paddingTop),
        };
      }
      this.frames.set(frame, origin);
    }
    return origin;
  }

  // Returns the top left corner of a document in the top viewport, or null
  // if one of the iframes around it is transformed.
  documentOrigin(document: Document): Point | null {
    let x = 0;
    let y = 0;
    let view: Window | null = document.defaultView;
    while (view !== this.window) {
      const frame: Element | null | undefined = view?.frameElement;
      const origin = frame && this.frameOrigin(frame);
      if (!view || !origin) return null;
      x += origin.x;
      y += origin.y;
      view = view.parent;
    }
    return { x, y };
  }
}

// Directions from the centre of a box to the middle of each of its quarters.
const QUARTERS = [
  [-1, -1],
  [1, -1],
  [-1, 1],
  [1, 1],
] as const;

/** Finds a point to click on an element so that the click reaches it. */
export class ClickablePoints {
  private viewport: Viewport;
  // The bounding boxes of elements that we found covering a target. A box
  // is null when the element is inside an iframe.
  private covers = new Map<Element, DOMRect | null>();

  constructor(viewport: Viewport) {
    this.viewport = viewport;
  }

  /**
   * Returns a point in the top viewport where a click reaches the element,
   * or null if we can't find one. A click reaches the element when it lands
   * on the element itself, on something inside it, or on its label. This
   * also works for elements in shadow roots and same-origin iframes.
   *
   * We try the centre of the element first. If something else is there, we
   * try the points halfway between the centre and each corner. For an
   * element that wraps over several lines, like a link, we try the centre
   * of each of its first four lines instead.
   */
  get(element: Element): Point | null {
    const viewport = this.viewport;
    const rect = element.getBoundingClientRect();
    if (!(rect.width > 0 && rect.height > 0)) return null;

    const origin = viewport.documentOrigin(element.ownerDocument);
    if (!origin) return null;

    const left = origin.x + rect.left;
    const top = origin.y + rect.top;
    const right = left + rect.width;
    const bottom = top + rect.height;
    if (
      right <= 0 ||
      left >= viewport.width ||
      bottom <= 0 ||
      top >= viewport.height
    )
      return null;

    const centerX = left + rect.width / 2;
    const centerY = top + rect.height / 2;
    const hit = viewport.elementAt(centerX, centerY);
    if (hit) {
      if (landsOn(element, hit)) return { x: centerX, y: centerY };

      // If we hit an ancestor, then nothing covers the element. This happens
      // with a wrapped link, because the centre of its box is between lines.
      if (!isInside(element, hit)) {
        let over = this.covers.get(hit);
        if (over === undefined) {
          over =
            hit.ownerDocument === viewport.window.document
              ? hit.getBoundingClientRect()
              : null;
          this.covers.set(hit, over);
        }
        // If the cover's box contains the whole element, then the other
        // points are covered too and there's no need to try them.
        if (
          over &&
          over.left <= left &&
          over.top <= top &&
          over.right >= right &&
          over.bottom >= bottom
        )
          return null;
      }
    }

    const fragments = element.getClientRects();
    if (fragments.length > 1) {
      for (let i = 0; i < fragments.length && i < 4; i++) {
        const fragment = fragments[i]!;
        const x = origin.x + fragment.left + fragment.width / 2;
        const y = origin.y + fragment.top + fragment.height / 2;
        if (landsOn(element, viewport.elementAt(x, y))) return { x, y };
      }
      return null;
    }

    // The centre is covered, so we try the middle of each quarter of the
    // element. This finds a point when something covers only part of it.
    for (const [signX, signY] of QUARTERS) {
      const x = centerX + (signX * rect.width) / 4;
      const y = centerY + (signY * rect.height) / 4;
      if (landsOn(element, viewport.elementAt(x, y))) return { x, y };
    }
    return null;
  }
}

function landsOn(element: Element, hit: Element | null): boolean {
  if (!hit) return false;
  if (isInside(hit, element)) return true;

  // A click on a label also clicks its control, unless the click lands on
  // a link or a button inside the label.
  const label = hit.closest("label,a,button,input,select,textarea");
  return (
    label?.localName === "label" &&
    (label as HTMLLabelElement).control === element
  );
}

// Like `ancestor.contains(node)`, but it follows the tree as it's rendered.
// A slotted node counts as inside its slot, and a shadow tree as inside its
// host.
function isInside(node: Node | null, ancestor: Element): boolean {
  while (node) {
    if (node === ancestor) return true;
    node =
      (node as Element).assignedSlot ??
      node.parentNode ??
      (node as ShadowRoot).host ??
      null;
  }
  return false;
}

/**
 * One axis of a scroll container, or of a viewport, that the mouse wheel can
 * scroll.
 */
export type WheelScroll = {
  // Where to send the wheel event.
  origin: Point;
  horizontal: boolean;
  // How far it can scroll each way.
  backward: number;
  forward: number;
  // The length of the container along the axis.
  size: number;
  snaps: boolean;
};

type Scroller = {
  // A document stands for its viewport.
  target: Element | Document;
  snaps: boolean;
  // Lengths are in top viewport pixels.
  width: number;
  height: number;
  x: ScrollAxis;
  y: ScrollAxis;
};

type ScrollAxis = {
  min: number;
  value: number;
  max: number;
  // Never passes a scroll on to its container.
  contains: boolean;
};

// We ignore overflow smaller than a line of text, because scrolling it
// brings nothing new into view.
const OVERFLOW_MIN = 16;

// Where we try to send a wheel event in a box: the centre first, and then
// the middle of each quarter.
const WHEEL_POINTS = [[0, 0], ...QUARTERS] as const;

/**
 * Returns what the mouse wheel can scroll on the page and where to send the
 * wheel event for it. That's the page itself, the scroll containers in it,
 * and the same for same-origin iframes.
 */
export function wheelScrolls(viewport: Viewport): WheelScroll[] {
  const window = viewport.window;
  const scrollers = new Map<Element | Document, Scroller>();

  const page = viewportScroller(window, window.document);
  if (page) scrollers.set(page.target, page);

  const stack: Element[] = [];
  if (window.document.documentElement) {
    stack.push(window.document.documentElement);
  }
  while (stack.length > 0) {
    const element = stack.pop()!;

    let children: ParentNode | null = element;
    if (element.shadowRoot) {
      children = element.shadowRoot;
    } else if (element.localName === "slot") {
      children = null;
      for (const assigned of (element as HTMLSlotElement).assignedElements({
        flatten: true,
      })) {
        stack.push(assigned);
      }
    } else if (element.localName === "iframe") {
      children = null;
      const framed = (element as HTMLIFrameElement).contentDocument;
      if (framed?.documentElement) {
        stack.push(framed.documentElement);
        const frame = viewportScroller(window, framed);
        if (frame) scrollers.set(frame.target, frame);
      }
    }
    if (children) {
      for (
        let child = children.lastElementChild;
        child;
        child = child.previousElementSibling
      ) {
        stack.push(child);
      }
    }

    // The root element doesn't scroll itself, its overflow belongs to the
    // viewport. The same goes for the body if the root's overflow is
    // visible.
    const document = element.ownerDocument;
    if (element === document.documentElement) continue;

    // We look at the style before the layout, because it's cheaper to read
    // and rules out most elements.
    const style = window.getComputedStyle(element);
    const scrollsX = style.overflowX === "auto" || style.overflowX === "scroll";
    const scrollsY = style.overflowY === "auto" || style.overflowY === "scroll";
    if (!scrollsX && !scrollsY) continue;
    if (style.writingMode !== "horizontal-tb") continue;
    if (element === document.body) {
      if (element === document.scrollingElement) continue;
      const root = window.getComputedStyle(document.documentElement);
      if (root.overflowX === "visible" && root.overflowY === "visible")
        continue;
    }

    const width = element.clientWidth;
    const height = element.clientHeight;
    const rangeX = overflow(scrollsX, element.scrollWidth, width);
    const rangeY = overflow(scrollsY, element.scrollHeight, height);
    if (rangeX === 0 && rangeY === 0) continue;

    // If the content starts at the far end, then the scroll positions are
    // negative. At position zero we can't see that from the position, so
    // we work it out from the layout.
    const flex = style.display.endsWith("flex");
    const column = flex && style.flexDirection.startsWith("column");
    const mainReversed = flex && style.flexDirection.endsWith("-reverse");
    const crossReversed = flex && style.flexWrap === "wrap-reverse";
    const rtl = style.direction === "rtl";
    const x = rangeX > 0 ? element.scrollLeft : 0;
    const y = rangeY > 0 ? element.scrollTop : 0;
    const reversedX =
      x < 0 || (x === 0 && rtl !== (column ? crossReversed : mainReversed));
    const reversedY =
      y < 0 || (y === 0 && (column ? mainReversed : crossReversed));

    // Scroll positions are in the element's own pixels, which are bigger
    // or smaller than the viewport's if the element is zoomed.
    const zoom =
      (element as Element & { currentCSSZoom?: number }).currentCSSZoom ?? 1;
    scrollers.set(element, {
      target: element,
      snaps: style.scrollSnapType !== "none",
      width: width * zoom,
      height: height * zoom,
      x: scrollAxis(
        x * zoom,
        rangeX * zoom,
        reversedX,
        style.overscrollBehaviorX !== "auto",
      ),
      y: scrollAxis(
        y * zoom,
        rangeY * zoom,
        reversedY,
        style.overscrollBehaviorY !== "auto",
      ),
    });
  }

  const scrolls: WheelScroll[] = [];
  for (const scroller of scrollers.values()) {
    const target = scroller.target;
    const element =
      target.nodeType === Node.ELEMENT_NODE ? (target as Element) : null;
    const origin = viewport.documentOrigin(
      element ? element.ownerDocument : (target as Document),
    );
    if (!origin) continue;

    // The part of the scroller's box that's in the top viewport.
    let left = origin.x;
    let top = origin.y;
    if (element) {
      const rect = element.getBoundingClientRect();
      left += rect.left + (rect.width - scroller.width) / 2;
      top += rect.top + (rect.height - scroller.height) / 2;
    }
    const right = Math.min(left + scroller.width, viewport.width);
    const bottom = Math.min(top + scroller.height, viewport.height);
    left = Math.max(left, 0);
    top = Math.max(top, 0);
    if (right <= left || bottom <= top) continue;

    // For each axis, we take the first point where a wheel event reaches
    // the scroller.
    let needsX = scroller.x.max > scroller.x.min;
    let needsY = scroller.y.max > scroller.y.min;
    for (const [signX, signY] of WHEEL_POINTS) {
      if (!needsX && !needsY) break;
      const point = {
        x: (left + right) / 2 + (signX * (right - left)) / 4,
        y: (top + bottom) / 2 + (signY * (bottom - top)) / 4,
      };
      const reaches = wheelReaches(viewport, scrollers, target, point);
      if (needsX && reaches.x) {
        needsX = false;
        scrolls.push({
          origin: point,
          horizontal: true,
          backward: scroller.x.value - scroller.x.min,
          forward: scroller.x.max - scroller.x.value,
          size: scroller.width,
          snaps: scroller.snaps,
        });
      }
      if (needsY && reaches.y) {
        needsY = false;
        scrolls.push({
          origin: point,
          horizontal: false,
          backward: scroller.y.value - scroller.y.min,
          forward: scroller.y.max - scroller.y.value,
          size: scroller.height,
          snaps: scroller.snaps,
        });
      }
    }
  }
  return scrolls;
}

function viewportScroller(window: Window, document: Document): Scroller | null {
  const root = document.scrollingElement;
  if (!root) return null;
  if (document.defaultView?.frameElement?.getAttribute("scrolling") === "no")
    return null;

  // The viewport takes its overflow from the root element, or from the body
  // if the root's overflow is visible.
  const rootStyle = window.getComputedStyle(document.documentElement);
  let style = rootStyle;
  if (
    style.overflowX === "visible" &&
    style.overflowY === "visible" &&
    document.body
  ) {
    style = window.getComputedStyle(document.body);
  }
  if (style.writingMode !== "horizontal-tb") return null;
  const scrollsX = style.overflowX !== "hidden" && style.overflowX !== "clip";
  const scrollsY = style.overflowY !== "hidden" && style.overflowY !== "clip";

  const width = root.clientWidth;
  const height = root.clientHeight;
  const rangeX = overflow(scrollsX, root.scrollWidth, width);
  const rangeY = overflow(scrollsY, root.scrollHeight, height);
  if (rangeX === 0 && rangeY === 0) return null;

  const x = rangeX > 0 ? root.scrollLeft : 0;
  const y = rangeY > 0 ? root.scrollTop : 0;
  const reversedX = x < 0 || (x === 0 && style.direction === "rtl");
  return {
    target: document,
    snaps: rootStyle.scrollSnapType !== "none",
    width,
    height,
    x: scrollAxis(x, rangeX, reversedX, false),
    y: scrollAxis(y, rangeY, false, false),
  };
}

// Returns how much of the content is hidden along one axis.
function overflow(scrolls: boolean, content: number, box: number): number {
  const hidden = scrolls ? content - box : 0;
  return hidden < OVERFLOW_MIN ? 0 : hidden;
}

function scrollAxis(
  value: number,
  range: number,
  reversed: boolean,
  contains: boolean,
): ScrollAxis {
  return {
    min: reversed ? -range : 0,
    value,
    max: reversed ? 0 : range,
    contains,
  };
}

// Returns the axes on which a wheel event at the point scrolls the target.
// The event scrolls the first scroller it finds for its axis, and it looks
// for one by going up the containing blocks. Those aren't always the
// ancestors: an absolutely positioned box skips the ones in between.
function wheelReaches(
  viewport: Viewport,
  scrollers: Map<Element | Document, Scroller>,
  target: Element | Document,
  point: Point,
): { x: boolean; y: boolean } {
  const reaches = { x: true, y: true };
  // Set while we're going up from a positioned box to its containing block.
  let positioned: "absolute" | "fixed" | null = null;
  let node: Node | null = viewport.elementAt(point.x, point.y);
  while (node) {
    let contains = false;
    if (node.nodeType === Node.DOCUMENT_NODE) {
      // An iframe's viewport contains every box in it. From there we go on
      // with the iframe element, which is a box like any other.
      contains = true;
      positioned = null;
    } else if (node.nodeType === Node.ELEMENT_NODE) {
      const style = viewport.window.getComputedStyle(node as Element);
      const position = style.position;
      contains =
        positioned === null ||
        (positioned === "absolute" && position !== "static") ||
        containsPositioned(style);
      if (contains) {
        positioned =
          position === "absolute" || position === "fixed" ? position : null;
      }
    }
    if (contains) {
      if (node === target) return reaches;
      const nested = scrollers.get(node as Element | Document);
      if (nested) {
        // A scroller at its end still takes the event if it has a fraction
        // of a pixel left, so we count it as taking the event always.
        if (nested.x.contains || nested.x.max > nested.x.min) reaches.x = false;
        if (nested.y.contains || nested.y.max > nested.y.min) reaches.y = false;
        if (!reaches.x && !reaches.y) return reaches;
      }
    }
    // A scroll that an iframe's viewport doesn't take goes on to the
    // iframe's containers.
    node =
      (node as Element).assignedSlot ??
      node.parentNode ??
      (node as ShadowRoot).host ??
      (node as Document).defaultView?.frameElement ??
      null;
  }
  return { x: false, y: false };
}

// Returns whether a box is the containing block of every positioned box in
// it, also the fixed ones.
function containsPositioned(style: CSSStyleDeclaration): boolean {
  return (
    style.transform !== "none" ||
    style.perspective !== "none" ||
    style.filter !== "none" ||
    (style.backdropFilter ?? "none") !== "none" ||
    (style.containerType ?? "normal") !== "normal" ||
    /paint|layout|strict|content/.test(style.contain) ||
    /transform|perspective|filter/.test(style.willChange)
  );
}
