SHELL := /bin/sh
NODE := node
E2B_BUILDER := $(NODE) scripts/e2b-build.mjs
E2B_FLAGS ?=
E2B_KEEP_WARM ?= 0
E2B_WARM_FLAG = $(if $(filter 1 true yes,$(E2B_KEEP_WARM)),--keep-warm,)
E2B_BUILD_FLAGS = $(strip $(E2B_WARM_FLAG) $(E2B_FLAGS))

define assert_main_repo
	@set -e; \
	unset GIT_DIR GIT_WORK_TREE; \
	if [ ! -d .git ]; then \
		echo "ERROR: Refusing to run install outside the main repository (missing .git directory)." >&2; \
		echo "       Merge the PR first, then run 'make install-*' in the main repository." >&2; \
		exit 1; \
	fi; \
	git_dir=$$(git rev-parse --path-format=absolute --git-dir); \
	common_dir=$$(git rev-parse --path-format=absolute --git-common-dir); \
	if [ -z "$$git_dir" ] || [ "$$git_dir" != "$$common_dir" ]; then \
		echo "ERROR: Refusing to run install inside a linked git worktree." >&2; \
		echo "       Merge the PR first, then run 'make install-*' in the main repository." >&2; \
		exit 1; \
	fi
endef

.PHONY: help e2b-templates e2b-status e2b-cleanup install-e2b-rust \
        check-readonly-guard test-readonly-guard build-readonly-guard install-readonly-guard \
        check-statusline test-statusline build-statusline install-statusline \
        check-worktree test-worktree build-worktree install-worktree \
        check-stats test-stats build-stats install-stats \
        check-adaptive-review test-adaptive-review build-adaptive-review install-adaptive-review \
        check-ecc-ref test-ecc-ref build-ecc-ref install-ecc-ref \
        check-ui-atlas test-ui-atlas build-ui-atlas install-ui-atlas \
        check-app-pitfalls test-app-pitfalls build-app-pitfalls install-app-pitfalls \
        check-guardrails test-guardrails build-guardrails install-guardrails \
        check-memory-vault test-memory-vault build-memory-vault install-memory-vault \
        check-instincts test-instincts build-instincts install-instincts \
        check-anti-stall test-anti-stall build-anti-stall install-anti-stall \
        check-context-audit test-context-audit build-context-audit install-context-audit \
        check-dot-bridge test-dot-bridge build-dot-bridge install-dot-bridge \
        check-x-search test-x-search build-x-search install-x-search \
        check-session-archive test-session-archive build-session-archive install-session-archive \
        check-mochan-bar test-mochan-bar build-mochan-bar install-mochan-bar \
        check-quota-bar test-quota-bar build-quota-bar install-quota-bar \
        check-linear-issues test-linear-issues build-linear-issues install-linear-issues \
        check-update-advisor test-update-advisor build-update-advisor install-update-advisor \
        check-agents-sync test-agents-sync build-agents-sync install-agents-sync \
        check-orca-bot-watchdog test-orca-bot-watchdog build-orca-bot-watchdog install-orca-bot-watchdog \
        check-host-bridge test-host-bridge build-host-bridge install-host-bridge \
        check-skills check-npm test-npm audit-supply-chain audit-agentshield verify-repo

