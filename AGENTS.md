## Agent skills

### Issue tracker

Issues are tracked in GitHub Issues for `zeodao/ADeck` via the `gh` CLI. See `docs/agents/issue-tracker.md`.

### Domain docs

Single-context: one `GLOSSARY.md` + `docs/adr/` at the repo root. See `docs/agents/domain.md`.

### Merge conflicts

When an integration branch conflicts with `target_branch`, only whitelisted documentation files
(`.gitignore`, `GLOSSARY.md`, `docs/STATUS.md`) may be auto-resolved by union; everything else
requires the Commander. Follow `docs/merge-conflict-policy.md`.
