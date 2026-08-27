# Task List: Product-Aware Runner (`tg.toml`)

## Task 1: Create `src/modules/project_config.rs`

**Description:** New module that defines the `tg.toml` schema, parses it, and discovers it by walking up from the current working directory. This is the foundation — everything else depends on it.

**Acceptance criteria:**
- [x] `ProjectConfig` struct with `services: IndexMap<String, ServiceConfig>` field
- [x] `ServiceConfig` struct with fields: `dir`, `port`, `runner`, `core`, `gate`, `env` (all with sensible defaults via `#[serde(default)]`)
- [x] `discover(cwd: &Path) -> Option<PathBuf>` walks up from cwd, returns path to nearest `tg.toml`
- [x] `load(path: &Path) -> Result<ProjectConfig>` parses the TOML file
- [x] `load_from_cwd() -> Option<ProjectConfig>` combines discover + load
- [x] Runner enum serializes as `"maven"` / `"npm"` / `"storybook"` in TOML
- [x] Unit tests for discovery (walk-up finds correct file), parsing (round-trip), and defaults

**Verification:**
- [x] Tests pass: `cargo test project_config`
- [x] Build succeeds: `cargo build`
- [x] Manual check: create a test `tg.toml` in a temp directory, verify parsing works

**Dependencies:** None

**Files likely touched:**
- `src/modules/project_config.rs` (new)

**Estimated scope:** Medium: 1 new file, ~150 lines

---

## Task 2: Modify `src/modules/services.rs` — Dynamic service loading

**Description:** Convert `Service` from `Copy` + `&'static str` to `Clone` + `String` so it can be loaded from TOML. Add `init()` function that loads services from `tg.toml` (via `project_config`), falling back to the hardcoded list. Update all public functions (`all()`, `core()`, `optional()`, `resolve()`, `names()`, `in_startup_order()`) to use internal dynamic state instead of the hardcoded `SERVICES` const.

**Acceptance criteria:**
- [x] `Service` derives `Clone` (remove `Copy`), fields change from `&'static str` to `String`
- [x] `Runner` and `Root` enums keep their current derives
- [x] `SERVICES` const is kept as `HARDCODED_SERVICES` (private) for fallback
- [x] `TENANT` const becomes `fn tenant() -> Service` (dynamic)
- [x] `init(project_root: Option<&Path>)` loads from tg.toml or falls back to hardcoded
- [x] `all()`, `core()`, `optional()`, `names()` read from the initialized state
- [x] `resolve()` and `resolve_all()` search the dynamic list
- [x] `in_startup_order()` preserves the order from the loaded services
- [x] `EXTRA_ALIASES` still works for synonyms
- [x] All existing tests updated to work with `String` fields and still pass

**Verification:**
- [x] Tests pass: `cargo test services`
- [x] Build succeeds: `cargo build`
- [x] Manual check: without tg.toml, `services::all()` returns the 14 hardcoded services

**Dependencies:** Task 1

**Files likely touched:**
- `src/modules/services.rs`

**Estimated scope:** Medium: 1 file, ~200 lines changed

---

## Task 3: Register new module

**Description:** Add `project_config` to the module tree so it's accessible from the rest of the crate.

**Acceptance criteria:**
- [x] `src/modules/mod.rs` includes `pub mod project_config;`
- [x] Build succeeds with no unused module warnings

**Verification:**
- [x] Build succeeds: `cargo build`

**Dependencies:** Task 1

**Files likely touched:**
- `src/modules/mod.rs`

**Estimated scope:** XS: 1 line change

---

## Task 4: Update `src/main.rs` — Initialize services at startup

**Description:** Call `services::init()` before command dispatch so all commands see the loaded services. Pass the current directory as the starting point for tg.toml discovery.

**Acceptance criteria:**
- [x] `services::init(None)` (or with cwd) is called in `run()` before the match on `cli.command`
- [x] Initialization happens once, before any command runs
- [x] If tg.toml is found, a brief info message is printed (e.g., "Proyecto: empresas")
- [x] If no tg.toml is found, no message (silent fallback)

**Verification:**
- [x] Build succeeds: `cargo build`
- [x] Tests pass: `cargo test`
- [x] Manual check: run `tg up --dry-run` from inside a product with tg.toml — verify services come from TOML

**Dependencies:** Task 2, Task 3

**Files likely touched:**
- `src/main.rs`

**Estimated scope:** S: 1 file, ~15 lines changed

---

## Task 5: Update `src/context.rs` — Expose project config

**Description:** Add the discovered `ProjectConfig` (and its path) to `AppContext` so commands can access it. This is needed for `config_cmd` to know the product root and for `up_cmd` to pass the correct roots.

**Acceptance criteria:**
- [x] `AppContext` gains `project_config: Option<ProjectConfig>` and `project_root: Option<PathBuf>`
- [x] `AppContext::new()` initializes these from `project_config::load_from_cwd()`
- [x] Getter methods: `project_config() -> Option<&ProjectConfig>`, `project_root() -> Option<&Path>`
- [x] Existing `config()` method unchanged

