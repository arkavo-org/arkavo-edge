# SwarmKit

Each agent in your swarm sees only the data its role permits.

Most agent frameworks treat the swarm as one trust boundary. SwarmKit pushes the boundary inward: every role declares its own TDF Attribute Release Policy, and the orchestrator constructs role-scoped policies before any data reaches the role.

## What it is

A SwarmKit is a YAML manifest that declares roles, per-role agent provisioning, per-role TDF attribute-release policies, an evaluation rubric, and completion rules. The runtime takes the manifest, builds one Agent Runtime Policy (ARP) per role, and isolates per-role state (DecisionTrace, PolicyCache) at flight launch. Skills are inline-signed (ed25519 over BLAKE3 of canonical content); the runtime verifies signatures eagerly when `LaunchOptions::resolver_config` is set.

Three subsystems:

- **Manifest** (`arkavo-swarmkit` crate) — parser + cross-block validator. `kit.id` is BLAKE3 of the JCS-canonical manifest with `kit.id` and `provenance.signatures` stripped — content-addressed.
- **Runtime** (`arkavo-swarmkit-runtime` crate) — `SwarmFlight::launch` builds per-role ARP runtimes, isolates DecisionTrace + PolicyCache, optionally resolves and verifies skill signatures via the `PublicKeyResolver` trait. Production resolver: `DidWebPublicKeyResolver` (`did:web` only in this MVP, sync via `ureq`).
- **Gateway integration** (`arkavo-agui` crate) — `ARKAVO_SWARMKIT_PATH` env var auto-launches a kit when the AG-UI gateway boots, which happens under `arkavo ui`; the AG-UI panel surfaces every role under `flight:<flight_id>:<role_id>`.

## A single agent is a one-role kit

There is no separate single-agent config format — running one agent means authoring a kit with exactly one entry in `roles`. `arkavo agent -c <kit> [-p <port>]` runs it directly; multi-role kits add `-n <role-id>` to pick which role a given process runs. `arkavo kit init <name>` scaffolds this minimal shape; see `examples/01-hello-world/hello-agent.swarmkit.yaml` for a complete single-role kit.

A role's `agent_provisioning.model` picks the model `arkavo agent` runs it on, local or cloud. A local edge model is a family/size pair (`family: ministral`, `size: 3B`); any other model the router knows, cloud models included, is its router id as the family with no size (`family: gpt-6-astra`, `family: kimi-k2.5`). Naming a cloud model counts as consent to use it under the kit's `runtime.cloud_policy`. `arkavo agent` refuses to start a kit whose role names a model the router does not know, and `arkavo kit validate` fails on one.

Four example kits in the repository's `examples/` directory, each with its own README:

| Kit | Domain | Roles |
|---|---|---|
| [campaign-kit](../examples/campaign-kit/README.md) | Marketing | analyst → copy → critic |
| [code-review-kit](../examples/code-review-kit/README.md) | Developer | reviewer → security_auditor → test_writer |
| [vrm-production-kit](../examples/vrm-production-kit/README.md) | Creative | prompt_designer → vrm_assembler → validator |
| [compliance-kit](../examples/compliance-kit/README.md) | Regulated | pii_classifier → policy_enforcer → auditor |

## Why role-boundary trust matters

The compliance-kit demonstrates per-role TDF policy enforcement concretely. Three roles share `clearance/restricted + jurisdiction/us-ca`, but only the `auditor` carries `audit_authority/true`:

| role | attributes |
|---|---|
| `pii_classifier` | `role/pii_classifier`, `clearance/restricted`, `jurisdiction/us-ca` |
| `policy_enforcer` | `role/policy_enforcer`, `clearance/restricted`, `jurisdiction/us-ca` |
| `auditor` | `role/auditor`, `clearance/restricted`, `jurisdiction/us-ca`, **`audit_authority/true`** |

The runtime's `role_policy()` (in `crates/arkavo-swarmkit-runtime/src/tdf.rs`) translates each role's `tdf_attribute_release_policy` block into an OpenTDF `Policy` via `arkavo_tdf::PolicyBuilder`. It is exercised by the runtime crate's tests; the `arkavo ui` and `arkavo agent` launch paths do not call it yet (see [What a kit launch does today](#what-a-kit-launch-does-today)). The rest of this section describes the design those policies implement. The Key Access Service (KAS) enforces these policies at unwrap time. Even if the orchestrator (compromised or not) tries to hand the auditor's data to another role, the rewrap fails — the trust boundary is no longer "outside the swarm vs. inside" but "between any two roles within the swarm."

