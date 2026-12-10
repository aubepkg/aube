#!/usr/bin/env node
// Writes the part of the benchmark refresh pull request that says what moved.
// The comparison itself lives in results-change.mts, where it can be tested.
import { readFileSync } from 'node:fs'

import { type Results, summarize } from './results-change.mts'

const [beforePath, afterPath] = process.argv.slice(2)
if (!beforePath || !afterPath) {
  console.error('usage: summarize-results-change.mts <before-results.json> <after-results.json>')
  process.exit(1)
}

const before: Results = JSON.parse(readFileSync(beforePath, 'utf8'))
const after: Results = JSON.parse(readFileSync(afterPath, 'utf8'))

process.stdout.write(summarize(before, after))
