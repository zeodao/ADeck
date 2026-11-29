# Issue tracker: Local Markdown

Issues for this repo live as local Markdown files under `.scratch/<feature-slug>/`. Until the
project has runnable code, these files are the tracker — no remote tracker, no claim, no sync.

- Spec: `.scratch/<feature-slug>/spec.md`
- Tickets: `.scratch/<feature-slug>/issues/<NN>-<slug>.md`

Each ticket file carries:

- `# NN: <title>`
- `**Status:** <status>` — one of `needs-triage`, `needs-info`, `ready-for-agent`,
  `ready-for-human`, `wontfix`, `resolved`
- `**Blocked by:** <ticket numbers>` or `—` when unblocked

Operations:

- Create: write a new `issues/<NN>-<slug>.md` file.
- Read: read the file.
- List: list `issues/*.md`.
- Comment: append under a `## Comments` section in the ticket file.
- Close: set `**Status:** resolved` and append `merge SHA: <sha>` under `## Comments`.

Ticket files are the truth layer: status writes go to these files, never to a remote tracker.
Worktree coders read them through absolute main-repo paths.

PRs as a request surface: **off**.
