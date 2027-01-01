# App updates

A packaged app can check for a newer version, download it and replace itself.
This works on macOS and Linux. You host two static files for each platform;
there is no update server.

```ts
import { checkForUpdates, downloadUpdate, installUpdate } from "@solo/solid"

const update = await checkForUpdates()
if (update) {
  console.log(`${update.version} is available`, update.notes)
  const downloaded = await downloadUpdate(update, {
    onProgress: ({ received, total }) => console.log(received / total),
  })
  installUpdate(downloaded) // replaces the app and restarts it
}
```

## Set up

Make a signing key once. Keep the file private and backed up: an app accepts
only updates signed with it, so losing it means users must reinstall by hand.

```bash
solo update-key ~/keys/tasks-update.pem
```

The command prints the public key for `package.json`:

```json
{
  "version": "1.0.0",
  "solo": {
    "identifier": "dev.solo.tasks",
    "update": {
      "url": "https://example.com/tasks/",
      "publicKey": "<printed by solo update-key>"
    }
  }
}
```

`url` is the folder that will hold the files. It must be `https`, except for
`localhost` while testing. For GitHub releases, use
`https://github.com/<owner>/<repo>/releases/latest/download/`.

## Publish

Raise `version`, then package with the private key's text in
`SOLO_UPDATE_KEY`:

```bash
SOLO_UPDATE_KEY="$(cat ~/keys/tasks-update.pem)" solo package
```

Next to the usual artifacts, `dist` then has:

| File | Content |
|---|---|
| `<slug>-<version>-<platform>-<arch>.tar.gz` | the app |
| `update-<platform>-<arch>.json` | the signed feed |

`<platform>` is `darwin` or `linux`. Upload the archive first and the feed
second, both to `url`. Without `SOLO_UPDATE_KEY`, `solo package` builds the
app and says that it wrote no update.

To include release notes, set `solo.update.notes` to the path of a text file.

## API

- `checkForUpdates({ signal })` resolves to the update, or `null` when the app
  is current. It rejects when the feed cannot be fetched or is not signed by
  your key. It never runs by itself; call it at startup or on a timer.
- `onUpdateAvailable(listener)` calls `listener` whenever a check finds an
  update, so the check and the notice can live in different components. It
  returns a function that stops it.
- `downloadUpdate(update, { onProgress, signal })` downloads and verifies the
  archive and unpacks it beside the app. It rejects before downloading when
  this copy cannot be replaced; see below.
- `installUpdate(downloaded)` replaces the app, quits and opens the new
  version. Like `restartApplication()`, it does not call `onQuitRequest`, so
  save the user's work first.

## When an app cannot replace itself

`downloadUpdate` rejects, with the reason, when the app:

- runs under `solo dev`, `bun` or `node`, rather than packaged;
- is in a folder the user cannot write, such as `/usr/bin`, or was installed
  by an administrator;
- runs from the disk image, or (macOS) from the temporary copy macOS makes of a
  downloaded app that has not been moved to Applications.

Show `update.version` and a download link in that case.

On Linux only the executable is replaced. The `.desktop` entry and the icon
stay as installed.

## Design

**Replace the bundle ourselves, no Sparkle.** Sparkle is a macOS framework
with its own windows and helper apps, and would still leave Linux to be
written. Solo already has the parts: the app can fetch, verify and restart.
One feed format and one API then serve both systems.

**Trust comes from the signature, not the host.** The feed is
`{ "payload": "<JSON text>", "signature": "<base64>" }`, an Ed25519 signature
over the exact payload text. The payload names the app's identifier, platform,
architecture, version, archive file name, size and SHA-256, and the path of
the app inside the archive. A changed host can therefore not:

- offer another app, platform or modified archive: these are signed;
- move users to an older version: the version must be newer than the running
  one.

It can withhold updates by serving an old feed. The app cannot detect that.

The signature is checked with the public key built into the running app before
any of the payload is used, and the archive's size and hash before it is
unpacked. Apple's signature is separate: sign and notarize as usual, and the
archive holds that same signed app.

**The swap is atomic.** The archive is unpacked into a hidden folder beside
the app, on the same disk. On macOS the two bundles then trade places in one
step (`renamex_np` with `RENAME_SWAP`); on Linux `rename` replaces the
executable. A crash at any moment leaves the old or the new app, never half of
one. Folders left by a crash are removed by the next download.

**AppImage is not covered.** `solo package` does not build AppImages, and they
bring an update format of their own.
