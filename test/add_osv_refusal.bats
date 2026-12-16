#!/usr/bin/env bats

# `aube add` checks newly resolved packages against OSV while they link
# and holds every visible write until the verdict. Without a terminal to
# prompt on, its name gates (OSV and the reputation checks on the typed
# names) also run alongside the install, which holds the same writes for
# them. These tests answer OSV from a local stub (`AUBE_TEST_OSV_API`,
# read by debug builds only) that flags `is-number`, which `is-odd` pulls
# in, or the package named in `OSV_STUB_FLAG`, and delays the versioned
# answer. With the project's own virtual store, the stub holds that
# answer until the prewarm has placed an entry, so the refusal has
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
		      const flagged = process.env.OSV_STUB_FLAG || 'is-number';
		      const results = queries.map((q) =>
		        q.version && q.package.name === flagged
		          ? { vulns: [{ id: 'MAL-0000-0001', modified: '2026-01-01T00:00:00Z' }] }
		          : {}
		      );
		      const reply = () => {
		        res.setHeader('content-type', 'application/json');
		        res.end(JSON.stringify({ results }));
		      };
		      // Fail the first versioned query that names the flagged
		      // package, so a later check has to ask about it again.
		      if (process.env.OSV_STUB_FAIL_FIRST && !fs.existsSync('osv-failed-once')
		        && queries.some((q) => q.version && q.package.name === flagged)) {
		        fs.writeFileSync('osv-failed-once', '');
		        res.statusCode = 500;
		        return res.end('{}');
		      }
		      if (!versioned) return reply();
		      if (!process.env.OSV_STUB_WAIT_FOR_ENTRY) return setTimeout(reply, Number(process.env.OSV_STUB_DELAY_MS || 400));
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

# Records the project's package.json, lockfile and node_modules (every
# path, link target and file's contents) to compare after a refused add.
# Portable `find` only, so it lists the same on macOS.
_snapshot_project() {
	local listing path
	{
		cat package.json
		if [ -e aube-lock.yaml ]; then cat aube-lock.yaml; fi
		if [ -e node_modules ]; then
			listing=$(
				set -o pipefail
				find node_modules | LC_ALL=C sort
			) || return 1
			while IFS= read -r path; do
				if [ -L "$path" ]; then
					echo "$path -> $(readlink "$path")"
				elif [ -d "$path" ]; then
					echo "$path/"
				else
					echo "$path $(cksum <"$path")"
				fi
			done <<<"$listing"
		fi
	} >"$1"
}

_install_project_with_a_dependency() {
	echo '{"name":"osv-refusal","version":"1.0.0","dependencies":{"is-positive":"3.1.0"}}' >package.json
	run env AUBE_ADVISORY_CHECK=off AUBE_ENABLE_GLOBAL_VIRTUAL_STORE="$1" aube install
	assert_success
	_snapshot_project project-before.snapshot
}

@test "aube add leaves the project byte-identical when the name gate refuses after the install started" {
	_install_project_with_a_dependency false
	OSV_STUB_FLAG=is-odd OSV_STUB_WAIT_FOR_ENTRY=1 _start_osv_stub

	run env AUBE_ENABLE_GLOBAL_VIRTUAL_STORE=false aube add is-odd@3.0.1
	assert_failure
	assert_output --partial "refusing to add malicious package(s)"
	assert_output --partial "MAL-0000-0001"
	# The stub answered only once the install had placed an entry, so the
	# gate ran alongside the install and the refusal had something to undo.
	assert_file_exists osv-saw-entry
	_snapshot_project project-after.snapshot
	run diff project-before.snapshot project-after.snapshot
	assert_success
}

@test "aube add with the global virtual store leaves the project byte-identical when the name gate refuses" {
	_install_project_with_a_dependency true
	OSV_STUB_FLAG=is-odd _start_osv_stub

	run env AUBE_ENABLE_GLOBAL_VIRTUAL_STORE=true aube add is-odd@3.0.1
	assert_failure
	assert_output --partial "refusing to add malicious package(s)"
	_snapshot_project project-after.snapshot
	run diff project-before.snapshot project-after.snapshot
	assert_success
}