help:
	@echo "mochan-skills build targets (E2B cloud-first with 10GB local fallback):"
	@echo "  make e2b-templates          Build E2B Rust sandbox templates (s/m/l)"
	@echo "  make e2b-status             Show active/paused E2B sandboxes"
	@echo "  make e2b-cleanup            Kill running E2B sandboxes for mochan-skills (pass E2B_FLAGS=--all for paused)"
	@echo "  make install-e2b-rust       Symlink ~/.local/bin/e2b-rust -> scripts/e2b-build.mjs (main repo only)"
	@echo "  make check-readonly-guard   Run fmt + clippy on tri-orchestrator readonly-guard"
	@echo "  make test-readonly-guard    Run cargo test on tri-orchestrator readonly-guard"
	@echo "  make build-readonly-guard   Run E2B fmt+clippy+test + build native release into tri-orchestrator/bin/"
	@echo "  make install-readonly-guard Build + sync tri-orchestrator plugin (main repo only)"
	@echo "  make check-statusline       Run fmt + clippy on agy-statusline"
	@echo "  make test-statusline        Run cargo test on agy-statusline"
	@echo "  make build-statusline       Run E2B fmt+clippy+test + build native release into agy-statusline/bin/"
	@echo "  make install-statusline     Build + symlink ~/.local/bin/agy-statusline (main repo only)"
	@echo "  make check-worktree         Run fmt + clippy on agy-worktree workspace"
	@echo "  make test-worktree          Run cargo test on agy-worktree workspace"
	@echo "  make build-worktree         Run E2B fmt+clippy+test + build worktree-guard & agy-wt into agy-worktree/bin/"
	@echo "  make install-worktree       Build + symlink ~/.local/bin/agy-wt (main repo only)"
	@echo "  make check-stats            Run fmt + clippy on agy-stats"
	@echo "  make test-stats             Run cargo test on agy-stats"
	@echo "  make build-stats            Run E2B fmt+clippy+test + build native release into agy-stats/bin/"
	@echo "  make install-stats          Build + symlink ~/.local/bin/agy-stats (main repo only)"
	@echo "  make check-adaptive-review  Run fmt + clippy on adaptive-review (ar-route)"
	@echo "  make test-adaptive-review   Run cargo test on adaptive-review (ar-route)"
	@echo "  make build-adaptive-review  Run E2B fmt+clippy+test + build native release into adaptive-review/bin/"
	@echo "  make install-adaptive-review Build + symlink ~/.local/bin/ar-route (main repo only)"
	@echo "  make check-ecc-ref          Run fmt + clippy on ecc-ref"
	@echo "  make test-ecc-ref           Run cargo test on ecc-ref"
	@echo "  make build-ecc-ref          Run E2B fmt+clippy+test + build native release into ecc-ref/bin/"
	@echo "  make install-ecc-ref        Build + symlink ~/.local/bin/ecc-ref (main repo only)"
	@echo "  make check-ui-atlas         Run fmt + clippy on ui-atlas"
	@echo "  make test-ui-atlas          Run cargo test on ui-atlas"
	@echo "  make build-ui-atlas         Run E2B fmt+clippy+test + build native release into ui-atlas/bin/"
	@echo "  make install-ui-atlas       Build + symlink ~/.local/bin/ui-atlas (main repo only)"
	@echo "  make check-app-pitfalls     Run fmt + clippy on app-pitfalls"
	@echo "  make test-app-pitfalls      Run cargo test on app-pitfalls"
	@echo "  make build-app-pitfalls     Run E2B fmt+clippy+test + build native release into app-pitfalls/bin/"
	@echo "  make install-app-pitfalls   Build + symlink ~/.local/bin/app-pitfalls (main repo only)"
	@echo "  make check-guardrails       Run fmt + clippy on agy-guardrails"
	@echo "  make test-guardrails        Run cargo test on agy-guardrails"
	@echo "  make build-guardrails       Run E2B fmt+clippy+test + build native release into agy-guardrails/bin/"
	@echo "  make install-guardrails     Build + print agy plugin install hint (main repo only)"
	@echo "  make check-memory-vault     Run fmt + clippy on agy-memory-vault"
	@echo "  make test-memory-vault      Run cargo test on agy-memory-vault"
	@echo "  make build-memory-vault     Run E2B fmt+clippy+test + build native release into agy-memory-vault/bin/"
	@echo "  make install-memory-vault   Build + symlink ~/.local/bin/agy-memory-vault (main repo only)"
	@echo "  make check-instincts        Run fmt + clippy on agy-instincts"
	@echo "  make test-instincts         Run cargo test on agy-instincts"
	@echo "  make build-instincts        Run E2B fmt+clippy+test + build native release into agy-instincts/bin/"
	@echo "  make install-instincts      Build + symlink ~/.local/bin/agy-instincts (main repo only)"
	@echo "  make check-anti-stall       Run fmt + clippy on agy-anti-stall"
	@echo "  make test-anti-stall        Run cargo test on agy-anti-stall"
	@echo "  make build-anti-stall       Run E2B fmt+clippy+test + build native release into agy-anti-stall/bin/"
	@echo "  make install-anti-stall     Build + refresh instructions for agy-anti-stall plugin (main repo only)"
	@echo "  make check-context-audit    Run fmt + clippy on agy-context-audit"
	@echo "  make test-context-audit     Run cargo test on agy-context-audit"
	@echo "  make build-context-audit    Run E2B fmt+clippy+test + build native release into agy-context-audit/bin/"
	@echo "  make install-context-audit  Build + symlink ~/.local/bin/agy-audit (main repo only)"
	@echo "  make check-dot-bridge       Run fmt + clippy on dot-bridge"
	@echo "  make test-dot-bridge        Run cargo test on dot-bridge"
	@echo "  make build-dot-bridge       Run E2B fmt+clippy+test + build native release into dot-bridge/bin/"
	@echo "  make install-dot-bridge     Build + symlink ~/.local/bin/dot-bridge (main repo only)"
	@echo "  make check-x-search         Run fmt + clippy on x-search"
	@echo "  make test-x-search          Run cargo test on x-search"
	@echo "  make build-x-search         Run E2B fmt+clippy+test + build native release into x-search/bin/"
	@echo "  make install-x-search       Build + symlink ~/.local/bin/x-search (main repo only)"
	@echo "  make check-session-archive  Run fmt + clippy on session-archive"
	@echo "  make test-session-archive   Run cargo test on session-archive"
	@echo "  make build-session-archive  Run E2B fmt+clippy+test + build native release into session-archive/bin/"
	@echo "  make install-session-archive Build + symlink ~/.local/bin/session-archive (main repo only)"
	@echo "  make check-mochan-bar       Run font/panel checks + fmt & clippy on all mochan-bar Rust backends (4 probes)"
	@echo "  make test-mochan-bar        Run all tests on the mochan-bar Rust backends (4 probes)"
	@echo "  make build-mochan-bar       Build all 4 mochan-bar Rust probe binaries"
	@echo "  make install-mochan-bar     Build + symlink all 4 mochan-bar probes + print Orca plugin install hint (main repo only)"
	@echo "  make check-quota-bar        Run fmt + clippy on orca-plugins/quota-bar"
	@echo "  make test-quota-bar         Run cargo test on orca-plugins/quota-bar"
	@echo "  make build-quota-bar        Run E2B fmt+clippy+test + build native release into orca-plugins/quota-bar/bin/"
	@echo "  make install-quota-bar      Build + symlink ~/.local/bin/quota-bar-probe (main repo only)"
	@echo "  make check-update-advisor   Run fmt + clippy on orca-plugins/update-advisor"
	@echo "  make test-update-advisor    Run cargo test on orca-plugins/update-advisor"
	@echo "  make build-update-advisor   Run E2B fmt+clippy+test + build native release into orca-plugins/update-advisor/bin/"
	@echo "  make install-update-advisor Build + symlink ~/.local/bin/update-advisor-probe + print Orca plugin install hint (main repo only)"
	@echo "  make check-linear-issues    Run fmt + clippy on orca-plugins/linear-issues"
	@echo "  make test-linear-issues     Run cargo test on orca-plugins/linear-issues"
	@echo "  make build-linear-issues    Run E2B fmt+clippy+test + build native release into orca-plugins/linear-issues/bin/"
	@echo "  make install-linear-issues  Build + symlink ~/.local/bin/linear-issues-probe (main repo only)"
	@echo "  make check-agents-sync      Run fmt + clippy on agents-sync"
	@echo "  make test-agents-sync       Run cargo test on agents-sync"
	@echo "  make build-agents-sync      Run E2B fmt+clippy+test + build native release into agents-sync/bin/"
	@echo "  make install-agents-sync    Build + symlink ~/.local/bin/agents-sync-probe + print launchd install hint (main repo only)"
	@echo "  make check-orca-bot-watchdog   Run fmt + clippy on orca-bot-watchdog (watchdog + relay)"
	@echo "  make test-orca-bot-watchdog    Run cargo test on orca-bot-watchdog (watchdog + relay)"
	@echo "  make build-orca-bot-watchdog   Run E2B fmt+clippy+test + build orca-bot-watchdog & orca-bot-relay into orca-bot-watchdog/bin/"
	@echo "  make install-orca-bot-watchdog Build + symlink ~/.local/bin/{orca-bot-watchdog,orca-bot-relay} + print launchd install hint (main repo only)"
	@echo "  make check-host-bridge      Run fmt + clippy on orca-plugins/host-bridge"
	@echo "  make test-host-bridge       Run cargo test on orca-plugins/host-bridge"
	@echo "  make build-host-bridge      Run E2B fmt+clippy+test + build host-bridge-probe & workflow-relay-probe into orca-plugins/host-bridge/bin/"
	@echo "  make install-host-bridge    Build + symlink ~/.local/bin/{host-bridge-probe,workflow-relay-probe} (main repo only)"
	@echo "  make check-skills           Validate all SKILL.md frontmatter/links and agy plugins"
	@echo "  make check-npm              Validate manifests/modules.json and npm pack tarball whitelist"
	@echo "  make test-npm               Run unit & integration tests for the npm installer CLI"
	@echo "  make audit-supply-chain     Run ECC supply-chain IOC scan on this repository"
	@echo "  make audit-agentshield      Run offline 5-surface Agent Harness security audit"
	@echo "  make verify-repo            Run full 5-step repo verification gate (lint, check-skills, agentshield, test, verify-pack)"

