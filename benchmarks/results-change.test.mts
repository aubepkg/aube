import assert from 'node:assert/strict'
import { test } from 'node:test'

import { type Results, type Row, read, summarize } from './results-change.mts'

// One benchmark row from `tool: [median ms, stddev ms]`.
function row(key: string, cells: Record<string, [number, number]>): Row {
  const values: Row['values'] = {}
  const stats: NonNullable<Row['stats']> = {}
  for (const [tool, [ms, stddev]] of Object.entries(cells)) {
    values[tool] = Math.round(ms)
    stats[tool] = { median: ms / 1000, stddev: stddev / 1000 }
  }
  return { key, label: key, values, stats }
}

function results(rows: Row[], versions: Record<string, string> = {}, extra: Partial<Results> = {}): Results {
  const managers = [...new Set(rows.flatMap((entry) => Object.keys(entry.values)))]
  return {
    rows,
    managers,
    versions: { aube: '2.0.0', bun: '1.4.5', pnpm: '12.0.0', node: '24.14.0', ...versions },
    machine: { arch: 'x86_64', cpu: 'Test CPU', cpus: 8, kernel: '6.8.0-1', memory_bytes: 1 },
    ...extra,
  }
}

const sample = (ms: number, stddev = 0) => ({ ms, stddev })

test('a move under the threshold is noise however tight the samples', () => {
  assert.equal(read(sample(100), sample(107), null), 'within noise')
})

test('a move of exactly the threshold is noise, and one past it is named', () => {
  assert.equal(read(sample(100, 1), sample(108, 1), null), 'within noise')
  assert.equal(read(sample(100, 1), sample(92, 1), null), 'within noise')
  assert.equal(read(sample(100, 1), sample(109, 1), null), 'slower')
  assert.equal(read(sample(100, 1), sample(91, 1), null), 'faster')

  // The same through the seconds the results record.
  const before = results([row('cold', { aube: [100, 1], bun: [200, 2] })])
  const exact = summarize(before, results([row('cold', { aube: [108, 1], bun: [200, 2] })]))
  const past = summarize(before, results([row('cold', { aube: [109, 1], bun: [200, 2] })]))

  assert.match(exact, /\| cold \| aube \| 100 ms \| 108 ms \| \+8% \| 0% \| within noise \|/)
  assert.match(exact, /Nothing stands out/)
  assert.match(past, /\| cold \| aube \| 100 ms \| 109 ms \| \+9% \| 0% \| slower \|/)
})

test("a large move inside either run's standard deviation is noise", () => {
  assert.equal(read(sample(100, 5), sample(120, 25), null), 'within noise')
})

test('a large move clear of both spreads is named', () => {
  assert.equal(read(sample(100, 5), sample(120, 5), null), 'slower')
  assert.equal(read(sample(120, 5), sample(100, 5), null), 'faster')
})

test('a move the unchanged competitors also made follows the control', () => {
  assert.equal(read(sample(100, 5), sample(120, 5), 0.25), 'follows the control')
})

test('a control that moved less or the other way does not excuse the row', () => {
  assert.equal(read(sample(100, 5), sample(120, 5), 0.05), 'slower')
  assert.equal(read(sample(100, 5), sample(120, 5), -0.3), 'slower')
})

test('a row with nothing published is new', () => {
  assert.equal(read(null, sample(100), null), 'new')
})

