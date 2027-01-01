import * as native from "@solo/native"
import { appInfo, appUpdateConfig } from "./app.js"
import { compareVersions, openUpdateFeed, updateFeedName } from "./update-feed.js"
import type { UpdatePayload } from "./update-feed.js"

/** A newer version of this app, found by `checkForUpdates`. */
export interface AppUpdate {
  version: string
  /** The text file set as `solo.update.notes` when the update was packaged. */
  notes: string | null
  /** Download size in bytes. */
  size: number
}

/** An update that is verified, unpacked beside the app and ready to install. */
export interface DownloadedUpdate {
  version: string
}

export interface DownloadUpdateOptions {
  onProgress?: (progress: { received: number; total: number }) => void
  signal?: AbortSignal
}

const MAX_FEED_BYTES = 1024 * 1024

// What the signature vouched for stays here, out of reach of changes to the
// objects handed to the app.
const payloads = new WeakMap<AppUpdate, UpdatePayload>()
const staged = new WeakMap<DownloadedUpdate, string>()
const listeners = new Set<(update: AppUpdate) => void>()

function requireConfig() {
  if (process.platform !== "darwin" && process.platform !== "linux") {
    throw new Error("App updates are supported only on macOS and Linux")
  }
  const config = appUpdateConfig()
  if (!config) {
    throw new Error('App updates need "solo": { "update": { "url", "publicKey" } } in package.json')
  }
  return config
}

/**
 * Look for a newer version. Resolves null when the app is current; rejects
 * when the feed cannot be fetched or is not signed with the app's key.
 */
export async function checkForUpdates(options: { signal?: AbortSignal } = {}): Promise<AppUpdate | null> {
  const config = requireConfig()
  const { platform, arch } = process
  const url = new URL(updateFeedName(platform, arch), config.url)
  const response = await request(url, options.signal)
  const bytes = await read(response, MAX_FEED_BYTES, "The update feed is too large")
  const payload = await openUpdateFeed(new TextDecoder().decode(bytes), config.publicKey)
  if (payload.identifier !== appInfo().identifier || payload.platform !== platform || payload.arch !== arch) {
    throw new Error(`The update feed is for ${payload.identifier} on ${payload.platform} ${payload.arch}`)
  }
  if (compareVersions(payload.version, config.version) <= 0) return null
  const update: AppUpdate = { version: payload.version, notes: payload.notes, size: payload.size }
  payloads.set(update, payload)
  for (const listener of [...listeners]) listener(update)
  return update
}

/**
 * Call `listener` whenever `checkForUpdates` finds an update. Returns a
 * function that stops it.
 */
export function onUpdateAvailable(listener: (update: AppUpdate) => void): () => void {
  if (typeof listener !== "function") throw new TypeError("onUpdateAvailable needs a function")
  // A wrapper, so that adding one listener twice needs removing it twice.
  const entry = (update: AppUpdate) => listener(update)
  listeners.add(entry)
  return () => { listeners.delete(entry) }
}

/**
 * Download and verify an update and unpack it beside the app. Rejects before
 * downloading when this copy of the app cannot be replaced.
 */
export async function downloadUpdate(
  update: AppUpdate,
  options: DownloadUpdateOptions = {},
): Promise<DownloadedUpdate> {
  const config = requireConfig()
  const payload = payloads.get(update)
  if (!payload) throw new TypeError("downloadUpdate needs the update checkForUpdates returned")
  native.checkUpdateTarget()
  const { size, sha256, entry, version } = payload
  const response = await request(new URL(payload.file, config.url), options.signal)
  const archive = await read(response, size, "The update is larger than its signed size", (received) =>
    options.onProgress?.({ received, total: size }))
  const digest = new Uint8Array(await crypto.subtle.digest("SHA-256", archive))
  if (Array.from(digest, (byte) => byte.toString(16).padStart(2, "0")).join("") !== sha256) {
    throw new Error("The downloaded update does not match its signed checksum")
  }
  options.signal?.throwIfAborted()
  const downloaded: DownloadedUpdate = { version }
  staged.set(downloaded, await native.stageUpdate(archive, entry))
  return downloaded
}

/**
 * Replace the app with a downloaded update, quit and open the new version.
 * Like `restartApplication`, it does not ask `onQuitRequest`.
 */
export function installUpdate(downloaded: DownloadedUpdate): void {
  const path = staged.get(downloaded)
  if (path === undefined) throw new TypeError("installUpdate needs what downloadUpdate returned")
  native.installUpdate(path)
}

async function request(url: URL, signal?: AbortSignal): Promise<Response> {
  const response = await fetch(url, { signal, cache: "no-store" })
  if (!response.ok) throw new Error(`Unable to fetch ${url.href}: HTTP ${response.status}`)
  return response
}

/** Read the body, refusing more than `limit` bytes. */
async function read(
  response: Response,
  limit: number,
  tooLarge: string,
  onProgress?: (received: number) => void,
): Promise<Uint8Array<ArrayBuffer>> {
  const chunks: Uint8Array[] = []
  let received = 0
  const reader = response.body?.getReader()
  while (reader) {
    const { done, value } = await reader.read()
    if (done) break
    received += value.length
    if (received > limit) {
      await reader.cancel()
      throw new Error(tooLarge)
    }
    chunks.push(value)
    onProgress?.(received)
  }
  const bytes = new Uint8Array(received)
  let offset = 0
  for (const chunk of chunks) {
    bytes.set(chunk, offset)
    offset += chunk.length
  }
  return bytes
}