e2b-templates:
	$(E2B_BUILDER) templates $(E2B_FLAGS)

e2b-status:
	$(E2B_BUILDER) status

e2b-cleanup:
	$(E2B_BUILDER) cleanup $(E2B_FLAGS)

install-e2b-rust:
	$(call assert_main_repo)
	$(E2B_BUILDER) --help >/dev/null
	@$(NODE) -e 'const fs=require("node:fs"),os=require("node:os"),path=require("node:path"),binDir=path.join(os.homedir(),".local","bin"),dst=path.join(binDir,"e2b-rust"),target=path.resolve("scripts/e2b-build.mjs"),tmp=path.join(binDir,".e2b-rust."+process.pid+".lnk");fs.mkdirSync(binDir,{recursive:true});try{if(!fs.lstatSync(dst).isSymbolicLink()){console.error("ERROR: Refusing to overwrite non-symlink path: "+dst);process.exit(1);}}catch(e){if(!e||e.code!=="ENOENT")throw e;}try{fs.symlinkSync(target,tmp);fs.renameSync(tmp,dst);}catch(e){try{fs.unlinkSync(tmp);}catch{}throw e;}console.log("Symlinked "+dst+" -> "+target);'

check-readonly-guard:
	$(E2B_BUILDER) build --skill tri-orchestrator --mode check-all $(E2B_BUILD_FLAGS)

test-readonly-guard:
	$(E2B_BUILDER) build --skill tri-orchestrator --mode test $(E2B_BUILD_FLAGS)

build-readonly-guard:
	$(E2B_BUILDER) build --skill tri-orchestrator --mode all --bin tri-readonly-guard $(E2B_BUILD_FLAGS)

install-readonly-guard:
	$(call assert_main_repo)
	$(E2B_BUILDER) build --skill tri-orchestrator --mode all --bin tri-readonly-guard $(E2B_BUILD_FLAGS)
	@echo "Built tri-orchestrator/bin/tri-readonly-guard."
	@echo "If tri-orchestrator plugin is installed in agy, refresh it with:"
	@echo "  agy plugin install \"$$(pwd)/tri-orchestrator\""

check-statusline:
	$(E2B_BUILDER) build --skill agy-statusline --mode check-all $(E2B_BUILD_FLAGS)

test-statusline:
	$(E2B_BUILDER) build --skill agy-statusline --mode test $(E2B_BUILD_FLAGS)

build-statusline:
	$(E2B_BUILDER) build --skill agy-statusline --mode all --bin agy-statusline $(E2B_BUILD_FLAGS)

install-statusline:
	$(call assert_main_repo)
	$(E2B_BUILDER) build --skill agy-statusline --mode all --bin agy-statusline $(E2B_BUILD_FLAGS)
	@set -e; \
	mkdir -p "$$HOME/.local/bin"; \
	dst="$$HOME/.local/bin/agy-statusline"; \
	if [ -d "$$dst" ] && [ ! -L "$$dst" ]; then \
		echo "ERROR: Refusing to replace directory $$dst" >&2; \
		exit 1; \
	fi; \
	bin_path="$$(pwd)/agy-statusline/bin/agy-statusline"; \
	tmp_lnk="$$HOME/.local/bin/.agy-statusline.$$$$.lnk"; \
	trap 'rm -f "$$tmp_lnk"' EXIT INT TERM; \
	ln -s "$$bin_path" "$$tmp_lnk"; \
	if [ -L "$$dst" ] && [ -d "$$dst" ]; then \
		rm -f "$$dst"; \
	fi; \
	mv -f "$$tmp_lnk" "$$dst"; \
	trap - EXIT INT TERM; \
	echo "Symlinked $$dst -> $$bin_path"; \
	echo "Run 'agy-statusline install && agy-statusline doctor' to update ~/.gemini/antigravity-cli/settings.json."

check-worktree:
	$(E2B_BUILDER) build --skill agy-worktree --mode check-all $(E2B_BUILD_FLAGS)

test-worktree:
	$(E2B_BUILDER) build --skill agy-worktree --mode test $(E2B_BUILD_FLAGS)

build-worktree:
	$(E2B_BUILDER) build --skill agy-worktree --mode all --bin worktree-guard $(E2B_BUILD_FLAGS)
	$(E2B_BUILDER) build --skill agy-worktree --mode release --bin agy-wt $(E2B_BUILD_FLAGS)

install-worktree:
	$(call assert_main_repo)
	$(E2B_BUILDER) build --skill agy-worktree --mode all --bin worktree-guard $(E2B_BUILD_FLAGS)
	$(E2B_BUILDER) build --skill agy-worktree --mode release --bin agy-wt $(E2B_BUILD_FLAGS)
	@set -e; \
	mkdir -p "$$HOME/.local/bin"; \
	dst="$$HOME/.local/bin/agy-wt"; \
	if [ -d "$$dst" ] && [ ! -L "$$dst" ]; then \
		echo "ERROR: Refusing to replace directory $$dst" >&2; \
		exit 1; \
	fi; \
	bin_path="$$(pwd)/agy-worktree/bin/agy-wt"; \
	tmp_lnk="$$HOME/.local/bin/.agy-wt.$$$$.lnk"; \
	trap 'rm -f "$$tmp_lnk"' EXIT INT TERM; \
	ln -s "$$bin_path" "$$tmp_lnk"; \
	if [ -L "$$dst" ] && [ -d "$$dst" ]; then \
		rm -f "$$dst"; \
	fi; \
	mv -f "$$tmp_lnk" "$$dst"; \
	trap - EXIT INT TERM; \
	echo "Symlinked $$dst -> $$bin_path"; \
	echo "Refresh the installed agy plugin with:"; \
	echo "  agy plugin install \"$$(pwd)/agy-worktree\" && agy-wt doctor"

check-stats:
	$(E2B_BUILDER) build --skill agy-stats --mode check-all $(E2B_BUILD_FLAGS)

test-stats:
	$(E2B_BUILDER) build --skill agy-stats --mode test $(E2B_BUILD_FLAGS)

build-stats:
	$(E2B_BUILDER) build --skill agy-stats --mode all --bin agy-stats $(E2B_BUILD_FLAGS)

