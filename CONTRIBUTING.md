# Contributing

Read the [contributing guide](docs/contributing.md) for setup, tests,
documentation, and pull-request expectations. The same guide is available
[on the docs site](https://aube.sh/contributing).

```sh
mise install
mise run build
mise run test
mise run docs:dev
```

## mbx build cache

mise wraps `cargo` with [mbx](https://mr-boxington.jdx.dev), so compiled work is
shared across checkouts. `mise run` tasks and `mise exec -- cargo …` use the
wrapper; plain `cargo` does too once mise is [activated in your
shell](https://mise.jdx.dev/getting-started.html#activate-mise). Builds that set
`MBX_DISABLE=1` skip the cache. The CI `build` and `api-stability` jobs use mbx
through [`jdx/mr-boxington-action`](https://github.com/jdx/mr-boxington-action);
the CI test and Windows jobs and the docs, release, publishing, perf and
benchmark, FFI, and Node addon workflows still set `MBX_DISABLE=1`.
