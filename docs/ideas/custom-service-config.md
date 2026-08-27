# Custom Service Configuration

## Problem Statement

**How Might we let developers choose which services to run and configure them per-machine — without recompiling the CLI or starting all 14 services every time?**

## Recommended Direction

Add a `[services]` section to `config.toml` where each service is defined with its alias, directory, port, and optional properties (core, gate, env). The hardcoded 14-service list in `services.rs` becomes the fallback when the section is missing — zero breaking changes.

`tg config` generates the full services section with all 14 defaults on first run. From there, devs edit config.toml to add/remove/reconfigure services. `tg up` reads from config.toml first, falls back to hardcoded. A new `--services` flag on `tg up` lets you filter at runtime without editing config: `tg up --services auth,gateway,front`.

This is the pragmatic step toward "Config as Code" — the config.toml becomes the source of truth, and the hardcoded list is just the bootstrap default.

## Key Assumptions to Validate

- [ ] **Devs will actually edit config.toml** — Test: after shipping, check if anyone customizes their services list within 2 weeks. If not, the wizard needs to prompt for service selection during `tg config`.
- [ ] **`tg config` generating defaults is enough** — If no one runs `tg config` or the generated section is too verbose, adoption stalls. Test: ship, then watch if the feature gets used.
- [ ] **The schema stays flat and simple** — If service config grows to include health check paths, custom runners, JVM args per service, it becomes a DSL. Test: keep the initial schema to alias + directory + port + core + gate + env. Resist adding more.
- [ ] **`--services` flag is the right UX for runtime filtering** — Alternative: interactive multi-select prompt. Test: ship `--services` first, add `--interactive` later if needed.

## MVP Scope

**In:**

- `[services]` section in config.toml (alias, directory, port, core, gate, env)
- `Config` struct extended to parse services from TOML
- `services.rs` reads from config, falls back to hardcoded list
- `tg config` wizard generates the services section with all 14 defaults
- `tg up --services a,b,c` flag to filter which services to start
- Backward compatibility: existing config.toml without `[services]` works exactly as before

**Out:**

- Profiles / named groups (not needed, state.json already remembers last selection)
- Per-service JVM args in config (heap is already configurable via `[heap]`)
- Interactive service picker (deferred — `--services` flag is enough for now)
- Removing the hardcoded list entirely (that's the next step, not this one)
- Service dependency ordering (gates already handle this)

## Not Doing (and Why)

- **Profiles / named groups** — state.json already remembers last selection. Named groups add config surface for a problem that doesn't exist.
- **Per-service custom runners** — The 14 services all use `mvn spring-boot:run` or `npm start`. Adding custom runner config is premature until a service actually needs it.
- **Interactive service picker** — `--services` flag + config.toml is enough. Interactive adds UX complexity and is slower for power users.
- **Removing hardcoded fallback** — Breaking change for anyone without `[services]` in their config. Let it ride as the default, remove later.
- **Service dependency graph in config** — Gates already handle startup ordering. Formalizing a DAG in TOML is over-engineering for 2 gate services.

## Open Questions

- Should `tg config` prompt "which services do you use daily?" and only add those, or add all 14 and let devs trim?
- Should `--services` also accept exclusions like `--services all --skip-inventarios`?
- What happens when config.toml defines a service that doesn't exist on disk? Silent skip or error?
