#!/usr/bin/env bats

# `aube add` checks newly resolved packages against OSV while they link
# and holds every visible write until the verdict. These tests answer
# OSV from a local stub (`AUBE_TEST_OSV_API`, read by debug builds only)
# that flags `is-number`, which `is-odd` pulls in, and delays the
# versioned answer. With the project's own virtual store, the stub holds
# that answer until the prewarm has placed an entry, so the refusal has
# something to take back.

setup() {
	load 'test_helper/common_setup'
	_common_setup
}

teardown() {
	if [ -n "${OSV_STUB_PID:-}" ]; then
		kill "$OSV_STUB_PID" 2>/dev/null || true
		wait "$OSV_STUB_PID" 2>/dev/null || true
	fi
	_common_teardown
}

_start_osv_stub() {
	cat >osv-stub.mjs <<-'NODE'
		import fs from 'node:fs';
		import http from 'node:http';
		const server = http.createServer((req, res) => {
		  let body = '';
		  req.on('data', (chunk) => { body += chunk; });
		  req.on('end', () => {
		    if (req.method === 'POST' && req.url === '/v1/querybatch') {
		      const { queries } = JSON.parse(body);
		      fs.appendFileSync('osv-queries.jsonl', JSON.stringify(queries) + '\n');
		      const versioned = queries.some((q) => q.version);
		      const results = queries.map((q) =>
		        q.version && q.package.name === 'is-number'
		          ? { vulns: [{ id: 'MAL-0000-0001', modified: '2026-01-01T00:00:00Z' }] }
		          : {}
		      );
		      const reply = () => {
		        res.setHeader('content-type', 'application/json');
		        res.end(JSON.stringify({ results }));
		      };
		      if (!versioned) return reply();
		      if (!process.env.OSV_STUB_WAIT_FOR_ENTRY) return setTimeout(reply, 400);
		      // Hold the refusal until the prewarm has placed an entry, and
		      // record that it did; give up after 10s so a missing entry fails
		      // the test instead of hanging it.
		      const deadline = Date.now() + 10000;
		      const poll = () => {
		        let names = [];
		        try { names = fs.readdirSync('node_modules/.aube'); } catch {}
		        if (names.some((n) => n.startsWith('is-odd@') || n.startsWith('is-number@'))) {
		          fs.writeFileSync('osv-saw-entry', '');
		          return reply();
		        }
		        if (Date.now() > deadline) return reply();
		        setTimeout(poll, 20);
		      };
		      poll();
		      return;
		    }
		    // No advisory detail, so the querybatch hit stands.
		    res.statusCode = 404;
		    res.end('{}');
		  });
		});
		server.listen(0, '127.0.0.1', () => {
		  fs.writeFileSync('osv-stub-port', String(server.address().port));
		});
	NODE
	node osv-stub.mjs &
	OSV_STUB_PID=$!
	for _ in $(seq 1 50); do
		[ -s osv-stub-port ] && break
		sleep 0.1
	done
	local port
	port=$(cat osv-stub-port)
	export AUBE_TEST_OSV_API="http://127.0.0.1:$port/v1"
	export AUBE_ADVISORY_CHECK=on
	# The OSV gates skip packages from registries other than npmjs; let them
	# treat the test Verdaccio as npmjs (debug builds only).
	export AUBE_TEST_PUBLIC_REGISTRY="$AUBE_TEST_REGISTRY"
}

_assert_refused_add_left_nothing() {
	assert_failure
	assert_output --partial "MAL-0000-0001"
	# The stub saw the versioned check of the new picks, so the refusal
	# came from the deferred verdict and not the name gate.
	run grep -F '"version"' osv-queries.jsonl
	assert_success
	# package.json already holds the new spec by then, as it did before the
	# check overlapped linking; the lockfile, links and store must not.
	assert_file_not_exists aube-lock.yaml
	assert_not_exists node_modules/is-odd
	# A dangling link fails -e too, so check for the link itself.
	[ ! -L node_modules/is-odd ]
	if [ -d node_modules/.aube ]; then
		run ls node_modules/.aube
		refute_output --partial "is-odd@"
		refute_output --partial "is-number@"
	fi
}

@test "aube add removes the project's virtual-store entries when the deferred OSV check refuses" {
	OSV_STUB_WAIT_FOR_ENTRY=1 _start_osv_stub
	echo '{"name":"osv-refusal","version":"1.0.0"}' >package.json

	run env AUBE_ENABLE_GLOBAL_VIRTUAL_STORE=false aube add is-odd@3.0.1
	_assert_refused_add_left_nothing
	# The refusal came after an entry was placed, so the rollback removed it.
	assert_file_exists osv-saw-entry
}

@test "aube add with the global virtual store links nothing when the deferred OSV check refuses" {
	_start_osv_stub
	echo '{"name":"osv-refusal","version":"1.0.0"}' >package.json

	run env AUBE_ENABLE_GLOBAL_VIRTUAL_STORE=true aube add is-odd@3.0.1
	_assert_refused_add_left_nothing
}
