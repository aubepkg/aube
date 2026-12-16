#!/usr/bin/env node
import { spawnSync } from 'node:child_process'
import { mkdir, readFile, writeFile } from 'node:fs/promises'
import { dirname, resolve } from 'node:path'

const args = new Map()
for (let i = 2; i < process.argv.length; i++) {
  const arg = process.argv[i]
  if (!arg.startsWith('--')) throw new Error(`unexpected argument: ${arg}`)
  const [key, inline] = arg.slice(2).split('=', 2)
  args.set(key, inline ?? process.argv[++i])
}

const top = Number(args.get('top') ?? 2000)
// Keep this default in sync with `DEFAULT_VERSION_CAP` in
// crates/aube-resolver/build.rs and `AUBE_PRIMER_VERSION_CAP` in
// .github/workflows/release.yml — the calibrated trade-off is
// documented in the build.rs comment.
const versionsArg = args.get('versions') ?? '50'
const versions = versionsArg === 'all' ? Infinity : Number(versionsArg)
const out = resolve(args.get('out') ?? `crates/aube-resolver/data/primer-top${top}.json`)
const namesFile = args.get('names')
const namesUrl = args.get('names-url') ?? 'https://raw.githubusercontent.com/jdx/aube-primer-packages/main/data/packages.json'
const concurrency = Number(args.get('concurrency') ?? 8)
const popularNamesOut = args.get('popular-names-out')
const popularNamesUrl =
  args.get('popular-names-url') ??
  'https://raw.githubusercontent.com/jdx/aube-primer-packages/main/data/popular.json'

if (!Number.isInteger(top) || top < 1) throw new Error('--top must be a positive integer')
if (versions !== Infinity && (!Number.isInteger(versions) || versions < 1)) {
  throw new Error('--versions must be a positive integer or "all"')
}
if (!Number.isInteger(concurrency) || concurrency < 1) throw new Error('--concurrency must be a positive integer')

const names = namesFile
  ? parseNames(await readFile(namesFile, 'utf8'), namesFile)
  : await fetchPopularNames(namesUrl)
if (!Array.isArray(names)) throw new Error('package-name source must be a JSON array')
if (popularNamesOut) {
  const popularNames = await fetchPopularNames(popularNamesUrl)
  if (popularNames.length !== 100000) {
    throw new Error(`popular-name source must contain exactly 100000 names, found ${popularNames.length}`)
  }
  await mkdir(dirname(resolve(popularNamesOut)), { recursive: true })
  await writeFile(resolve(popularNamesOut), `${JSON.stringify(popularNames)}\n`)
}

// Full documents are far larger than the abbreviated ones, so fetch several
// at once. Seeds are stored by index so the output order stays the input order.
const selectedNames = names.slice(0, top)
const seeds = new Array(selectedNames.length)
let next = 0
await Promise.all(
  Array.from({ length: Math.min(concurrency, selectedNames.length) }, async () => {
    while (next < selectedNames.length) {
      const index = next++
      const name = selectedNames[index]
      console.error(
        `[${index + 1}/${selectedNames.length}] ${name} (${versions === Infinity ? 'all versions' : `newest ${versions} + line maxima`})`,
      )
      seeds[index] = await packumentSeed(name, versions)
    }
  }),
)
const primer = {}
for (const [index, name] of selectedNames.entries()) {
  if (seeds[index]) primer[name] = seeds[index]
}

await mkdir(dirname(out), { recursive: true })
const raw = Buffer.from(`${JSON.stringify(primer)}\n`)
if (out.endsWith('.json')) {
  await writeFile(out, raw)
} else {
  const zstd = spawnSync('zstd', ['-q', '-19', '-f', '-o', out], { input: raw, stdio: ['pipe', 'inherit', 'inherit'] })
  if (zstd.status !== 0) throw new Error('zstd compression failed')
}
console.error(`wrote ${Object.keys(primer).length} packages to ${out}`)

