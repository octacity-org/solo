/// <markdown> as a document reader: images, headings, tasks, HTML and
/// documents longer than the view.

import fs from "fs"
import os from "os"
import path from "path"
import { pathToFileURL } from "url"
import { createSignal } from "solid-js"
import { afterAll, beforeAll, describe, expect, it, vi } from "vitest"
import type { EventPayload } from "@solo/native"
import { View } from "../components.js"
import type { MarkdownController, MarkdownTaskToggle } from "../markdown.js"
import { flushMutations } from "../runtime.js"
import type { ScrollController } from "../scroll.js"
import { createSolidNativeTestRoot, hasNativeTestRenderer } from "../testing.js"

const describeNative = hasNativeTestRenderer ? describe : describe.skip

let dir: string

beforeAll(() => {
  dir = fs.mkdtempSync(path.join(os.tmpdir(), "solo-markdown-"))
  for (const [name, width, height] of [["wide one", 1200, 600], ["small", 50, 40]] as const) {
    fs.writeFileSync(
      path.join(dir, `${name}.svg`),
      `<svg xmlns="http://www.w3.org/2000/svg" width="${width}" height="${height}"><rect width="${width}" height="${height}" fill="#ff0000"/></svg>`,
    )
  }
})

afterAll(() => fs.rmSync(dir, { recursive: true, force: true }))

/** `<markdown>` in a 400 x 300 scroll container. */
function mount(source: string, props: Record<string, unknown> = {}) {
  const t = createSolidNativeTestRoot()
  let controller!: MarkdownController
  let scroller!: ScrollController
  const [text, setText] = createSignal(source)
  const [width, setWidth] = createSignal(400)
  t.render(() => (
    <View
      ref={(c) => (scroller = c)}
      style={{ width: width(), height: 300, overflowY: "scroll" }}
    >
      <markdown ref={(c) => (controller = c)} source={text()} {...props} />
    </View>
  ))
  const update = (change: () => void) => {
    change()
    flushMutations()
    t.renderer.flush()
    t.renderer.flush()
  }
  const bounds = () => {
    t.renderer.flush()
    const [x, y, w, h] = t.renderer.getElementBounds(controller.id)!
    return { x: x!, y: y!, width: w!, height: h! }
  }
  return { ...t, controller, scroller, update, setText, setWidth, bounds }
}

/** Draw frames until `done`, as an image loads in the background. */
async function until(t: { renderer: { flush(): void } }, done: () => boolean) {
  for (let i = 0; i < 100 && !done(); i++) {
    await new Promise((resolve) => setTimeout(resolve, 10))
    t.renderer.flush()
  }
  expect(done()).toBe(true)
}

const paragraphs = (count: number) =>
  Array.from({ length: count }, (_, i) => `Paragraph ${i} with some text.`)

describeNative("<markdown> images", () => {
  it("shrinks a wide image to the text and keeps a small one its size", async () => {
    const wide = mount("![w](wide%20one.svg)", { baseDir: dir })
    await until(wide, () => Math.round(wide.bounds().height) === 200)
    const small = mount("![s](small.svg)", { baseDir: dir })
    await until(small, () => Math.round(small.bounds().height) === 40)
  })

  it("loads absolute paths, file URLs and HTML images", async () => {
    const file = path.join(dir, "small.svg")
    for (const source of [`![](${file})`, `![](${pathToFileURL(file)})`, `<img src="small.svg">`]) {
      const t = mount(source, { baseDir: dir })
      await until(t, () => Math.round(t.bounds().height) === 40)
    }
  })

  it("shows the alternative text of a missing image", async () => {
    const t = mount("before ![a lost cat](none.png) after", { baseDir: dir })
    await until(t, () => t.renderer.getPaintedText().includes("a lost cat"))
    expect(t.renderer.getPaintedText()).toEqual(["before ", "a lost cat", " after"])
  })

  it("keeps web images, and every image without baseDir, as links", () => {
    const web = mount("a ![web](https://example.com/a.png)", { baseDir: dir })
    expect(web.renderer.getPaintedText()).toEqual(["a web"])
    const none = mount("a ![local](small.svg)")
    expect(none.renderer.getPaintedText()).toEqual(["a local"])
  })
})