**Verification:**
- [x] Build succeeds: `cargo build`
- [x] Tests pass: `cargo test`

**Dependencies:** Task 1, Task 3

**Files likely touched:**
- `src/context.rs`

**Estimated scope:** S: 1 file, ~30 lines changed

---

## Task 6: Update `src/commands/up_cmd.rs` — Use dynamic services

**Description:** Remove the hardcoded `SERVICES` constant (the interactive picker list). Use `services::all()` and `services::core()` from the dynamic state. Update `resolve_selection()` to work with the dynamic service list. Ensure `--all`, `--core`, `--with`, `--only` flags all work with dynamic services.

**Acceptance criteria:**
- [x] `SERVICES` constant removed (was the interactive picker alias list)
- [x] `resolve_selection()` uses `services::all()`, `services::core()`, etc. from dynamic state
- [x] Interactive picker lists services from `services::optional()` (dynamic)
- [x] `--all` returns `services::all()` (dynamic)
- [x] `--core` returns `services::core()` (dynamic)
- [x] `--with` and `--only` resolve against dynamic services
- [x] `--dry-run` mode shows correct service list from tg.toml
- [x] Tests updated and passing

**Verification:**
- [x] Tests pass: `cargo test up_cmd`
- [x] Build succeeds: `cargo build`
- [x] Manual: `tg up --all --dry-run` with tg.toml — verify it lists services from TOML
- [x] Manual: `tg up --core --dry-run` — verify core services from TOML
- [x] Manual: `tg up --dry-run` (no tg.toml) — verify hardcoded fallback

**Dependencies:** Task 2, Task 4

**Files likely touched:**
- `src/commands/up_cmd.rs`

**Estimated scope:** M: 1 file, ~80 lines changed

---

## Task 7: Update `src/commands/config_cmd.rs` — Generate tg.toml

**Description:** When `tg config` is run inside a product directory (one that contains `svc-*`, `servicio-*`, `servidor-*`, `app-*` subdirectories), generate a `tg.toml` in that directory with all detected services. The wizard should detect the product root and offer to create the file.

**Acceptance criteria:**
- [x] After saving global config.toml, detect if cwd is inside a product directory
- [x] If product directory detected: scan for service directories (same prefix convention as repo discovery)
- [x] Generate `tg.toml` with `[services.<alias>]` entries for each detected service
- [x] Alias is derived from directory name (e.g., `svc-servidor-configuracion` → `configuracion`)
- [x] Port is not auto-detected (left as `null` or omitted — the user fills it in)
- [x] `runner` defaults to `"maven"` for backend, `"npm"` for frontend
- [x] `core` and `gate` default to `false`
- [x] Show the generated file to the user and ask for confirmation before writing
- [x] If `tg.toml` already exists, ask if user wants to overwrite

**Verification:**
- [x] Build succeeds: `cargo build`
- [x] Manual: `tg config` inside `apps/empresas/` — verify tg.toml is generated with correct services
- [x] Manual: `tg config` outside any product — verify no tg.toml is generated

**Dependencies:** Task 1, Task 5

**Files likely touched:**
- `src/commands/config_cmd.rs`

**Estimated scope:** M: 1 file, ~100 lines added

---

## Task 8: Update `src/cli.rs` — Add `--project` flag

**Description:** Add a `--project` flag to `UpArgs` (and possibly as a global flag) that overrides tg.toml discovery. Useful when you want to run a different product's services from anywhere.

**Acceptance criteria:**
- [x] `--project <PATH>` flag on `UpArgs` (or global)
- [x] When provided, `services::init()` uses this path instead of walk-up discovery
- [x] Path can be to a `tg.toml` file or a directory containing one
- [x] Error message if the path doesn't contain a valid `tg.toml`

**Verification:**
- [x] Build succeeds: `cargo build`
- [x] Tests pass: `cargo test`
- [x] Manual: `tg up --project ../../apps/empresas --dry-run` — verify it reads empresas' tg.toml

**Dependencies:** Task 4

**Files likely touched:**
- `src/cli.rs`
- `src/main.rs` (pass the flag to init)

**Estimated scope:** S: 2 files, ~25 lines changed

---

## Checkpoint: Foundation (After Tasks 1-3)
- [x] `cargo build` succeeds
- [x] `cargo test` passes (all existing tests)
- [x] New `project_config` tests pass
- [x] Manual: create a test `tg.toml`, verify parsing

## Checkpoint: Core Flow (After Tasks 4-6)
- [x] `cargo build` succeeds
- [x] `cargo test` passes
- [x] `tg up --dry-run` works with tg.toml
- [x] `tg up --all --dry-run` lists correct services
- [x] `tg up --core --dry-run` lists core services
- [x] Fallback to hardcoded works when no tg.toml

## Checkpoint: Complete (After Tasks 7-8)
- [x] All acceptance criteria met
- [x] `cargo test` passes
- [x] `tg config` generates tg.toml in product directories
- [x] `tg up --project /path --dry-run` works
- [x] Ready for review
