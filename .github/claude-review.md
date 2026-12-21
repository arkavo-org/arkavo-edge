<!-- Guidance for .github/workflows/claude-code-review.yml, read from the base branch. -->

# Review guidance: arkavo-edge

Read AGENTS.md and CLAUDE.md. "Core Development Rules" and "Architecture & Tech Stack" are rules.

- Tool execution, sandboxing and environment filtering fail closed. Check that a new tool or
  subprocess cannot receive withheld credentials.
- Personal data and secrets are scrubbed on every path to a model, log or peer, not only the main one.
- Delegation and peer identity: unverified or missing keys grant nothing. Development escape hatches
  stay off by default.
- `rustls` only; no OpenSSL. The default Windows build has no C++ dependency.
- A bug fix needs a regression test.
- Pull requests are often stacked. Review only this layer, and do not report what a lower or later
  layer provides.