describeNative("<markdown> headings", () => {
  const source = [
    "[Jump](#the-end)",
    ...paragraphs(30),
    "## The end",
    ...paragraphs(30),
    "# The end",
  ].join("\n\n")

  it("lists the headings and scrolls to one", () => {
    const { controller, scroller, renderer } = mount(source)
    renderer.flush()
    const headings = controller.headings()
    expect(headings.map(({ id, level, text }) => ({ id, level, text }))).toEqual([
      { id: "the-end", level: 2, text: "The end" },
      { id: "the-end-1", level: 1, text: "The end" },
    ])
    expect(controller.scrollToHeading("the-end")).toBe(true)
    renderer.flush()
    renderer.flush()
    expect(scroller.scrollOffset().y).toBeCloseTo(headings[0]!.y!, 0)
    expect(controller.scrollToHeading("missing")).toBe(false)
  })

  it("follows a # link and still reports it", () => {
    const onLinkClick = vi.fn()
    const { controller, scroller, renderer } = mount(source, { onLinkClick })
    renderer.nativeSimulateClick(10, 10)
    renderer.flush()
    renderer.flush()
    expect(onLinkClick.mock.calls[0]![0].value).toBe("#the-end")
    expect(scroller.scrollOffset().y).toBeCloseTo(controller.headings()[0]!.y!, 0)
  })

  it("scrolls to a heading asked for before the first frame", () => {
    const t = createSolidNativeTestRoot()
    let scroller!: ScrollController
    t.render(() => (
      <View ref={(c) => (scroller = c)} style={{ width: 400, height: 300, overflowY: "scroll" }}>
        <markdown ref={(c) => queueMicrotask(() => c.scrollToHeading("the-end"))} source={source} />
      </View>
    ))
    return Promise.resolve().then(() => {
      t.renderer.flush()
      t.renderer.flush()
      expect(scroller.scrollOffset().y).toBeGreaterThan(500)
    })
  })

  it("follows a footnote to its text", () => {
    const text = ["Note[^a]", ...paragraphs(40), "[^a]: The note."].join("\n\n")
    const { scroller, renderer } = mount(text)
    expect(renderer.getPaintedText()[0]).toBe("Note[1]")
    renderer.nativeSimulateClick(44, 10)
    renderer.flush()
    renderer.flush()
    expect(scroller.scrollOffset().y).toBeGreaterThan(500)
    expect(renderer.getPaintedText()).toContain("The note.")
  })
})

describeNative("<markdown> tasks", () => {
  const source = "é 🎉\n\n- [ ] one\n- [x] two\n- three"

  it("draws boxes and reports the marker that was clicked", () => {
    const onTaskToggle = vi.fn<(event: EventPayload) => void>()
    const { renderer, controller } = mount(source, { onTaskToggle })
    expect(renderer.getPaintedText()).toEqual(["é 🎉", "one", "✓", "two", "three"])
    for (let y = 1; y < renderer.getElementBounds(controller.id)![3]!; y += 4) {
      renderer.nativeSimulateClick(7, y)
    }
    const toggles = onTaskToggle.mock.calls.map(([event]) => event.data as MarkdownTaskToggle)
    const positions = new Map(toggles.map((toggle) => [toggle.position, toggle.checked]))
    expect(positions).toEqual(new Map([[source.indexOf("[ ]"), true], [source.indexOf("[x]"), false]]))
    expect(renderer.getPaintedText()).toEqual(["é 🎉", "one", "✓", "two", "three"])
  })
})

describeNative("<markdown> HTML", () => {
  it("applies common tags and drops the rest", () => {
    const { renderer } = mount(
      '<p align="center"><b>Solo</b><br>apps</p>\n\n<!-- hidden -->\n\n<details><summary>More</summary>\n\ntext <sup>up</sup>\n\n</details>',
    )
    expect(renderer.getPaintedText()).toEqual(["Solo\napps", "More", "text up"])
  })
})

