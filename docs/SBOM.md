# SBOM — Software Bill of Materials

**Format:** CycloneDX 1.5 (OWASP-blessed; NIST SSDF compliant)
**File:** `sbom.cyclonedx.json`, attached to [GitHub Releases](https://github.com/OpenSatchelOfficial/open-satchel/releases) starting with v0.5.3

## Why

Government, hospital, and regulated buyers increasingly require an
SBOM as a procurement-checklist item — a machine-readable inventory of
every third-party dependency in the shipped binary. Open Satchel's
SBOM lets your security/compliance team:

- **Audit licenses** — confirm the project license and third-party MIT,
  Apache, BSD, and other dependency licenses are acceptable
- **Track CVEs** — feed into Dependency-Track / Snyk / FOSSA
- **Verify supply chain** — every dep has a PURL + integrity hash

## Where it comes from

The file is made from `package-lock.json` and `Cargo.lock` at the release
tag. Crate licenses come from each crate's own manifest. PDFium, the
vendored zgapdfsigner and the bundled fonts are listed as well, because
they ship with the app but are in neither lockfile.

The release workflow makes it with
[`scripts/generate-sbom.mjs`](../scripts/generate-sbom.mjs). To make one for
your own checkout (it needs Node and Rust, and writes
`sbom/sbom.cyclonedx.json`):

```sh
npm run sbom
```

v0.5.3 lists 974 components:

- 347 npm packages (from `package-lock.json`)
- 621 Rust crates (from `Cargo.lock`)
- PDFium, zgapdfsigner and four fonts

## What's in each component

```json
{
  "type": "library",
  "bom-ref": "pkg:npm/react@18.3.1",
  "name": "react",
  "version": "18.3.1",
  "scope": "required",
  "hashes": [{ "alg": "SHA-512", "content": "..." }],
  "licenses": [{ "license": { "id": "MIT" } }],
  "purl": "pkg:npm/react@18.3.1",
  "properties": [
    { "name": "open-satchel:source", "value": "package-lock.json" }
  ]
}
```

- **`bom-ref`** + **`purl`** are PackageURL strings (purl spec), the
  industry-standard component identifier.
- **`licenses`** uses the SPDX license from the package's own manifest.
- **`scope`** (npm) separates runtime packages (`required`) from
  development ones (`optional`).
- **`hashes`** carries the SHA-512 hash from `package-lock.json` or the
  SHA-256 hash from `Cargo.lock`. Tampered downloads fail these hashes
  when the app is built.

## How procurement consumes it

Common ingestion paths:

- **OWASP Dependency-Track** (open-source) — dashboards CVEs across
  components, alerts on new vulns. Free; runs on-prem.
- **FOSSA** (commercial) — license compliance + vulnerability scan.
- **Snyk** (commercial) — same.
- **Manual diff** — diff against the prior release's BOM to see which
  components changed. The component list is sorted by PURL so a plain
  `diff` is meaningful.

Hand the BOM to your security team; the pitch is "every third-party
component in this binary, machine-readable, version-pinned, with
integrity hashes for supply-chain verification."

## Per-release file

Each file belongs to one release: it names the app version and the commit
it was made from. The `serialNumber` and `timestamp` are unique to the
file. The component list depends only on the source at that commit, apart
from the PDFium version (see Limitations).

To get the v0.5.3 file:

```sh
gh release download v0.5.3 -R OpenSatchelOfficial/open-satchel -p sbom.cyclonedx.json
```

## Spec compatibility

The v0.5.3 file passes the CycloneDX 1.5 JSON schema. It has not been run
through Dependency-Track, FOSSA or Snyk yet.

If a buyer requires SPDX format instead, post-process with
`cyclonedx-cli convert --output-format spdx`.

## Licenses

Every component has a license filled in. Third-party components are under
permissive licenses, or offer one as a choice, with five exceptions.
These Rust crates are under MPL-2.0, which is a copyleft license that
applies per file:

- `cssparser`, `cssparser-macros`, `dtoa-short` and `selectors`
- `option-ext`

They are used unmodified from crates.io.

## Vulnerability scanning

The SBOM is the inventory; CVE matching happens downstream. Recommended
workflows:

| Tool | How |
|------|-----|
| **OWASP Dependency-Track** (free, on-prem) | Upload `sbom.cyclonedx.json`. Dashboard shows CVEs, alerts on new vulns. |
| **`cargo audit`** | `cargo install cargo-audit && cargo audit`. Checks Cargo deps against RustSec advisory DB. |
| **`npm audit`** | `npm audit --omit=dev`. Checks npm deps against the GitHub Advisory Database. |
| **Snyk / FOSSA** (commercial) | Ingest the CycloneDX SBOM for license + vulnerability analysis. |

We plan to gate `cargo audit` and `npm audit` in CI so that known
vulnerabilities block the release pipeline.

A vulnerability scan output (`vuln-scan-report.json`) will be
attached to each GitHub Release alongside the SBOM once the CI gate
is in place.

## Limitations

- **Build-time deps only.** `package-lock.json` and `Cargo.lock` cover
  what compiles into the binary. Runtime-injected deps (system
  libraries, OS-loaded fonts) are out of scope — those are the host's
  responsibility.
- **Lockfiles list more than one installer contains.** They include
  packages used only to build the app and crates used only on another
  operating system.
- **PDFium is not pinned.** The build fetches the newest PDFium build, so
  the version listed is the newest one from before the first file of the
  release was uploaded. A file you make yourself lists PDFium without a
  version.

## Related

- [`docs/COMPLIANCE-CHECKLIST.md`](COMPLIANCE-CHECKLIST.md) — broader
  compliance posture (HIPAA, FedRAMP, SOC 2, licensing).
- [`docs/SSDF-ATTESTATION.md`](SSDF-ATTESTATION.md) — NIST SSDF
  practice mapping (includes supply-chain practices).
- [`docs/AIRGAP-AUDIT.md`](AIRGAP-AUDIT.md) — the runtime air-gap
  evidence; SBOM is the build-time complement.
