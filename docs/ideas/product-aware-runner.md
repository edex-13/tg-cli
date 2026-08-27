# Product-Aware Runner (`tg.toml`)

## Problem Statement

**How Might we make `tg` a generic runner that works across all TechGrow products — so each product defines its own services in a `tg.toml`, and the CLI auto-discovers them from the current project?**

## Recommended Direction

Move from a single hardcoded product (alimentación) to a per-project model. Each product root gets a `tg.toml` that defines its services — aliases, directories, ports, runners, core/gate flags. The CLI walks up from the working directory to find the nearest `tg.toml` and uses it as the service registry.

Global `config.toml` (`%APPDATA%\tg\config.toml`) stays for user preferences only: developer name, git settings, branch defaults. Service definitions live in the product.

`tg config` generates a starter `tg.toml` with all detected services when run inside a product directory. The hardcoded 14-service list in `services.rs` becomes the backward-compatible fallback when no `tg.toml` is found — zero breaking changes for existing users.

This is the same pattern as `docker-compose.yml`, `turbo.json`, or `pnpm-workspace.yaml` — the project defines its own services, the tool reads them.

## Key Assumptions to Validate

- [ ] **Devs will create/edit `tg.toml`** — Test: ship, then ask if anyone customizes their product's service list within 2 weeks. If not, `tg config` needs to auto-generate from directory scanning.
- [ ] **Walking up from cwd is the right discovery mechanism** — Alternative: always look in a fixed relative path from the git root. Test: ship walk-up, watch if anyone gets confused about which `tg.toml` is being used. Add `tg --project-path` flag if needed.
- [ ] **The schema stays minimal** — If `tg.toml` grows to include health check paths, custom runners, dependency graphs, JVM args per service, it becomes a DSL. Test: initial schema is alias + dir + port + runner + core + gate + env. Resist adding more until a real need appears.
- [ ] **Separation of global config vs project config is clean** — User prefs (name, git) in global, services in project. Test: no one needs to override a service port globally (if they do, the model breaks).

## MVP Scope

**In:**

- `tg.toml` schema: `[services.<alias>]` with dir, port, runner, core, gate, env
- Config discovery: walk up from cwd to find `tg.toml`
- `services.rs` reads from tg.toml, falls back to hardcoded list
- `tg config` generates `tg.toml` with detected services in current directory
- Backward compatibility: no `tg.toml` = hardcoded list works as before

**Out:**

- Profiles / named groups (not needed, state.json remembers last selection)
- Per-service custom runners (all services use mvn/npm, premature until a real need)
- Interactive service picker (deferred)
- Removing hardcoded fallback (that's the next step, not this one)
- Product switching command (`tg product`) — auto-detection from cwd is enough for now
- Migrating global config.toml settings (heap, tasks) to tg.toml — keep them separate

## Not Doing (and Why)

- **Product switcher command** — Auto-detection from cwd is enough. If you're in `apps/empresas/...`, the CLI finds `apps/empresas/tg.toml`. No explicit switching needed.
- **Shared service catalog across products** — You said no overlap. Defining services per-product is simpler than a shared catalog with per-product overrides.
- **Custom runners in TOML** — All 14+ services use `mvn spring-boot:run` or `npm start`. Adding runner config is premature until a service actually needs a different runner.
- **Health check config in TOML** — Gates already handle startup ordering. The health endpoint is always `/actuator/health` for Maven services. Don't generalize until needed.
- **Migrating heap/tasks/front_serve to tg.toml** — Those are user prefs, not product config. Keep them in global config.toml.

## Open Questions

- Should `tg.toml` be committed to the repo (shared by all devs on that product) or gitignored (per-machine)?
- What happens when `tg.toml` defines a service whose directory doesn't exist on disk? Silent skip or error?
- Should `tg config` prompt "which services do you use?" or auto-detect from directory names?
