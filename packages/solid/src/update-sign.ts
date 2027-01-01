/// The publishing side of app updates: `solo update-key`, and the signed feed
/// `solo package` writes beside the archive.

import { createHash, createPrivateKey, createPublicKey, generateKeyPairSync, sign } from "node:crypto"
import type { KeyObject } from "node:crypto"
import { readFileSync, writeFileSync } from "node:fs"
import { basename, dirname, join } from "node:path"
import { updateFeedName } from "./update-feed.js"
import type { UpdatePayload } from "./update-feed.js"

function publicKeyOf(key: KeyObject): string {
  const { x } = createPublicKey(key).export({ format: "jwk" })
  return Buffer.from(x!, "base64url").toString("base64")
}

/** Write a new private key to `path`, never over an existing file; returns the public key. */
export function createUpdateKey(path: string): string {
  const { privateKey } = generateKeyPairSync("ed25519")
  writeFileSync(path, privateKey.export({ type: "pkcs8", format: "pem" }), { flag: "wx", mode: 0o600 })
  return publicKeyOf(privateKey)
}

/** Read the PEM text of `SOLO_UPDATE_KEY` and check it against package.json. */
export function readUpdateKey(pem: string, publicKey: string): KeyObject {
  let key: KeyObject
  try {
    key = createPrivateKey(pem)
  } catch {
    throw new Error('SOLO_UPDATE_KEY must hold the text of the key file written by "solo update-key"')
  }
  if (key.asymmetricKeyType !== "ed25519" || publicKeyOf(key) !== publicKey) {
    throw new Error("SOLO_UPDATE_KEY does not match solo.update.publicKey; installed apps would refuse the update")
  }
  return key
}

/** Describe and sign `archive`; returns the path of the feed written beside it. */
export function writeUpdateFeed(
  archive: string,
  app: Pick<UpdatePayload, "identifier" | "platform" | "arch" | "version" | "notes" | "entry">,
  key: KeyObject,
): string {
  const bytes = readFileSync(archive)
  const payload = JSON.stringify({
    format: 1,
    ...app,
    file: basename(archive),
    size: bytes.length,
    sha256: createHash("sha256").update(bytes).digest("hex"),
  } satisfies UpdatePayload)
  const signature = sign(null, Buffer.from(payload), key).toString("base64")
  const feed = join(dirname(archive), updateFeedName(app.platform, app.arch))
  writeFileSync(feed, `${JSON.stringify({ payload, signature })}\n`)
  return feed
}