async function packumentSeed(name, keepVersions) {
  const url = `https://registry.npmjs.org/${encodePackageName(name)}`
  // The full document, not the abbreviated install document: only the full
  // one carries per-version publish times (`time`) and `_npmUser`. The
  // resolver enforces `minimumReleaseAge` and `trustPolicy=no-downgrade`
  // from those, and refuses a seed that lacks publish times while a policy
  // applies, so an abbreviated primer would never answer a default install.
  const { res, body: full } = await fetchBodyWithRetry(url, { headers: { accept: 'application/json' } }, (res) =>
    res.json(),
  )
  if (!res.ok) {
    console.error(`  skipped: HTTP ${res.status}`)
    return null
  }
  const selected = selectVersions(full, keepVersions)
  const kept = new Set(selected)
  const omitted = Object.keys(full.versions ?? {}).filter((v) => !kept.has(v))
  const missingTime = selected.filter((v) => typeof full.time?.[v] !== 'string')
  if (missingTime.length) {
    // The resolver would refuse this seed under any release-age or trust
    // policy, so it would only add bytes.
    console.error(`  skipped: no publish time for ${missingTime.length} of ${selected.length} versions`)
    return null
  }
  const packument = {
    n: full.name ?? name,
    // Full documents keep the last modification under `time`; only the
    // abbreviated document has it at the top level.
    m: full.time?.modified ?? full.modified,
    d: trimDistTags(full['dist-tags'], selected),
    v: selected.map((v) => ({
      v,
      t: full.time?.[v],
      m: trimVersion(full.versions[v]),
    })),
    // Every other release, without metadata. The resolver picks over the
    // whole list and answers from the primer only when that pick is a
    // release it carries, so a range the carried releases match imperfectly
    // (`<17.0.6`, `3.0.1 - 3.6.4`, a lowest-version pick) still goes to the
    // registry.
    o: omitted.filter((v) => !isDeprecated(full.versions[v])),
    od: omitted.filter((v) => isDeprecated(full.versions[v])),
    tr: trustAnchors(full),
  }
  // No validators: a `304` for them would vouch for the full document while
  // the seed holds only its newest releases.
  return { p: packument }
}

// `trustPolicy=no-downgrade` rejects a pick when any release published
// before it carried stronger trust evidence. The seed keeps only the newest
// releases, so it records, for each evidence rank, the earliest release of
// the whole history that carried it: once over every release and once over
// stable releases only (a stable pick ignores prerelease history). The
// strongest rank whose anchor predates a pick is exactly the strongest
// evidence among all releases before it.
function trustAnchors(full) {
  const all = [null, null, null]
  const stable = [null, null, null]
  for (const [version, meta] of Object.entries(full.versions ?? {})) {
    const time = full.time?.[version]
    if (typeof time !== 'string') continue
    const rank = trustRank(meta)
    if (!rank) continue
    const anchor = { v: version, t: time }
    if (!all[rank - 1] || time < all[rank - 1].t) all[rank - 1] = anchor
    if (!isPrerelease(version) && (!stable[rank - 1] || time < stable[rank - 1].t)) stable[rank - 1] = anchor
  }
  if (all.every((anchor) => !anchor)) return undefined
  return { a: all, s: stable }
}

// Mirrors `classify` in crates/aube-resolver/src/trust.rs: staged publish
// (3) > trusted publisher with provenance (2) > provenance (1).
function trustRank(meta = {}) {
  if (isApprover(meta._npmUser?.approver)) return 3
  const provenance = hasProvenance(meta.dist?.attestations)
  if (provenance && hasTrustedPublisher(meta._npmUser)) return 2
  return provenance ? 1 : 0
}

// A version node-semver parses with a prerelease tag. Versions it cannot
// parse count as stable, as they do in the resolver's check.
function isPrerelease(version) {
  const match = /^[=v\s]*(\d+)\.(\d+)\.(\d+)(?:-([0-9A-Za-z.-]+))?(?:\+[0-9A-Za-z.-]+)?$/.exec(version)
  return Boolean(match?.[4])
}

// The newest `keepVersions` releases, plus the highest release of every
// major.minor line and every dist-tag target. The newest releases answer
// fresh ranges and exact pins to recent builds; the line maxima answer a
// range on an older line (`typescript@^5` behind daily 6.x/7.x builds,
// `tailwindcss@^3`, `eslint@^8`), whose pick is the highest release of the
// highest line it matches.
function selectVersions(packument, keepVersions) {
  const versions = Object.keys(packument.versions ?? {})
  const byTime = versions
    .filter((v) => packument.time?.[v])
    .sort((a, b) => packument.time[a].localeCompare(packument.time[b]))
  const ordered = byTime.length ? byTime : versions
  if (keepVersions === Infinity) return ordered
  const keep = new Set(ordered.slice(-keepVersions))
  for (const v of lineMaxima(packument)) keep.add(v)
  for (const v of Object.values(packument['dist-tags'] ?? {})) {
    if (typeof v === 'string' && packument.versions?.[v]) keep.add(v)
  }
  return ordered.filter((v) => keep.has(v))
}

