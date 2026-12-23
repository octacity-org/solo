import { isAbsolute } from "node:path"
import * as native from "@solo/native"

/**
 * Open an absolute HTTP/HTTPS URL in the default browser (macOS).
 * Throws on invalid input, unsupported platforms, or OS rejection. Success
 * means macOS accepted the request, not that the page finished loading.
 */
export function openExternalUrl(url: string): void {
  if (typeof url !== "string") throw new TypeError("URL must be a string")
  native.openExternalUrl(url)
}

/** Replace the macOS clipboard with plain Unicode text; throws on failure. */
export function writeClipboardText(text: string): void {
  if (typeof text !== "string") throw new TypeError("Clipboard text must be a string")
  native.writeClipboardText(text)
}

/**
 * The macOS clipboard's plain text, or `null` when it holds no text: it is
 * empty, or holds only images, files or other formats. Throws off macOS.
 */
export function readClipboardText(): string | null {
  return native.readClipboardText() ?? null
}

/** An encoded image on the clipboard. */
export interface ClipboardImage {
  /**
   * Its MIME type: `image/png`, `image/jpeg`, `image/webp`, `image/gif`,
   * `image/svg+xml`, `image/bmp` or `image/tiff`.
   */
  type: string
  /** The bytes of the image file. */
  data: Uint8Array
}

/**
 * Replace the clipboard with an image (macOS and Windows). `data` is an image
 * file's bytes, passed on as they are. PNG is the format other apps are most
 * likely to accept. Throws for other types, on Linux, or on failure.
 */
export function writeClipboardImage(image: ClipboardImage): void {
  if (typeof image?.type !== "string" || !(image.data instanceof Uint8Array) || image.data.length === 0) {
    throw new TypeError("Expected an image as { type, data }, with data as a non-empty Uint8Array")
  }
  const { buffer, byteOffset, byteLength } = image.data
  native.writeClipboardImage(image.type, Buffer.from(buffer, byteOffset, byteLength))
}

/**
 * The image on the clipboard, such as a copied screenshot, or `null` when it
 * holds none. An image offered in several formats is read as the first of
 * those `ClipboardImage` lists.
 */
export function readClipboardImage(): ClipboardImage | null {
  return native.readClipboardImage() ?? null
}

/**
 * Replace the clipboard with files and folders, as copying them in Finder
 * does (macOS). Throws for a path that is not absolute or does not exist, and
 * off macOS.
 */
export function writeClipboardFiles(paths: readonly string[]): void {
  requireAbsolutePaths(paths)
  if (paths.length === 0) throw new TypeError("Expected at least one path")
  native.writeClipboardFiles([...paths])
}

/**
 * The absolute paths of files copied in Finder or File Explorer, or `null`
 * when the clipboard holds none (macOS and Windows). Throws on Linux.
 */
export function readClipboardFiles(): string[] | null {
  return native.readClipboardFiles() ?? null
}

/**
 * Whether files can be dragged out of the app, with the `dragFiles` prop, on
 * this system: on macOS and on Linux under Wayland.
 */
export function canDragFilesOut(): boolean {
  return native.canDragFilesOut()
}

/** Throws unless `value` may be set as an element's `dragFiles`. */
export function checkDragFiles(value: unknown): void {
  if (value == null) return
  requireAbsolutePaths(value)
  if (value.length > 0 && !canDragFilesOut()) {
    throw new Error("dragFiles is supported only on macOS and on Linux under Wayland; check canDragFilesOut() first")
  }
}

function requireAbsolutePaths(paths: unknown): asserts paths is readonly string[] {
  if (!Array.isArray(paths)) throw new TypeError("Paths must be an array of absolute paths")
  for (const path of paths) requireAbsolutePath(path)
}

function requireAbsolutePath(path: unknown): asserts path is string {
  if (typeof path !== "string" || !isAbsolute(path)) {
    throw new TypeError(`Expected an absolute path, got ${JSON.stringify(path)}`)
  }
}

/**
 * Show a file or folder selected in a Finder window (macOS). Throws for a
 * path that is not absolute or does not exist, off macOS, or on OS rejection.
 */
export function revealPath(path: string): void {
  requireAbsolutePath(path)
  native.revealPath(path)
}

/**
 * Open a file or folder with its default application, as a double-click in
 * Finder would (macOS). Throws like `revealPath`.
 */
export function openPath(path: string): void {
  requireAbsolutePath(path)
  native.openPath(path)
}

/** The outcome of moving one path to the Trash. */
export interface TrashResult {
  path: string
  ok: boolean
  /** Why the move failed, when `ok` is false. */
  error?: string
}

/**
 * Move files and folders to the Trash (macOS), in order. Resolves with one
 * result per path: a path that cannot be moved reports why and does not stop
 * the others. Rejects for a path that is not absolute, or off macOS.
 */
export async function moveToTrash(paths: readonly string[]): Promise<TrashResult[]> {
  requireAbsolutePaths(paths)
  if (paths.length === 0) return []
  return native.moveToTrash([...paths])
}
