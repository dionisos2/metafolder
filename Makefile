# metafolder — build & install
#
# A task runner over the project's cargo/npm/script commands. `make help` lists
# every target. Release binaries land in $(BINDIR); the git-backed user config
# at ~/.config/metafolder/ is installed by metafolder-sync-config.
#
# Common flows:
#   make check-deps          # verify build/runtime deps, list what is missing
#   make dev                 # the complete development build (debug) + user config
#   make build               # build everything (release)
#   make install             # build + install binaries + install user config
#   make install-headless    # daemon + CLI only (no GUI toolkit; node renders the docs)
#   make run-daemon / run-gui
#   make uninstall
#
# Override the install prefix:  make install PREFIX=/usr/local
#
# On Windows (Git Bash, doc "Installing on Windows") the programs go under
# %LOCALAPPDATA%\Programs\metafolder, the daemon starts with the session by a
# logon task, and the folder goes on the user's PATH: scripts/dev/windows-install.sh.

# Windows sets OS=Windows_NT in every environment.
ifeq ($(OS),Windows_NT)
WINDOWS := yes
EXE     := .exe
# Expanded once (`?=` would run cygpath at every use).
ifeq ($(origin PREFIX),undefined)
PREFIX  := $(shell cygpath -u '$(LOCALAPPDATA)')/Programs/metafolder
endif
else
WINDOWS :=
EXE     :=
PREFIX  ?= $(HOME)/.local
endif
BINDIR  ?= $(PREFIX)/bin

CARGO   ?= cargo
NPM     ?= npm
FRONTEND := crates/gui/frontend
TARGET  := target/release

# Binaries copied by `install` (name in target/release).
BINS_HEADLESS := metafolder-daemon mf
BINS_GUI      := metafolder-gui

# On Windows, also the launcher the logon task starts (no console window), and
# the task stopped while the programs are replaced: Windows refuses to replace
# a running program's file.
ifeq ($(WINDOWS),yes)
BINS_HEADLESS += metafolder-daemon-background
BEFORE_COPY   := scripts/dev/windows-install.sh stop '$(BINDIR)'
AFTER_COPY    := scripts/dev/windows-install.sh register '$(BINDIR)'
BEFORE_REMOVE := scripts/dev/windows-install.sh unregister '$(BINDIR)'
INSTALLED     := Installed: the daemon runs with your session.
else
BEFORE_COPY   := :
AFTER_COPY    := :
BEFORE_REMOVE := :
INSTALLED     := Installed. Ensure $(BINDIR) is on your PATH.
endif

# metafolder-watchd, the privileged fanotify broker (doc "The fanotify broker"),
# is a system service, installed apart by `install-watchd`: root-owned, where
# its unit runs it from — never under $(HOME), where a binary your user can
# rewrite would run with CAP_SYS_ADMIN.
WATCHD_BIN  := /usr/local/bin/metafolder-watchd
WATCHD_UNIT := /etc/systemd/system/metafolder-watchd.service
WATCHD_USER := /etc/sysusers.d/metafolder-watchd.conf

.DEFAULT_GOAL := help

# ── help ─────────────────────────────────────────────────────────────────────
.PHONY: help
help:
	@echo 'metafolder — make targets:'
	@echo ''
	@echo '  check-deps         verify build & runtime dependencies'
	@echo '  dev                complete debug build: frontend, workspace, test binaries,'
	@echo '                     prune of target/, docs, then the user config applied'
	@echo '  build              build everything, release (daemon, cli, gui, config)'
	@echo '  build-headless     build daemon + cli only (no GUI toolkit / frontend)'
	@echo '  frontend           (re)build the GUI frontend bundle'
	@echo '  docs               render the documentation wiki (docs/wiki/dist/)'
	@echo '  apply-docs         docs, then sync-config: the help panel shows them'
	@echo '                     (applies every shipped default to the user config)'
	@echo ''
	@echo '  install            build + install binaries into $(BINDIR) + user config'
	@echo '  install-headless   daemon + cli + user config'
	@echo '  install-config     install/update ~/.config/metafolder/ (sync-config)'
	@echo '  uninstall          remove installed binaries from $(BINDIR)'
	@echo '  release            dist/metafolder-<version>-<target>.tar.gz: every program,'
	@echo '                     the defaults and install.sh, for a machine without a checkout'
	@echo ''
	@echo '  install-watchd     the fanotify broker as a system service (sudo):'
	@echo '                     binary, system user, unit, (re)started; rerun to update'
	@echo '  uninstall-watchd   stop and remove it (the daemon falls back to inotify)'
	@echo ''
	@echo '  run-daemon         run the daemon from the build tree'
	@echo '  run-gui            build frontend + run the GUI from the build tree'
	@echo '  test / check       run the suite (+ a global total)  /  all static checks'
	@echo '  clean              cargo clean'
	@echo ''
	@echo '  PREFIX=$(PREFIX)  BINDIR=$(BINDIR)'

