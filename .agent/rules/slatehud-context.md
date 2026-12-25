---
trigger: always_on
---
# SlateHUD Workspace Context

1. Always read `AGENTS.md` at the start of a task and use its Task → File Routing Table to open the right files first.
2. Consult `docs/ARCHITECTURE.md` for crate maps, threading/idle design, config/layout pipelines, and change playbooks before scanning source directories.
3. Follow all 5 guardrails in `AGENTS.md`: `#![forbid(unsafe_code)]` in `slate-core` and `slate-app` (all `unsafe` RAII-wrapped in `slate-win32`), 0 FPS / 0% idle overhead, zero DWM acrylic/blur, zero shell spawns inside Rust crates, and never block the GPUI UI thread (use background threads + `cx.defer(...)`).
4. Build and test offline with MSVC (`vcvars64.bat`): `cargo test --offline`, `cargo build --workspace --release --offline`, and `.\deploy.ps1` / `.\deploy.ps1 -Build`.
5. Keep `AGENTS.md` and `docs/ARCHITECTURE.md` updated in the same change whenever files, config fields, cards, tabs, or threading/guardrail patterns change; reference symbols by file path + Rust symbol name (no line numbers).
