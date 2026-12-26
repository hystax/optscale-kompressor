# kompressor — build, test and release.
#
# `make` on its own lists what there is. Every target here is one someone
# actually runs; anything that needs a tool the machine may not have says so
# rather than failing with a compiler error from three layers down.

BIN          := kompressor
CARGO        ?= cargo
PREFIX       ?= /usr/local
DESTDIR      ?=
RELEASE_BIN  := target/release/$(BIN)
CORPUS       ?= fixtures/corpus.jsonl.gz
BASELINE     ?= fixtures/baseline.json
STATIC_TARGET?= x86_64-unknown-linux-musl
MACOS_ARCH   ?= universal2
DOCKER_IMAGE ?= kompressor
DOCKER_TAG   ?= $(shell sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)

.DEFAULT_GOAL := help
SHELL := /bin/bash

# ---------------------------------------------------------------- everyday ---

##@ Everyday

.PHONY: help
help: ## List the targets worth knowing
	@awk 'BEGIN {FS = ":.*##"; printf "\nkompressor\n"} \
		/^##@ / { printf "\n\033[1m%s\033[0m\n", substr($$0, 5) } \
		/^[a-zA-Z0-9_-]+:.*?##/ { printf "  \033[36m%-26s\033[0m %s\n", $$1, $$2 }' $(MAKEFILE_LIST)
	@echo

.PHONY: build
build: ## Debug build of the whole workspace
	$(CARGO) build --workspace

.PHONY: release
release: ## Optimised build of the binary
	$(CARGO) build --release -p kompressor-cli

.PHONY: test
test: ## Run every test
	$(CARGO) test --workspace

.PHONY: fmt
fmt: ## Format in place
	$(CARGO) fmt --all

.PHONY: lint
lint: sync-check size-check ## Formatting, clippy, the doc links and the org invariants, as CI runs them
	$(CARGO) fmt --all --check
	$(CARGO) clippy --workspace --all-targets -- -D warnings
	# Clippy does not see intra-doc links. A dangling one sat in the websocket
	# module header pointing at a function that no longer existed anywhere in
	# the workspace, and nothing caught it: in this codebase the comments carry
	# the reasoning and the measurements, so a link that no longer resolves is
	# a measurement about to be attached to the wrong thing.
	RUSTDOCFLAGS="-D warnings" $(CARGO) doc --workspace --no-deps --quiet

# The org invariants. Not one of them announces itself when it breaks: a crate
# missing `repository` publishes with no source link at all, and an action
# outside the org allowlist fails the whole CI run at startup — zero jobs, no
# logs, and no annotation naming the line that did it. Each has been noticed
# late at least once, including after a push. Hence a gate.
#
# Hung off `lint` so it runs first and costs a second, rather than behind a
# build. Pure grep: no toolchain, no network, works in a tarball without .git.
ORG_URL   := https://github.com/hystax/optscale-kompressor
ORG_HOLDER := Hystax
SYNC_SKIP := --exclude-dir=.git --exclude-dir=target --exclude-dir=runs --exclude=Cargo.lock
# Actions the org allowlist permits. Anything else startup-fails the run, so
# this list is the allowlist, not a style preference. Check before extending.
SYNC_ACTIONS := ^(actions/|github/codeql-action|dorny/paths-filter|actions-ecosystem/|pnpm/action-setup|the-pr-agent/pr-agent)

