# Implementation Plan: Product-Aware Runner (`tg.toml`)

## Overview

Make `tg` a generic runner that works across all TechGrow products. Each product root gets a `tg.toml` defining its services. The CLI walks up from cwd to find it, reads the service definitions, and uses them instead of the hardcoded 14-service list. The hardcoded list becomes the backward-compatible fallback when no `tg.toml` is found.

## Architecture Decisions

1. **`tg.toml` at product root** — Same pattern as `docker-compose.yml` / `turbo.json`. The project defines its own services. Global `config.toml` stays for user prefs only.

2. **Walk up from cwd** — Discovery mechanism: start at cwd, walk up parent directories until `tg.toml` is found. Simple, no fixed paths, works regardless of where the developer stands in the directory tree.

3. **Hardcoded list as fallback** — When no `tg.toml` exists, the current 14-service list works exactly as before. Zero breaking changes. This is the migration path: existing users don't notice, new products opt in.

4. **`Service` struct becomes `Clone`** — Currently `Copy` because it's a `const`. With dynamic loading from TOML, it needs to be `Clone` (and the `&'static str` fields become `String`). This is the biggest structural change.

5. **`services.rs` gets internal state** — A `LazyLock<Vec<Service>>` (or similar) holds the loaded services. Public functions (`all()`, `core()`, `resolve()`) read from this state. `init()` is called once at startup from `main.rs`.

## Task List

### Phase 1: Foundation

- [x] **Task 1:** Create `src/modules/project_config.rs` — tg.toml schema, parsing, and walk-up discovery
- [x] **Task 2:** Modify `src/modules/services.rs` — Make `Service` cloneable, add `init()` that loads from tg.toml with hardcoded fallback, update all public functions to use dynamic state
- [x] **Task 3:** Update `src/modules/mod.rs` — Register the new `project_config` module

### Checkpoint: Foundation
- [x] `cargo build` succeeds
- [x] `cargo test` passes (existing tests still work with hardcoded fallback)
- [x] Manual: create a `tg.toml` in a test directory, run `tg up --dry-run`, verify services are read from TOML

### Phase 2: Integration

- [x] **Task 4:** Update `src/main.rs` — Call `services::init()` at startup before command dispatch
- [x] **Task 5:** Update `src/context.rs` — Add `project_config` to `AppContext`, expose it for commands
- [x] **Task 6:** Update `src/commands/up_cmd.rs` — Remove hardcoded `SERVICES` constant, use `services::all()` from dynamic state

### Checkpoint: Core Flow
- [x] `cargo build` succeeds
- [x] `cargo test` passes
- [x] Manual: `tg up --dry-run` works with both tg.toml and fallback
- [x] Manual: `tg up --all --dry-run` lists correct services from tg.toml

### Phase 3: Config Generation

- [x] **Task 7:** Update `src/commands/config_cmd.rs` — Generate `tg.toml` when run inside a product directory
- [x] **Task 8:** Update `src/cli.rs` — Add `--project` flag to `UpArgs` for explicit tg.toml path override

### Checkpoint: Complete
- [x] All acceptance criteria met
- [x] `cargo test` passes
- [x] Manual: `tg config` generates tg.toml with detected services
- [x] Manual: `tg up --project /path/to/tg.toml --dry-run` works
- [x] Ready for review

## Risks and Mitigations

| Risk | Impact | Mitigation |
|------|--------|------------|
| `Service` becomes `Clone` + `String` — performance impact on hot paths | Low | Services are loaded once, used by reference. `Clone` is only for returning from functions. No hot loop. |
| TUI hardcodes service count or aliases | Medium | Grep for hardcoded service names in tui.rs. The TUI already uses `services::all()` — should be fine. |
| Tests use hardcoded service aliases | Low | Tests call `services::resolve("pos")` etc. These will work as long as tg.toml defines the same aliases, or the fallback is used. |
| `services::TENANT` is a `const` — can't be dynamic | Medium | Convert TENANT to a function or include it in the tg.toml schema. Tenant is special (no port, runs to completion). |
| Walk-up discovery finds wrong `tg.toml` in nested repos | Low | Document: `tg.toml` should be at the product root, not inside individual service repos. |

## Open Questions

- Should `tg.toml` be committed to the repo (shared) or gitignored (per-machine)? **Recommendation: committed.** It defines the product's services — every dev on that product needs the same list.
- What happens when `tg.toml` defines a service whose directory doesn't exist? **Recommendation: warn and skip.** Don't fail the entire stack because one service's folder is missing.
- Should `tg config` auto-detect services from directory names or prompt? **Recommendation: auto-detect first, then prompt to confirm.** Same pattern as the current repo discovery.
