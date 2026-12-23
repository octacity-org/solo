import { beforeEach, describe, expect, it, vi } from "vitest"
import * as solo from "@solo/solid"
import { checkDragFiles } from "../desktop.js"

const platform = vi.hoisted(() => ({
  openExternalUrl: vi.fn(),
  writeClipboardText: vi.fn(),
  readClipboardText: vi.fn(),
  moveToTrash: vi.fn(),
  revealPath: vi.fn(),
  openPath: vi.fn(),
  writeClipboardImage: vi.fn(),
  readClipboardImage: vi.fn(),
  writeClipboardFiles: vi.fn(),
  readClipboardFiles: vi.fn(),
  canDragFilesOut: vi.fn(),
}))
vi.mock("@solo/native", async (original) => ({
  ...await original<typeof import("@solo/native")>(),
  ...platform,
}))

beforeEach(() => { vi.resetAllMocks() })

describe("public desktop actions", () => {
  it("opens browser URLs without requiring a mounted renderer", () => {
    const url = "https://example.com/article?q=%E4%B8%96%E7%95%8C&literal=$(echo)"
    solo.openExternalUrl(url)
    expect(platform.openExternalUrl).toHaveBeenCalledExactlyOnceWith(url)
  })

  it("writes Unicode, multiline, and empty text unchanged", () => {
    for (const text of ["Hello 世界 👋\nİstanbul", "", "https://example.com/?q=';$()"])
      solo.writeClipboardText(text)
    expect(platform.writeClipboardText.mock.calls).toEqual([
      ["Hello 世界 👋\nİstanbul"], [""], ["https://example.com/?q=';$()"],
    ])
  })

  it("reads clipboard text unchanged, and null when there is no text", () => {
    platform.readClipboardText.mockReturnValueOnce("Hello 世界 👋\nİstanbul")
    expect(solo.readClipboardText()).toBe("Hello 世界 👋\nİstanbul")
    platform.readClipboardText.mockReturnValueOnce("")
    expect(solo.readClipboardText()).toBe("")
    platform.readClipboardText.mockReturnValueOnce(null)
    expect(solo.readClipboardText()).toBeNull()
    // napi-rs maps a Rust `None` to `undefined` on some paths.
    platform.readClipboardText.mockReturnValueOnce(undefined)
    expect(solo.readClipboardText()).toBeNull()
  })

  it("rejects non-string arguments before platform dispatch", () => {
    for (const value of [undefined, null, 42, {}, new URL("https://example.com")]) {
      expect(() => solo.openExternalUrl(value as never)).toThrow("URL must be a string")
      expect(() => solo.writeClipboardText(value as never)).toThrow("Clipboard text must be a string")
    }
    expect(platform.openExternalUrl).not.toHaveBeenCalled()
    expect(platform.writeClipboardText).not.toHaveBeenCalled()
  })

  it("preserves catchable validation, platform, and unsupported errors", () => {
    const error = new Error("macOS refused the operation")
    platform.openExternalUrl.mockImplementation(() => { throw error })
    platform.writeClipboardText.mockImplementation(() => { throw error })
    platform.readClipboardText.mockImplementation(() => { throw error })
    expect(() => solo.openExternalUrl("https://example.com")).toThrow(error)
    expect(() => solo.writeClipboardText("text")).toThrow(error)
    expect(() => solo.readClipboardText()).toThrow(error)
  })
})

describe("clipboard images and files", () => {
  it("passes an image's exact bytes, also from a view into a larger buffer", () => {
    const data = new Uint8Array([9, 137, 80, 78, 71, 9]).subarray(1, 5)
    solo.writeClipboardImage({ type: "image/png", data })
    const [type, bytes] = platform.writeClipboardImage.mock.calls[0]!
    expect(type).toBe("image/png")
    expect([...bytes]).toEqual([137, 80, 78, 71])
  })

  it("rejects malformed images and paths before platform dispatch", () => {
    for (const image of [undefined, {}, { type: "image/png" }, { type: "image/png", data: "x" }, { type: "image/png", data: new Uint8Array() }])
      expect(() => solo.writeClipboardImage(image as never)).toThrow(TypeError)
    for (const paths of [undefined, "/tmp/a", [], ["relative"], ["/tmp/a", 4]])
      expect(() => solo.writeClipboardFiles(paths as never)).toThrow(TypeError)
    expect(platform.writeClipboardImage).not.toHaveBeenCalled()
    expect(platform.writeClipboardFiles).not.toHaveBeenCalled()
  })

  it("reads images and files, and null when there are none", () => {
    expect(solo.readClipboardImage()).toBeNull()
    expect(solo.readClipboardFiles()).toBeNull()
    const image = { type: "image/png", data: Buffer.from([1, 2]) }
    platform.readClipboardImage.mockReturnValueOnce(image)
    expect(solo.readClipboardImage()).toBe(image)
    platform.readClipboardFiles.mockReturnValueOnce(["/tmp/a b.txt"])
    expect(solo.readClipboardFiles()).toEqual(["/tmp/a b.txt"])
  })
})