.PHONY: sync-check
sync-check: ## Org invariants: crates carry `repository`, CI uses only allowed actions, LICENSE holder
	@fail=0; \
	missing=$$(grep -L '^repository.workspace' crates/*/Cargo.toml 2>/dev/null || true); \
	if [ -n "$$missing" ]; then \
		fail=1; \
		echo "sync-check: crates not inheriting repository (these publish with no source link):"; \
		echo "$$missing" | sed 's/^/  /'; \
		echo "  fix: add 'repository.workspace = true' under license.workspace in each"; \
	fi; \
	bad=$$(grep -hoE 'uses: [^ ]+' .github/workflows/*.yml 2>/dev/null | sed 's/^uses: //' | sort -u | grep -vE '$(SYNC_ACTIONS)' || true); \
	if [ -n "$$bad" ]; then \
		fail=1; \
		echo "sync-check: workflow actions outside the org allowlist:"; \
		echo "$$bad" | sed 's/^/  /'; \
		echo "  these fail the run at startup: no jobs, no logs, nothing naming the cause."; \
		echo "  use a GitHub-owned action, or install the toolchain with plain rustup."; \
	fi; \
	if ! grep -qE '^Copyright \(c\) [0-9]{4} $(ORG_HOLDER)$$' LICENSE 2>/dev/null; then \
		fail=1; \
		echo "sync-check: LICENSE copyright holder is not $(ORG_HOLDER):"; \
		grep -n 'Copyright' LICENSE 2>/dev/null | sed 's/^/  /' || echo "  (no Copyright line at all)"; \
		echo "  an incoming branch can carry a different holder, and it has"; \
		echo "  silently shipped here before. Restore $(ORG_HOLDER)."; \
	fi; \
	if [ $$fail -ne 0 ]; then exit 1; fi; \
	echo "sync-check: ok"

# A ratchet: 800 lines of production code to a file, 1,200 of tests, 150 to a
# function. What is longer is recorded by name in scripts/dev/module-size.json
# with the reason, and may only get shorter.
.PHONY: size-check
size-check: ## No module or function past its size limit
	@python3 scripts/dev/module-size.py --check

.PHONY: check
check: lint test bench bench-selftest clients-test docs-check ## Everything CI gates on (no docker; see `check-full`)

.PHONY: clients-test
clients-test: ## The Python and TypeScript clients' tests, against in-process fakes
	cd clients/python && python3 -m unittest discover -s tests
	@# The TypeScript half needs tsc; without it the build is skipped and said so.
	@if command -v npx >/dev/null 2>&1 && [ -d clients/typescript/node_modules/typescript ]; then \
		cd clients/typescript && npm test; \
	else \
		echo "clients-test: TypeScript skipped (run \`npm install\` in clients/typescript)"; \
	fi

.PHONY: bench-selftest
bench-selftest: ## The benchmark and replay scripts' own checks. No provider, no spend
	python3 scripts/harbor/bench.py --self-test
	python3 scripts/harbor/ab.py --self-test
	# The scripts a run is read with. They decide whether a cache loss is
	# called ours and whether a replay can reach a provider, and until they ran
	# here a wrong answer from either was found by reading a report. The replay
	# suite drives a built binary where there is one, and skips that where not.
	python3 -m unittest discover -s scripts/harbor -p 'test_*.py'
	python3 -m unittest discover -s scripts/bench -p 'test_*.py'
	python3 -m unittest discover -s scripts/dev -p 'test_*.py'
	# The e2e runner's own gate: that a floor nothing was measured against, or
	# a corpus that is not there, fails the suite rather than annotating it.
	python3 -m unittest discover -s e2e/runner -t e2e -p 'test_*.py'

.PHONY: check-full
check-full: check e2e ## `check` plus the hermetic end-to-end suite. Needs docker

.PHONY: clean
clean: ## Remove build output
	$(CARGO) clean

# ------------------------------------------------------------- correctness ---

##@ Correctness

.PHONY: test-matrix
test-matrix: ## Tests with and without the tree-sitter grammars
	$(CARGO) test --workspace
	$(CARGO) test --workspace --no-default-features

# The query benchmarks (docs/FUNCTIONAL_REVIEW.md, Tier 2): generated
# fixtures only, never a real database. Each line is VM steps, peak RSS,
# p50/p95 and a digest of the answer. Run once without planner statistics
# and once after ANALYZE; the digests must match, because statistics may
# change a plan but never a result. Read the costs as trends, not gates.
BENCH_DB_OUT ?= target/bench-db
.PHONY: bench-db
bench-db: ## SQLite query benchmarks, with and without ANALYZE; gates on equal answers
	@mkdir -p "$(BENCH_DB_OUT)"
	@set -eo pipefail; for analyze in 0 1; do \
		out="$(BENCH_DB_OUT)/analyze-$$analyze"; \
		KOMPRESSOR_BENCH_ANALYZE=$$analyze $(CARGO) test --locked --release \
			-p kompressor-stats -p kompressor-store --lib query_bench::bench_ \
			-- --ignored --nocapture --test-threads=1 2>&1 \
			| tee "$$out.log" | grep -o 'BENCH .*' | tee "$$out.txt" \
			|| { cat "$$out.log" >&2; exit 1; }; \
		sed -nE 's/^BENCH (.*) vm_steps=.* digest=([[:xdigit:]]{16})$$/\1 \2/p' "$$out.txt" > "$$out.digests"; \
		test -s "$$out.digests" || { echo "bench-db: no result digests"; exit 1; }; \
	done
	@diff "$(BENCH_DB_OUT)/analyze-0.digests" "$(BENCH_DB_OUT)/analyze-1.digests"
	@echo "bench-db: answers equal with and without ANALYZE"

.PHONY: test-cache
test-cache: ## Claude cache-cost tests, the committed capture included, with their ledgers
	$(CARGO) test -p kompressor-proxy --test cachesavings -- --nocapture

.PHONY: test-cache-replay
test-cache-replay: ## Price a captured run through the proxy: make test-cache-replay BODIES=kompressor-bodies.jsonl
	@[ -n "$(BODIES)" ] || { echo "set BODIES to a run's kompressor-bodies.jsonl" >&2; exit 2; }
	KOMPRESSOR_REPLAY_BODIES="$(BODIES)" KOMPRESSOR_REPLAY_DETAIL=1 $(CARGO) test --release \
	  -p kompressor-proxy --test cachesavings a_captured_run -- --nocapture

.PHONY: replay-diff
# The comparison a refactor of the proxy is held to, on the committed capture:
#   git worktree add /tmp/base <ref>, build it, copy its binary aside, then
#   make replay-diff BODIES=fixtures/claude-capture.jsonl.gz BASE_BIN=<that binary>
replay-diff: release ## Byte-compare upstream traffic of two binaries on a capture: make replay-diff BODIES=… BASE_BIN=… [CONFIG=…]
	@[ -n "$(BODIES)" ] && [ -n "$(BASE_BIN)" ] || { echo "set BODIES (a kompressor-bodies.jsonl) and BASE_BIN (the binary to compare against)" >&2; exit 2; }
	python3 scripts/bench/replay-bodies.py --bin "$(BASE_BIN)" --capture "$(BODIES)" --out target/replay/base $(if $(CONFIG),--config "$(CONFIG)")
	python3 scripts/bench/replay-bodies.py --bin ./$(RELEASE_BIN) --capture "$(BODIES)" --out target/replay/head $(if $(CONFIG),--config "$(CONFIG)")
	python3 scripts/bench/replay-bodies.py --compare target/replay/base target/replay/head

.PHONY: bench
bench: release ## Replay the committed corpus and gate on the recorded baseline
	./$(RELEASE_BIN) bench replay --corpus $(CORPUS) --compare $(BASELINE) --check-determinism

.PHONY: bench-save
bench-save: release ## Re-record the baseline. Deliberate: it moves the gate
	@echo 'This overwrites $(BASELINE), which is what "make bench" measures against.'
	@read -p "Re-record it? [y/N] " a; [ "$$a" = y ] || { echo aborted; exit 1; }
	./$(RELEASE_BIN) bench replay --corpus $(CORPUS) --save $(BASELINE)

.PHONY: bench-corpus
bench-corpus: release ## Replay another corpus: make bench-corpus CORPUS=path.jsonl.gz
	./$(RELEASE_BIN) bench replay --corpus $(CORPUS) --check-determinism

.PHONY: smoke
smoke: release ## Start every surface, exercise it end to end, stop it
	./scripts/smoke.sh

.PHONY: e2e
e2e: ## Hermetic end-to-end suite: all modes, refs, the retrieve loop, efficiency
	docker compose -f e2e/compose.yaml up --build \
	  --abort-on-container-exit --exit-code-from runner
	docker compose -f e2e/compose.yaml down -v --remove-orphans

.PHONY: e2e-down
e2e-down: ## Tear the end-to-end stack down, including its volumes
	docker compose -f e2e/compose.yaml down -v --remove-orphans

.PHONY: golden
golden: ## Re-record the compression vectors. Deliberate: it moves the snapshot
	./scripts/export-golden.sh

# --------------------------------------------------------------------- docs ---

##@ Benchmark

harbor-gates: release ## Every benchmark gate, no provider spend (needs UPSTREAM + OPENAI_API_KEY)
	SKIP_HARBOR=1 scripts/harbor/suite.sh smoke

harbor-smoke: release ## One terminal-bench task through the proxy. Costs money
	scripts/harbor/suite.sh smoke

harbor-suite: release ## The ten-task comparison set. Costs real money
	scripts/harbor/suite.sh suite

harbor-watch: ## Live view of the newest benchmark run
	scripts/harbor/watch.py

harbor-lab: release ## Offline: one codex-shaped turn through the proxy, against a recording upstream
	scripts/harbor/lab/lab.sh openai

##@ Subscription sweeps (sweep, retrieval and bughunt spend plan quota)

SWEEP := scripts/kompressor-sweep

# claude.sh, opencode.sh and cursor.sh measure the repo's release build, so
# they depend on `release`. codex.sh builds and installs the binary itself (SKIP_BUILD=1 or
# KOMPRESSOR=... to opt out), so its targets have no prerequisite.
.PHONY: sweep-claude-all sweep-claude-sweep sweep-claude-retrieval sweep-claude-bughunt
sweep-claude-all: release ## Claude Code: fixtures, sweep, retrieval, bughunt, report. Costs quota
	$(SWEEP)/claude.sh all
sweep-claude-sweep: release ## Claude Code: one compression sweep session. Costs quota
	$(SWEEP)/claude.sh sweep
sweep-claude-retrieval: release ## Claude Code: can the model fetch back a planted token? Costs quota
	$(SWEEP)/claude.sh retrieval
sweep-claude-bughunt: release ## Claude Code: code compressor + retrieval, eight languages. Costs quota
	$(SWEEP)/claude.sh bughunt

.PHONY: sweep-codex-all sweep-codex-sweep sweep-codex-retrieval sweep-codex-bughunt
sweep-codex-all: ## Codex: reset, fixtures, sweep, retrieval, bughunt, report. Costs quota
	$(SWEEP)/codex.sh all
sweep-codex-sweep: ## Codex: one compression sweep session. Costs quota
	$(SWEEP)/codex.sh sweep
sweep-codex-retrieval: ## Codex: can the model fetch back a planted token? Costs quota
	$(SWEEP)/codex.sh retrieval
sweep-codex-bughunt: ## Codex: code compressor + retrieval, eight languages. Costs quota
	$(SWEEP)/codex.sh bughunt

.PHONY: sweep-opencode-all sweep-opencode-sweep sweep-opencode-retrieval sweep-opencode-bughunt
sweep-opencode-all: release ## opencode: fixtures, sweep, retrieval, bughunt, report. Costs money
	$(SWEEP)/opencode.sh all
sweep-opencode-sweep: release ## opencode: one compression sweep session. Costs money
	$(SWEEP)/opencode.sh sweep
sweep-opencode-retrieval: release ## opencode: can the model fetch back a planted token? Costs money
	$(SWEEP)/opencode.sh retrieval
sweep-opencode-bughunt: release ## opencode: code compressor + retrieval, eight languages. Costs money
	$(SWEEP)/opencode.sh bughunt

.PHONY: sweep-cursor-all sweep-cursor-sweep sweep-cursor-retrieval sweep-cursor-bughunt
sweep-cursor-all: release ## Cursor CLI (hooks, no proxy): fixtures, sweep, retrieval, bughunt, report. Costs quota
	$(SWEEP)/cursor.sh all
sweep-cursor-sweep: release ## Cursor CLI: one compression sweep session through the shell hook. Costs quota
	$(SWEEP)/cursor.sh sweep
sweep-cursor-retrieval: release ## Cursor CLI: can the model fetch back a planted token? Costs quota
	$(SWEEP)/cursor.sh retrieval
sweep-cursor-bughunt: release ## Cursor CLI: code compressor + retrieval, eight languages. Costs quota
	$(SWEEP)/cursor.sh bughunt

##@ Docs

.PHONY: docs-check
docs-check: release ## Check the docs against the code they describe
	./scripts/docs/check.py

.PHONY: diagrams
diagrams: ## Re-render the charts at a uniform scale (each .drawio.png already holds its diagram)
	./scripts/docs/export-diagrams.sh

# ------------------------------------------------------------------ release ---

##@ Release

# Not the default goal: `.DEFAULT_GOAL := help` above keeps a bare `make`
# printing the target list, which is what someone arriving at this repo wants.
# The name is still `all` because that is the one every release script guesses.
.PHONY: all
all: ## Every binary and package this machine can build, into target/dist
	./scripts/build/all.sh

.PHONY: install
install: release ## Install the binary under PREFIX (default /usr/local)
	install -Dm755 $(RELEASE_BIN) $(DESTDIR)$(PREFIX)/bin/$(BIN)
	@echo "installed $(DESTDIR)$(PREFIX)/bin/$(BIN)"

.PHONY: uninstall
uninstall: ## Remove an installed binary
	rm -f $(DESTDIR)$(PREFIX)/bin/$(BIN)

.PHONY: static
static: ## Static musl binary, for the scratch image and for copying about
	./scripts/build/static.sh $(STATIC_TARGET)

.PHONY: deb
deb: release ## Debian package (needs cargo-deb)
	@command -v cargo-deb >/dev/null || { echo "cargo-deb is not installed: cargo install cargo-deb"; exit 1; }
	$(CARGO) deb -p kompressor-cli --no-build
	@ls -1 target/debian/*.deb

.PHONY: deb-static
deb-static: static ## Debian package with no libc6 dependency (musl, needs cargo-deb)
	@command -v cargo-deb >/dev/null || { echo "cargo-deb is not installed: cargo install cargo-deb"; exit 1; }
	@mkdir -p target/static
	cp -f target/$(STATIC_TARGET)/release/$(BIN) target/static/$(BIN)
	@rm -rf target/debian-static
	$(CARGO) deb -p kompressor-cli --variant musl --target $(STATIC_TARGET) --no-build \
		-o target/debian-static
	@# cargo-deb names the file after the package and version, and both are
	@# deliberately the same as the glibc package's. That leaves the filename as
	@# the only thing that can say which libc is inside, so it has to say it:
	@# downloaded side by side the two are otherwise identical until someone
	@# reads Depends, and the one that matters is the one you cannot install.
	@f=$$(ls -1 target/debian-static/*.deb); \
		mv "$$f" "$${f%_*}-static_$${f##*_}"
	@ls -1 target/debian-static/*.deb
	@dpkg-deb -f target/debian-static/*.deb Package Version Depends

.PHONY: rpm
rpm: release ## RPM package (needs cargo-generate-rpm)
	@command -v cargo-generate-rpm >/dev/null || { echo "cargo-generate-rpm is not installed: cargo install cargo-generate-rpm"; exit 1; }
	$(CARGO) generate-rpm -p crates/kompressor-cli
	@ls -1 target/generate-rpm/*.rpm

.PHONY: rpm-static
rpm-static: static ## RPM with no glibc dependency (musl, needs cargo-generate-rpm)
	@command -v cargo-generate-rpm >/dev/null || { echo "cargo-generate-rpm is not installed: cargo install cargo-generate-rpm"; exit 1; }
	@mkdir -p target/static
	cp -f target/$(STATIC_TARGET)/release/$(BIN) target/static/$(BIN)
	@rm -rf target/generate-rpm-static && mkdir -p target/generate-rpm-static
	$(CARGO) generate-rpm -p crates/kompressor-cli --variant musl \
		--auto-req disabled -o target/generate-rpm-static
	@# Same reasoning as deb-static: name and version match the glibc package
	@# deliberately, so the filename is the only place the difference can show.
	@f=$$(ls -1 target/generate-rpm-static/*.rpm); \
		mv "$$f" "$$(echo "$$f" | sed 's/\.\([^.]*\.rpm\)$$/-static.\1/')"
	@ls -1 target/generate-rpm-static/*.rpm
	@rpm -qp --requires target/generate-rpm-static/*.rpm 2>/dev/null | grep -v '^rpmlib' || true

.PHONY: macos-pkg-docker
macos-pkg-docker: ## macOS .pkg built in a container, so the host needs only Docker
	docker build -f scripts/build/Dockerfile.macos -t kompressor-macos-builder .
	docker run --rm -u "$$(id -u):$$(id -g)" -e MACOS_ARCH=$(MACOS_ARCH) \
		-v "$(CURDIR):/src" kompressor-macos-builder

.PHONY: win-builder
win-builder:
	docker build -f scripts/build/Dockerfile.windows -t kompressor-windows-builder \
		--build-arg WITH_JSIGN=$(if $(WIN_SIGN_CMD),1,0) scripts/build

# Optional Authenticode signing, see scripts/build/windows-sign.sh. Passed by
# name only, so secrets never appear on a command line; unset ones are skipped.
WIN_SIGN_ENV := -e WIN_SIGN_CMD -e WIN_SIGN_PFX -e WIN_SIGN_PASSWORD -e WIN_SIGN_TSA

.PHONY: win
win: win-builder ## Windows x86_64 .exe built in a container (signed if WIN_SIGN_* is set)
	docker run --rm -u "$$(id -u):$$(id -g)" -v "$(CURDIR):/src" $(WIN_SIGN_ENV) \
		kompressor-windows-builder ./scripts/build/windows.sh exe

.PHONY: win-installer
win-installer: win-builder ## Windows installer (setup .exe), built in the same container
	docker run --rm -u "$$(id -u):$$(id -g)" -v "$(CURDIR):/src" $(WIN_SIGN_ENV) \
		kompressor-windows-builder ./scripts/build/windows.sh installer

.PHONY: freebsd-builder
freebsd-builder:
	docker build -f scripts/build/Dockerfile.freebsd -t kompressor-freebsd-builder scripts/build

.PHONY: freebsd
freebsd: freebsd-builder ## FreeBSD x86_64 binary built in a container
	docker run --rm -u "$$(id -u):$$(id -g)" -v "$(CURDIR):/src" \
		kompressor-freebsd-builder ./scripts/build/freebsd.sh bin

.PHONY: freebsd-pkg
freebsd-pkg: freebsd-builder ## FreeBSD .pkg (binary, rc.d service, config), built in the same container
	docker run --rm -u "$$(id -u):$$(id -g)" -v "$(CURDIR):/src" \
		kompressor-freebsd-builder ./scripts/build/freebsd.sh pkg

.PHONY: linux-arm64-builder
linux-arm64-builder:
	docker build -f scripts/build/Dockerfile.linux-arm64 -t kompressor-linux-arm64-builder scripts/build

# All four run scripts/build/linux-arm64.sh in the container. That script also
# runs directly on a host with zig and cargo-zigbuild, x86_64 or arm64.
LINUX_ARM64_RUN := docker run --rm -u "$$(id -u):$$(id -g)" -v "$(CURDIR):/src" \
	kompressor-linux-arm64-builder ./scripts/build/linux-arm64.sh

.PHONY: linux-arm64 linux-arm64-deb linux-arm64-rpm linux-arm64-all
linux-arm64: linux-arm64-builder ## Linux arm64 (aarch64, glibc >= 2.28) binary built in a container
	$(LINUX_ARM64_RUN) bin
linux-arm64-deb: linux-arm64-builder ## Linux arm64 .deb, built in the same container
	$(LINUX_ARM64_RUN) deb
linux-arm64-rpm: linux-arm64-builder ## Linux arm64 .rpm, built in the same container
	$(LINUX_ARM64_RUN) rpm
linux-arm64-all: linux-arm64-builder ## Linux arm64 binary, .deb and .rpm from one build, into target/linux-arm64
	$(LINUX_ARM64_RUN) all

.PHONY: docker
docker: ## Container image from the static binary
	./scripts/build/docker.sh $(DOCKER_IMAGE) $(DOCKER_TAG) $(STATIC_TARGET)

.PHONY: audit
audit: ## Licences and advisories (needs cargo-deny)
	@command -v cargo-deny >/dev/null || { echo "cargo-deny is not installed: cargo install cargo-deny"; exit 1; }
	$(CARGO) deny check