// Per stable major.minor line: the highest release, and the highest one
// not deprecated (the resolver prefers a release that is not deprecated
// over a higher one that is).
function lineMaxima(packument) {
  const lines = new Map()
  for (const [v, meta] of Object.entries(packument.versions ?? {})) {
    const m = /^(\d+)\.(\d+)\.(\d+)(?:\+.*)?$/.exec(v)
    if (!m) continue
    const key = `${m[1]}.${m[2]}`
    const patch = Number(m[3])
    const line = lines.get(key) ?? {}
    if (!line.top || patch > line.top.patch) line.top = { v, patch }
    if (!isDeprecated(meta) && (!line.live || patch > line.live.patch)) line.live = { v, patch }
    lines.set(key, line)
  }
  return [...lines.values()].flatMap((line) => [line.top?.v, line.live?.v]).filter(Boolean)
}

function isDeprecated(v) {
  return typeof v?.deprecated === 'string' && v.deprecated !== ''
}

function trimDistTags(tags = {}, selected) {
  const out = {}
  for (const [tag, version] of Object.entries(tags)) {
    if (selected.includes(version)) out[tag] = version
  }
  return out
}

function trimVersion(v = {}) {
  return {
    d: stringMap(v.dependencies),
    p: stringMap(v.peerDependencies),
    pm: peerDepMetaMap(v.peerDependenciesMeta),
    o: stringMap(v.optionalDependencies),
    b: bundledDependencies(v.bundledDependencies ?? v.bundleDependencies),
    dt:
      typeof v.dist?.tarball === 'string'
        ? {
            // Omit the tarball URL when it matches the deterministic
            // `{registry}/{name}/-/{unscoped}-{version}.tgz` pattern.
            // The runtime synthesizes that form from name+version, so
            // dropping it shaves ~20% of primer bytes. A handful of
            // legacy publishes (e.g. handlebars@1.0.2-beta -> `1.0.2beta`
            // in the basename) diverge from the pattern and still need
            // the field.
            t: deterministicTarball(v.name, v.version) === v.dist.tarball ? undefined : v.dist.tarball,
            i: typeof v.dist.integrity === 'string' ? v.dist.integrity : undefined,
            // Hex SHA-1 the registry publishes as `dist.shasum`. Yarn Classic
            // lockfiles append it to `resolved` as a `#<sha1>` fragment.
            s:
              typeof v.dist.shasum === 'string' && /^[0-9a-f]{40}$/i.test(v.dist.shasum)
                ? v.dist.shasum.toLowerCase()
                : undefined,
            a: hasProvenance(v.dist.attestations),
          }
        : undefined,
    os: stringArray(v.os),
    cpu: stringArray(v.cpu),
    libc: stringArray(v.libc),
    e: stringMap(v.engines),
    l: typeof v.license === 'string' ? v.license : typeof v.license?.type === 'string' ? v.license.type : undefined,
    f: fundingUrl(v.funding),
    bin: binMap(v.name, v.bin),
    // Full documents omit `hasInstallScript`; derive it from `scripts` as the
    // registry decoder does (crates/aube-registry/src/lib.rs).
    h: typeof v.hasInstallScript === 'boolean' ? v.hasInstallScript : declaresInstallScript(v.scripts) || undefined,
    x: isDeprecated(v) ? v.deprecated : undefined,
    u: hasTrustedPublisher(v._npmUser),
    ap: isApprover(v._npmUser?.approver) || undefined,
  }
}

function stringArray(value) {
  if (typeof value === 'string') return [value]
  if (Array.isArray(value)) return value.filter((v) => typeof v === 'string')
  return undefined
}

function stringMap(value) {
  if (typeof value !== 'object' || !value || Array.isArray(value)) return undefined
  const out = Object.fromEntries(Object.entries(value).filter(([, v]) => typeof v === 'string'))
  return Object.keys(out).length ? out : undefined
}

function peerDepMetaMap(value) {
  if (typeof value !== 'object' || !value || Array.isArray(value)) return undefined
  const out = {}
  for (const [name, meta] of Object.entries(value)) {
    if (typeof meta === 'object' && meta && typeof meta.optional === 'boolean') {
      out[name] = { optional: meta.optional }
    }
  }
  return Object.keys(out).length ? out : undefined
}

function bundledDependencies(value) {
  if (value === true) return true
  if (Array.isArray(value)) return value.filter((v) => typeof v === 'string')
  return undefined
}