install-stats:
	$(call assert_main_repo)
	$(E2B_BUILDER) build --skill agy-stats --mode all --bin agy-stats $(E2B_BUILD_FLAGS)
	@set -e; \
	mkdir -p "$$HOME/.local/bin"; \
	dst="$$HOME/.local/bin/agy-stats"; \
	if [ -d "$$dst" ] && [ ! -L "$$dst" ]; then \
		echo "ERROR: Refusing to replace directory $$dst" >&2; \
		exit 1; \
	fi; \
	bin_path="$$(pwd)/agy-stats/bin/agy-stats"; \
	tmp_lnk="$$HOME/.local/bin/.agy-stats.$$$$.lnk"; \
	trap 'rm -f "$$tmp_lnk"' EXIT INT TERM; \
	ln -s "$$bin_path" "$$tmp_lnk"; \
	if [ -L "$$dst" ] && [ -d "$$dst" ]; then \
		rm -f "$$dst"; \
	fi; \
	mv -f "$$tmp_lnk" "$$dst"; \
	trap - EXIT INT TERM; \
	echo "Symlinked $$dst -> $$bin_path"

check-adaptive-review:
	$(E2B_BUILDER) build --skill adaptive-review --mode check-all $(E2B_BUILD_FLAGS)

test-adaptive-review:
	$(E2B_BUILDER) build --skill adaptive-review --mode test $(E2B_BUILD_FLAGS)

build-adaptive-review:
	$(E2B_BUILDER) build --skill adaptive-review --mode all --bin ar-route $(E2B_BUILD_FLAGS)

install-adaptive-review:
	$(call assert_main_repo)
	$(E2B_BUILDER) build --skill adaptive-review --mode all --bin ar-route $(E2B_BUILD_FLAGS)
	@set -e; \
	mkdir -p "$$HOME/.local/bin"; \
	dst="$$HOME/.local/bin/ar-route"; \
	if [ -d "$$dst" ] && [ ! -L "$$dst" ]; then \
		echo "ERROR: Refusing to replace directory $$dst" >&2; \
		exit 1; \
	fi; \
	bin_path="$$(pwd)/adaptive-review/bin/ar-route"; \
	tmp_lnk="$$HOME/.local/bin/.ar-route.$$$$.lnk"; \
	trap 'rm -f "$$tmp_lnk"' EXIT INT TERM; \
	ln -s "$$bin_path" "$$tmp_lnk"; \
	if [ -L "$$dst" ] && [ -d "$$dst" ]; then \
		rm -f "$$dst"; \
	fi; \
	mv -f "$$tmp_lnk" "$$dst"; \
	trap - EXIT INT TERM; \
	echo "Symlinked $$dst -> $$bin_path"; \
	if [ -f "$$HOME/.config/adaptive-review/config.local.json" ]; then \
		"$$dst" sync-skill --skill-dir "$$(pwd)/adaptive-review" || echo "WARN: ar-route sync-skill skipped or failed" >&2; \
	fi

check-ecc-ref:
	$(E2B_BUILDER) build --skill ecc-ref --mode check-all $(E2B_BUILD_FLAGS)

test-ecc-ref:
	$(E2B_BUILDER) build --skill ecc-ref --mode test $(E2B_BUILD_FLAGS)

build-ecc-ref:
	$(E2B_BUILDER) build --skill ecc-ref --mode all --bin ecc-ref $(E2B_BUILD_FLAGS)

install-ecc-ref:
	$(call assert_main_repo)
	$(E2B_BUILDER) build --skill ecc-ref --mode all --bin ecc-ref $(E2B_BUILD_FLAGS)
	@set -e; \
	mkdir -p "$$HOME/.local/bin"; \
	dst="$$HOME/.local/bin/ecc-ref"; \
	if [ -d "$$dst" ] && [ ! -L "$$dst" ]; then \
		echo "ERROR: Refusing to replace directory $$dst" >&2; \
		exit 1; \
	fi; \
	bin_path="$$(pwd)/ecc-ref/bin/ecc-ref"; \
	tmp_lnk="$$HOME/.local/bin/.ecc-ref.$$$$.lnk"; \
	trap 'rm -f "$$tmp_lnk"' EXIT INT TERM; \
	ln -s "$$bin_path" "$$tmp_lnk"; \
	if [ -L "$$dst" ] && [ -d "$$dst" ]; then \
		rm -f "$$dst"; \
	fi; \
	mv -f "$$tmp_lnk" "$$dst"; \
	trap - EXIT INT TERM; \
	echo "Symlinked $$dst -> $$bin_path"

check-ui-atlas:
	$(E2B_BUILDER) build --skill ui-atlas --mode check-all $(E2B_BUILD_FLAGS)

test-ui-atlas:
	$(E2B_BUILDER) build --skill ui-atlas --mode test $(E2B_BUILD_FLAGS)

build-ui-atlas:
	$(E2B_BUILDER) build --skill ui-atlas --mode all --bin ui-atlas $(E2B_BUILD_FLAGS)

install-ui-atlas:
	$(call assert_main_repo)
	$(E2B_BUILDER) build --skill ui-atlas --mode all --bin ui-atlas $(E2B_BUILD_FLAGS)
	@set -e; \
	mkdir -p "$$HOME/.local/bin"; \
	dst="$$HOME/.local/bin/ui-atlas"; \
	if [ -d "$$dst" ] && [ ! -L "$$dst" ]; then \
		echo "ERROR: Refusing to replace directory $$dst" >&2; \
		exit 1; \
	fi; \
	bin_path="$$(pwd)/ui-atlas/bin/ui-atlas"; \
	tmp_lnk="$$HOME/.local/bin/.ui-atlas.$$$$.lnk"; \
	trap 'rm -f "$$tmp_lnk"' EXIT INT TERM; \
	ln -s "$$bin_path" "$$tmp_lnk"; \
	if [ -L "$$dst" ] && [ -d "$$dst" ]; then \
		rm -f "$$dst"; \
	fi; \
	mv -f "$$tmp_lnk" "$$dst"; \
	trap - EXIT INT TERM; \
	echo "Symlinked $$dst -> $$bin_path"

check-app-pitfalls:
	$(E2B_BUILDER) build --skill app-pitfalls --mode check-all $(E2B_BUILD_FLAGS)

test-app-pitfalls:
	$(E2B_BUILDER) build --skill app-pitfalls --mode test $(E2B_BUILD_FLAGS)

build-app-pitfalls:
	$(E2B_BUILDER) build --skill app-pitfalls --mode all --bin app-pitfalls $(E2B_BUILD_FLAGS)

