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
const versionsArg = args.get('versions') ?? '100'
const versions = versionsArg === 'all' ? Infinity : Number(versionsArg)
const out = resolve(args.get('out') ?? `crates/aube-resolver/data/primer-top${top}.json`)
const namesFile = args.get('names')
const namesUrl = args.get('names-url') ?? 'https://raw.githubusercontent.com/jdx/aube-primer-packages/main/data/packages.json'
const concurrency = Number(args.get('concurrency') ?? 16)
const popularNamesOut = args.get('popular-names-out')
const popularNamesUrl =
  args.get('popular-names-url') ??
  'https://raw.githubusercontent.com/jdx/aube-primer-packages/main/data/popular.json'

if (!Number.isInteger(top) || top < 1) throw new Error('--top must be a positive integer')
if (!Number.isInteger(concurrency) || concurrency < 1) throw new Error('--concurrency must be a positive integer')
if (versions !== Infinity && (!Number.isInteger(versions) || versions < 1)) {
  throw new Error('--versions must be a positive integer or "all"')
}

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

// Each package costs two registry round trips, one of them for a full
// document that can run to tens of megabytes, so fetch several at once.
const selectedNames = names.slice(0, top)
const seeds = new Array(selectedNames.length)
let next = 0
let done = 0
await Promise.all(
  Array.from({ length: Math.min(concurrency, selectedNames.length) }, async () => {
    while (next < selectedNames.length) {
      const index = next++
      const name = selectedNames[index]
      seeds[index] = await packumentSeed(name, versions)
      console.error(
        `[${++done}/${selectedNames.length}] ${name} (${versions === Infinity ? 'all versions' : `latest ${versions}`})`,
      )
    }
  }),
)
const primer = {}
let untimed = 0
for (const [index, seed] of seeds.entries()) {
  if (!seed) continue
  primer[selectedNames[index]] = seed
  if (seed.p.v.some((v) => v.t === undefined)) untimed++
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
if (untimed) console.error(`${untimed} packages lack a publish time for some kept release`)

async function packumentSeed(name, keepVersions) {
  const url = `https://registry.npmjs.org/${encodePackageName(name)}`
  const { res, body: abbreviated } = await fetchBodyWithRetry(
    url,
    {
      headers: { accept: 'application/vnd.npm.install-v1+json; q=1.0, application/json; q=0.8, */*' },
    },
    (res) => res.json(),
  )
  if (!res.ok) {
    console.error(`  ${name} skipped: HTTP ${res.status}`)
    return null
  }
  const selected = selectVersions(abbreviated, keepVersions)
  const { time, users } = await fullDocumentFacts(url, name)
  const packument = {
    n: abbreviated.name ?? name,
    m: abbreviated.modified,
    d: trimDistTags(abbreviated['dist-tags'], selected),
    v: selected.map((v) => ({
      v,
      t: time[v],
      m: trimVersion(abbreviated.versions[v], users[v]),
    })),
  }
  // The validators stay the abbreviated response's: the full document has
  // its own etag, and a 304 for it would pass the capped primer off as a
  // complete full packument.
  return {
    e: res.headers.get('etag'),
    lm: res.headers.get('last-modified'),
    p: packument,
  }
}

// Abbreviated packuments carry no `time` map and no `_npmUser`; the full
// document has both.
//
// Without publish times the resolver can answer a `minimumReleaseAge` cutoff
// from the primer only when the whole package last changed before it. It
// compares times as strings against `YYYY-MM-DDTHH:MM:SS.sssZ` cutoffs, so UTC
// times are rewritten to that form (a few old publishes lack the
// milliseconds) and anything else is dropped; a release without a time stays
// untimed, which the resolver treats as unknown.
//
// Once releases have times, the `trustPolicy=no-downgrade` check ranks the
// publishing evidence of the releases the primer carries, so each one needs
// the evidence the registry would show: a release that lost its staged-publish
// approval or trusted-publisher record would look like a downgrade.
async function fullDocumentFacts(url, name) {
  // The primer stays usable without these facts, so a document that still
  // fails after the retries leaves the package untimed instead of failing the
  // whole run.
  let fetched
  try {
    fetched = await fetchBodyWithRetry(url, { headers: { accept: 'application/json' } }, (res) => res.json())
  } catch (err) {
    console.error(`  ${name}: no publish times: ${err.cause?.code ?? err.code ?? err.message}`)
    return { time: {}, users: {} }
  }
  const { res, body } = fetched
  if (!res.ok) {
    console.error(`  ${name}: no publish times: HTTP ${res.status}`)
    return { time: {}, users: {} }
  }
  const users = {}
  for (const [version, meta] of Object.entries(body.versions ?? {})) users[version] = meta?._npmUser
  const time = {}
  for (const [version, published] of Object.entries(body.time ?? {})) {
    if (typeof published === 'string' && /^\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d(\.\d+)?Z$/.test(published)) {
      const instant = new Date(published)
      if (!Number.isNaN(instant.getTime())) time[version] = instant.toISOString()
    }
  }
  return { time, users }
}

function selectVersions(packument, keepVersions) {
  const versions = Object.keys(packument.versions ?? {})
  const byTime = versions
    .filter((v) => packument.time?.[v])
    .sort((a, b) => packument.time[a].localeCompare(packument.time[b]))
  const ordered = byTime.length ? byTime : versions
  if (keepVersions === Infinity) return ordered
  return ordered.slice(-keepVersions)
}

function trimDistTags(tags = {}, selected) {
  const out = {}
  for (const [tag, version] of Object.entries(tags)) {
    if (selected.includes(version)) out[tag] = version
  }
  return out
}

function trimVersion(v = {}, npmUser) {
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
    h: v.hasInstallScript,
    x: typeof v.deprecated === 'string' && v.deprecated ? v.deprecated : undefined,
    u: hasTrustedPublisher(npmUser),
    ap: isApprover(npmUser?.approver) || undefined,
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

// Same test as `is_approver` in crates/aube-resolver/src/trust.rs.
function isApprover(value) {
  if (typeof value === 'string') return value.length > 0
  if (Array.isArray(value)) return value.some(isApprover)
  if (typeof value === 'object' && value) return Object.values(value).some(isApprover)
  if (typeof value === 'boolean') return value
  if (typeof value === 'number') return value !== 0 && !Number.isNaN(value)
  return false
}

// Same test as `is_provenance` in crates/aube-resolver/src/trust.rs.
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
      console.error(`  ${url}: retry ${i}/${attempts - 1}: HTTP ${res.status}`)
    } catch (err) {
      if (i === attempts) throw err
      console.error(`  ${url}: retry ${i}/${attempts - 1}: ${err.cause?.code ?? err.code ?? err.message}`)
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