function binMap(name, bin) {
  if (typeof bin === 'string') return { [unscopedName(name)]: bin }
  if (typeof bin === 'object' && bin && !Array.isArray(bin)) return stringMap(bin)
  return undefined
}

function unscopedName(name = '') {
  return name.split('/').pop() || name
}

function deterministicTarball(name, version) {
  if (typeof name !== 'string' || typeof version !== 'string') return undefined
  return `https://registry.npmjs.org/${name}/-/${unscopedName(name)}-${version}.tgz`
}

function fundingUrl(funding) {
  if (typeof funding === 'string') return funding
  if (Array.isArray(funding)) return funding.map(fundingUrl).find(Boolean)
  if (typeof funding?.url === 'string') return funding.url
  return undefined
}

function hasTrustedPublisher(user) {
  return Boolean(
    user &&
      typeof user === 'object' &&
      user.trustedPublisher &&
      typeof user.trustedPublisher === 'object' &&
      typeof user.trustedPublisher.id === 'string' &&
      user.trustedPublisher.id,
  )
}

function declaresInstallScript(scripts) {
  if (typeof scripts !== 'object' || !scripts || Array.isArray(scripts)) return false
  return ['preinstall', 'install', 'postinstall'].some(
    (hook) => typeof scripts[hook] === 'string' && scripts[hook].trim() !== '',
  )
}

// Mirrors `is_approver` in crates/aube-resolver/src/trust.rs: a staged
// publish's `_npmUser.approver` is the strongest trust evidence.
function isApprover(value) {
  if (value === null || value === undefined) return false
  if (typeof value === 'string') return value.length > 0
  if (typeof value === 'boolean') return value
  if (typeof value === 'number') return value !== 0
  if (Array.isArray(value)) return value.some(isApprover)
  if (typeof value === 'object') return Object.values(value).some(isApprover)
  return false
}

// Mirrors `is_provenance` in crates/aube-resolver/src/trust.rs, which only
// requires a digit after the `v`.
function hasProvenance(attestations) {
  const predicate = attestations?.provenance?.predicateType
  return typeof predicate === 'string' && /^https:\/\/slsa\.dev\/provenance\/v\d/.test(predicate)
}

async function fetchPopularNames(url) {
  const { res, body } = await fetchBodyWithRetry(url, undefined, (res) => res.text())
  if (!res.ok) throw new Error(`${url}: HTTP ${res.status}`)
  return parseNames(body, url)
}

// Wrap fetch and body reads to retry transient failures: socket resets /
// TLS hangups from npmjs.com can happen after headers arrive, while
// res.json() is still reading the body. Also retry 5xx and 429. 4xx
// other than 429 are permanent - propagate.
async function fetchBodyWithRetry(url, init, readBody, attempts = 5) {
  let delay = 1000
  for (let i = 1; i <= attempts; i++) {
    try {
      const res = await fetch(url, init)
      if (res.ok) return { res, body: await readBody(res) }
      if (res.status >= 400 && res.status < 500 && res.status !== 429) return { res }
      if (i === attempts) return { res }
      console.error(`  retry ${i}/${attempts - 1}: HTTP ${res.status}`)
    } catch (err) {
      if (i === attempts) throw err
      console.error(`  retry ${i}/${attempts - 1}: ${err.cause?.code ?? err.code ?? err.message}`)
    }
    await new Promise((r) => setTimeout(r, delay))
    delay *= 2
  }
  throw new Error('unreachable')
}

function parseNames(text, source) {
  const trimmed = text.trim()
  if (trimmed.startsWith('[')) return JSON.parse(trimmed)
  const lines = trimmed
    .split(/\r?\n/)
    .map((line) => line.trim())
    .filter((line) => line && !line.startsWith('#'))
  if (lines.length && lines.every((line) => !/\s/.test(line))) return lines
  if (trimmed.includes('npmjs.com/package/')) return parseNpmRankHtml(trimmed)
  throw new Error(`could not parse package names from ${source}`)
}

function parseNpmRankHtml(html) {
  const names = []
  const seen = new Set()
  for (const match of html.matchAll(/https:\/\/www\.npmjs\.com\/package\/([^"'<>?#\s]+)/g)) {
    const name = decodeURIComponent(match[1])
    if (!seen.has(name)) {
      seen.add(name)
      names.push(name)
    }
  }
  if (!names.length) throw new Error('could not parse package names from npm-rank HTML')
  return names
}

function encodePackageName(name) {
  return name.startsWith('@') ? name.replace('/', '%2F') : encodeURIComponent(name)
}