@test "aube add asks OSV about the typed package once when the name gate runs alongside the install" {
	OSV_STUB_FLAG=none _start_osv_stub
	echo '{"name":"osv-refusal","version":"1.0.0"}' >package.json

	run aube add is-odd@3.0.1
	assert_success
	assert_link_exists node_modules/is-odd
	# The name gate asks about is-odd@3.0.1; the install's check of the
	# new picks leaves it to the gate and asks only about is-number.
	run grep -c '"is-odd"' osv-queries.jsonl
	assert_output 1
	run grep -c '"is-number"' osv-queries.jsonl
	assert_output 1
}

@test "aube add still checks the typed package when the name gate's OSV request fails" {
	_install_project_with_a_dependency false
	OSV_STUB_FLAG=is-odd OSV_STUB_FAIL_FIRST=1 _start_osv_stub

	run env AUBE_ENABLE_GLOBAL_VIRTUAL_STORE=false aube add is-odd@3.0.1
	assert_failure
	# The gate's failed request lets the add go on under `advisoryCheck =
	# on`; the install's check then asks about is-odd itself and refuses.
	assert_file_exists osv-failed-once
	assert_output --partial "MAL-0000-0001"
	run grep -c '"is-odd"' osv-queries.jsonl
	assert_output 2
}

@test "aube add runs no pnpm:devPreinstall hook before the name gate clears" {
	echo '{"name":"osv-refusal","version":"1.0.0","scripts":{"pnpm:devPreinstall":"touch preinstall-ran"}}' >package.json
	cp package.json package.json.before
	OSV_STUB_FLAG=is-odd _start_osv_stub

	run aube add is-odd@3.0.1
	assert_failure
	assert_output --partial "refusing to add malicious package(s)"
	assert_file_not_exists preinstall-ran
	run cmp package.json package.json.before
	assert_success
}

@test "aube add runs no git dep prepare script before the name gate clears" {
	local work="$TEST_TEMP_DIR/gitprep-work"
	mkdir -p "$work"
	(
		cd "$work" || exit 1
		git init -q
		git config user.email t@t
		git config user.name t
		git config commit.gpgsign false
		cat >package.json <<-EOF
			{"name":"gitprep","version":"1.0.0","scripts":{"prepare":"touch $TEST_TEMP_DIR/prepare-ran"}}
		EOF
		git add -A
		git commit -q -m init
	)
	git init -q --bare "$TEST_TEMP_DIR/gitprep.git"
	(cd "$work" && git push -q "$TEST_TEMP_DIR/gitprep.git" HEAD:refs/heads/main)
	echo '{"name":"osv-refusal","version":"1.0.0"}' >package.json
	# Slow enough that the clone and its `prepare` would finish first.
	OSV_STUB_FLAG=is-odd OSV_STUB_DELAY_MS=3000 _start_osv_stub

	run aube add is-odd@3.0.1 "git+file://$TEST_TEMP_DIR/gitprep.git"
	assert_failure
	assert_output --partial "refusing to add malicious package(s)"
	assert_file_not_exists "$TEST_TEMP_DIR/prepare-ran"
}

@test "aube add merges no branch lockfiles before the name gate clears" {
	git init -q
	git config user.email t@t
	git config user.name t
	git checkout -q -b main
	_install_project_with_a_dependency false
	cp aube-lock.yaml 'aube-lock.feature!a.yaml'
	printf 'mergeGitBranchLockfilesBranchPattern:\n  - main\n' >pnpm-workspace.yaml
	OSV_STUB_FLAG=is-odd _start_osv_stub

	run env AUBE_ENABLE_GLOBAL_VIRTUAL_STORE=false aube add is-odd@3.0.1
	assert_failure
	assert_output --partial "refusing to add malicious package(s)"
	assert_file_exists 'aube-lock.feature!a.yaml'
	_snapshot_project project-after.snapshot
	run diff project-before.snapshot project-after.snapshot
	assert_success
}