install-app-pitfalls:
	$(call assert_main_repo)
	$(E2B_BUILDER) build --skill app-pitfalls --mode all --bin app-pitfalls $(E2B_BUILD_FLAGS)
	@set -e; \
	mkdir -p "$$HOME/.local/bin"; \
	dst="$$HOME/.local/bin/app-pitfalls"; \
	if [ -d "$$dst" ] && [ ! -L "$$dst" ]; then \
		echo "ERROR: Refusing to replace directory $$dst" >&2; \
		exit 1; \
	fi; \
	bin_path="$$(pwd)/app-pitfalls/bin/app-pitfalls"; \
	tmp_lnk="$$HOME/.local/bin/.app-pitfalls.$$$$.lnk"; \
	trap 'rm -f "$$tmp_lnk"' EXIT INT TERM; \
	ln -s "$$bin_path" "$$tmp_lnk"; \
	if [ -L "$$dst" ] && [ -d "$$dst" ]; then \
		rm -f "$$dst"; \
	fi; \
	mv -f "$$tmp_lnk" "$$dst"; \
	trap - EXIT INT TERM; \
	echo "Symlinked $$dst -> $$bin_path"

check-guardrails:
	$(E2B_BUILDER) build --skill agy-guardrails --mode check-all $(E2B_BUILD_FLAGS)

test-guardrails:
	$(E2B_BUILDER) build --skill agy-guardrails --mode test $(E2B_BUILD_FLAGS)

build-guardrails:
	$(E2B_BUILDER) build --skill agy-guardrails --mode all --bin agy-guardrails $(E2B_BUILD_FLAGS)

install-guardrails:
	$(call assert_main_repo)
	$(E2B_BUILDER) build --skill agy-guardrails --mode all --bin agy-guardrails $(E2B_BUILD_FLAGS)
	@echo "Built agy-guardrails/bin/agy-guardrails."
	@echo "Refresh the installed agy plugin with:"
	@echo "  agy plugin validate \"$$(pwd)/agy-guardrails\" --strict && agy plugin install \"$$(pwd)/agy-guardrails\""

check-memory-vault:
	$(E2B_BUILDER) build --skill agy-memory-vault --mode check-all $(E2B_BUILD_FLAGS)

test-memory-vault:
	$(E2B_BUILDER) build --skill agy-memory-vault --mode test $(E2B_BUILD_FLAGS)

build-memory-vault:
	$(E2B_BUILDER) build --skill agy-memory-vault --mode all --bin agy-memory-vault $(E2B_BUILD_FLAGS)

install-memory-vault:
	$(call assert_main_repo)
	$(E2B_BUILDER) build --skill agy-memory-vault --mode all --bin agy-memory-vault $(E2B_BUILD_FLAGS)
	@set -e; \
	mkdir -p "$$HOME/.local/bin"; \
	dst="$$HOME/.local/bin/agy-memory-vault"; \
	if [ -d "$$dst" ] && [ ! -L "$$dst" ]; then \
		echo "ERROR: Refusing to replace directory $$dst" >&2; \
		exit 1; \
	fi; \
	bin_path="$$(pwd)/agy-memory-vault/bin/agy-memory-vault"; \
	tmp_lnk="$$HOME/.local/bin/.agy-memory-vault.$$$$.lnk"; \
	trap 'rm -f "$$tmp_lnk"' EXIT INT TERM; \
	ln -s "$$bin_path" "$$tmp_lnk"; \
	if [ -L "$$dst" ] && [ -d "$$dst" ]; then \
		rm -f "$$dst"; \
	fi; \
	mv -f "$$tmp_lnk" "$$dst"; \
	trap - EXIT INT TERM; \
	echo "Symlinked $$dst -> $$bin_path"

check-instincts:
	$(E2B_BUILDER) build --skill agy-instincts --mode check-all $(E2B_BUILD_FLAGS)

test-instincts:
	$(E2B_BUILDER) build --skill agy-instincts --mode test $(E2B_BUILD_FLAGS)

build-instincts:
	$(E2B_BUILDER) build --skill agy-instincts --mode all --bin agy-instincts $(E2B_BUILD_FLAGS)

install-instincts:
	$(call assert_main_repo)
	$(E2B_BUILDER) build --skill agy-instincts --mode all --bin agy-instincts $(E2B_BUILD_FLAGS)
	@set -e; \
	mkdir -p "$$HOME/.local/bin"; \
	dst="$$HOME/.local/bin/agy-instincts"; \
	if [ -d "$$dst" ] && [ ! -L "$$dst" ]; then \
		echo "ERROR: Refusing to replace directory $$dst" >&2; \
		exit 1; \
	fi; \
	bin_path="$$(pwd)/agy-instincts/bin/agy-instincts"; \
	tmp_lnk="$$HOME/.local/bin/.agy-instincts.$$$$.lnk"; \
	trap 'rm -f "$$tmp_lnk"' EXIT INT TERM; \
	ln -s "$$bin_path" "$$tmp_lnk"; \
	if [ -L "$$dst" ] && [ -d "$$dst" ]; then \
		rm -f "$$dst"; \
	fi; \
	mv -f "$$tmp_lnk" "$$dst"; \
	trap - EXIT INT TERM; \
	echo "Symlinked $$dst -> $$bin_path"

check-anti-stall:
	$(E2B_BUILDER) build --skill agy-anti-stall --mode check-all $(E2B_BUILD_FLAGS)

test-anti-stall:
	$(E2B_BUILDER) build --skill agy-anti-stall --mode test $(E2B_BUILD_FLAGS)

build-anti-stall:
	$(E2B_BUILDER) build --skill agy-anti-stall --mode all --bin anti-stall-guard $(E2B_BUILD_FLAGS)

install-anti-stall:
	$(call assert_main_repo)
	$(E2B_BUILDER) build --skill agy-anti-stall --mode all --bin anti-stall-guard $(E2B_BUILD_FLAGS)
	@echo "Built agy-anti-stall/bin/anti-stall-guard."
	@echo "Validate and install/refresh the plugin in agy with:"
	@echo "  agy plugin validate \"$$(pwd)/agy-anti-stall\" --strict && agy plugin install \"$$(pwd)/agy-anti-stall\""
	@echo "If agy-cli-modify is also installed, refresh it to v1.2.0+ to avoid rule conflicts:"
	@echo "  agy plugin install \"$$(pwd)/agy-cli-modify\""

check-context-audit:
	$(E2B_BUILDER) build --skill agy-context-audit --mode check-all $(E2B_BUILD_FLAGS)

test-context-audit:
	$(E2B_BUILDER) build --skill agy-context-audit --mode test $(E2B_BUILD_FLAGS)

build-context-audit:
	$(E2B_BUILDER) build --skill agy-context-audit --mode all --bin agy-audit $(E2B_BUILD_FLAGS)

