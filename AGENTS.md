# Agent instructions

Read [CLAUDE.md](CLAUDE.md) for the full project architecture, conventions, and
design rules.

## Non-negotiable workflow & safety rules

- **Never edit the real database by hand.** The live app data lives under
  `~/.local/share/xyz.aakwsp.job-trackwsp`.
- **Test data and migration changes on a copy.** Set `DATA_DIR` in `.env` to a
  separate folder (or use a temp folder in unit tests) so worktree lanes
  (`jt-a`, `jt-b`, etc.) never touch the real database.
- **One branch per issue**, named `moshi/jt-<n>`, with commits formatted as
  `moshi/jt-<n>: <lowercase summary>`.
- **Run the same checks as CI before pushing** (`.github/workflows/ci.yml`, job
  `check`):
  ```bash
  cd frontend && npm run build && npx oxlint
  cd src-tauri && cargo test && cargo clippy -- -D warnings
  ```