@test "aube add leaves no node_modules behind in a fresh project when the name gate refuses" {
	echo '{"name":"osv-refusal","version":"1.0.0"}' >package.json
	_snapshot_project project-before.snapshot
	OSV_STUB_FLAG=is-odd OSV_STUB_WAIT_FOR_ENTRY=1 _start_osv_stub

	run env AUBE_ENABLE_GLOBAL_VIRTUAL_STORE=false aube add is-odd@3.0.1
	assert_failure
	assert_output --partial "refusing to add malicious package(s)"
	# The install had placed an entry before the refusal.
	assert_file_exists osv-saw-entry
	assert_not_exists node_modules
	_snapshot_project project-after.snapshot
	run diff project-before.snapshot project-after.snapshot
	assert_success
}

@test "aube add puts the project back when stopped before the name gate clears" {
	echo '{"name":"osv-refusal","version":"1.0.0"}' >package.json
	_snapshot_project project-before.snapshot
	OSV_STUB_FLAG=none OSV_STUB_DELAY_MS=10000 _start_osv_stub

	AUBE_ENABLE_GLOBAL_VIRTUAL_STORE=false aube add is-odd@3.0.1 >add.log 2>&1 &
	local pid=$! status=0
	# Wait until the install has placed a virtual-store entry, so the
	# stop has more than package.json to take back.
	for _ in $(seq 1 200); do
		compgen -G 'node_modules/.aube/is-*' >/dev/null && break
		sleep 0.05
	done
	run compgen -G 'node_modules/.aube/is-*'
	assert_success
	kill -TERM "$pid"
	wait "$pid" || status=$?
	# Killed by SIGTERM, as without the restore.
	if [ "$status" -ne 143 ]; then
		echo "exit status $status" >&2
		cat add.log >&2
		false
	fi
	_snapshot_project project-after.snapshot
	run diff project-before.snapshot project-after.snapshot
	assert_success
}

_refused_add_runs_no_exec_generator() {
	cat >gen.mjs <<EOF
fs.writeFileSync('$PWD/exec-ran', '');
fs.writeFileSync(path.join(execEnv.buildDir, 'package.json'), JSON.stringify({ name: 'gen', version: '1.0.0' }));
EOF
	cp package.json package.json.before
	OSV_STUB_FLAG=is-odd OSV_STUB_DELAY_MS=3000 _start_osv_stub

	run aube add is-odd@3.0.1
	assert_failure
	assert_output --partial "refusing to add malicious package(s)"
	assert_file_not_exists exec-ran
	run cmp package.json package.json.before
	assert_success
}

@test "aube add runs no exec: generator before the name gate clears" {
	echo '{"name":"osv-refusal","version":"1.0.0","dependencies":{"gen":"exec:./gen.mjs"}}' >package.json
	_refused_add_runs_no_exec_generator
}

@test "aube add runs no exec: generator reached through a catalog before the name gate clears" {
	echo '{"name":"osv-refusal","version":"1.0.0","dependencies":{"gen":"catalog:"}}' >package.json
	printf 'catalog:\n  gen: exec:./gen.mjs\n' >pnpm-workspace.yaml
	_refused_add_runs_no_exec_generator
}

@test "aube add keeps node_modules when the name gate refuses an add that switches the global virtual store" {
	_install_project_with_a_dependency false
	OSV_STUB_FLAG=is-odd _start_osv_stub

	run env AUBE_ENABLE_GLOBAL_VIRTUAL_STORE=true aube add is-odd@3.0.1
	assert_failure
	assert_output --partial "refusing to add malicious package(s)"
	_snapshot_project project-after.snapshot
	run diff project-before.snapshot project-after.snapshot
	assert_success
}
