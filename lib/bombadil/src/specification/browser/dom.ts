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

    let offsetX = 0;
    let offsetY = 0;
    let view: Window | null = element.ownerDocument.defaultView;
    while (view !== viewport.window) {
      const frame: Element | null | undefined = view?.frameElement;
      const origin = frame && viewport.frameOrigin(frame);
      if (!view || !origin) return null;
      offsetX += origin.x;
      offsetY += origin.y;
      view = view.parent;
    }

    const left = offsetX + rect.left;
    const top = offsetY + rect.top;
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
        const x = offsetX + fragment.left + fragment.width / 2;
        const y = offsetY + fragment.top + fragment.height / 2;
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
