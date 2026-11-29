# Domain docs

Layout: **single-context**.

- `GLOSSARY.md` (repo root): canonical domain terms and their meanings.
- `docs/adr/NNNN-title.md`: architecture decision records.
- Supporting context: `docs/architecture.md` and module specs in `docs/specs/`.

Consumer rules:
- Read `GLOSSARY.md` before naming things; use its terms in code, issues, and docs.
- Check `docs/adr/` before changing architecture; don't silently contradict an accepted ADR — propose a superseding one.
- If a file doesn't exist yet, proceed without it; create it only when a skill (e.g. `domain-modeling`) needs to record something.
