import { createHash, generateKeyPairSync, sign } from "node:crypto"
import { mkdtempSync, readFileSync, rmSync, statSync, writeFileSync } from "node:fs"
import { tmpdir } from "node:os"
import { join } from "node:path"
import { afterAll, afterEach, beforeEach, describe, expect, it, vi } from "vitest"
import { packageApp } from "../package.js"
import { compareVersions, parseUpdateConfig } from "../update-feed.js"
import { createUpdateKey, readUpdateKey } from "../update-sign.js"

const platform = vi.hoisted(() => ({
  checkUpdateTarget: vi.fn(),
  stageUpdate: vi.fn(),
  installUpdate: vi.fn(),
}))
vi.mock("@solo/native", async (original) => ({
  ...await original<typeof import("@solo/native")>(),
  ...platform,
}))

const folder = mkdtempSync(join(tmpdir(), "solo-updates-test-"))
afterAll(() => rmSync(folder, { recursive: true, force: true }))

const keyFile = join(folder, "key.pem")
const publicKey = createUpdateKey(keyFile)
const pem = readFileSync(keyFile, "utf8")

vi.stubGlobal("__SOLO_APP_INFO__", {
  name: "tasks",
  version: "1.0.0",
  identifier: "dev.solo.tasks",
  root: folder,
  update: { url: "https://updates.test/tasks/", publicKey, version: "1.0.0" },
})
const { checkForUpdates, downloadUpdate, installUpdate, onUpdateAvailable } = await import("../updates.js")

const archive = Buffer.from("the new app")
const feedUrl = `https://updates.test/tasks/update-${process.platform}-${process.arch}.json`
const sha256 = (bytes: Buffer) => createHash("sha256").update(bytes).digest("hex")

function feed(changes: Record<string, unknown> = {}, key = readUpdateKey(pem, publicKey)): string {
  const payload = JSON.stringify({
    format: 1,
    identifier: "dev.solo.tasks",
    platform: process.platform,
    arch: process.arch,
    version: "1.1.0",
    file: "tasks-1.1.0.tar.gz",
    size: archive.length,
    sha256: sha256(archive),
    notes: "Faster",
    entry: "Tasks.app",
    ...changes,
  })
  return JSON.stringify({ payload, signature: sign(null, Buffer.from(payload), key).toString("base64") })
}

/** The files the host serves. */
let served: Record<string, string | Buffer>
beforeEach(() => {
  vi.resetAllMocks()
  served = { [feedUrl]: feed(), "https://updates.test/tasks/tasks-1.1.0.tar.gz": archive }
  vi.stubGlobal("fetch", vi.fn(async (url: URL) => {
    const body = served[url.href]
    return body === undefined ? new Response("", { status: 404 }) : new Response(body as BodyInit)
  }))
})

// Windows has no updates; there every call rejects before fetching.
describe.skipIf(process.platform === "win32")("app updates", () => {
  it("finds, downloads and installs a signed update", async () => {
    const available = vi.fn()
    const stop = onUpdateAvailable(available)
    const update = await checkForUpdates()
    expect(update).toEqual({ version: "1.1.0", notes: "Faster", size: archive.length })
    expect(available).toHaveBeenCalledExactlyOnceWith(update)
    stop()
    await checkForUpdates()
    expect(available).toHaveBeenCalledOnce()

    platform.stageUpdate.mockResolvedValue("/apps/.staged/Tasks.app")
    const onProgress = vi.fn()
    const downloaded = await downloadUpdate(update!, { onProgress })
    expect(onProgress).toHaveBeenLastCalledWith({ received: archive.length, total: archive.length })
    const [bytes, entry] = platform.stageUpdate.mock.calls[0]
    expect(Buffer.from(bytes)).toEqual(archive)
    expect(entry).toBe("Tasks.app")
    expect(platform.installUpdate).not.toHaveBeenCalled()
    installUpdate(downloaded)
    expect(platform.installUpdate).toHaveBeenCalledExactlyOnceWith("/apps/.staged/Tasks.app")
  })

  it("resolves null for the running version and older ones", async () => {
    for (const version of ["1.0.0", "0.9.9", "1.0.0-beta.1"]) {
      served[feedUrl] = feed({ version })
      expect(await checkForUpdates()).toBeNull()
    }
  })

  it("rejects a feed that is missing, unsigned, changed or signed by another key", async () => {
    delete served[feedUrl]
    await expect(checkForUpdates()).rejects.toThrow("404")
    served[feedUrl] = "<html>"
    await expect(checkForUpdates()).rejects.toThrow("not JSON")
    served[feedUrl] = JSON.stringify({ payload: "{}" })
    await expect(checkForUpdates()).rejects.toThrow("no signed payload")
    served[feedUrl] = feed().replace("1.1.0", "9.9.9")
    await expect(checkForUpdates()).rejects.toThrow("not signed")
    served[feedUrl] = feed({}, generateKeyPairSync("ed25519").privateKey)
    await expect(checkForUpdates()).rejects.toThrow("not signed")
  })

  it("rejects a signed feed of another app or platform", async () => {
    for (const changes of [{ identifier: "dev.solo.other" }, { platform: "win32" }, { arch: "mips" }]) {
      served[feedUrl] = feed(changes)
      await expect(checkForUpdates()).rejects.toThrow("The update feed is for")
    }
  })

  it("rejects an archive that differs from the signed one", async () => {
    const update = (await checkForUpdates())!
    served["https://updates.test/tasks/tasks-1.1.0.tar.gz"] = Buffer.from("the bad app")
    await expect(downloadUpdate(update)).rejects.toThrow("checksum")
    served["https://updates.test/tasks/tasks-1.1.0.tar.gz"] = Buffer.from("a much larger app")
    await expect(downloadUpdate(update)).rejects.toThrow("larger")
    expect(platform.stageUpdate).not.toHaveBeenCalled()
  })

  it("does not download when the app cannot be replaced, or for a made-up update", async () => {
    const update = (await checkForUpdates())!
    platform.checkUpdateTarget.mockImplementation(() => { throw new Error("not writable") })
    vi.mocked(fetch).mockClear()
    await expect(downloadUpdate(update)).rejects.toThrow("not writable")
    await expect(downloadUpdate({ ...update })).rejects.toThrow(TypeError)
    expect(fetch).not.toHaveBeenCalled()
    expect(() => installUpdate({ version: "1.1.0" })).toThrow(TypeError)
  })
})