This is structurally different from agent-level access control, which gates access *to the orchestrator*. SwarmKit gates access *per role*. A compromised single role cannot exfiltrate other roles' data because the policy is enforced cryptographically before the data ever reaches it.

Ecosystem ties:

- **TØR-G** ([torg-decision spec](https://github.com/arkavo-org/specifications/tree/main/torg-decision)) for decision provenance — every per-role outcome lands in a DecisionTrace that can feed a TØR-G stream.
- **OpenTDF** ([opentdf.io](https://opentdf.io)) — the policy enforcement substrate. SwarmKit constructs OpenTDF `Policy` objects per role; KAS enforces them.
- **DIF/ToIP DID resolution** — currently `did:web` only via `DidWebPublicKeyResolver`; trait-extensible to `did:key`/`did:plc` (one new file per method).

## How to run it

The example kits live in the repository's `examples/` directory. Homebrew, the `.pkg`, the `.deb`, and the release archives install only the `arkavo` binary, so clone the repository to get them:

```bash
git clone https://github.com/arkavo-org/arkavo-edge.git
cd arkavo-edge
```

With only the binary installed, `arkavo kit init <name>` is the starting point; see [Author your own kit](#author-your-own-kit).

### What a kit launch does today

Launching a kit into the gateway (`ARKAVO_SWARMKIT_PATH=<kit> arkavo ui`) parses the manifest and builds, for each role:

- an Agent Runtime Policy (ARP) runtime, made of a policy cache, an adaptation engine, and a decision trace, derived from the role's `agent_provisioning` and the kit's `constraints.global_budget`;
- the role's resolved skills;
- an entry in the AG-UI ARP panel under `flight:<flight_id>:<role_id>`.

It does not:

- spawn a process or load a model for any role;
- execute `handoffs` or pass work from one role to the next;
- apply the `evaluation` rubric or the `completion` rules;
- take the kit's `inputs` or write its `deliverables` (their `type` accepts `text`, `json`, `binary`, `tdf-ref`, `iroh-ticket`);
- build the roles' TDF attribute-release policies;
- enforce skill signatures, unless `ARKAVO_SWARMKIT_VERIFY=required` is set. By default signatures are parsed and not enforced, because the example kits are signed with a local development key.

A launched kit is a set of per-role policy and audit records that you can inspect in the panel. To run the roles, start each one as an agent, as shown below. Handoffs are executed there, for kits whose topology is `pipeline`: see [Run a pipeline](#run-a-pipeline).

### Validate

```bash
arkavo kit validate examples/compliance-kit/compliance-kit.swarmkit.yaml
```

`arkavo kit validate` accepts several paths. For a `pipeline` kit it prints the roles in running order and the role to send requests to. It fails on an expired kit, on a `kit.id` that does not match the manifest, and on a role that names a model the router does not know. It fails on a `pipeline` kit whose handoffs are not lines of roles: a role that hands off to more than one role, a role that receives from more than one, or handoffs that form a cycle. It also lists the manifest controls that are declared but not enforced on the `arkavo agent -c` path; for a `pipeline` kit the list leaves out what a pipeline run carries out.

### Load a kit into the gateway

```bash
ARKAVO_SWARMKIT_PATH=examples/compliance-kit/compliance-kit.swarmkit.yaml arkavo ui
```

Roles surface in the AG-UI ARP panel. This applies to builds with the web renderer (Homebrew, the `.deb`, and the release archives). The macOS `.pkg` build opens a native window and does not start the gateway, so it does not load the kit.

Bare `arkavo` does not start the gateway either. With `ARKAVO_SWARMKIT_PATH` set it runs the kit's first role as a single agent.

### Run the roles as agents

Each role runs as its own process. Start one per role, each on its own port:

```bash
arkavo agent -c examples/compliance-kit/compliance-kit.swarmkit.yaml -n pii_classifier -p 8341
arkavo agent -c examples/compliance-kit/compliance-kit.swarmkit.yaml -n policy_enforcer -p 8342
arkavo agent -c examples/compliance-kit/compliance-kit.swarmkit.yaml -n auditor -p 8343
```

`-n` takes a role `id` from the manifest; without it the first role runs. Each process takes the role's id, model, and skill instructions, and the kit-level `runtime` block (`listen`, `mdns`, `mode`, `mcp_servers`, `preflight`, `cloud_policy`). The role's `isolation`, network egress, budget, `inference`, `context`, and `mcp_tools` grant fields are not enforced on this path. One grant is read: a role that lists `mcp_tools` grants hosts local image generation only when they include `image_generation` (ASSET-010), so several roles of one kit can run on one Mac with one of them generating.

Send a running role work with `arkavo chat --agent-id <role-id>` or `arkavo task --agent-id <role-id> '<task>'`.

By default an agent announces itself over mDNS and listens on every interface, so the machines it is announced to, this one included, can reach it. The agent's RPC endpoint is not authenticated yet, so run it on networks you trust. A kit with `runtime.mdns: false` listens on loopback unless it names an address.

`--bind 127.0.0.1` keeps an agent on this machine: it listens on loopback and is not announced over mDNS, so other agents, `arkavo chat --agent-id` and `arkavo task --agent-id` cannot find it. A kit can pin an address with `runtime.listen`:

```yaml
runtime:
  listen: "127.0.0.1:0"   # this machine only; -p still sets the port
```

`--bind <address>` overrides the host the kit names, and says so on stderr. Without a port in the address it keeps the port that `-p` or `runtime.listen` selects; `--bind 127.0.0.1:8343` names both. `--trust` shows the agent's authorization QR code and does not change where it listens.

### Give roles to agents already running

`arkavo kit apply <kit>` hands a kit's roles to agents that are already running on the network, instead of starting each role by hand. It implements SwarmKit draft-02 §7 (arkavo-org/specifications#8); behavior is in `specs/arkavo-edge/swarmkit-delegation.spec.yaml`.

```bash
arkavo agent                                  # on each machine, without a kit
arkavo kit apply image-swarm.swarmkit.yaml    # on the machine that orchestrates
```

- **Who orchestrates.** The orchestrator is the identity key of the host that runs `kit apply`, printed on its first line. Each role travels in an envelope signed with that key, addressed to one agent's own key, valid for `--days` (7 by default, at most 30, never past `kit.expires`).
- **Who takes roles.** An agent started without a kit binds to the first orchestrator that gives it a role, and refuses every other orchestrator afterwards. Run agents only on networks you trust, or start each with `arkavo agent --orchestrator <did:key>` to name its orchestrator first. `arkavo agent release` forgets the orchestrator and the role. An agent started with a kit runs its kit's role and takes no other.
- **Which agent gets which role.** Agents are found over mDNS. Roles that need a host capability go first: a role with `host_requirements: [image_generation]`, or one that grants `image_generation` as a tool, goes to a Mac that can generate, one with its weights downloaded if possible. An agent that refuses a role, for example because it has no model for the role's family and size, is skipped and the role offered to the next. If any role finds no agent, the command fails, naming the role and what each agent said, after putting every agent it touched back as it was: the role it gave is revoked, a binding the agent did not have is released, and a role the agent held from an earlier apply of the same kit is given back. An agent whose answer was lost is put back too. One that was already bound to this orchestrator and had no role stays bound, and may be left as an agent whose role ended; the command says which.
- **What a role changes.** The agent's purpose (the objective and the role's skill instructions), its model, its tools (the role's grants, enforced) and whether it serves image generation. Agents keep their roles across restarts until they expire.
- **When a role ends.** After a revocation or expiry the agent goes back to its own purpose and model, but keeps no tool except `notify_operator` and serves no images, until it is given another role or released. Its orchestrator can release it with a signed revocation, and its operator with `arkavo agent release` and a restart; either gives every tool back. The conversation and tool memory of a role end with it.
- **Limits.**
  - Every agent process on one host shares that host's key, so a host takes one role this way. Several roles on one Mac still start with `arkavo agent -c <kit> -n <role>`.
  - A `pipeline` kit's roles find each other by role id, which enlisted agents do not have, so `kit apply` refuses one.
  - Envelopes are signed, not encrypted, and carry no credentials: a grant with `auth: delegated` is refused.

### Run a pipeline

A kit with `coordination.topology: pipeline` runs its roles in order. The order comes from `handoffs`: each role hands off to at most one role and receives from at most one. The role that no role hands off to is the entry role.

Start every role of the kit, each as its own agent, in any order:

```bash
arkavo agent -c examples/campaign-kit/campaign-kit.swarmkit.yaml -n analyst -p 8341
arkavo agent -c examples/campaign-kit/campaign-kit.swarmkit.yaml -n copy -p 8342
arkavo agent -c examples/campaign-kit/campaign-kit.swarmkit.yaml -n critic -p 8343
```

Then send the request to the entry role:

```bash
arkavo task --agent-id analyst 'Write launch copy for the spring campaign.'
```

A message to the entry role runs the whole pipeline. The entry role's agent answers the request as its own role, sends each next role its input, waits for the answer, and completes the caller's task with the last role's answer. A message to any other role is answered by that role alone, as it is for a kit of any other topology. The agents find each other by role id over mDNS, so the kit must not set `runtime.mdns: false`.

#### What each role is sent

The entry role works from the caller's message as it arrived. Every other role is sent one text part:

- a heading that names the step, `## Pipeline step 2 of 3: copy`;
- the original request, under `## Original request`;
- the output of each earlier role it may read, under `## Output from role: <role id>`, in pipeline order.

A role may read the earlier roles named in its `context_scope.can_read`. `self` and names that are not earlier roles of the pipeline grant nothing. A role with no `context_scope` is shown the output of the role that handed off to it. `can_write` is not applied: the roles share no context store.

The message metadata marks it as a step of a run:

```json
{
  "source": "pipeline",
  "task_type": "delegated",
  "pipeline": {
    "run_id": "0c0f4f0e-6d0b-4a53-8a07-0d2f6c1e5b9a",
    "step": 2,
    "steps": 3,
    "role": "copy",
    "entry_role": "analyst",
    "attempt": 1,
    "timeout_ms": 281000
  }
}
```

`step` and `attempt` count from 1. An agent that receives a message with a `pipeline` key in its metadata answers it on its own: outside its agent loop, with no conversation from earlier messages, and never as the start of a pipeline. If `timeout_ms` is set, the agent stops working on the step after that long and fails its task.

The RPC endpoint does not authenticate callers, so the marker is not a credential: an agent accepts it from any caller that can reach the endpoint. By default that is the local network, so run a pipeline on a network you trust. The entry role finds the other roles over mDNS, so a role on loopback, which is not announced, cannot take part.

#### The critic's verdict

When `evaluation.critic_role` names a role of the pipeline other than the entry role, that role's answer decides whether the run goes on. The critic's input ends with an instruction to give a verdict, and its answer is read for a verdict line:

- a verdict line is a line that is exactly `VERDICT: PASS` or `VERDICT: FAIL`;
- the match is case-sensitive, and whitespace around the line is allowed;
- nothing else may share the line, so `**VERDICT: PASS**` and `VERDICT: PASS.` are not verdict lines;
- when several lines qualify, the last one wins;
- an answer with no verdict line counts as `VERDICT: FAIL`.

On `VERDICT: PASS` the run goes on to the next role, or ends if the critic is the last one. On a failing verdict with retries left, the role immediately before the critic is sent its previous draft and the critic's full answer, and the critic then reviews the revision. `completion.max_retries` is the number of revisions allowed in a run.

When the retries are used up the caller's task fails. The error names the verdict and carries the last draft and the last review. `completion.on_failure: abort` is the only value carried out. `retry`, `escalate` and `partial` end a failed run the same way as `abort`, and the error says which value the kit declared.

The rubric is not scored. `evaluation.rubric` reaches the critic only through that role's own skill instructions. A critic that is the entry role, or is not a role of the pipeline, is not consulted: there is no earlier role for it to send back.

Of the example kits, campaign-kit, vrm-production-kit and compliance-kit end with their critic, so their runs are gated by its verdict. code-review-kit names its entry role, `reviewer`, as the critic, so its runs have no verdict gate, and `arkavo kit validate` lists its `evaluation` and `completion` blocks as not enforced.

#### Time

A run, revisions included, has `constraints.global_budget.max_wallclock_seconds` to finish. Each role is given what is left of that budget when its step starts. A run that uses it up fails, naming the role it was in.

`arkavo task` and `arkavo chat` stop polling after five minutes. A kit with a larger budget can outlast them; the run goes on, and `tasks/get` with the task id returns its result.

A caller that cancels its task with `tasks/cancel` stops the run before the next role starts. The task stays canceled.

#### What the caller gets back

`message/send` returns a task id at once. While the run is going, `tasks/get` reports progress on that task, for example `pipeline run <run id>: copy finished (step 2 of 3)`.

A finished run completes the task with two parts. The text part has the final answer first, then every other role's output, each under a heading that names the role:

```text
## Final answer (role: critic, step 3 of 3)

<the critic's answer>

## Output from role: analyst (step 1 of 3)

<the analyst's answer>

## Output from role: copy (step 2 of 3, revision 1)

<the copy role's revised answer>

Pipeline run <run id>
```

The data part has the schema `urn:arkavo:pipeline:result:v1` and holds the same run as data, for a client that takes the result apart. A heading in the text cannot be told from a heading a role wrote in its own answer; the data can.

```json
{
  "run_id": "0c0f4f0e-6d0b-4a53-8a07-0d2f6c1e5b9a",
  "status": "completed",
  "roles": ["analyst", "copy", "critic"],
  "final_role": "critic",
  "final": "<the critic's answer>",
  "verdict": "PASS",
  "retries_used": 1,
  "steps": [
    {"step": 1, "role": "analyst", "attempt": 1, "superseded": false, "output": "..."},
    {"step": 2, "role": "copy", "attempt": 1, "superseded": true, "output": "..."},
    {"step": 3, "role": "critic", "attempt": 1, "superseded": true, "output": "..."},
    {"step": 2, "role": "copy", "attempt": 2, "superseded": false, "output": "..."},
    {"step": 3, "role": "critic", "attempt": 2, "superseded": false, "output": "..."}
  ]
}
```

`steps` lists every answer in the order it was given. A draft that was sent back, and the review that sent it back, are marked `superseded`. `verdict` is `null` for a run without a critic.

A run that fails, fails the task. It never completes the task with the outputs it had collected. The error has the code `PIPELINE_FAILED`, a message that names the role and the reason, and `details` with the schema `urn:arkavo:pipeline:failure:v1`:

```json
{
  "schema": "urn:arkavo:pipeline:failure:v1",
  "run_id": "0c0f4f0e-6d0b-4a53-8a07-0d2f6c1e5b9a",
  "status": "failed",
  "reason": "agent_not_found",
  "role": "copy",
  "step": 2,
  "roles": ["analyst", "copy", "critic"],
  "verdict": null,
  "retries_used": 0,
  "max_retries": 1,
  "on_failure": "abort",
  "steps": [
    {"step": 1, "role": "analyst", "attempt": 1, "superseded": false, "output": "..."}
  ]
}
```

| `reason` | What happened |
|---|---|
| `agent_not_found` | No agent with exactly that role id was found. A similar id is not a match. |
| `unreachable` | The role's agent did not answer at its address, or stopped answering during the step. |
| `refused` | The role's agent refused the message, for example by a preflight policy or a spent budget. |
| `step_failed`, `step_canceled`, `step_rejected`, `step_stalled` | The role's agent ended the step's task in that state. |
| `timed_out` | The role did not answer in the time it was given. |
| `no_output` | The role finished and had written nothing. |
| `entry_failed` | The entry role could not produce its own answer. |
| `budget_exhausted` | The run used up `max_wallclock_seconds`. |
| `verdict_fail`, `verdict_missing` | The critic did not pass the work and no retries were left. |

#### What a pipeline run does not enforce

`arkavo kit validate` prints this list for the kit it is given. For a `pipeline` kit it is:

- `agent_provisioning.isolation`, `budget`, `tool_use`, `inference` and `context`;
- `mcp_tools` grants;
- `context_scope.can_write`, and the whole `context_scope` of a role that is not part of a pipeline;
- TDF attribute-release policies, skill signatures and manifest signatures;
- `constraints.global_budget.max_total_tokens` and `max_cost_usd`, `constraints.network`, `data_classifications` and `jurisdiction`;
- `evaluation.rubric` scoring and `sample_size`;
- `completion.rules`, and any `completion.on_failure` other than `abort`.

`coordination.routing` and `coordination.context_sharing` have no effect on a pipeline run either: the order is the handoffs, and each role is sent its input in the message. In a kit of any other topology `handoffs`, `evaluation` and `completion` are not executed.

### Author your own kit

With the binary alone, generate a single-role kit and build on it:

```bash
arkavo kit init my-kit
# writes .arkavo/my-kit.swarmkit.yaml; edit it to add roles, models, and skills
arkavo kit validate .arkavo/my-kit.swarmkit.yaml
arkavo agent -c .arkavo/my-kit.swarmkit.yaml
```

From a git checkout you can start from an example kit instead. The copied manifest keeps its old file name, so rename it:

```bash
cp -r examples/campaign-kit examples/my-kit
mv examples/my-kit/campaign-kit.swarmkit.yaml examples/my-kit/my-kit.swarmkit.yaml
# edit examples/my-kit/my-kit.swarmkit.yaml: kit name, created/expires dates, role IDs, descriptions, attributes
arkavo kit validate examples/my-kit/my-kit.swarmkit.yaml
```

`kit.id` is a hash of the manifest, so any edit makes the declared id stale. Set `kit.id: ""` while you edit; `arkavo kit validate` then prints the computed id. Paste it into `kit.id` when the manifest is final.

Skill signatures cover the skill content, so an edited skill needs a new signature. The signing helpers are source-only and sign with a development key. Each reads the skills from the kit file it is given: `cargo run -p arkavo-swarmkit-runtime --example sign_campaign_skills -- <kit path>` prints the `signature` and `signed_by` values for every skill in that kit.

Per-kit READMEs in `examples/<kit>/README.md` document each kit's role decomposition, evaluation rubric, and TDF attribute-release sets.

### From source

The same validation is available without an installed binary:

```bash
cargo run -p arkavo-swarmkit --example validate_kit -- \
  examples/compliance-kit/compliance-kit.swarmkit.yaml
```

## The role names are yours

The SwarmKit spec defines `role_type` as a free-form string. A conformance test (`SK-006`) proves orchestrators MUST NOT reject manifests with domain-specific values. The four shipped kits each pick their own:

- campaign-kit: `asset_analyst`, `platform_copy`, `critic`
- code-review-kit: `code_reviewer`, `security_auditor`, `test_author`
- vrm-production-kit: `prompt_designer`, `vrm_assembler`, `vrm_validator`
- compliance-kit: `pii_classifier`, `policy_enforcer`, `auditor`

This isn't a label system. Domain-specific role types travel through the manifest, the runtime, the panel, and the audit trail unchanged. The recommended vocabulary in spec Appendix C (`scribe`, `historian`, `planner`, `critic`, `operator`, `specialist`) is exactly that — recommended, not required.

## Status: what's wired, what's deferred

| Capability | Status |
|---|---|
| Manifest parser + cross-block validation | wired (SK-001..006) |
| Per-role ARP runtime construction at launch | wired (SK-010..015) |
| Per-role TDF attribute-release policies | wired in the runtime library (§6.4 / SK-053..054); not called by a launch path |
| Skill signature verification (ed25519 over BLAKE3 canonical) | wired (SK-090..092); enforced at gateway launch only with `ARKAVO_SWARMKIT_VERIFY=required` |
| TDF envelope wrap/unwrap + KAS-gated decrypt | wired (SK-050..062) |
| `ARKAVO_SWARMKIT_PATH` auto-launch | wired under `arkavo ui` (SK-022, SK-061..062) |
| AG-UI panel: live SwarmFlight roles | wired (SK-020..033) |
| Operator stop control (`requestStopFlight`) | wired (SK-040) |
| A2A JSON-RPC delegation envelope (§7.2) | wired as draft-02 §7.2: signed, addressed to one agent, with orchestrator binding (SKD-001..011) |
| Roles given to running agents | wired: `arkavo kit apply <kit>` for kits of other topologies than `pipeline` (SKD-012) |
| Specialist process spawning + inference | aspirational; start each role with `arkavo agent -c <kit> -n <role-id>`, or give roles to running agents with `arkavo kit apply` |
| `handoffs` and `context_scope.can_read` in a `pipeline` kit | wired on the `arkavo agent -c` path: a message to the entry role runs the roles in order |
| Critic verdict, `completion.max_retries`, `completion.on_failure: abort`, `max_wallclock_seconds` in a `pipeline` kit | wired on the `arkavo agent -c` path |
| `handoffs` in kits of other topologies, rubric scoring, `completion.rules`, `on_failure` other than `abort`, `context_scope.can_write`, `inputs`, `deliverables` | parsed and validated; not executed |
| `agent_provisioning.inference` and `agent_provisioning.context` | parsed and validated; read by nothing |
| Manifest-level signing helper (TDF assertions) | aspirational |
| `source: tdf-ref` skills | roadmap |
| `did:key` / `did:plc` resolution | roadmap |

The full audit lives at [`swarmkit-launch-audit-2026-05-08.md`](swarmkit-launch-audit-2026-05-08.md) — 87 invariant-level rows, evidence cells with `file:line` references, four spec-gap categories. Diff against [`swarmkit-launch-audit-2026-05-07.md`](swarmkit-launch-audit-2026-05-07.md) is the evidence Phase 2 closed the only two ship-blocker rows in v1.

## Specification + roadmap

The SwarmKit specification is published at [`github.com/arkavo-org/specifications/tree/main/swarmkit`](https://github.com/arkavo-org/specifications/tree/main/swarmkit). Two drafts are live:

- [`swarmkit-spec-draft-00`](https://github.com/arkavo-org/specifications/blob/main/swarmkit/swarmkit-spec-draft-00.md) — the original spec defining manifest schema (§4), `agent_provisioning` (§5), TDF encryption envelope (§6), orchestrator decryption + delegation flow (§7), skills + MCP tool distribution (§8), versioning + identity (§9), security considerations (§10), and conformance criteria (§11).
- [`swarmkit-spec-draft-01`](https://github.com/arkavo-org/specifications/blob/main/swarmkit/swarmkit-spec-draft-01.md) — additive draft. Bumps `spec_version` to `1.1.0`. Promotes Phase 2's invented Skill resolver protocol (SkillContent JSON schema, Ed25519/BLAKE3 signing, registry cache layout) to normative status. Closes the v2 audit's spec-language-vs-runtime gaps (§4.6, §9.1, §1.2 promoted to MUST). Adds the audit-authority privilege-differentiation threat model entry (§10.1) and the Domain-Specific Examples appendix.

Changelog: [`CHANGELOG.md`](https://github.com/arkavo-org/specifications/blob/main/swarmkit/CHANGELOG.md). Future drafts will land here.

RFC AE-2026-004 (forthcoming) targets the formal IETF-style draft for community review.

Phase 5 spec proposals (sourced from the v2 audit's "Skill resolver gaps" subsection):

- SkillContent JSON schema (Phase 2 invented `{ name, description, instructions, resources }` — needs §8.1 sub-section).
- ed25519 over BLAKE3 of JCS-canonical bytes signing algorithm (Phase 2 invented; needs normative §8.1 paragraph).
- Registry cache layout: `<blake3-hex>.skill.json` (and reserved `.sig.json` sidecar).
- Audit-authority attribute pattern (the compliance-kit's `audit_authority/true` privilege differentiator).

## Links

- Spec: [`swarmkit-spec-draft-00`](https://github.com/arkavo-org/specifications/blob/main/swarmkit/swarmkit-spec-draft-00.md), [`draft-01`](https://github.com/arkavo-org/specifications/blob/main/swarmkit/swarmkit-spec-draft-01.md), [CHANGELOG](https://github.com/arkavo-org/specifications/blob/main/swarmkit/CHANGELOG.md)
- v2 audit: [`swarmkit-launch-audit-2026-05-08.md`](swarmkit-launch-audit-2026-05-08.md)
- v1 audit (Phase 1 snapshot): [`swarmkit-launch-audit-2026-05-07.md`](swarmkit-launch-audit-2026-05-07.md)
- Per-kit READMEs: [campaign-kit](../examples/campaign-kit/README.md), [code-review-kit](../examples/code-review-kit/README.md), [vrm-production-kit](../examples/vrm-production-kit/README.md), [compliance-kit](../examples/compliance-kit/README.md)
- Companion specs: [Agent Runtime Policy (ARP)](https://github.com/arkavo-org/specifications/tree/main/agent-runtime-policy), [TØR-G (decision provenance)](https://github.com/arkavo-org/specifications/tree/main/torg-decision)
- OpenTDF (policy enforcement substrate): [opentdf.io](https://opentdf.io)
- Issues: file at the [arkavo-edge issue tracker](https://github.com/arkavo-org/arkavo-edge/issues).