install-context-audit:
	$(call assert_main_repo)
	$(E2B_BUILDER) build --skill agy-context-audit --mode all --bin agy-audit $(E2B_BUILD_FLAGS)
	@set -e; \
	mkdir -p "$$HOME/.local/bin"; \
	dst="$$HOME/.local/bin/agy-audit"; \
	if [ -d "$$dst" ] && [ ! -L "$$dst" ]; then \
		echo "ERROR: Refusing to replace directory $$dst" >&2; \
		exit 1; \
	fi; \
	bin_path="$$(pwd)/agy-context-audit/bin/agy-audit"; \
	tmp_lnk="$$HOME/.local/bin/.agy-audit.$$$$.lnk"; \
	trap 'rm -f "$$tmp_lnk"' EXIT INT TERM; \
	ln -s "$$bin_path" "$$tmp_lnk"; \
	if [ -L "$$dst" ] && [ -d "$$dst" ]; then \
		rm -f "$$dst"; \
	fi; \
	mv -f "$$tmp_lnk" "$$dst"; \
	trap - EXIT INT TERM; \
	echo "Symlinked $$dst -> $$bin_path"; \
	echo "Validate and install/refresh the plugin in agy with:"; \
	echo "  agy plugin validate \"$$(pwd)/agy-context-audit\" --strict && agy plugin install \"$$(pwd)/agy-context-audit\" && agy-audit doctor"

check-skills:
	$(NODE) scripts/check-skills.mjs

check-npm:
	$(NODE) scripts/npm-pack.mjs validate
	$(NODE) scripts/npm-pack.mjs verify-pack

test-npm:
	$(NODE) --test tests/npm-cli.test.mjs

audit-supply-chain:
	$(NODE) scripts/audit-security.mjs supply-chain --root "$$(pwd)"

audit-agentshield:
	$(NODE) scripts/audit-security.mjs agentshield --path "$$(pwd)"

verify-repo:
	npm run lint:js
	$(NODE) scripts/check-skills.mjs --strict --require-git
	$(NODE) scripts/audit-security.mjs agentshield
	npm test
	$(NODE) scripts/npm-pack.mjs verify-pack

check-mochan-bar: check-quota-bar check-linear-issues check-host-bridge
	python3 orca-plugins/quota-bar/scripts/build-font.py --check
	node orca-plugins/workflow-relay/scripts/build-panel.mjs --check

test-mochan-bar: test-quota-bar test-linear-issues test-host-bridge

build-mochan-bar: build-quota-bar build-linear-issues build-host-bridge
	python3 orca-plugins/quota-bar/scripts/build-font.py --check
	node orca-plugins/workflow-relay/scripts/build-panel.mjs --check

install-mochan-bar: install-quota-bar install-linear-issues install-host-bridge
	@echo "Inspect and install the unified Mochan Bar plugin with:"
	@echo "  orca plugin inspect \"$$(pwd)/orca-plugins/mochan-bar/plugin\" --json"
	@echo "  orca plugin install \"$$(pwd)/orca-plugins/mochan-bar/plugin\" --json"

check-quota-bar:
	$(E2B_BUILDER) build --skill orca-plugins/quota-bar --mode check-all $(E2B_BUILD_FLAGS)

test-quota-bar:
	$(E2B_BUILDER) build --skill orca-plugins/quota-bar --mode test $(E2B_BUILD_FLAGS)

build-quota-bar:
	$(E2B_BUILDER) build --skill orca-plugins/quota-bar --mode all --bin quota-bar-probe $(E2B_BUILD_FLAGS)

install-quota-bar:
	$(call assert_main_repo)
	$(E2B_BUILDER) build --skill orca-plugins/quota-bar --mode all --bin quota-bar-probe $(E2B_BUILD_FLAGS)
	@set -e; \
	mkdir -p "$$HOME/.local/bin"; \
	dst="$$HOME/.local/bin/quota-bar-probe"; \
	if [ -d "$$dst" ] && [ ! -L "$$dst" ]; then \
		echo "ERROR: Refusing to replace directory $$dst" >&2; \
		exit 1; \
	fi; \
	bin_path="$$(pwd)/orca-plugins/quota-bar/bin/quota-bar-probe"; \
	tmp_lnk="$$HOME/.local/bin/.quota-bar-probe.$$$$.lnk"; \
	trap 'rm -f "$$tmp_lnk"' EXIT INT TERM; \
	ln -s "$$bin_path" "$$tmp_lnk"; \
	if [ -L "$$dst" ] && [ -d "$$dst" ]; then \
		rm -f "$$dst"; \
	fi; \
	mv -f "$$tmp_lnk" "$$dst"; \
	trap - EXIT INT TERM; \
	echo "Symlinked $$dst -> $$bin_path"; \
	echo "Use 'make install-mochan-bar' to install the unified Mochan Bar plugin."

check-dot-bridge:
	$(E2B_BUILDER) build --skill dot-bridge --mode check-all $(E2B_BUILD_FLAGS)

test-dot-bridge:
	$(E2B_BUILDER) build --skill dot-bridge --mode test $(E2B_BUILD_FLAGS)

build-dot-bridge:
	$(E2B_BUILDER) build --skill dot-bridge --mode all --bin dot-bridge $(E2B_BUILD_FLAGS)

install-dot-bridge:
	$(call assert_main_repo)
	$(E2B_BUILDER) build --skill dot-bridge --mode all --bin dot-bridge $(E2B_BUILD_FLAGS)
	@set -e; \
	mkdir -p "$$HOME/.local/bin"; \
	dst="$$HOME/.local/bin/dot-bridge"; \
	if [ -d "$$dst" ] && [ ! -L "$$dst" ]; then \
		echo "ERROR: Refusing to replace directory $$dst" >&2; \
		exit 1; \
	fi; \
	bin_path="$$(pwd)/dot-bridge/bin/dot-bridge"; \
	tmp_lnk="$$HOME/.local/bin/.dot-bridge.$$$$.lnk"; \
	trap 'rm -f "$$tmp_lnk"' EXIT INT TERM; \
	ln -s "$$bin_path" "$$tmp_lnk"; \
	if [ -L "$$dst" ] && [ -d "$$dst" ]; then \
		rm -f "$$dst"; \
	fi; \
	mv -f "$$tmp_lnk" "$$dst"; \
	trap - EXIT INT TERM; \
	echo "Symlinked $$dst -> $$bin_path"

check-linear-issues:
	node orca-plugins/linear-issues/scripts/build-panel.mjs --check
	$(E2B_BUILDER) build --skill orca-plugins/linear-issues --mode check-all $(E2B_BUILD_FLAGS)

