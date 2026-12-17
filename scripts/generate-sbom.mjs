#!/usr/bin/env node
// Make a CycloneDX 1.5 SBOM: every npm package in package-lock.json, every
// crate in Cargo.lock, and the parts that ship with the app but are in
// neither lockfile (PDFium, the vendored zgapdfsigner, the bundled fonts).
//
// Crate licenses are not in Cargo.lock, so they come from `cargo metadata`,
// which may download crate manifests the first time.
//
// Usage:
//   node scripts/generate-sbom.mjs
//     --root <dir>     source tree to describe (default: this repository)
//     --out <file>     default: <root>/sbom/sbom.cyclonedx.json
//     --pdfium <v@t>   PDFium version and bblanchon/pdfium-binaries tag, for
//                      example 161.0.8206.0@chromium/8206. Without it PDFium
//                      is listed with no version.
//
// .github/workflows/release-files.yml runs this for each release.

import crypto from 'node:crypto'
import fs from 'node:fs'
import path from 'node:path'
import { execFileSync } from 'node:child_process'
import { fileURLToPath } from 'node:url'
import { parseArgs } from 'node:util'

const { values: args } = parseArgs({
  options: { root: { type: 'string' }, out: { type: 'string' }, pdfium: { type: 'string' } },
})
const ROOT = path.resolve(args.root ?? path.join(path.dirname(fileURLToPath(import.meta.url)), '..'))
const OUT = path.resolve(args.out ?? path.join(ROOT, 'sbom', 'sbom.cyclonedx.json'))
const REPO = 'https://github.com/OpenSatchelOfficial/open-satchel'

const read = (rel) => fs.readFileSync(path.join(ROOT, rel), 'utf8')
const run = (cmd, argv) =>
  execFileSync(cmd, argv, { cwd: ROOT, encoding: 'utf8', maxBuffer: 1 << 28, stdio: ['ignore', 'pipe', 'inherit'] })
const from = (value) => [{ name: 'open-satchel:source', value }]

// Single licenses that the CycloneDX 1.5 schema knows by id. Anything else is
// written as an SPDX expression.
const LICENSE_IDS = new Set([
  '0BSD', 'AGPL-3.0-only', 'Apache-2.0', 'BlueOak-1.0.0', 'BSD-2-Clause', 'BSD-3-Clause', 'CC-BY-4.0',
  'CC0-1.0', 'ISC', 'MIT', 'MPL-2.0', 'OFL-1.1', 'Zlib',
])

function licenses(text) {
  if (!text) return {}
  if (LICENSE_IDS.has(text)) return { licenses: [{ license: { id: text } }] }
  if (text.includes('SEE LICENSE')) return { licenses: [{ license: { name: text } }] }
  // Older crates write "MIT/Apache-2.0" for "MIT OR Apache-2.0".
  return { licenses: [{ expression: text.replace(/\s*\/\s*/g, ' OR ') }] }
}

const components = new Map()
function add(component) {
  const seen = components.get(component['bom-ref'])
  if (!seen) components.set(component['bom-ref'], component)
  // The same package can be listed twice. One use in the app makes it required.
  else if (component.scope === 'required') seen.scope = 'required'
}

// ── npm ────────────────────────────────────────────────────────────
for (const [key, pkg] of Object.entries(JSON.parse(read('package-lock.json')).packages)) {
  if (!key) continue // the app itself
  const full = pkg.name ?? key.slice(key.lastIndexOf('node_modules/') + 'node_modules/'.length)
  const [group, name] = full.startsWith('@') ? full.split('/') : [null, full]
  const purl = `pkg:npm/${full.replace('@', '%40')}@${pkg.version}`
  const integrity = pkg.integrity?.split(' ')[0]
  add({
    type: 'library',
    'bom-ref': purl,
    ...(group ? { group } : {}),
    name,
    version: pkg.version,
    scope: pkg.dev ? 'optional' : 'required',
    ...(integrity?.startsWith('sha512-')
      ? { hashes: [{ alg: 'SHA-512', content: Buffer.from(integrity.slice(7), 'base64').toString('hex') }] }
      : {}),
    ...licenses(pkg.license),
    purl,
    properties: from('package-lock.json'),
  })
}

// ── cargo ──────────────────────────────────────────────────────────
const metadata = JSON.parse(run('cargo', ['metadata', '--format-version', '1', '--locked']))
const crateLicense = new Map(metadata.packages.map((p) => [`${p.name}@${p.version}`, p.license]))
for (const block of read('Cargo.lock').split('[[package]]').slice(1)) {
  const field = (name) => block.match(new RegExp(`^${name} = "([^"]+)"`, 'm'))?.[1]
  const name = field('name')
  const version = field('version')
  const checksum = field('checksum')
  if (name === 'open-satchel') continue // the app itself
  const ours = !field('source')
  const ref = `pkg:cargo/${name}@${version}`
  add({
    type: 'library',
    'bom-ref': ref,
    name,
    version,
    ...(checksum ? { hashes: [{ alg: 'SHA-256', content: checksum }] } : {}),
    ...licenses(crateLicense.get(`${name}@${version}`)),
    ...(ours ? {} : { purl: ref }),
    properties: from(ours ? 'this repository' : 'Cargo.lock'),
  })
}

