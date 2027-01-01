/// The update feed: one signed JSON file per platform and architecture.
/// `solo package` writes it, the app reads it. Shipped code: no Node imports.
/// See docs/updates.md.

/** `solo.update` in package.json. */
export interface UpdateConfig {
  /** The folder holding the feed and the archive, with a trailing slash. */
  url: string
  /** Ed25519 public key: 32 bytes, base64. */
  publicKey: string
}

export interface UpdatePayload {
  format: 1
  identifier: string
  platform: string
  arch: string
  version: string
  /** The archive's file name, beside the feed. */
  file: string
  size: number
  sha256: string
  notes: string | null
  /** The app inside the archive: the `.app`, or the Linux executable. */
  entry: string
}

const VERSION = /^(\d+)\.(\d+)\.(\d+)(?:-([0-9A-Za-z-]+(?:\.[0-9A-Za-z-]+)*))?$/
const FILE_NAME = /^[A-Za-z0-9._-]+$/
const LOOPBACK = ["localhost", "127.0.0.1", "[::1]"]

export function updateFeedName(platform: string, arch: string): string {
  return `update-${platform}-${arch}.json`
}

/** Validate `solo.update`; `source` names the file in errors. */
export function parseUpdateConfig(value: unknown, source: string): UpdateConfig | null {
  if (value === undefined || value === null) return null
  const { url, publicKey } = value as Record<string, unknown>
  const base = typeof url === "string" && URL.canParse(url) ? new URL(url) : null
  if (!base || !(base.protocol === "https:" || (base.protocol === "http:" && LOOPBACK.includes(base.hostname)))) {
    throw new Error(`${source}: solo.update.url must be an https URL, got ${JSON.stringify(url)}`)
  }
  if (base.search || base.hash) {
    throw new Error(`${source}: solo.update.url must be a folder without a query, got ${JSON.stringify(url)}`)
  }
  if (!base.pathname.endsWith("/")) base.pathname += "/"
  if (typeof publicKey !== "string" || !/^[A-Za-z0-9+/]{43}=$/.test(publicKey)) {
    throw new Error(`${source}: solo.update.publicKey must be the key printed by "solo update-key"`)
  }
  return { url: base.href, publicKey }
}

/** Updates are ordered by version, so refuse one that has no order. */
export function requireUpdateVersion(version: string, source: string): void {
  if (!VERSION.test(version)) {
    throw new Error(`${source}: updates need a version such as 1.2.3 or 1.2.3-beta.1, got ${JSON.stringify(version)}`)
  }
}

/** Semantic Versioning precedence: negative when `a` is older than `b`. */
export function compareVersions(a: string, b: string): number {
  const [left, right] = [VERSION.exec(a), VERSION.exec(b)]
  if (!left || !right) throw new Error(`Cannot compare versions ${JSON.stringify(a)} and ${JSON.stringify(b)}`)
  for (const index of [1, 2, 3]) {
    const order = Number(left[index]) - Number(right[index])
    if (order) return order
  }
  // A release is newer than its own prereleases.
  if (!left[4] || !right[4]) return Number(!left[4]) - Number(!right[4])
  const [leftParts, rightParts] = [left[4].split("."), right[4].split(".")]
  for (let index = 0; index < Math.max(leftParts.length, rightParts.length); index++) {
    const [x, y] = [leftParts[index], rightParts[index]]
    if (x === undefined) return -1
    if (y === undefined) return 1
    if (x === y) continue
    const [xNumeric, yNumeric] = [/^\d+$/.test(x), /^\d+$/.test(y)]
    if (xNumeric && yNumeric) return Number(x) - Number(y)
    if (xNumeric !== yNumeric) return xNumeric ? -1 : 1
    return x < y ? -1 : 1
  }
  return 0
}

/** Check the feed's signature, then read its payload. */
export async function openUpdateFeed(text: string, publicKey: string): Promise<UpdatePayload> {
  let feed: { payload?: unknown; signature?: unknown }
  try {
    feed = JSON.parse(text) ?? {}
  } catch {
    throw new Error("The update feed is not JSON")
  }
  if (typeof feed.payload !== "string" || typeof feed.signature !== "string") {
    throw new Error("The update feed has no signed payload")
  }
  const key = await crypto.subtle.importKey("raw", fromBase64(publicKey), "Ed25519", false, ["verify"])
  const signed = new TextEncoder().encode(feed.payload)
  if (!(await crypto.subtle.verify("Ed25519", key, fromBase64(feed.signature), signed))) {
    throw new Error("The update feed is not signed with this app's key")
  }
  const payload = JSON.parse(feed.payload) as UpdatePayload
  if (payload.format !== 1) throw new Error(`Unknown update format ${payload.format}`)
  if (!VERSION.test(payload.version) || !FILE_NAME.test(payload.file) || !Number.isSafeInteger(payload.size)) {
    throw new Error("The update feed is malformed")
  }
  return payload
}

function fromBase64(text: string): Uint8Array<ArrayBuffer> {
  try {
    return Uint8Array.from(atob(text), (character) => character.charCodeAt(0))
  } catch {
    throw new Error("The update feed's signature is not base64")
  }
}