test-linear-issues:
	node orca-plugins/linear-issues/scripts/build-panel.mjs --check
	$(E2B_BUILDER) build --skill orca-plugins/linear-issues --mode test $(E2B_BUILD_FLAGS)

build-linear-issues:
	node orca-plugins/linear-issues/scripts/build-panel.mjs --check
	$(E2B_BUILDER) build --skill orca-plugins/linear-issues --mode all --bin linear-issues-probe $(E2B_BUILD_FLAGS)

install-linear-issues:
	node orca-plugins/linear-issues/scripts/build-panel.mjs --check
	$(call assert_main_repo)
	$(E2B_BUILDER) build --skill orca-plugins/linear-issues --mode all --bin linear-issues-probe $(E2B_BUILD_FLAGS)
	@set -e; \
	mkdir -p "$$HOME/.local/bin"; \
	dst="$$HOME/.local/bin/linear-issues-probe"; \
	if [ -d "$$dst" ] && [ ! -L "$$dst" ]; then \
		echo "ERROR: Refusing to replace directory $$dst" >&2; \
		exit 1; \
	fi; \
	bin_path="$$(pwd)/orca-plugins/linear-issues/bin/linear-issues-probe"; \
	tmp_lnk="$$HOME/.local/bin/.linear-issues-probe.$$$$.lnk"; \
	trap 'rm -f "$$tmp_lnk"' EXIT INT TERM; \
	ln -s "$$bin_path" "$$tmp_lnk"; \
	if [ -L "$$dst" ] && [ -d "$$dst" ]; then \
		rm -f "$$dst"; \
	fi; \
	mv -f "$$tmp_lnk" "$$dst"; \
	trap - EXIT INT TERM; \
	echo "Symlinked $$dst -> $$bin_path"; \
	echo "Use 'make install-mochan-bar' to install the unified Mochan Bar plugin."

check-update-advisor:
	$(E2B_BUILDER) build --skill orca-plugins/update-advisor --mode check-all $(E2B_BUILD_FLAGS)

test-update-advisor:
	$(E2B_BUILDER) build --skill orca-plugins/update-advisor --mode test $(E2B_BUILD_FLAGS)

build-update-advisor:
	$(E2B_BUILDER) build --skill orca-plugins/update-advisor --mode all --bin update-advisor-probe $(E2B_BUILD_FLAGS)

install-update-advisor:
	$(call assert_main_repo)
	$(E2B_BUILDER) build --skill orca-plugins/update-advisor --mode all --bin update-advisor-probe $(E2B_BUILD_FLAGS)
	@set -e; \
	mkdir -p "$$HOME/.local/bin"; \
	dst="$$HOME/.local/bin/update-advisor-probe"; \
	if [ -d "$$dst" ] && [ ! -L "$$dst" ]; then \
		echo "ERROR: Refusing to replace directory $$dst" >&2; \
		exit 1; \
	fi; \
	bin_path="$$(pwd)/orca-plugins/update-advisor/bin/update-advisor-probe"; \
	tmp_lnk="$$HOME/.local/bin/.update-advisor-probe.$$$$.lnk"; \
	trap 'rm -f "$$tmp_lnk"' EXIT INT TERM; \
	ln -s "$$bin_path" "$$tmp_lnk"; \
	if [ -L "$$dst" ] && [ -d "$$dst" ]; then \
		rm -f "$$dst"; \
	fi; \
	mv -f "$$tmp_lnk" "$$dst"; \
	trap - EXIT INT TERM; \
	echo "Symlinked $$dst -> $$bin_path"; \
	echo "Review permissions before installing the Orca Desktop plugin:"; \
	echo "  orca plugin install \"$$(pwd)/orca-plugins/update-advisor/plugin\" --json"

check-agents-sync:
	$(E2B_BUILDER) build --skill agents-sync --mode check-all $(E2B_BUILD_FLAGS)

test-agents-sync:
	$(E2B_BUILDER) build --skill agents-sync --mode test $(E2B_BUILD_FLAGS)

build-agents-sync:
	$(E2B_BUILDER) build --skill agents-sync --mode all --bin agents-sync-probe $(E2B_BUILD_FLAGS)

install-agents-sync:
	$(call assert_main_repo)
	$(E2B_BUILDER) build --skill agents-sync --mode all --bin agents-sync-probe $(E2B_BUILD_FLAGS)
	@set -e; \
	mkdir -p "$$HOME/.local/bin"; \
	dst="$$HOME/.local/bin/agents-sync-probe"; \
	if [ -d "$$dst" ] && [ ! -L "$$dst" ]; then \
		echo "ERROR: Refusing to replace directory $$dst" >&2; \
		exit 1; \
	fi; \
	bin_path="$$(pwd)/agents-sync/bin/agents-sync-probe"; \
	tmp_lnk="$$HOME/.local/bin/.agents-sync-probe.$$$$.lnk"; \
	trap 'rm -f "$$tmp_lnk"' EXIT INT TERM; \
	ln -s "$$bin_path" "$$tmp_lnk"; \
	if [ -L "$$dst" ] && [ -d "$$dst" ]; then \
		rm -f "$$dst"; \
	fi; \
	mv -f "$$tmp_lnk" "$$dst"; \
	trap - EXIT INT TERM; \
	echo "Symlinked $$dst -> $$bin_path"; \
	echo "Review and install the macOS launchd service (zero idle memory):"; \
	echo "  agents-sync-probe launchd install --dry-run --json"; \
	echo "  agents-sync-probe launchd install"

check-host-bridge:
	$(E2B_BUILDER) build --skill orca-plugins/host-bridge --mode check-all $(E2B_BUILD_FLAGS)

test-host-bridge:
	$(E2B_BUILDER) build --skill orca-plugins/host-bridge --mode test $(E2B_BUILD_FLAGS)

build-host-bridge:
	$(E2B_BUILDER) build --skill orca-plugins/host-bridge --mode all --bin host-bridge-probe $(E2B_BUILD_FLAGS)
	$(E2B_BUILDER) build --skill orca-plugins/host-bridge --mode release --bin workflow-relay-probe $(E2B_BUILD_FLAGS)

