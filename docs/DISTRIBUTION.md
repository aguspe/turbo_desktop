# Distributing a Turbo Desktop app

Turbo Desktop apps are [Tauri](https://tauri.app) apps, so distribution means producing native
installers per OS. This guide covers the easy path (a release workflow), local builds, and the
optional-but-recommended signing/update setup.

## TL;DR — cut a release by pushing a tag

This repo ships [`.github/workflows/release.yml`](../.github/workflows/release.yml). To release:

```bash
git tag v0.2.6
git push origin v0.2.6
```

CI then builds on three runners (Tauri can't cross-compile) and attaches installers to a **draft
GitHub Release** for you to review and publish:

| Platform | You get |
|----------|---------|
| macOS (universal) | `.dmg` + `.app` (runs on Intel **and** Apple Silicon) |
| Windows | `.msi` + NSIS `.exe` |
| Linux | `.deb` + `.AppImage` |

You can also run it manually from the **Actions → Release → Run workflow** button.

## What ships inside the app

Turbo Desktop follows the Hotwire Native model: the shell loads `server_url` from
`turbo-desktop.config.json`, baked in at build time. So a distributed app is a **thin native shell
pointing at your hosted Rails app** — you ship the binary, your Rails app is the product. Set
`server_url` to your production URL before building for release.

## Building locally (to test a bundle)

```bash
npm run build                    # cargo tauri build — bundles for the current OS
npm run build:apple-silicon      # arm64 macOS only
```
Output: `src-tauri/target/release/bundle/`.

## Using this in your own app

`npx turbo-desktop new myapp` (and `init`) writes the same workflow into your Rails app at
`.github/workflows/release.yml`, pointed at `desktop/`, where the scaffold puts the Tauri project.
Push a tag and you get the draft release above, named after your repository.

Scaffolded before this existed? Copy
[`templates/release.yml`](../templates/release.yml) into your app's `.github/workflows/`.

## Signing & notarization (recommended before shipping to real users)

Unsigned builds trigger Gatekeeper (macOS) and SmartScreen (Windows) warnings; on macOS the user
has to right-click → Open the first time. Builds are **unsigned by default** so a first release
just works.

**macOS:** add six repository secrets and the next tag ships signed and notarized. There is
nothing to edit in the workflow: a step before the build checks for `APPLE_CERTIFICATE` and
passes the secrets through only when it is set. If some are set and some are missing, the
workflow stops in seconds and names the missing one.

You need an [Apple Developer Program](https://developer.apple.com/programs/) membership (paid,
yearly) and Xcode installed once to create the certificate.

| Secret | Value | How to get it |
|---|---|---|
| `APPLE_CERTIFICATE` | the `.p12` export, base64-encoded | Xcode → Settings → Accounts → Manage Certificates → **+** → *Developer ID Application*. Then in Keychain Access, right-click that certificate → Export → `.p12`, choose a password. `base64 -i cert.p12 \| pbcopy` |
| `APPLE_CERTIFICATE_PASSWORD` | the password you chose at export | |
| `APPLE_SIGNING_IDENTITY` | `Developer ID Application: Your Name (TEAMID)` | `security find-identity -v -p codesigning` prints it in quotes |
| `APPLE_ID` | the email of your Apple account | |
| `APPLE_PASSWORD` | an app-specific password, not your account password | [appleid.apple.com](https://appleid.apple.com) → Sign-In and Security → App-Specific Passwords |
| `APPLE_TEAM_ID` | ten characters, e.g. `A1B2C3D4E5` | [developer.apple.com/account](https://developer.apple.com/account) → Membership details |

From the terminal, with the [GitHub CLI](https://cli.github.com):

```bash
gh secret set APPLE_CERTIFICATE < <(base64 -i cert.p12)
gh secret set APPLE_CERTIFICATE_PASSWORD
gh secret set APPLE_SIGNING_IDENTITY
gh secret set APPLE_ID
gh secret set APPLE_PASSWORD
gh secret set APPLE_TEAM_ID
```

Each command without input prompts for the value. Verify a released build with
`spctl -a -vv "YourApp.app"`; a notarized app prints `source=Notarized Developer ID`.

**Windows** (Authenticode): configure `bundle.windows.certificateThumbprint` (or a signing
command) in `tauri.conf.json`. See the Tauri guide: [Windows](https://tauri.app/distribute/sign/windows/).

## Auto-update (optional)

An installed app checks a `latest.json` file, compares versions, and installs the new build only
if its signature matches the public key it was built with. GitHub Releases hosts the file, so no
update server is needed.

Turbo Desktop itself is already configured. An app you scaffold starts with updates **off**, since
it needs its own key and its own feed:

1. Generate a key pair, once per app:

   ```bash
   npx tauri signer generate -w ~/.tauri/myapp.key
   ```

   Back up the private key and its password. Installed apps accept only updates signed with it, so
   if it is lost, every user has to download the next version by hand.
2. In `desktop/src-tauri/tauri.conf.json`, set `plugins.updater`:

   ```json
   "updater": {
     "endpoints": ["https://github.com/you/myapp/releases/latest/download/latest.json"],
     "pubkey": "the contents of ~/.tauri/myapp.key.pub"
   }
   ```

   The repository must be public: installed apps download the file without signing in. For a
   private one, host `latest.json` and the installers elsewhere and point `endpoints` there.
3. Add the private key as a repository secret, and its password if you chose one:

   ```bash
   gh secret set TAURI_SIGNING_PRIVATE_KEY < ~/.tauri/myapp.key
   gh secret set TAURI_SIGNING_PRIVATE_KEY_PASSWORD
   ```

   With the key set, the release workflow signs the update files and attaches them to the draft
   release along with `latest.json`. A workflow written by 0.2.5 or earlier does not turn the update
   files on; copy [`templates/release.yml`](../templates/release.yml) over it.

Raise `version` in `tauri.conf.json` for every release: that is what installed apps compare. They
see the update when you **publish** the draft. Check the manifest first; it should list macOS,
Windows and Linux:

```bash
gh release download v0.2.6 -p latest.json -O - | jq '.platforms | keys'
```

Nothing checks on its own. Your app decides when, from any page:

```js
const update = await TurboDesktop.updater.check()
if (update?.status === "available" && await TurboDesktop.confirm(`Install ${update.version}?`)) {
  const result = await TurboDesktop.updater.downloadAndInstall()
  if (result?.status === "installed") await TurboDesktop.updater.restart()
}
```

On Windows the app closes while the installer runs. On macOS and Linux the new version starts
with `restart()`, or the next time the app is opened. Versions released before updates were configured have no feed to
check, so their users install the first updating version by hand.

Details: [Tauri updater](https://tauri.app/plugin/updater/).

## Status

- ✅ Cross-OS installers via one tag (this workflow).
- ✅ macOS signing / notarization — automatic once the six `APPLE_*` secrets are set.
- ⚙️ Windows signing — configure in `tauri.conf.json`.
- ✅ Auto-update: signed updates and `latest.json`, once the `TAURI_SIGNING_PRIVATE_KEY` secret is set.

---

More at the official site: **[turbo-desktop.dev](https://turbo-desktop.dev/)**.