test('leads with a slowdown and how far the unchanged competitors moved', () => {
  const before = results([row('cold', { aube: [1454, 70], bun: [1687, 20], pnpm: [17000, 200] })])
  const after = results(
    [row('cold', { aube: [1601, 80], bun: [1686, 20], pnpm: [17340, 200] })],
    { aube: '2.0.1' },
  )

  const summary = summarize(before, after)

  assert.ok(summary.startsWith('### Needs a look\n\n- **cold** (aube): took 1601 ms, up from 1454 ms (+10%)'))
  assert.match(summary, /Competitors whose versions did not change moved \+1% \(0% to \+2%\)\./)
  assert.match(summary, /### aube 2\.0\.0 to 2\.0\.1\n\n1 slower\. Same competitor versions/)
  assert.match(summary, /\| cold \| aube \| 1454 ms \| 1601 ms \| \+10% \| \+1% \(0% to \+2%\) \| slower \|/)
  assert.ok(summary.indexOf('### aube 2.0.0 to 2.0.1') < summary.indexOf('<details>'))
  assert.match(summary, /\| cold \| 1454ms -> 1601ms \(\+10%\) \| 1687ms -> 1686ms \(0%\) \|/)
})

test('a competitor whose version changed is not a control', () => {
  const before = results([row('warm', { aube: [100, 2], bun: [200, 2], pnpm: [400, 4] })])
  const after = results([row('warm', { aube: [120, 2], bun: [260, 2], pnpm: [404, 4] })], { bun: '1.4.6' })

  const summary = summarize(before, after)

  assert.match(summary, /\| warm \| aube \| 100 ms \| 120 ms \| \+20% \| \+1% \| slower \|/)
  assert.match(summary, /Also different from the published run: bun 1\.4\.5 to 1\.4\.6\./)
})

test('says so when nothing stands out', () => {
  const same = results([row('warm', { aube: [100, 2], bun: [200, 2] })])

  const summary = summarize(same, same)

  assert.match(summary, /Nothing stands out/)
  assert.match(summary, /### aube 2\.0\.0, measured again\n\n1 within noise\./)
})

test('reports a competitor that newly leads aube, but not a tie or an old lead', () => {
  const before = results([
    row('overtaken', { aube: [100, 3], bun: [110, 3] }),
    row('tied', { aube: [100, 10], bun: [110, 10] }),
    row('already-behind', { aube: [160, 3], bun: [147, 3] }),
  ])
  const after = results([
    row('overtaken', { aube: [100, 3], bun: [90, 3] }),
    row('tied', { aube: [100, 10], bun: [95, 10] }),
    row('already-behind', { aube: [160, 3], bun: [146, 3] }),
  ])

  const summary = summarize(before, after)
  const findings = summary.slice(0, summary.indexOf('### aube')).split('\n').filter((line) => line.startsWith('- '))

  assert.deepEqual(findings, [
    '- **overtaken**: bun is ahead of aube (90.0 ms against 100 ms), by more than either ' +
      "tool's standard deviation. In the published numbers aube led (100 ms against 110 ms).",
  ])
})

test('reports a published ratio that drops', () => {
  const before = results([row('gvs-warm', { aube: [100, 2], bun: [180, 2], pnpm: [400, 4] })])
  const after = results([row('gvs-warm', { aube: [100, 2], bun: [120, 2], pnpm: [440, 4] })], { bun: '1.4.6' })

  const summary = summarize(before, after)

  assert.match(summary, /- The published claim "warm installs vs Bun" drops from 1\.8x to 1\.2x\./)
  assert.doesNotMatch(summary, /claim "warm installs vs pnpm"/)
  assert.match(summary, /Public ratios: warm installs vs Bun 1\.8x -> 1\.2x; warm installs vs pnpm 4x -> 4x\./)
})

test('a tool or row the published results lack is new, not a change', () => {
  const before = results([row('warm', { aube: [100, 2], bun: [200, 2] })])
  const after = results([
    row('warm', { aube: [100, 2], 'aube-nogvs': [150, 2], bun: [200, 2] }),
    row('cold', { aube: [900, 9], 'aube-nogvs': [950, 9], bun: [1000, 9] }),
  ])

  const summary = summarize(before, after)

  assert.match(summary, /\| warm \| aube-nogvs \| - \| 150 ms \| - \| 0% \| new \|/)
  assert.match(summary, /\| cold \| aube \| - \| 900 ms \| - \| - \| new \|/)
  assert.match(summary, /\| cold \| new 900ms \| new 950ms \| new 1000ms \|/)
})

test('a different runner is reported before any row, a patched kernel only as context', () => {
  const before = results([row('warm', { aube: [100, 2], bun: [200, 2] })])
  const patched = results([row('warm', { aube: [100, 2], bun: [200, 2] })], {}, {
    machine: { arch: 'x86_64', cpu: 'Test CPU', cpus: 8, kernel: '6.8.0-2', memory_bytes: 2 },
  })
  const moved = results([row('warm', { aube: [100, 2], bun: [200, 2] })], {}, {
    machine: { arch: 'x86_64', cpu: 'Other CPU', cpus: 16, kernel: '6.8.0-1', memory_bytes: 1 },
  })

  assert.match(summarize(before, patched), /Nothing stands out/)
  assert.match(summarize(before, patched), /Also different from the published run: kernel 6\.8\.0-1 to 6\.8\.0-2\./)
  assert.match(
    summarize(before, moved),
    /- The runner changed \(x86_64, Test CPU, 8 to x86_64, Other CPU, 16\), so every change below compares two machines\./,
  )
})

test('results published before per-sample statistics still compare', () => {
  const before: Results = {
    rows: [{ key: 'warm', label: 'warm', values: { aube: 100, bun: 200 } }],
    managers: ['aube', 'bun'],
    versions: { aube: '1.0.0', bun: '1.4.5', pnpm: '12.0.0', node: '24.14.0' },
  }
  const after = results([row('warm', { aube: [130, 2], bun: [200, 2] })])

  assert.match(summarize(before, after), /\| warm \| aube \| 100 ms \| 130 ms \| \+30% \| 0% \| slower \|/)
})

test('an aube row this run did not measure is kept and named', () => {
  const before = results([row('warm', { aube: [100, 2], bun: [200, 2] }), row('cold', { aube: [900, 9], bun: [1000, 9] })])
  const after = results([row('warm', { aube: [100, 2], bun: [200, 2] }), row('cold', { bun: [1000, 9] })])
  after.rows[1].values.aube = null
  after.managers = ['aube', 'bun']

  const summary = summarize(before, after)

  assert.match(
    summary,
    /- \*\*cold\*\* \(aube\): this run has no measurement; the published one is 900 ms\. The benchmark failed or was skipped for it\./,
  )
  assert.match(summary, /\| cold \| aube \| 900 ms \| - \| - \| 0% \| not measured \|/)
  assert.match(summary, /\n1 not measured, 1 within noise\./)
  assert.doesNotMatch(summary, /Nothing stands out/)
})

test('a slowdown with no control says it cannot be told from the runner', () => {
  const before = results([row('warm', { aube: [100, 2], bun: [200, 2], pnpm: [400, 4] })])
  const rows = [row('warm', { aube: [120, 2], bun: [200, 2], pnpm: [400, 4] })]

  const versions = summarize(before, results(rows, { bun: '1.4.6', pnpm: '12.0.1' }))
  const node = summarize(before, results(rows, { node: '24.15.0' }))

  assert.match(versions, /\| warm \| aube \| 100 ms \| 120 ms \| \+20% \| - \| slower \|/)
  assert.match(
    versions,
    /up from 100 ms \(\+20%\), further than either run's standard deviation\. There is no control for this row \(no competitor kept its version between the two runs\), so this cannot be told apart from a slower runner\./,
  )
  assert.match(
    node,
    /There is no control for this row \(Node changed \(24\.14\.0 to 24\.15\.0\), which every tool runs on\), so this cannot/,
  )
})

test('a missing control measurement is not explained as a changed version', () => {
  const before = results([row('cold', { aube: [100, 2], bun: [200, 2], pnpm: [400, 4] })])
  // bun changed version; pnpm kept its own but failed to measure this row.
  const after = results([row('cold', { aube: [120, 2], bun: [200, 2] })], { bun: '1.4.6' })
  after.rows[0].values.pnpm = null
  after.managers = ['aube', 'bun', 'pnpm']

  const summary = summarize(before, after)

  assert.match(summary, /\| cold \| aube \| 100 ms \| 120 ms \| \+20% \| - \| slower \|/)
  assert.match(
    summary,
    /There is no control for this row \(pnpm kept its version but had no measurement here in both runs\), so this cannot/,
  )
  assert.doesNotMatch(summary, /no competitor kept its version/)
})

test('a competitor with no recorded version is not a control', () => {
  const before = results([row('warm', { aube: [100, 2], bun: [200, 2] })])
  const after = results([row('warm', { aube: [120, 2], bun: [260, 2] })])
  delete before.versions.bun
  delete after.versions.bun

  const summary = summarize(before, after)

  // bun slowed further, but nothing says it is the same bun.
  assert.match(summary, /\| warm \| aube \| 100 ms \| 120 ms \| \+20% \| - \| slower \|/)
  assert.match(
    summary,
    /There is no control for this row \(no competitor is known to have kept its version between the two runs \(bun: no version recorded in one of them\)\), so this cannot/,
  )
  assert.match(summary, /Also different from the published run: bun has no recorded version\./)
})

test('an unrecorded Node version leaves no control', () => {
  const before = results([row('warm', { aube: [100, 2], bun: [200, 2] })])
  const after = results([row('warm', { aube: [120, 2], bun: [260, 2] })])
  delete before.versions.node
  delete after.versions.node

  assert.match(
    summarize(before, after),
    /There is no control for this row \(the Node version was not recorded in both runs, and every tool runs on it\)/,
  )
})

test('a competitor that was level with aube and now clearly leads is reported', () => {
  const before = results([row('cold', { aube: [100, 10], bun: [99, 10] })])
  const after = results([row('cold', { aube: [100, 1], bun: [80, 1] })])

  const summary = summarize(before, after)

  assert.match(
    summary,
    /- \*\*cold\*\*: bun is ahead of aube \(80\.0 ms against 100 ms\), by more than either tool's standard deviation\. In the published numbers the two were level, inside their standard deviation \(100 ms against 99\.0 ms\)\./,
  )
})