# ── dependency check ─────────────────────────────────────────────────────────
.PHONY: check-deps
check-deps:
	@scripts/dev/check-deps.sh

.PHONY: check-deps-headless
check-deps-headless:
	@scripts/dev/check-deps.sh --headless

# ── npm dependencies ─────────────────────────────────────────────────────────
# node_modules lives at the repo root: the frontend and the documentation wiki
# are members of the npm workspace declared there, and the root package-lock.json
# is what pins them. `npm --prefix crates/gui/frontend install` ignores all that.
# The hidden lockfile npm writes is the stamp, so a pull that moves the lock
# reinstalls.
NPM_STAMP := node_modules/.package-lock.json

$(NPM_STAMP): package-lock.json
	$(NPM) ci

# ── build ────────────────────────────────────────────────────────────────────
# The GUI frontend (Tauri embeds crates/gui/frontend/dist at compile time) must
# be built BEFORE cargo touches the gui crate — hence `build` depends on it.
.PHONY: frontend
frontend: $(NPM_STAMP)
	$(NPM) --prefix $(FRONTEND) run build

# sync-config is feature-gated on core only: enabling the feature on the whole
# workspace would recompile every crate against a feature-enabled core and
# duplicate all artifacts in target/.
.PHONY: build-config
build-config:
	$(CARGO) build --release -p metafolder-core --features sync-config --bin metafolder-sync-config

.PHONY: build-headless
build-headless: build-config
	$(CARGO) build --release -p metafolder-daemon -p metafolder-cli

.PHONY: build-watchd
build-watchd:
	$(CARGO) build --release -p metafolder-watchd

.PHONY: build-gui
build-gui: frontend
	$(CARGO) build --release -p metafolder-gui

.PHONY: build
build: build-headless build-gui

# The documentation wiki rendered into docs/wiki/dist/, which install-config
# installs as ~/.config/metafolder/docs/ (the help panel reads it there).
# Rendered on every install: sync-config only checks that dist/ exists, so a
# stale one went in silently — a new note missing from the help panel.
.PHONY: docs
docs: $(NPM_STAMP)
	scripts/dev/doc build

# The documentation rendered, then applied to the configuration so that the help
# panel shows it. sync-config applies every shipped default, not only docs/: this
# touches the user configuration, which `docs` alone never does. Debug build of
# sync-config, the one `make dev` builds and keeps.
.PHONY: apply-docs
apply-docs: docs
	$(CARGO) build -p metafolder-core --features sync-config --bin metafolder-sync-config
	target/debug/metafolder-sync-config --source .

# The complete development build, doc "Building". The frontend comes before cargo:
# Tauri embeds it at compile time, and bundled after, the binary keeps the
# previous bundle until the next run. Each build reports the artifacts it uses, and
# what none reported is pruned (doc "Keeping the target directory small"): a build
# added here without the flag would see its artifacts deleted every time.
LIVE_LIST := target/debug/.live-artifacts
CARGO_REPORT := --message-format=json-render-diagnostics

.PHONY: dev
dev: frontend docs
	@mkdir -p target/debug
	@: >$(LIVE_LIST)
	$(CARGO) build $(CARGO_REPORT) >>$(LIVE_LIST)
	$(CARGO) test --workspace --no-run $(CARGO_REPORT) >>$(LIVE_LIST)
	$(CARGO) build -p metafolder-core --features sync-config --bin metafolder-sync-config $(CARGO_REPORT) >>$(LIVE_LIST)
	scripts/dev/prune-target.sh target/debug $(LIVE_LIST)
	target/debug/metafolder-sync-config --source .