// ── In neither lockfile ────────────────────────────────────────────
const [pdfiumVersion, pdfiumTag] = args.pdfium?.split('@') ?? []
if (args.pdfium && !(pdfiumVersion && pdfiumTag)) throw new Error(`--pdfium needs version@tag, got "${args.pdfium}"`)
add({
  type: 'library',
  'bom-ref': pdfiumVersion ? `pdfium@${pdfiumVersion}` : 'pdfium',
  name: 'pdfium',
  ...(pdfiumVersion ? { version: pdfiumVersion } : {}),
  scope: 'required',
  ...licenses('BSD-3-Clause'),
  ...(pdfiumTag ? { purl: `pkg:github/bblanchon/pdfium-binaries@${encodeURIComponent(pdfiumTag)}` } : {}),
  externalReferences: [
    {
      type: 'distribution',
      url: `https://github.com/bblanchon/pdfium-binaries/releases${pdfiumTag ? `/tag/${encodeURIComponent(pdfiumTag)}` : ''}`,
    },
    { type: 'vcs', url: 'https://pdfium.googlesource.com/pdfium/' },
  ],
  properties: from('scripts/install-pdfium.mjs'),
})

const signer = read('vendor/zgapdfsigner/ATTRIBUTION.md').match(/version \*\*([\d.]+)\*\*/)?.[1]
if (!signer) throw new Error('no zgapdfsigner version in vendor/zgapdfsigner/ATTRIBUTION.md')
add({
  type: 'library',
  'bom-ref': `pkg:npm/zgapdfsigner@${signer}`,
  name: 'zgapdfsigner',
  version: signer,
  scope: 'required',
  ...licenses('MIT'),
  purl: `pkg:npm/zgapdfsigner@${signer}`,
  properties: from('vendor/zgapdfsigner'),
})

for (const [name, file] of [
  ['Inter Tight', 'inter-tight/InterTight-latin.woff2'],
  ['JetBrains Mono', 'jetbrains-mono/JetBrainsMono-latin.woff2'],
  ['Newsreader', 'newsreader/Newsreader-latin.woff2'],
  ['Source Sans 3', 'SourceSans3-Regular.otf'],
]) {
  const bytes = fs.readFileSync(path.join(ROOT, 'public/fonts', file))
  add({
    type: 'file',
    'bom-ref': `font:${file}`,
    name: `${name} (font)`,
    scope: 'required',
    hashes: [{ alg: 'SHA-256', content: crypto.createHash('sha256').update(bytes).digest('hex') }],
    ...licenses('OFL-1.1'),
    properties: from(`public/fonts/${file}`),
  })
}

// ── Write ──────────────────────────────────────────────────────────
const list = [...components.values()].sort((a, b) => (a['bom-ref'] < b['bom-ref'] ? -1 : 1))
const unlicensed = list.filter((c) => !c.licenses).map((c) => c['bom-ref'])
if (unlicensed.length) throw new Error(`no license found for: ${unlicensed.join(', ')}`)

const app = JSON.parse(read('package.json'))
const commit = run('git', ['rev-parse', 'HEAD']).trim()
const bom = {
  bomFormat: 'CycloneDX',
  specVersion: '1.5',
  serialNumber: `urn:uuid:${crypto.randomUUID()}`,
  version: 1,
  metadata: {
    timestamp: new Date().toISOString().replace(/\.\d+Z$/, 'Z'),
    component: {
      type: 'application',
      'bom-ref': `pkg:github/OpenSatchelOfficial/open-satchel@v${app.version}`,
      name: app.name,
      version: app.version,
      ...licenses(app.license),
      purl: `pkg:github/opensatchelofficial/open-satchel@v${app.version}`,
      externalReferences: [{ type: 'vcs', url: REPO }],
    },
    properties: [{ name: 'open-satchel:commit', value: commit }],
  },
  components: list,
}
fs.mkdirSync(path.dirname(OUT), { recursive: true })
fs.writeFileSync(OUT, JSON.stringify(bom, null, 2) + '\n')
console.log(`${OUT}\n${app.name} ${app.version}, commit ${commit}, ${list.length} components`)
if (!args.pdfium) console.log('PDFium is listed without a version (no --pdfium given).')
