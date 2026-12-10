// What moved between the published benchmark results and a refreshed run.
//
// The refresh pull request is read by someone deciding whether new numbers
// may go on the site and into the README. They need to know first which aube
// rows moved, and whether a move is aube or the runner. A table of every
// tool's before and after answers neither without the reader doing the work.
//
// `summarize` leads with the rows that need a look, then reads each aube row
// in a word or two. The table of every tool follows, folded away.

export interface Stat {
  median: number | null
  stddev: number | null
}

export interface Row {
  key: string
  label: string
  values: Record<string, number | null | undefined>
  stats?: Record<string, Stat | null | undefined>
}

export interface Results {
  rows: Row[]
  managers?: string[]
  versions: Record<string, string | undefined>
  machine?: Record<string, unknown> | null
}

// A change in a median of this much or less is not reported as one. Measured on the
// refresh runner: across the nine refreshes from 2026-09-29 to 2026-12-04,
// the 140 cells of a competitor whose version had not changed moved by a
// median of 0.9% and at most 5.9%. Nothing about those tools changed, so that
// is how far the same code moves between two refreshes.
export const NOISE_PERCENT = 8

// The README and landing page quote these as "Nx faster", so a refresh that
// lowers one changes published copy.
const PUBLIC_RATIOS: Array<[label: string, key: string, tool: string]> = [
  ['warm installs vs Bun', 'gvs-warm', 'bun'],
  ['warm installs vs pnpm', 'gvs-warm', 'pnpm'],
  ['repeat test vs Bun', 'install-test', 'bun'],
  ['repeat test vs pnpm', 'install-test', 'pnpm'],
]

interface Sample {
  ms: number
  stddev: number
}

// `aube-nogvs` is the aube binary with the global virtual store off: a second
// row of aube's own, not a competitor.
function own(tool: string): boolean {
  return tool === 'aube' || tool.startsWith('aube-')
}

// The unrounded median and its spread where the results recorded them. The
// published `values` are whole milliseconds, which is 8% of a 12 ms cell.
function sample(row: Row | undefined, tool: string): Sample | null {
  if (!row) return null
  const stat = row.stats?.[tool]
  if (stat && typeof stat.median === 'number') {
    return { ms: stat.median * 1000, stddev: (stat.stddev ?? 0) * 1000 }
  }
  const value = row.values[tool]
  return typeof value === 'number' ? { ms: value, stddev: 0 } : null
}

function change(before: Sample, after: Sample): number {
  return after.ms / before.ms - 1
}

// Whether a median moved by more than the threshold, either way. Compared
// without dividing: 108 over 100, less one, is a hair more than 0.08, and a
// move of exactly the threshold would read as past it. The medians are
// recorded as fractions of a second, so the last few bits are not a move
// either.
function beyondNoise(before: Sample, after: Sample): boolean {
  return Math.abs(after.ms - before.ms) * 100 > before.ms * NOISE_PERCENT * (1 + 1e-9)
}

// Whether two medians are further apart than either one's run-to-run spread.
function clear(first: Sample, second: Sample): boolean {
  return Math.abs(first.ms - second.ms) > Math.max(first.stddev, second.stddev)
}

function duration(value: Sample): string {
  return value.ms < 100 ? `${value.ms.toFixed(1)} ms` : `${Math.round(value.ms)} ms`
}

function percent(value: number): string {
  const rounded = Math.round(value * 100)
  return rounded === 0 ? '0%' : `${rounded > 0 ? '+' : ''}${rounded}%`
}

function median(values: number[]): number {
  const sorted = [...values].sort((a, b) => a - b)
  const middle = Math.floor(sorted.length / 2)
  return sorted.length % 2 ? sorted[middle] : (sorted[middle - 1] + sorted[middle]) / 2
}

export type Read = 'not measured' | 'new' | 'within noise' | 'follows the control' | 'slower' | 'faster'

// What one aube row's movement amounts to. `drift` is how far the control
// moved between the same two runs, when there is one.
export function read(before: Sample | null, after: Sample, drift: number | null): Read {
  if (!before) return 'new'
  const delta = change(before, after)
  if (!beyondNoise(before, after) || !clear(before, after)) return 'within noise'
  if (drift != null && drift * delta > 0 && Math.abs(drift) >= Math.abs(delta)) return 'follows the control'
  return delta > 0 ? 'slower' : 'faster'
}

function ratio(row: Row | undefined, tool: string): string | null {
  const other = row?.values[tool]
  const aube = row?.values.aube
  if (other == null || aube == null) return null
  const speedup = other / aube
  return speedup < 2 ? `${speedup.toFixed(1)}x` : `${Math.round(speedup)}x`
}