install-host-bridge:
	$(call assert_main_repo)
	$(E2B_BUILDER) build --skill orca-plugins/host-bridge --mode all --bin host-bridge-probe $(E2B_BUILD_FLAGS)
	$(E2B_BUILDER) build --skill orca-plugins/host-bridge --mode release --bin workflow-relay-probe $(E2B_BUILD_FLAGS)
	@set -e; \
	mkdir -p "$$HOME/.local/bin"; \
	for bin_name in host-bridge-probe workflow-relay-probe; do \
		dst="$$HOME/.local/bin/$$bin_name"; \
		if [ -d "$$dst" ] && [ ! -L "$$dst" ]; then \
			echo "ERROR: Refusing to replace directory $$dst" >&2; \
			exit 1; \
		fi; \
		bin_path="$$(pwd)/orca-plugins/host-bridge/bin/$$bin_name"; \
		tmp_lnk="$$HOME/.local/bin/.$$bin_name.$$$$.lnk"; \
		trap 'rm -f "$$tmp_lnk"' EXIT INT TERM; \
		ln -s "$$bin_path" "$$tmp_lnk"; \
		if [ -L "$$dst" ] && [ -d "$$dst" ]; then \
			rm -f "$$dst"; \
		fi; \
		mv -f "$$tmp_lnk" "$$dst"; \
		trap - EXIT INT TERM; \
		echo "Symlinked $$dst -> $$bin_path"; \
	done; \
	echo "Use 'make install-mochan-bar' to install the unified Mochan Bar plugin."

check-x-search:
	$(E2B_BUILDER) build --skill x-search --mode check-all $(E2B_BUILD_FLAGS)

test-x-search:
	$(E2B_BUILDER) build --skill x-search --mode test $(E2B_BUILD_FLAGS)

build-x-search:
	$(E2B_BUILDER) build --skill x-search --mode all --bin x-search $(E2B_BUILD_FLAGS)

install-x-search:
	$(call assert_main_repo)
	$(E2B_BUILDER) build --skill x-search --mode all --bin x-search $(E2B_BUILD_FLAGS)
	@set -e; \
	mkdir -p "$$HOME/.local/bin"; \
	dst="$$HOME/.local/bin/x-search"; \
	if [ -d "$$dst" ] && [ ! -L "$$dst" ]; then \
		echo "ERROR: Refusing to replace directory $$dst" >&2; \
		exit 1; \
	fi; \
	bin_path="$$(pwd)/x-search/bin/x-search"; \
	tmp_lnk="$$HOME/.local/bin/.x-search.$$$$.lnk"; \
	trap 'rm -f "$$tmp_lnk"' EXIT INT TERM; \
	ln -s "$$bin_path" "$$tmp_lnk"; \
	if [ -L "$$dst" ] && [ -d "$$dst" ]; then \
		rm -f "$$dst"; \
	fi; \
	mv -f "$$tmp_lnk" "$$dst"; \
	trap - EXIT INT TERM; \
	echo "Symlinked $$dst -> $$bin_path"; \
	echo "Register the skill directory with:"; \
	echo "  ln -sfn \"$$(pwd)/x-search\" ~/.gemini/config/skills/x-search"

check-session-archive:
	$(E2B_BUILDER) build --skill session-archive --mode check-all $(E2B_BUILD_FLAGS)

test-session-archive:
	$(E2B_BUILDER) build --skill session-archive --mode test $(E2B_BUILD_FLAGS)

build-session-archive:
	$(E2B_BUILDER) build --skill session-archive --mode all --bin session-archive $(E2B_BUILD_FLAGS)

install-session-archive:
	$(call assert_main_repo)
	$(E2B_BUILDER) build --skill session-archive --mode all --bin session-archive $(E2B_BUILD_FLAGS)
	@set -e; \
	mkdir -p "$$HOME/.local/bin"; \
	dst="$$HOME/.local/bin/session-archive"; \
	if [ -d "$$dst" ] && [ ! -L "$$dst" ]; then \
		echo "ERROR: Refusing to replace directory $$dst" >&2; \
		exit 1; \
	fi; \
	bin_path="$$(pwd)/session-archive/bin/session-archive"; \
	tmp_lnk="$$HOME/.local/bin/.session-archive.$$$$.lnk"; \
	trap 'rm -f "$$tmp_lnk"' EXIT INT TERM; \
	ln -s "$$bin_path" "$$tmp_lnk"; \
	if [ -L "$$dst" ] && [ -d "$$dst" ]; then \
		rm -f "$$dst"; \
	fi; \
	mv -f "$$tmp_lnk" "$$dst"; \
	trap - EXIT INT TERM; \
	echo "Symlinked $$dst -> $$bin_path"; \
	echo "Register the skill directory with:"; \
	echo "  mkdir -p ~/.gemini/config/skills && ln -sfn \"$$(pwd)/session-archive\" ~/.gemini/config/skills/session-archive"

check-orca-bot-watchdog:
	$(E2B_BUILDER) build --skill orca-bot-watchdog --mode check-all $(E2B_BUILD_FLAGS)

test-orca-bot-watchdog:
	$(E2B_BUILDER) build --skill orca-bot-watchdog --mode test $(E2B_BUILD_FLAGS)

build-orca-bot-watchdog:
	$(E2B_BUILDER) build --skill orca-bot-watchdog --mode all --bin orca-bot-watchdog $(E2B_BUILD_FLAGS)
	$(E2B_BUILDER) build --skill orca-bot-watchdog --mode release --bin orca-bot-relay $(E2B_BUILD_FLAGS)

install-orca-bot-watchdog:
	$(call assert_main_repo)
	$(E2B_BUILDER) build --skill orca-bot-watchdog --mode all --bin orca-bot-watchdog $(E2B_BUILD_FLAGS)
	$(E2B_BUILDER) build --skill orca-bot-watchdog --mode release --bin orca-bot-relay $(E2B_BUILD_FLAGS)
	@set -e; \
	mkdir -p "$$HOME/.local/bin"; \
	for bin_name in orca-bot-watchdog orca-bot-relay; do \
		dst="$$HOME/.local/bin/$$bin_name"; \
		if [ -d "$$dst" ] && [ ! -L "$$dst" ]; then \
			echo "ERROR: Refusing to replace directory $$dst" >&2; \
			exit 1; \
		fi; \
		bin_path="$$(pwd)/orca-bot-watchdog/bin/$$bin_name"; \
		tmp_lnk="$$HOME/.local/bin/.$$bin_name.$$$$.lnk"; \
		trap 'rm -f "$$tmp_lnk"' EXIT INT TERM; \
		ln -s "$$bin_path" "$$tmp_lnk"; \
		if [ -L "$$dst" ] && [ -d "$$dst" ]; then \
			rm -f "$$dst"; \
		fi; \
		mv -f "$$tmp_lnk" "$$dst"; \
		trap - EXIT INT TERM; \
		echo "Symlinked $$dst -> $$bin_path"; \
	done; \
	echo "Review and install the macOS launchd service (zero idle memory):"; \
	echo "  orca-bot-watchdog doctor --json"; \
	echo "  orca-bot-watchdog launchd install --dry-run --json"; \
	echo "  orca-bot-watchdog launchd install"
