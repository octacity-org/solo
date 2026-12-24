import { readdirSync, readFileSync } from "node:fs"
import { describe, expect, it } from "vitest"
import * as automation from "../automation.js"
import { solidUniversal } from "../vite.js"

type PackageManifest = {
  dependencies?: Record<string, string>
  peerDependencies?: Record<string, string>
  exports?: Record<string, unknown>
}

function readPackage(relativePath: string): PackageManifest {
  return JSON.parse(
    readFileSync(new URL(relativePath, import.meta.url), "utf8"),
  ) as PackageManifest
}

describe("Solid public package boundary", () => {
  it("exposes automation through @solo/solid", () => {
    expect(automation.connectStdio).toBeTypeOf("function")
    expect(automation.launch).toBeTypeOf("function")
  })

  it("publishes dedicated testing, automation, and Vite entrypoints", () => {
    const manifest = readPackage("../../package.json")

    expect(manifest.exports).toHaveProperty("./testing")
    expect(manifest.exports).toHaveProperty("./automation")
    expect(manifest.exports).toHaveProperty("./vite")
    expect(solidUniversal()).toMatchObject({ name: "solo:solid-universal" })
  })

  it("keeps bundled native imports behind the Solid package", async () => {
    const plugin = solidUniversal()
    const config = plugin.config
    if (typeof config !== "function") {
      throw new Error("solidUniversal must provide a config hook")
    }
    config.call({} as never, {}, { command: "build", mode: "production" })

    const resolveId = plugin.resolveId
    if (typeof resolveId !== "function") {
      throw new Error("solidUniversal must provide a resolveId hook")
    }

    await expect(
      resolveId.call({} as never, "@solo/native", undefined, {} as never),
    ).resolves.toEqual({
      id: "@solo/solid/_native",
      external: true,
    })
  })

  it("never calls a bare require, which installed ES modules lack in Node", () => {
    // Vitest supplies one for sources, so the other tests would not notice.
    const src = new URL("../", import.meta.url)
    const files = readdirSync(src, { recursive: true, encoding: "utf8" })
      .filter((file) => /\.tsx?$/.test(file) && !file.startsWith("__tests__"))
    const offenders = files.filter((file) => /(?<![\w.])require\(["']/.test(readFileSync(new URL(file, src), "utf8")))
    expect(offenders).toEqual([])
  })

  it("keeps the native package behind @solo/solid", () => {
    const solid = readPackage("../../package.json")
    const tasks = readPackage("../../../../examples/tasks/package.json")
    const counter = readPackage(
      "../../../../examples/solid-counter/package.json",
    )

    expect(solid.dependencies).toHaveProperty("@solo/native")
    expect(solid.peerDependencies ?? {}).not.toHaveProperty("@solo/native")

    for (const example of [tasks, counter]) {
      expect(example.dependencies).toHaveProperty("@solo/solid")
      expect(example.dependencies).not.toHaveProperty("@solo/native")
      expect(example.dependencies).not.toHaveProperty("@solidjs/universal")
    }
  })

  // src/core is the framework-free kernel: the mutation protocol, event
  // registry, batching, mock renderer and automation. It must not import
  // Solid or the Solid host around it.
  it("keeps src/core free of Solid and of the rest of the package", () => {
    const core = new URL("../core/", import.meta.url)
    const files = readdirSync(core, { recursive: true, encoding: "utf8" })
      .filter((file) => /\.tsx?$/.test(file))
    expect(files).toContain("index.ts")

    const allowed = /^(node:|@solo\/native$|eventsource-parser$)/
    for (const file of files) {
      const source = readFileSync(new URL(file, core), "utf8")
      const specifiers = [
        ...source.matchAll(/\bfrom\s+"([^"]+)"|\bimport\s*\(\s*"([^"]+)"\s*\)/g),
      ].map((match) => match[1] ?? match[2]!)
      for (const specifier of specifiers) {
        if (specifier.startsWith(".")) {
          const target = new URL(specifier, new URL(file, core)).href
          expect(target.startsWith(core.href), `${file} imports ${specifier}`).toBe(true)
        } else {
          expect(specifier, `${file} imports ${specifier}`).toMatch(allowed)
        }
      }
    }
  })
})
