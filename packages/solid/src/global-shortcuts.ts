import { flush, getOwner, onCleanup } from "solid-js"
import { appInfo } from "./app.js"
import { requireCapability } from "./capability.js"
import { registerEventHandler, unregisterEventHandler } from "./core/index.js"
import type { NativeRenderer } from "./core/index.js"
import { getSoloRenderer } from "./runtime.js"

export interface GlobalShortcutOptions {
  /**
   * Names the shortcut to the system; defaults to the shortcut. The Linux
   * desktop remembers the user's keys by it, so keep it across releases.
   */
  id?: string
  /** What the Linux desktop shows when it asks the user. Defaults to the shortcut. */
  description?: string
  /** The system refused the shortcut. Defaults to logging the error. */
  onError?: (error: Error) => void
}

interface Entry {
  descriptor: { token: string; id: string; shortcut: string; description: string }
  run: () => void
  onError?: (error: Error) => void
}

const registries = new WeakMap<NativeRenderer, Map<string, Entry>>()
let nextToken = 0
let activeRegistry: Map<string, Entry> | undefined

/**
 * Run `run` when the user presses `shortcut`, even while another application
 * is active (macOS, and Linux through the GlobalShortcuts portal). Call it
 * inside a Solid component/owner after render() installs its renderer. The
 * returned disposer removes the shortcut early; owner cleanup also does.
 *
 * Throws for an invalid shortcut or a repeated id. When the system refuses
 * the shortcut, now or after asking the user, `onError` is called.
 */
export function registerGlobalShortcut(
  shortcut: string,
  run: () => void,
  options: GlobalShortcutOptions = {},
): () => void {
  if (!getOwner()) throw new Error("Register global shortcuts inside a Solid component or owner")
  const { id = shortcut, description = shortcut, onError } = options
  for (const [name, value] of Object.entries({ shortcut, id, description })) {
    if (typeof value !== "string" || !value.trim()) {
      throw new TypeError(`Global shortcut ${name} must be a non-empty string`)
    }
  }
  if (typeof run !== "function") throw new TypeError("Global shortcut handler must be a function")
  if (onError !== undefined && typeof onError !== "function") {
    throw new TypeError("Global shortcut onError must be a function")
  }
  const renderer = getSoloRenderer()
  const replace = requireCapability(renderer, "setGlobalShortcuts", "support global shortcuts")
  let registry = registries.get(renderer)
  if (!registry) {
    registry = new Map()
    registries.set(renderer, registry)
  }
  const entries = registry
  if (entries.has(id)) throw new Error(`Global shortcut ${id} is already registered`)
  const publish = (): void => replace(JSON.stringify({
    appId: appInfo().identifier,
    shortcuts: [...entries.values()].map((entry) => entry.descriptor),
  }))
  entries.set(id, { descriptor: { token: String(++nextToken), id, shortcut, description }, run, onError })
  try {
    publish()
  } catch (error) {
    entries.delete(id)
    throw error
  }
  activeRegistry = entries
  const find = (token: unknown): Entry | undefined => {
    // Apply pending owner disposal before accepting a queued native event.
    flush()
    return [...entries.values()].find((entry) => entry.descriptor.token === token)
  }
  registerEventHandler(0, "globalShortcut", (event) => find(event.value)?.run())
  registerEventHandler(0, "globalShortcutError", (event) => {
    const { token, message } = JSON.parse(event.value ?? "{}") as { token?: string; message?: string }
    const entry = find(token)
    if (!entry) return
    const error = new Error(`Global shortcut ${entry.descriptor.shortcut}: ${message}`)
    if (entry.onError) entry.onError(error)
    else console.error(error)
  })

  let disposed = false
  const dispose = (): void => {
    if (disposed) return
    disposed = true
    entries.delete(id)
    if (!entries.size && activeRegistry === entries) {
      unregisterEventHandler(0, "globalShortcut")
      unregisterEventHandler(0, "globalShortcutError")
      activeRegistry = undefined
    }
    publish()
  }
  onCleanup(dispose)
  return dispose
}