# ── install ──────────────────────────────────────────────────────────────────
# install-config runs the freshly built binary from the repo root: sync-config
# gathers crates/*/default-config/ relative to the working directory.
.PHONY: install-config
install-config: build-config docs
	$(TARGET)/metafolder-sync-config --source .

$(BINDIR):
	@mkdir -p $(BINDIR)

.PHONY: install-headless
install-headless: check-deps-headless build-headless install-config | $(BINDIR)
	@$(BEFORE_COPY)
	@for b in $(BINS_HEADLESS); do \
	    echo "install $(BINDIR)/$$b$(EXE)"; \
	    install -m 0755 $(TARGET)/$$b$(EXE) $(BINDIR)/$$b$(EXE); \
	done
	@$(AFTER_COPY)
	@echo '$(INSTALLED)'

.PHONY: install
install: check-deps build install-config | $(BINDIR)
	@$(BEFORE_COPY)
	@for b in $(BINS_HEADLESS) $(BINS_GUI); do \
	    echo "install $(BINDIR)/$$b$(EXE)"; \
	    install -m 0755 $(TARGET)/$$b$(EXE) $(BINDIR)/$$b$(EXE); \
	done
	@$(AFTER_COPY)
	@echo '$(INSTALLED)'

# The broker, in one command: built, installed root-owned, its system user
# created, its unit installed, enabled and (re)started — rerunning it is how
# the broker is updated. Daemons pick it up when they (re)load a repository.
.PHONY: install-watchd
install-watchd: build-watchd
	sudo install -D -m 0755 $(TARGET)/metafolder-watchd $(WATCHD_BIN)
	sudo install -D -m 0644 scripts/dev/metafolder-watchd.sysusers $(WATCHD_USER)
	sudo systemd-sysusers $(WATCHD_USER)
	sudo install -D -m 0644 scripts/dev/metafolder-watchd.service $(WATCHD_UNIT)
	sudo systemctl daemon-reload
	sudo systemctl enable metafolder-watchd
	sudo systemctl restart metafolder-watchd
	@sleep 1; if systemctl is-active --quiet metafolder-watchd; then \
	    echo 'metafolder-watchd is running. Restart the daemon to watch with it;'; \
	    echo '`mf -n <repo> watch status` then reports backend fanotify.'; \
	else \
	    echo 'metafolder-watchd failed to start:'; \
	    sudo journalctl -u metafolder-watchd -n 30 --no-pager; exit 1; \
	fi

.PHONY: uninstall-watchd
uninstall-watchd:
	-sudo systemctl disable --now metafolder-watchd
	sudo rm -f $(WATCHD_UNIT) $(WATCHD_BIN)
	sudo systemctl daemon-reload
	@echo 'Removed. Restart the daemon: it watches with inotify again.'
	@echo '(The metafolder-watchd system user stays; remove $(WATCHD_USER) and the user to drop it.)'

.PHONY: uninstall
uninstall:
	@$(BEFORE_REMOVE)
	@for b in $(BINS_HEADLESS) $(BINS_GUI); do \
	    if [ -e $(BINDIR)/$$b$(EXE) ]; then echo "rm $(BINDIR)/$$b$(EXE)"; rm -f $(BINDIR)/$$b$(EXE); fi; \
	done

# A release archive, installed without a checkout (doc "Building a release").
.PHONY: release
release:
	scripts/dev/release.sh

# ── run / test / maintenance ─────────────────────────────────────────────────
.PHONY: run-daemon
run-daemon:
	$(CARGO) run --release -p metafolder-daemon

.PHONY: run-gui
run-gui: frontend
	$(CARGO) run --release -p metafolder-gui

.PHONY: test
# scripts/dev/run-tests.sh is `cargo test --workspace` plus the report cargo never
# prints: the totals across every test binary, and which tests failed where.
test:
	@CARGO='$(CARGO)' scripts/dev/run-tests.sh

.PHONY: check
check:
	@scripts/dev/check.sh

.PHONY: clean
clean:
	$(CARGO) clean