describe("update versions and configuration", () => {
  it("orders versions as Semantic Versioning does", () => {
    const ordered = [
      "0.9.0", "1.0.0-alpha", "1.0.0-alpha.1", "1.0.0-alpha.beta", "1.0.0-beta", "1.0.0-beta.2",
      "1.0.0-beta.11", "1.0.0-rc.1", "1.0.0", "1.0.10", "1.10.0", "2.0.0",
    ]
    for (let index = 1; index < ordered.length; index++) {
      expect(compareVersions(ordered[index - 1], ordered[index])).toBeLessThan(0)
      expect(compareVersions(ordered[index], ordered[index - 1])).toBeGreaterThan(0)
    }
    expect(compareVersions("1.2.3", "1.2.3")).toBe(0)
  })

  it("accepts an https folder, and http only on this machine", () => {
    const parse = (url: unknown, key: unknown = publicKey) => parseUpdateConfig({ url, publicKey: key }, "package.json")
    expect(parse("https://example.com/tasks")).toEqual({ url: "https://example.com/tasks/", publicKey })
    expect(parse("http://localhost:8080/")?.url).toBe("http://localhost:8080/")
    for (const url of ["http://example.com/", "file:///tmp/", "nope", 1, "https://example.com/?a=b"]) {
      expect(() => parse(url)).toThrow("solo.update.url")
    }
    expect(() => parse("https://example.com/", "short")).toThrow("solo.update.publicKey")
    expect(parseUpdateConfig(undefined, "package.json")).toBeNull()
  })
})

describe("publishing an update", () => {
  const roots: string[] = []
  afterEach(() => { for (const root of roots.splice(0)) rmSync(root, { recursive: true, force: true }) })

  function run(os: "darwin" | "linux", env: NodeJS.ProcessEnv, changes: Record<string, unknown> = {}) {
    const root = mkdtempSync(join(tmpdir(), "solo-updates-test-"))
    roots.push(root)
    writeFileSync(join(root, "notes.txt"), "Faster")
    writeFileSync(join(root, "package.json"), JSON.stringify({
      name: "tasks",
      version: "1.1.0",
      solo: {
        name: "Tasks",
        identifier: "dev.solo.tasks",
        update: { url: "https://updates.test/tasks/", publicKey, notes: "notes.txt" },
      },
      ...changes,
    }))
    const commands: string[] = []
    const logs: string[] = []
    const { artifacts } = packageApp(root, {
      platform: os,
      arch: "arm64",
      env,
      contextMenuHelper: null,
      symlink: () => {},
      log: (message) => logs.push(message),
      exec: (command, args) => {
        commands.push(command)
        const output = args[args.indexOf("-czf") + 1]
        if (command.endsWith("tar")) writeFileSync(output, archive)
      },
    })
    return { artifacts, commands, logs, dist: join(root, "dist") }
  }

  it.each([
    ["darwin", "Tasks.app"],
    ["linux", "tasks-1.1.0-linux-arm64/bin/tasks"],
  ] as const)("writes a feed the app accepts on %s", async (os, entry) => {
    const { artifacts, dist } = run(os, { SOLO_UPDATE_KEY: pem })
    const file = `tasks-1.1.0-${os}-arm64.tar.gz`
    expect(artifacts.slice(-2)).toEqual([join(dist, file), join(dist, `update-${os}-arm64.json`)])
    const { openUpdateFeed } = await import("../update-feed.js")
    expect(await openUpdateFeed(readFileSync(artifacts.at(-1)!, "utf8"), publicKey)).toEqual({
      format: 1, identifier: "dev.solo.tasks", platform: os, arch: "arm64", version: "1.1.0",
      file, size: archive.length, sha256: sha256(archive), notes: "Faster", entry,
    })
  })

  it("packages without a feed, and says so, when no key is set", () => {
    const { artifacts, logs } = run("darwin", {})
    expect(artifacts).toHaveLength(2)
    expect(logs.join("\n")).toContain("SOLO_UPDATE_KEY is not set")
  })

  it("stops before building for a wrong key or an unordered version", () => {
    const other = generateKeyPairSync("ed25519").privateKey.export({ type: "pkcs8", format: "pem" }) as string
    expect(() => run("darwin", { SOLO_UPDATE_KEY: other })).toThrow("does not match")
    expect(() => run("darwin", { SOLO_UPDATE_KEY: "nope" })).toThrow("must hold the text")
    expect(() => run("darwin", { SOLO_UPDATE_KEY: pem }, { version: "1.1" })).toThrow("version such as")
  })

  it("keeps the key file private and never overwrites it", () => {
    if (process.platform !== "win32") expect(statSync(keyFile).mode & 0o777).toBe(0o600)
    expect(() => createUpdateKey(keyFile)).toThrow("EEXIST")
  })
})
