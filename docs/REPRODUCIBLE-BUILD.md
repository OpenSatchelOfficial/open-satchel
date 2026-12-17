# Build From Source and Check a Release

How to build Open Satchel yourself from the exact source of a release,
and what you can check against the files we publish.

Two builds of the same source do not come out byte for byte identical
(see "App file" below), so a matching hash is not the test. What you can
confirm is that the source, every npm package and every Rust crate are
the same ones the release used.

The commands are for a POSIX shell. On Windows, use Git Bash.

---

## Tools

| Tool | Version | How to check |
|------|---------|--------------|
| Node | 20 | `node --version` |
| npm | bundled with Node | `npm --version` |
| Rust | 1.88 or newer, stable | `rustc --version` |
| Tauri CLI | 2.x | installed by `npm ci` |
| System | Windows 11, macOS 13 or newer, or Ubuntu 22.04 | |

You also need the system packages Tauri lists for your platform:
<https://tauri.app/start/prerequisites/>. The exact `apt-get` line for
Ubuntu 22.04 is in `.github/workflows/release.yml`.

The release workflow uses Node 20 and whatever stable Rust is current that
day. v0.5.3 was built with Node 20.20.2 and Rust 1.100.1.

---

## Build

```sh
# 1. Get the source of the release.
git clone https://github.com/OpenSatchelOfficial/open-satchel.git
cd open-satchel
git checkout v0.5.3
git status                     # should say "nothing to commit"

# 2. Install the npm packages exactly as locked.
npm ci                         # not "npm install"

# 3. Build the app.
npm run tauri:build -- --no-bundle
```

The app is `target/release/open-satchel` (`open-satchel.exe` on Windows).

- `npm ci` stops if `package-lock.json` and `package.json` disagree, or if
  a package does not match its hash in the lockfile. Do not add
  `--legacy-peer-deps` or `--force`.
- `npm ci` also runs `scripts/install-pdfium.mjs`, which downloads the
  newest PDFium build. PDFium is not pinned, so a build made later can get
  a newer one than the release has.
- Use the Tauri command for the last step. A plain `cargo build` leaves
  out the app's own pages and looks for a development server instead.

To make the installers too, turn off the signed update files. They need a
private key that only the project has:

```sh
npx tauri build --config '{"bundle":{"createUpdaterArtifacts":false}}'
```

They land in `target/release/bundle/`.

---

## Check

### Source and dependencies

Download `sbom.cyclonedx.json` from the release (v0.5.3 and later). It
names the commit the release was built from, under `open-satchel:commit`:

```sh
grep -A1 'open-satchel:commit' sbom.cyclonedx.json
git log -1 --format=%H         # in your checkout: the same commit
```

It also lists every npm package and crate with the hash from the lockfile.
To compare the whole list, make your own and diff the two:

```sh
npm run sbom
diff sbom/sbom.cyclonedx.json /path/to/release/sbom.cyclonedx.json
```

Only the serial number, the timestamp and the PDFium entry should differ.
v0.5.3 came out before this script was added, so for that release run it
from a checkout of `main` instead:

```sh
node scripts/generate-sbom.mjs --root /path/to/v0.5.3-checkout --out my-sbom.json
```

### Installers

`SHA256SUMS.txt` on the release (v0.5.3 and later) has the SHA-256 of
every other file in it. Put it next to your download and run:

```sh
sha256sum -c --ignore-missing SHA256SUMS.txt
```

### App file

Do not expect the hash of your own `target/release/open-satchel` to match
the one in our installer. Compiler and linker versions, folder paths and
build times can all end up in the file, and we do not control for them yet.

### Tests

The same checks GitHub runs on every push to `main`:

```sh
npx tsc --noEmit
npx vite build
cd src-tauri
cargo check --no-default-features
cargo test --lib --no-default-features
```

---

## Build without a network

Once everything is downloaded, the build needs no connection:

```sh
# Online
npm ci
cargo fetch --locked

# Offline
export CARGO_NET_OFFLINE=true
npm run tauri:build -- --no-bundle
```

`CARGO_NET_OFFLINE` makes cargo refuse to go online, so the build fails if
it needs a crate that was not downloaded.

---

## Troubleshooting

**`npm ci` says the lockfile is out of sync.** One of the two files was
edited. Put both back instead of running `npm install`, which would
rewrite the lockfile:

```sh
git checkout package.json package-lock.json
npm ci
```

**`git status` shows `src-tauri/Cargo.toml` changed after a build.** The
Tauri CLI rewrites that file, and on Windows the line endings can change.
If `git diff` shows nothing, nothing else did.

**Cargo wants to change `Cargo.lock`.** A `Cargo.toml` was edited. Put the
files back:

```sh
git checkout Cargo.lock Cargo.toml src-tauri/Cargo.toml crates
```

---

## Related

- [`docs/SBOM.md`](SBOM.md): what is in the SBOM file.
- [`docs/AIRGAP-AUDIT.md`](AIRGAP-AUDIT.md): which network calls the app makes.
- [`docs/COMPLIANCE-CHECKLIST.md`](COMPLIANCE-CHECKLIST.md): what we do and
  do not claim.
