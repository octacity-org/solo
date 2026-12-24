/// Types and controller methods for the native `<markdown>`.

import type { NativeRenderer } from "./core/index.js"
import { requireCapability } from "./capability.js"

/** A heading of a Markdown document. */
export interface MarkdownHeading {
  /** The name `#` links use, which is the one GitHub gives the heading. */
  id: string
  level: number
  text: string
  /**
   * Pixels from the top of the document's first block, or `null` before the
   * first frame. A heading inside a list or a quote has the position of that.
   */
  y: number | null
}

/** What `onTaskToggle` gives in `event.data`. */
export interface MarkdownTaskToggle {
  /** UTF-16 offset in `source` of the `[` of the task's `[ ]` or `[x]`. */
  position: number
  /** What the click asks for: the opposite of what is shown. */
  checked: boolean
}

/** The `ref` of a `<markdown>`. Its methods first flush pending changes. */
export interface MarkdownController {
  readonly id: number
  /** The headings, in document order. */
  headings(): MarkdownHeading[]
  /**
   * Scroll the nearest scrollable ancestor so that heading `id` is at its
   * top, in the next frame. Returns whether there is such a heading.
   */
  scrollToHeading(id: string): boolean
}

/**
 * The `MarkdownController` methods, shared by every `<markdown>` node
 * through its prototype. They read the element from `this.id`.
 */
export function createMarkdownMethods(
  renderer: () => NativeRenderer,
  flush: () => void,
): Omit<MarkdownController, "id"> & ThisType<{ id: number }> {
  function call(id: number, method: string, args: unknown = null): unknown {
    const callElement = requireCapability(renderer(), "callElement", "support Markdown methods")
    flush()
    return JSON.parse(callElement(id, method, JSON.stringify(args)))
  }

  return {
    headings(this: { id: number }) {
      return call(this.id, "headings") as MarkdownHeading[]
    },
    scrollToHeading(this: { id: number }, id) {
      if (typeof id !== "string") throw new TypeError("id must be a string")
      return call(this.id, "scrollToHeading", { id }) as boolean
    },
  }
}