// The table the pull request used to lead with: every tool, before and after.
function everyTool(before: Results, after: Results, tools: string[]): string[] {
  const beforeRows = new Map(before.rows.map((row) => [row.key, row]))
  // A tool the previous results did not measure (a newly added subject such as
  // aube-nogvs) is shown as new rather than as a change from n/a.
  const newTools = new Set(tools.filter((tool) => before.managers?.includes(tool) === false))
  const ms = (value: number | null | undefined) => (value == null ? 'n/a' : `${value}ms`)
  const pct = (from: number | null | undefined, to: number | null | undefined) =>
    from == null || to == null ? 'n/a' : percent(to / from - 1)

  const lines = [`| Benchmark | ${tools.join(' | ')} |`, `| --- | ${tools.map(() => '---:').join(' | ')} |`]
  for (const row of after.rows) {
    const oldRow = beforeRows.get(row.key)
    const cells = tools.map((tool) =>
      !oldRow || newTools.has(tool)
        ? `new ${ms(row.values[tool])}`
        : `${ms(oldRow.values[tool])} -> ${ms(row.values[tool])} (${pct(oldRow.values[tool], row.values[tool])})`,
    )
    lines.push(`| ${row.label} | ${cells.join(' | ')} |`)
  }
  return lines
}

export function summarize(before: Results, after: Results): string {
  const beforeRows = new Map(before.rows.map((row) => [row.key, row]))
  const tools = after.managers || ['aube', 'bun', 'pnpm']
  const measuredBefore = (tool: string) => before.managers?.includes(tool) !== false
  // A competitor is a control only while nothing about it changed: the same
  // version, on the same Node, measured in both runs. A version that was not
  // recorded is not known to be the same: the benchmark keeps a measurement
  // whose version command failed.
  const nodeKnown = Boolean(before.versions.node && after.versions.node)
  const sameNode = nodeKnown && before.versions.node === after.versions.node
  const competitors = tools.filter((tool) => !own(tool) && measuredBefore(tool))
  const unrecorded = competitors.filter((tool) => !before.versions[tool] || !after.versions[tool])
  const controls = competitors.filter(
    (tool) => sameNode && !unrecorded.includes(tool) && before.versions[tool] === after.versions[tool],
  )

  // Without a control a slowdown cannot be told from a slower runner, and the
  // reader should know that rather than infer it from a dash. Why there is
  // none is per row: a competitor that kept its version can still lack a
  // measurement for one benchmark, in either run.
  let noControl: string
  if (!nodeKnown) {
    noControl = 'the Node version was not recorded in both runs, and every tool runs on it'
  } else if (!sameNode) {
    noControl = `Node changed (${before.versions.node} to ${after.versions.node}), which every tool runs on`
  } else if (controls.length > 0) {
    noControl =
      `${controls.join(' and ')} kept ${controls.length > 1 ? 'their versions' : 'its version'} ` +
      'but had no measurement here in both runs'
  } else if (unrecorded.length > 0) {
    noControl =
      'no competitor is known to have kept its version between the two runs ' +
      `(${unrecorded.join(' and ')}: no version recorded in one of them)`
  } else {
    noControl = 'no competitor kept its version between the two runs'
  }

  const findings: string[] = []
  const table: string[] = []
  const reads: Read[] = []

  // Hardware only: the kernel is patched and the reported memory differs by a
  // few kilobytes from boot to boot on the same machine.
  const hardware = (results: Results) =>
    ['arch', 'cpu', 'cpus'].map((field) => String(results.machine?.[field] ?? '')).join(', ')
  if (before.machine && after.machine && hardware(before) !== hardware(after)) {
    findings.push(
      `The runner changed (${hardware(before)} to ${hardware(after)}), so every change below compares two machines.`,
    )
  }

  for (const row of after.rows) {
    const oldRow = beforeRows.get(row.key)

    const drifts: number[] = []
    for (const tool of controls) {
      const was = sample(oldRow, tool)
      const now = sample(row, tool)
      if (was && now) drifts.push(change(was, now))
    }
    const drift = drifts.length > 0 ? median(drifts) : null
    let control = '-'
    if (drift != null) {
      control = percent(drift)
      if (drifts.length > 1) control += ` (${percent(Math.min(...drifts))} to ${percent(Math.max(...drifts))})`
    }

    for (const tool of tools.filter(own)) {
      const now = sample(row, tool)
      const was = measuredBefore(tool) ? sample(oldRow, tool) : null
      if (!now) {
        // The benchmark lets one measurement fail without failing the run.
        // Dropping the row would let the summary say nothing stands out.
        reads.push('not measured')
        table.push(`| ${row.label} | ${tool} | ${was ? duration(was) : '-'} | - | - | ${control} | not measured |`)
        findings.push(
          `**${row.label}** (${tool}): this run has no measurement` +
            `${was ? `; the published one is ${duration(was)}` : ''}. The benchmark failed or was skipped for it.`,
        )
        continue
      }
      const verdict = read(was, now, drift)
      reads.push(verdict)
      table.push(
        `| ${row.label} | ${tool} | ${was ? duration(was) : '-'} | ${duration(now)} ` +
          `| ${was ? percent(change(was, now)) : '-'} | ${control} | ${verdict} |`,
      )
      if (verdict === 'slower' && was) {
        let finding =
          `**${row.label}** (${tool}): took ${duration(now)}, up from ${duration(was)} ` +
          `(${percent(change(was, now))}), further than either run's standard deviation.`
        finding +=
          drift != null
            ? ` Competitors whose versions did not change moved ${control}.`
            : ` There is no control for this row (${noControl}), so this cannot be told apart from a slower runner.`
        findings.push(finding)
      }
    }

    // A competitor that is ahead of aube now and was not on the published
    // page. One that already led is not news, and one inside either tool's
    // spread is a tie, then as now: a competitor that was nominally ahead
    // inside the spread had not established a lead.
    const aube = sample(row, 'aube')
    const aubeWas = measuredBefore('aube') ? sample(oldRow, 'aube') : null
    for (const tool of tools.filter((name) => !own(name))) {
      const now = sample(row, tool)
      if (!aube || !now || now.ms >= aube.ms || !clear(now, aube)) continue
      const was = measuredBefore(tool) ? sample(oldRow, tool) : null
      if (was && aubeWas && was.ms < aubeWas.ms && clear(was, aubeWas)) continue
      let since = 'The published numbers have no earlier figure for this pair.'
      if (was && aubeWas) {
        since = clear(was, aubeWas)
          ? `In the published numbers aube led (${duration(aubeWas)} against ${duration(was)}).`
          : `In the published numbers the two were level, inside their standard deviation (${duration(aubeWas)} against ${duration(was)}).`
      }
      findings.push(
        `**${row.label}**: ${tool} is ahead of aube (${duration(now)} against ${duration(aube)}), ` +
          `by more than either tool's standard deviation. ${since}`,
      )
    }
  }

  const ratios: string[] = []
  for (const [label, key, tool] of PUBLIC_RATIOS) {
    const was = ratio(beforeRows.get(key), tool)
    const now = ratio(
      after.rows.find((row) => row.key === key),
      tool,
    )
    if (!was || !now) continue
    ratios.push(`${label} ${was} -> ${now}`)
    if (Number.parseFloat(now) < Number.parseFloat(was)) {
      findings.push(`The published claim "${label}" drops from ${was} to ${now}.`)
    }
  }

  const others = Object.keys(after.versions)
    .filter((name) => !own(name) && before.versions[name] !== after.versions[name])
    .map((name) => `${name} ${before.versions[name] ?? '<unset>'} to ${after.versions[name]}`)
  for (const tool of unrecorded) {
    if (!after.versions[tool]) others.push(`${tool} has no recorded version`)
  }
  for (const field of ['os_version', 'kernel']) {
    const was = before.machine?.[field]
    const now = after.machine?.[field]
    if (was && now && was !== now) others.push(`${field === 'kernel' ? 'kernel' : 'OS'} ${was} to ${now}`)
  }
  const context =
    others.length > 0
      ? `Also different from the published run: ${others.join(', ')}.`
      : 'Same competitor versions, Node and kernel as the published run.'

  const counts = (['not measured', 'slower', 'faster', 'follows the control', 'within noise', 'new'] as Read[])
    .filter((verdict) => reads.includes(verdict))
    .map((verdict) => `${reads.filter((seen) => seen === verdict).length} ${verdict}`)
    .join(', ')

  const was = before.versions.aube
  const now = after.versions.aube
  const heading = was === now ? `### aube ${now}, measured again` : `### aube ${was ?? '<unset>'} to ${now}`

  const lines = [
    '### Needs a look',
    '',
    ...(findings.length > 0
      ? findings.map((finding) => `- ${finding}`)
      : [
          `Nothing stands out: no aube row slowed by more than ${NOISE_PERCENT}%, clear of its spread, ` +
            'without its control slowing as far; no competitor newly leads aube; and no published ratio dropped.',
        ]),
    '',
    heading,
    '',
    `${counts}. ${context}`,
    '',
    '| Benchmark | Tool | Published | Refreshed | Change | Control | Read |',
    '| :--- | :--- | ---: | ---: | ---: | :--- | :--- |',
    ...table,
    '',
  ]
  if (ratios.length > 0) lines.push(`Public ratios: ${ratios.join('; ')}.`, '')
  lines.push(
    '### How to read the table',
    '',
    '- **Published** is what the site and README show now and **Refreshed** is this run. Both are medians.',
    `- **Read** says faster or slower only when the median moved by more than ${NOISE_PERCENT}% and by more than ` +
      "either run's standard deviation. Across nine refreshes on this runner, competitors whose version had not " +
      'changed moved by a median of 0.9% and never more than 5.9%, so a smaller move is within noise.',
    '- **Control** is the median change, and the range, of the competitors in the same benchmark whose version ' +
      'did not change between the two runs. Nothing about them changed, so it shows how far the runner moved. ' +
      'An aube row that moved no further than its control follows the control. A dash means there is none: ' +
      'every competitor changed version or has none recorded, Node did, or the ones that did not lack a measurement for that ' +
      'benchmark in one of the runs, so a move there may be the runner.',
    '- **Not measured** means this run has no number for the row. One benchmark can fail without failing the run.',
    '- Each refresh is compared with the one before it, so a row that creeps by less than the threshold every ' +
      'time is never named. Check the history of `benchmarks/results.json` for that.',
    '',
    '<details>',
    '<summary>Every tool in every benchmark</summary>',
    '',
    ...everyTool(before, after, tools),
    '',
    '</details>',
  )
  return `${lines.join('\n')}\n`
}