describeNative("long <markdown> documents", () => {
  const long = (count: number) => paragraphs(count).join("\n\n")

  it("builds only what is in view, with the height of the whole", () => {
    const { renderer, scroller, bounds } = mount(long(500))
    // The first frame measures everything, the next draws the view.
    renderer.flush()
    const height = bounds().height
    const painted = renderer.getPaintedText()
    expect(painted[0]).toBe("Paragraph 0 with some text.")
    expect(painted.length).toBeLessThan(20)

    scroller.scrollTo({ y: height / 2 })
    renderer.flush()
    const middle = renderer.getPaintedText()
    expect(middle.length).toBeLessThan(20)
    expect(middle).toContain("Paragraph 250 with some text.")
    expect(bounds().height).toBe(height)

    scroller.scrollTo({ y: 1e9 })
    renderer.flush()
    expect(renderer.getPaintedText().at(-1)).toBe("Paragraph 499 with some text.")
  })

  it("splits a long list into its items", () => {
    const list = paragraphs(500).map((text) => `1. ${text}`).join("\n")
    const { renderer, scroller } = mount(list)
    renderer.flush()
    expect(renderer.getPaintedText().length).toBeLessThan(50)
    scroller.scrollTo({ y: 1e9 })
    renderer.flush()
    expect(renderer.getPaintedText().slice(-2)).toEqual(["500.", "Paragraph 499 with some text."])
  })

  it("is as tall as the same text laid out whole", () => {
    // 60 blocks are laid out by GPUI, 65 are measured one by one.
    const t = mount(long(60))
    const block = (t.bounds().height + 12) / 60
    t.update(() => t.setText(long(65)))
    const perBlock = (t.bounds().height + 12) / 65
    expect(perBlock).toBeCloseTo(block, 0)
  })

  it("stays put when text below changes and follows edits above", () => {
    const parts = paragraphs(200)
    const t = mount(parts.join("\n\n"))
    t.renderer.flush()
    const height = t.bounds().height
    t.update(() => t.setText([...parts.slice(0, 150), "new", ...parts.slice(150)].join("\n\n")))
    expect(t.bounds().height).toBeGreaterThan(height)
    expect(t.renderer.getPaintedText()[0]).toBe("Paragraph 0 with some text.")
    t.update(() => t.setText(["# First", ...parts].join("\n\n")))
    expect(t.renderer.getPaintedText().slice(0, 2)).toEqual(["First", "Paragraph 0 with some text."])
  })

  it("lays out again when its width changes", () => {
    const wordy = Array.from({ length: 100 }, () => "word ".repeat(20).trim()).join("\n\n")
    const t = mount(wordy)
    t.renderer.flush()
    const height = t.bounds().height
    t.update(() => t.setWidth(200))
    expect(t.bounds().height).toBeGreaterThan(height * 1.5)
    t.update(() => t.setWidth(400))
    expect(t.bounds().height).toBeCloseTo(height, 0)
  })

  it("copies a selection that reaches out of view", () => {
    const t = mount(long(200))
    t.renderer.flush()
    t.renderer.nativeSimulateMouseDown(2, 8)
    t.renderer.nativeSimulateMouseMove(300, 100, 0)
    t.scroller.scrollTo({ y: 2000 })
    t.renderer.flush()
    t.renderer.nativeSimulateMouseMove(390, 290, 0)
    t.renderer.nativeSimulateMouseUp(390, 290)
    t.renderer.flush()
    const lines = t.renderer.getSelectedText()!.split("\n")
    expect(lines.length).toBeGreaterThan(50)
    expect(lines).toEqual(paragraphs(lines.length))
    // It is settled now: still all there once most of it is not built.
    t.scroller.scrollTo({ y: 0 })
    t.renderer.flush()
    expect(t.renderer.getSelectedText()!.split("\n")).toEqual(lines)
  })
})
