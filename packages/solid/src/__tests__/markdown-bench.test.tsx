/// Opt-in timing of <markdown> on long documents. Not a pass/fail test: run
/// with SOLO_MARKDOWN_BENCH=1 and read the printed numbers.

import fs from "fs"
import { createSignal } from "solid-js"
import { describe, it } from "vitest"
import { View } from "../components.js"
import { flushMutations } from "../runtime.js"
import type { ScrollController } from "../scroll.js"
import { createSolidNativeTestRoot, hasNativeTestRenderer } from "../testing.js"

const run = hasNativeTestRenderer && process.env.SOLO_MARKDOWN_BENCH === "1"
const describeBench = run ? describe : describe.skip

const REPS = 15

const SECTION = `## Section

Some **bold** text with \`code\`, a [link](https://example.com) and enough words to wrap onto a second line in the view.

- one item
- another item

\`\`\`
const value = 1
\`\`\`
`

function median(values: number[]): string {
  const sorted = [...values].sort((a, b) => a - b)
  return `${sorted[Math.floor(sorted.length / 2)]!.toFixed(1)} ms`
}

describeBench("markdown on long documents", () => {
  for (const sections of [10, 100, 1000]) {
    it(`${sections} sections`, { timeout: 600_000 }, () => {
      const t = createSolidNativeTestRoot()
      const source = SECTION.repeat(sections)
      const [text, setText] = createSignal(source)
      let scroller!: ScrollController
      const time = (work: () => void) => {
        const started = performance.now()
        work()
        t.renderer.flush()
        return performance.now() - started
      }
      const mount = time(() =>
        t.render(() => (
          <View ref={(c) => (scroller = c)} style={{ width: 700, height: 600, overflowY: "scroll" }}>
            <markdown source={text()} />
          </View>
        )),
      )
      t.renderer.flush()
      const scrolls: number[] = []
      const edits: number[] = []
      for (let i = 1; i <= REPS; i++) {
        scrolls.push(time(() => scroller.scrollTo({ y: i * 40 })))
      }
      for (let i = 1; i <= REPS; i++) {
        edits.push(time(() => {
          setText(`${"x".repeat(i)}\n\n${source}`)
          flushMutations()
        }))
      }
      // Straight to stderr: vitest swallows console output from passing tests.
      fs.writeSync(
        2,
        `[bench] ${sections} sections (${source.length} bytes): mount ${mount.toFixed(0)} ms, scroll ${median(scrolls)}, edit ${median(edits)}\n`,
      )
    })
  }
})