describe("dragFiles", () => {
  it("accepts absolute paths where files can be dragged out", () => {
    platform.canDragFilesOut.mockReturnValue(true)
    expect(() => checkDragFiles(["/tmp/a", "/tmp/b c"])).not.toThrow()
    for (const paths of ["/tmp/a", ["relative"], [1]]) expect(() => checkDragFiles(paths)).toThrow(TypeError)
  })

  it("throws where they cannot, unless there is nothing to drag", () => {
    platform.canDragFilesOut.mockReturnValue(false)
    expect(() => checkDragFiles(["/tmp/a"])).toThrow(/supported only on macOS/)
    for (const none of [undefined, null, []]) expect(() => checkDragFiles(none)).not.toThrow()
  })
})

describe("moveToTrash", () => {
  it("returns one result per path, in order", async () => {
    const results = [
      { path: "/tmp/a b.txt", ok: true },
      { path: "/tmp/missing", ok: false, error: "The file doesn’t exist." },
    ]
    platform.moveToTrash.mockResolvedValue(results)
    await expect(solo.moveToTrash(["/tmp/a b.txt", "/tmp/missing"])).resolves.toEqual(results)
    expect(platform.moveToTrash).toHaveBeenCalledExactlyOnceWith(["/tmp/a b.txt", "/tmp/missing"])
  })

  it("resolves an empty list without platform dispatch", async () => {
    await expect(solo.moveToTrash([])).resolves.toEqual([])
    expect(platform.moveToTrash).not.toHaveBeenCalled()
  })

  it("rejects malformed input before platform dispatch", async () => {
    for (const paths of [undefined, "/tmp/a", [42], [""], ["relative/file"], ["/tmp/a", "./b"]]) {
      await expect(solo.moveToTrash(paths as never)).rejects.toThrow(TypeError)
    }
    expect(platform.moveToTrash).not.toHaveBeenCalled()
  })

  it("rejects when the platform cannot trash at all", async () => {
    platform.moveToTrash.mockImplementation(() => {
      throw new Error("Moving to the Trash is supported only on macOS")
    })
    await expect(solo.moveToTrash(["/tmp/a"])).rejects.toThrow("supported only on macOS")
  })
})

describe("revealPath and openPath", () => {
  it("pass absolute paths through unchanged", () => {
    solo.revealPath("/Users/me/Downloads/a b 世界.zip")
    solo.openPath("/Users/me/Documents/$(echo).txt")
    expect(platform.revealPath).toHaveBeenCalledExactlyOnceWith("/Users/me/Downloads/a b 世界.zip")
    expect(platform.openPath).toHaveBeenCalledExactlyOnceWith("/Users/me/Documents/$(echo).txt")
  })

  it("reject relative, empty, and non-string paths before platform dispatch", () => {
    for (const value of [undefined, 42, "", "relative/file", "./file", "~/file"]) {
      expect(() => solo.revealPath(value as never)).toThrow(TypeError)
      expect(() => solo.openPath(value as never)).toThrow(TypeError)
    }
    expect(platform.revealPath).not.toHaveBeenCalled()
    expect(platform.openPath).not.toHaveBeenCalled()
  })

  it("preserve catchable platform errors", () => {
    const error = new Error("\"/missing\": No such file or directory (os error 2)")
    platform.revealPath.mockImplementation(() => { throw error })
    platform.openPath.mockImplementation(() => { throw error })
    expect(() => solo.revealPath("/missing")).toThrow(error)
    expect(() => solo.openPath("/missing")).toThrow(error)
  })
})
