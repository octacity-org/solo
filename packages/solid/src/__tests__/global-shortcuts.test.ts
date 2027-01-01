import { createRoot } from "solid-js"
import { afterEach, describe, expect, it, vi } from "vitest"
import { registerGlobalShortcut, setSoloRenderer } from "@solo/solid"
import { handleSoloEvent, MockNativeRenderer } from "../core/index.js"

interface Sent {
  appId: string | null
  shortcuts: Array<{ token: string; id: string; shortcut: string; description: string }>
}

class ShortcutRenderer extends MockNativeRenderer {
  sent: Sent = { appId: null, shortcuts: [] }
  failNext = false

  setGlobalShortcuts(json: string): void {
    if (this.failNext) {
      this.failNext = false
      throw new Error("invalid shortcut")
    }
    this.sent = JSON.parse(json)
  }
}

const disposers: Array<() => void> = []
afterEach(() => {
  for (const dispose of disposers.splice(0).reverse()) dispose()
  vi.restoreAllMocks()
})

function owned(fn: () => void): () => void {
  const dispose = createRoot((cleanup) => {
    fn()
    return cleanup
  })
  disposers.push(dispose)
  return dispose
}

function setup(): ShortcutRenderer {
  const renderer = new ShortcutRenderer()
  setSoloRenderer(renderer)
  return renderer
}

const press = (token: string) =>
  handleSoloEvent({ elementId: 0, eventType: "globalShortcut", value: token })
const refuse = (token: string, message: string) =>
  handleSoloEvent({ elementId: 0, eventType: "globalShortcutError", value: JSON.stringify({ token, message }) })

describe("global shortcuts", () => {
  it("registers, runs the handler, and unregisters with its owner", () => {
    const renderer = setup()
    const run = vi.fn()
    const dispose = owned(() => registerGlobalShortcut("cmd-shift-p", run, { id: "palette", description: "Open" }))
    expect(renderer.sent.shortcuts).toEqual([
      { token: expect.any(String), id: "palette", shortcut: "cmd-shift-p", description: "Open" },
    ])
    const { token } = renderer.sent.shortcuts[0]
    press(token)
    expect(run).toHaveBeenCalledOnce()
    dispose()
    expect(renderer.sent.shortcuts).toEqual([])
    press(token)
    expect(run).toHaveBeenCalledOnce()
  })

  it("names a shortcut after its keys by default", () => {
    const renderer = setup()
    owned(() => registerGlobalShortcut("cmd-shift-p", () => {}))
    expect(renderer.sent.shortcuts[0]).toMatchObject({ id: "cmd-shift-p", description: "cmd-shift-p" })
  })

  it("keeps the other shortcuts when one is disposed, more than once", () => {
    const renderer = setup()
    let disposeFirst!: () => void
    owned(() => {
      disposeFirst = registerGlobalShortcut("cmd-1", () => {})
      registerGlobalShortcut("cmd-2", () => {})
    })
    disposeFirst()
    disposeFirst()
    expect(renderer.sent.shortcuts.map((entry) => entry.id)).toEqual(["cmd-2"])
  })

  it("rejects a repeated id and a shortcut native refuses to parse, keeping the rest", () => {
    const renderer = setup()
    owned(() => {
      registerGlobalShortcut("cmd-1", () => {}, { id: "one" })
      expect(() => registerGlobalShortcut("cmd-2", () => {}, { id: "one" })).toThrow("already registered")
      renderer.failNext = true
      expect(() => registerGlobalShortcut("nope", () => {})).toThrow("invalid shortcut")
      registerGlobalShortcut("cmd-3", () => {})
    })
    expect(renderer.sent.shortcuts.map((entry) => entry.id)).toEqual(["one", "cmd-3"])
  })

  it("reports a refusal to onError, or to the console without one", () => {
    const renderer = setup()
    const onError = vi.fn()
    const logged = vi.spyOn(console, "error").mockImplementation(() => {})
    owned(() => {
      registerGlobalShortcut("cmd-1", () => {}, { onError })
      registerGlobalShortcut("cmd-2", () => {})
    })
    const [first, second] = renderer.sent.shortcuts
    refuse(first.token, "taken")
    expect(onError.mock.calls[0][0]).toBeInstanceOf(Error)
    expect(onError.mock.calls[0][0].message).toContain("taken")
    expect(logged).not.toHaveBeenCalled()
    refuse(second.token, "refused")
    expect(logged).toHaveBeenCalledOnce()
  })

  it("needs an owner, a handler and a renderer that supports it", () => {
    setup()
    expect(() => registerGlobalShortcut("cmd-1", () => {})).toThrow("owner")
    owned(() => {
      expect(() => registerGlobalShortcut("", () => {})).toThrow(TypeError)
      expect(() => registerGlobalShortcut("cmd-1", undefined as never)).toThrow(TypeError)
      setSoloRenderer(new MockNativeRenderer())
      expect(() => registerGlobalShortcut("cmd-1", () => {})).toThrow("does not support global shortcuts")
    })
  })
})
