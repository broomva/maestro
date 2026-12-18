# Maestro

Maestro is the governance and orchestration metalayer for Broomva's agent fleet. It types what the
fleet already runs on (asks, decisions, work, loops, ticks, initiatives, grants and fleet reports)
and exposes it the same way to every agent harness: a `maestro` CLI and an MCP server.

Maestro sits on top of the existing substrate. It does not replace any of it:

- the fleet skill keeps census, classification and agent-to-agent mail;
- bstack keeps the hooks, gates and primitives;
- the workspace's `.broomva/` (legacy `.control/`) stays the source of truth. Every path comes from
  bstack's path registry: `crates/store/src/broomva_paths.rs` is its generated reader, vendored
  byte for byte by `scripts/vendor-paths.sh` (BRO-3266).

Maestro reads those, computes the views every surface shares (needs, loop drift, context packets),
and injects that context into agent sessions.

This is the Rust successor to the Paseo plugin (`broomva/maestro-paseo`) and the earlier TypeScript
app (archived as `broomva/maestro-legacy`). Design and phases: [`docs/specs/2026-10-18-maestro-rust.html`](docs/specs/2026-10-18-maestro-rust.html).

## Install

A release build for macOS or Linux (x86_64 or arm64), checked against the release's `SHA256SUMS`:

```bash
curl -fsSL https://github.com/broomva/maestro/releases/latest/download/install.sh | sh
```

It installs `maestro` to `~/.local/bin` (`MAESTRO_INSTALL_DIR` picks another folder,
`MAESTRO_VERSION=v0.1.0` another release) and writes nothing else. From a checkout:

```bash
cargo install --locked --path crates/cli --root ~/.local   # installs ~/.local/bin/maestro
```

Releases come from `.github/workflows/release.yml`: a `v*` tag equal to the workspace version
builds each target, runs it through `scripts/release-smoke.sh` and publishes the archives,
`SHA256SUMS` and `scripts/install.sh`.

## Outside the Broomva workspace

Maestro reads a workspace: by `--workspace`, else `BROOMVA_WORKSPACE` (then `MAESTRO_WORKSPACE`,
then `BSTACK_WORKSPACE`), else `~/broomva`. When none of those is set and `~/broomva` does not
exist, it reads the project you run it in instead: the nearest folder above the current one that
holds `.broomva/` or `.control/`. The search ends at a home (`HOME`, or the account's home in the
password database when `HOME` points elsewhere, as in CI). A folder whose `.broomva` is a machine
root (`$BROOMVA_HOME`, or a home's `~/.broomva`, existing yet or not) is passed over, and
`maestro init` refuses it. When this account's home cannot be read from the password database
(a container started under a user ID it has no entry for), discovery finds no project and init
writes nothing; an existing workspace is still read when `--workspace` or `BROOMVA_WORKSPACE`
names it. Where a variable or `~/broomva` names the workspace, nothing changes.

```bash
cd my-project
maestro init        # creates .broomva/asks, .broomva/initiatives, .broomva/loops and ~/.broomva/work
maestro snapshot    # reads them, from any folder inside the project
```

`maestro init` creates empty folders (each workspace one with a `.gitkeep`, so it can be committed)
and keeps any that exist, at the new place or the legacy one. It writes no ask, initiative or loop.
A project with no `origin/main` yet (no remote) is read from its working tree, asks included; once
it has one, reads follow the home rule and use `origin/main`. `--tree` or `MAESTRO_TREE` still
chooses. With no workspace and no project, `maestro snapshot` says so and how to set one up, and the
MCP server's instructions tell the agent the same.

Reading a project needs git 2.43.2 or newer (`git show-ref --exists`, which the ask overlays
already use; 2.43.0 and 2.43.1 misreport a ref under `origin/main/`). Maestro runs
`/usr/bin/git` on Linux and the Command Line Tools' git on macOS. When git cannot say whether
`origin/main` exists, the snapshot keeps reading `origin/main` and its error says why.

Two sections stay unread until their writers run on the machine: loop ticks (bstack's tick ledger,
`~/.broomva/ledger/loops/ticks.jsonl`) and the fleet (the fleet skill's reports in
`~/.local/state/fleet-reconcile`). Unread is not empty, so Maestro reports them as unread rather
than as zero.

### MCP server

```bash
claude mcp add maestro -- maestro mcp        # Claude Code, from the project folder
```

or in a project's `.mcp.json`:

```json
{ "mcpServers": { "maestro": { "command": "maestro", "args": ["mcp"] } } }
```

The server reads the workspace the same way, from the folder the client starts it in.

## Use

```bash
maestro snapshot                     # counts across the control plane, with read health per section
maestro init                         # set a project up: the empty folders Maestro reads (see below)
maestro needs                        # holds on the owner: the "Needs you" list
maestro asks [--project P] [--blocking] [--state open|answered|archived|all]
maestro asks show <ledger.yaml> <id> # one ask in full, with its content hash
maestro asks validate <ledger.yaml>  # runs the workspace's ask_ledger.py, the validator of record
maestro work [--state "Needs you"]   # canonical states: Queued, Running, Stuck, Needs you, Done, Standing
maestro loops [--drifting]           # loop registry joined with tick receipts (the ledger's tail): drift and notices
maestro initiatives [--all]
maestro fleet
maestro context [--cwd D] [--format markdown|json|hook]
maestro authority                    # what each surface may do, and the standing invariants
maestro hosts                        # this node, surfaces and harnesses, each with its capabilities
maestro mcp                          # MCP server on stdio
maestro serve --http [--bind ADDR]   # MCP server over Streamable HTTP at /mcp, 127.0.0.1:7171 by default
maestro doctor [--bstack DIR]        # is the vendored path reader the one bstack generates (as of that checkout's last fetch)? exit 1 if stale or unread
maestro delegation assess|plan|brief|ladder   # tiers, assessments and agent-graph rules (the workspace's delegation.py, ported)
maestro economy capacity --usage F [--samples F] [--now T] [--state F]   # capacity forecast, cadence mode and launch gates; --state = provider_manager --json state (failover)
maestro economy tiers [--path F]     # Maestro's economy by tier, and what to re-plan
```

Agent requests (BRO-3267). Each names the session making it (`--session surface:env/id`, or
`MAESTRO_SESSION`), is journalled in `$BROOMVA_HOME/ledger/requests/requests.jsonl`, and starts nothing:

```bash
maestro ask file --ledger L.yaml --ask '<json>'   # file one ask (or JSON on stdin) into an existing ledger
maestro queue --title T --brief B                 # queue work for the owner to dispatch: held
maestro action-request --action A --reason R      # one exact action the owner must allow: held
maestro close --receipt R                         # this session's work is finished, with its evidence
maestro handback --summary S [--next N]
maestro escalate --reason R
```

- **Filing.** `ask file` files through the workspace's writer of record, `ask_ledger.py file` (or
  `MAESTRO_ASK_LEDGER`; BRO-3406), and writes no YAML itself. The writer holds the ledger's §5.5 lock
  (the Paseo plugin's `server/locks.ts`; root `MAESTRO_PASEO_ASK_LOCKS`, else
  `~/.local/state/control-asks/locks`, which Maestro passes on) and the flock, appends the ask in the
  line shape its own `stamp` and `archive` edit, records the origin `{via: maestro, session, verified:
  false}`, and replaces the ledger only when it reads back as the ledger's asks plus exactly that ask with
  no new validator error. Maestro holds its shared checkout lock, files in its own checkout, commits
  the one ledger file with a `Maestro-Ask` trailer, and pushes `maestro/ledger`. The owner checkout
  is unchanged. The ask appears before the landing PR merges. It refuses an answer, a status or an origin in
  the ask, an id or uid outside `^[A-Za-z0-9][A-Za-z0-9._-]*$` or one any existing ask is addressed by,
  values Maestro's reader would read back otherwise (integers beyond ±(2^53 − 1), `-0.0`), a result over
  the readers' 1 MiB limit, and a ledger that does not exist or is a symlink. A lock busy for the
  whole wait (the writer's exit 75, or the journal's) makes `maestro` exit 75 too, and MCP answers an
  error with `data.busy: true`: retry. An ask filed whose journal line cannot be written is a failed
  request whose error names the filed ask (filing it again is refused as a duplicate).
  `crates/store/src/locks.rs` (the same lock, ported) guards the requests journal.
- **Unverified callers.** Until sessions are verified against their surface (BRO-3268), every caller is
  unverified: an ask is filed with `origin: {via: maestro, session, verified: false}` and no `agent_id`,
  so no answer is routed into a session on a caller's word; every other request is held.
- **Not a trust boundary.** The CLI takes its workspace, home and validator from the caller's
  environment (`BROOMVA_WORKSPACE`, `MAESTRO_ASK_LEDGER`): it files for an agent that could write the
  file itself, and it records that agent as unverified. Verification is the surfaces' (BRO-3268).

Flows (BRO-3634). The flow kernel's verbs (`crates/flow`), each the CLI twin of a `maestro_flow_*`
MCP tool, printing the tool's JSON. A refusal is a result, `{"ok": false, "code", "reason"}`, and
the CLI exits 1 on it:

```bash
maestro flow start --definition F.yaml [--params '<json>']   # start an instance, owned by this session
maestro flow next --instance I                               # the nodes to claim now, and why not the rest
maestro flow status --instance I                             # every node's state, and terminal: nothing left to do now
maestro flow claim --instance I --node-id N                  # take a node: a claim token and a lease
maestro flow heartbeat --claim-token T                       # extend the lease
maestro flow complete --claim-token T [--outputs '<json>']   # the kernel runs the node's command
maestro flow choose --claim-token T --edge E                 # take a choice node's edge if its guard holds
maestro flow ask --instance I --node-id N [--ledger L.yaml --ask '<json>']   # a human node: file its ask, then take the answer
maestro flow propose-adoption --instance I [--ledger L.yaml --ask '<json>']    # ask the owner to hand you an instance
maestro flow propose-retirement --instance I [--ledger L.yaml --ask '<json>']  # ask the owner to retire an instance
maestro flow spine --instance I [--against J]                # the accepting spine; exit 1 at the first difference from J's
maestro flow open                                            # your session's unfinished instances: work, waiting, refuses_stop
maestro flow stop-gate --harness claude|codex < stop.json    # the Stop-hook gate (no tool's twin); always exits 0
maestro flow stop-gate --check-install --harness H [--settings F]   # does F wire the gate as H's Stop hook? exit 1 when not
maestro dogfood verify-receipt --head=H --surface=S < outputs.json   # check a dogfood receipt (verify@1's exercise verify)
maestro flow driver-skill --definition F.yaml [--out SKILL.md] [--check]   # the flow's driver skill, generated from its IR (no tool's twin)
maestro agents render [--root DIR] [--check]                 # agents/*.agent.yaml to each harness's agent file; --check exits 1 at the first drift
```

Definitions declare params as a list (`params: [repo, head, surface?]`); `?` makes a param optional. An optional `types` map constrains declared params at start, for example `types: {head: sha256, repo: string}`. `sha256` means `sha256:` followed by 64 lowercase hexadecimal digits. Untyped params accept any JSON value. A typed optional param given `null` is treated as absent.

- **Human steps (BRO-3635).** A waiting `human` node is the owner's. `flow ask` (MCP
  `maestro_flow_ask`) files its ask on the first call: the kernel mints the id, takes the question
  from the definition (filling `{{params.name}}` from the pinned params) and `asked_at` from its own clock. An ask containing `{{` is treated as a template and uses IR version 6; use that syntax only for parameter placeholders. A human node can declare `required_body_fields: [evidence]` to require those fields in `--ask`; the kernel refuses a missing or null field before pinning. It adds your `--ask` fields (what the
  ledger's validator requires), pins that body in the flow's log, and files it through the
  writer of record (`ask_ledger.py file`, as `ask file` does) with the flow ledger's lock
  released. It confirms the row at the committed ledger branch by id and hash. Call it again until
  it says `answered`: the answer counts on main, or on `maestro/ledger` and the legacy
  `maestro/answers` branch when the commit that last changed the row carries a valid owner passkey
  proof (owner decision 2026-11-22). The kernel queries the compiled answers remote
  `https://github.com/broomva/workspace.git` for the branch ref and verifies each commit, tree and
  ledger object against its id. No local ref counts as answer evidence. The proof must match the
  ledger, ask, option and note, and verify against the enrolled key and relying party. Missing
  owner configuration or unreadable remote objects are `answers_unread`; a missing or invalid
  proof is `answer_unproven`. The answer is
  never read from the working tree or from you; it is recorded as the node's receipt, with the
  answer's fields as its outputs (`answer_option`, `answer`, ...). A busy asks ledger is retried
  until the kernel's deadline, then `ask_refused_busy`; a row with that id and another body is
  `ask_refused`. `flow next` and `flow status` return `relay`: each waiting node's question, its
  state (`unfiled`, `owner`, `answer_waiting_to_land`) and ask, and for a T3 owner, links that open
  its thread with a draft to take the answer.

- **Adoption and retirement (BRO-3635).** Who owns a flow is the owner's decision, so no verb
  adopts or retires an instance: `flow propose-adoption` and `flow propose-retirement` (MCP
  `maestro_flow_propose_adoption`, `maestro_flow_propose_retirement`) put it to the owner as a
  Maestro ask, filed, linked and answered exactly as a human node's ask is, and the kernel
  carries out only the owner's answer, read from main or the verified ledger branch of the answers remote. The first call
  takes `--ledger` and `--ask` (the fields the validator requires; the kernel writes the
  question, the options and the default) and files an ask naming the instance, its owner, your
  session (each with its owner marker's digest, never the marker) and the progress so far.
  Call it again until it says where it ended. Only the option `adopt` (or `retire`) approves.
  Anything else, `keep` included, is `declined` on every call, and nothing changes; `--again`
  (with `--ledger` and `--ask`) files a new proposal. Unread is
  `answers_unread`. Neither verb takes an answer or an ask id. An adoption is proposed by a
  session that does not own the instance, often a replacement of its owner. On approval the
  kernel records `Adopted`: completed steps stand, the former owner is refused every write, its
  claims are not transferred (`former_owners_claim`) and run out on their leases, and the new
  owner claims the next attempt. Any verified session may propose a retirement, the owner
  included. On approval the kernel records `Retired` and moves the instance to `retired/`, as
  the operator's retire does: the log is kept, and every later read or write is refused
  `retired`. A proposal belongs to the ownership it was filed under: once the instance changes
  owner (even back to the same owner) it is stale for good, every call says `proposal_stale`,
  and `--again` proposes anew. One session pins at most eight proposals on an instance
  (`proposals_exhausted`). `flow next` and `flow status` list each standing
  proposal (`proposals`: kind, ask, proposer, state) and the current `owner`.
- **Receipt-aware command input (BRO-3827).** A definition may set `receipt_stdin: true` to
  opt in to IR version 7. Its work verifies and pure and observe runs read JSON on stdin with
  `outputs` (the work outputs, or null for runs) and `inputs` (params and consumed node receipts,
  in the same form guards read). A pure node in a snapshot receives the same input. Definitions
  without this field retain their original stdin contract, including verify@1.

- **The verifier pilot (BRO-3636).** `crates/flow/flows/verify.yaml` is `verify@1`: `pin`
  observes that the repository is at `params.head` (fresh for 10 minutes); `check` runs
  `params.check` in a snapshot of `params.head`, never in the working tree; and `exercise`, only
  when `params.surface` is set, takes the dogfood receipt its performer names. The snapshot is a
  new repository in a private temporary folder, a `git clone --shared --no-checkout` of the
  repository (read only, its objects shared, its history and tags kept) with the head checked out
  detached, removed once the check ends, whatever it came to, so the result depends on the head's
  content alone. Setup and the check share the run's one timeout. A snapshot that cannot be made
  is `snapshot_failed`, a check that moved the snapshot's HEAD off the head (even and back)
  `snapshot_moved`, and a snapshot commit that is not a full object id `snapshot_invalid`, never
  an exit status of the project's. The performer completes `exercise` with `--outputs '{"receipt": "<path>",
  "receipt_sha256": "sha256:<hex>"}'`. The kernel hands those outputs to the verify as JSON on its
  standard input, never in its argv, and records them, so the log pins the receipt's content and
  the receipt pins its evidence. The verify is `maestro dogfood verify-receipt --head=H
  --surface=S`, which reads a `dogfood-receipt@1` (`schema`, `head`, `surface`, `entry`, `driver`,
  `evidence` `{path, sha256}`, `result`, `at`; see `maestro_flow::dogfood`). It opens the receipt
  and the evidence without following a link and without blocking, and takes regular files only.
  It exits 0 only for a receipt that hashes to `receipt_sha256` and passes for that head and
  surface, with evidence that hashes to the receipt's digest. Each failure has its own exit status:
  3 missing, 4 unreadable, 5 malformed, 6 wrong head, 7 wrong surface, 8 not pass, 9 evidence
  unreadable, 10 evidence mismatch, 11 outputs invalid, 12 receipt changed, 13 receipt not a
  regular file, 14 evidence not a regular file. `{{outputs.<name>}}` in any command or the
  workdir is refused when a definition compiles.
- **kernel-ready@2, the meta dogfood (BRO-3842).** `crates/flow/flows/kernel-ready.yaml` is the
  flow kernel checking its own readiness, one node per check, in one chain: `pin` (the repository
  is at `params.head` with no tracked change), `suite` (`params.suite` exits 0 in a snapshot of the
  head, which proves that command and no more),
  `installed` (`~/.local/bin/maestro --version` names the head as the commit its sources came from,
  clean; build configuration outside the tree, such as Cargo config or `RUSTFLAGS`, is not
  recorded, the floor accepted in BRO-3635),
  `mcp_tools` (that binary's MCP server lists every `maestro flow` verb with an MCP twin),
  `stop_gate` (the gate is wired as Claude Code's and Codex's Stop hook through that binary itself,
  and Codex lists that hook enabled and trusted), `consumers` (the flows in `params.consumer`
  compile, with current driver skills and agent renders, checked directly rather than through its
  Makefile, which could check nothing), `exercise`
  (the `verifier` agent, routed to a provider other than `params.writer_provider`, returns a
  dogfood receipt for the head). The instance reaching terminal is the head being ready: no node
  waits on the owner, because readiness is the agents' to verify, not a question for the owner
  (owner, 2026-11-20, BRO-4044; @1 ended in an owner `ready` node that only ever showed the owner
  passing evidence to confirm). The
  machine checks are `scripts/kernel-ready.py`, which each check node runs as committed at
  `params.head` (`git show`), never the working tree's copy. Every check node fails closed:
  an observe node maps only exit 0 to `pass`, so a broken subject, or one the check cannot read,
  is refused (`exit_unmapped`), and the chain stops there.
  `crates/cli/tests/kernel_ready.rs` seeds a fault into each node's subject and shows the kernel
  refuses it. `maestro --version` prints the build commit (`crates/cli/build.rs`), with `-dirty`
  when the build could have read what the commit does not hold (any tracked change, or an
  untracked file git does not ignore inside one of the commit's top-level entries, the paths the
  build watches) and `unknown` outside a git checkout; neither matches a head. `~/.local/bin/codex` must run with
  the kernel's `PATH` (the system folders, `/usr/local/bin` and `/opt/homebrew/bin`): Codex's native
  install does, and a Node shim does only when `node` is in one of those folders; otherwise it is
  refused, never passed unread. The definition follows the owner's rule that structure is fixed and treatment is
  per instance (D6, BRO-3980): the definition fixes what must hold and in what order, and the
  params say how one instance meets it (which suite this host runs, which consumers this
  installation serves, who wrote the head, what the verifier exercises). Two instances, driven from
  Claude Code and from Codex, run the same checks in the same order, so `flow spine --against`
  compares them.

- **Specialist agents (BRO-3636).** One source per specialist, `agents/<name>.agent.yaml`
  (`agent@1`: `schema`, `name`, `description`, `role`, `posture` (`read_only` or `execute`),
  `model` per provider (`claude`, `codex`, `gemini`, `grok`), `skills`, and `outputs`, a JSON
  Schema of type object), parsed strictly: an unknown or repeated field of the source (at the top
  and in `model`) is refused, and so is a name its file does not have (see `maestro_flow::agents`).
  `outputs` is checked less: its keys must be unique at every level and its `type` must be
  `object`, but its keywords are not validated as JSON Schema (Maestro has no schema validator),
  so an unknown keyword there is kept as written. `agents/verifier.agent.yaml`
  performs verify@1's `exercise`. `maestro agents render` writes `.claude/agents/<name>.md`,
  `.gemini/agents/<name>.md` and `.grok/agents/<name>.md` from every source and removes the
  renders whose source is gone (a file whose second line is not the render marker is never
  touched); the Codex `spawn_agent` brief is not a file but part of the driver skill and of the
  launch spec. `--check` writes nothing and exits 1 naming the first render that is missing,
  differs, is a symbolic link, or has no source: what `bstack doctor` will call. No link under
  the root is followed: each render folder is opened component by component with `O_NOFOLLOW`
  (a link or a non-folder on the way is refused, `render_path_unsafe`), and every later step goes
  through that open folder, not its path: a new temporary file (`O_EXCL`, `O_NOFOLLOW`) renamed
  into place in the same folder, reads with `O_NOFOLLOW`, and orphan removal (regular files only,
  checked again just before) through the folder they were found in. A folder moved or swapped for
  a link after it is opened redirects nothing: the write lands in the folder that was opened. The
  root itself may be reached through a link, and the sources are read by path. Each harness gets only the fields
  its docs define: Claude Code `name`, `description`, `tools`, `model`, `skills`; Gemini CLI
  `name`, `description`, `kind: local`, `tools`, `model`; Grok `name`, `description`, `tools`,
  `model`. **Gemini CLI's docs and runtime disagree:** the docs bundled with 0.66.0 call each agent
  as a tool named after it, but the 0.66.0 runtime registers one tool, `invoke_agent`, taking
  `agent_name` and `prompt` (read from its bundle, not from a live run); the launch spec follows
  the runtime. **Not confirmed:** that Claude Code's `subagent_type` is the agent's `name` (inferred
  from its docs, not stated); any Grok field beyond those (its built-in agents use
  `prompt_mode`, `permission_mode` and `agents_md`, which no page defines, so none is set), how
  Grok skills reach an agent, and which of two same-named agents Grok takes (it reads
  `.claude/agents/` too); and Codex's `spawn_agent` arguments, read from its source, not its
  docs (`task_name` is only in its second version, and a Codex subagent always takes its
  parent's sandbox, so the posture is a sentence in the brief). Agent files shape behaviour; they
  are not a security boundary: the kernel's verify is the check.
- **Launch specs (BRO-3636).** `flow next` (and `maestro_flow_next`) gives each enabled node whose
  performer is `agent:<name>` a `launch_spec`: `kind: agent`, the agent, the node's skill, its
  source and digest, its output schema, `claude`, `gemini` and `grok` (each `{file, tool,
  subagent_type?, agent_name?}`: the `Agent` tool with `subagent_type`, `invoke_agent` with
  `agent_name`, `spawn_subagent` with `subagent_type`) and
  `codex` (`{tool: spawn_agent, task_name, model, message}`). Other nodes have none, so their
  shape is unchanged. The compiler resolves builtins and a definition's optional `agents:` root;
  unknown names are refused, as are collisions between a root agent and a builtin. The root is
  relative to the definition and must resolve inside its Git repository. New instances pin launch
  data and `source_sha256` in their IR; old IR uses the current builtin source. MCP start needs
  an absolute `definition_path` when `agents:` is declared. This amends the BRO-3636 round-1
  decision that all running instances take the current build's agent.
- **Driver skills (BRO-3636).** `maestro flow driver-skill` (with `--json`, `{"skill", "path"}`)
  generates a flow's `SKILL.md` (Agent
  Skills format, named `flow-<flow>-v<version>`) from its compiled IR: loop `flow next`, do each
  enabled node with its own skill (an agent performer through the harness's own subagent, or
  Codex's brief), `flow complete`, and stop when `flow status` says `terminal` (a field of
  `status` and `next`, decided by the kernel: no node `ready`, `stale` or `waiting`, and no repeat
  awaiting its `until` verdict) or the kernel's `work` list is empty (the stop gate's own
  predicate, below): the instance then waits on someone else. The loop first checks that
  `status.ir_hash` is the hash the skill was generated from, and stops on another; it calls `flow
  ask` for a filed ask as well as an unfiled one, since only that verb reads the owner's answer
  from main; and it retries a repeat awaiting its verdict through `flow claim` (which judges
  every pending verdict first), at most `driver::VERDICT_RETRIES` (3) times, then stops and
  reports. Its steps put each node after everything it waits on (needs, the node
  its switch reads, a needed repeat's body, and the whole body of a repeat it reaches into from
  outside), by id within a step; the loop's text is fixed, and nothing in
  the order is written by hand. `skills/flow-verify-v1/SKILL.md` is verify@1's, regenerated with
  `maestro flow driver-skill --definition crates/flow/flows/verify.yaml --out
  skills/flow-verify-v1/SKILL.md`; tests hold it, and the committed renders, to a fresh
  generation.
- **Commands an agent's `PATH` cannot stand in for (BRO-3636).** The kernel runs a command's
  first word `maestro` as its own executable, and `sh`, `git` and `test` as the system's files at
  their real path, owned by root and writable by no one else, as is every folder above them.
  Every command searches a fixed system `PATH`. The one exception is the project's own command in
  a snapshot, which needs the project's toolchain (cargo, bun, ...) and so searches the caller's
  `PATH`. Faking that toolchain takes the user-level write that can already replace Maestro's own
  binary, the residual risk the owner accepted in BRO-3635.
- **The accepting spine (BRO-3636).** `flow spine` (MCP `maestro_flow_spine`) is one record per
  node and iteration the kernel accepted, with the edge chosen and the exit status of the verify it
  ran, in log order. Refusals, repairs, leases, re-claims, attempts, performers and timestamps are
  left out, so two runs of one flow compare equal on it however often their agents were refused.
  A node re-run in its iteration (a lapsed observation, say) is one record, at the place of its
  first receipt, holding its latest result; so receipts A, B, then A again read as A, B.
  `--against` compares two runs of one definition and exits 1 with `spine_differs` and the first
  difference: a node skipped or reordered, another edge, or another exit. Two instances of
  different definitions are not compared: `definition_mismatch`, exit 3. It writes nothing.
- **The stop gate (BRO-3636; flow kernel spec, "L4: gates").** `flow next` and `flow status` add
  `work` and `waiting`: what the instance's owner can do now (an enabled node, its own live claim,
  a repeat awaiting its `until` verdict, an ask to file, an answer this clone sees on
  `origin/main` to take) and whom it waits on (the owner's answer to a filed ask, unanswered or
  only on an answers branch; a former owner's claim until its lease ends). One kernel predicate
  decides it (`maestro_flow::kernel::stop`); the driver skill's step 4 stops on an empty `work`,
  and `maestro flow stop-gate`, run as the harness's Stop hook, refuses a final message while an
  instance the session owns has any. Waiting only on someone else is no ground to refuse, or a
  session could never end. `flow open` (MCP `maestro_flow_open`) lists the session's open
  instances, so judged, and `refuses_stop`; it needs a verified session, since ownership is the
  session with its owner marker, and writes nothing. The block reason names each instance and the
  verb to run next.
  - **Loop bound** (owner decision). Refused 3 times in a row over one instance at one log
    position (`seq`), the session's 4th stop goes through: the gate appends `StopUnblockable`
    (reason `no_progress`) to that instance and files the alert. The count starts again whenever
    the instance's `seq` moves, and drops an instance it no longer refuses over. It lives in one
    file per session under the ledger's own root, `.broomva/flows/stop-gate/<digest>.json`, read
    and written through the root's descriptor (never through a link), and taken under the
    ledger's write lock from the load through the save. So the lock's checks bind it (another
    host's ledger is `foreign_host`, a moved root or another epoch is refused), two stops at once
    are both counted, and a lock held past 2 s lets the stop through (fail open). The file
    records its epoch and counts of another epoch are none; it moves with the root, so an archive
    takes it away and a fresh ledger starts with none. A stop with nothing to count writes nothing.
  - **Fail open** (owner decision). The gate refuses only on the kernel's positive answer. Stdin
    that is not a Stop payload, a session that does not verify, a ledger that does not read, or
    counts that cannot be kept let the stop through, say why on stderr and file the alert. A
    broken ledger must not trap every session; a root moved or archived is such a ledger, never
    "no ledger". An instance that does not read is noted and alerted in every case: beside one
    with work, the stop is refused and the reason names it. No session named, or no flow ledger,
    is no flow: the stop goes through with a note, no alert. A command line that does not parse exits
    0 too: exit 2 would block.
  - **`StopUnblockable`** (`harness`, `session`, `open_instances`, `reason`: `no_progress` or
    `harness_cannot_block`) is appended only by the gate, as the instance's owner, with every
    write's checks, and not again while the instance has not moved. Replay lists it and changes
    no node; `status` reports it as `stop_unblockable`.
  - **The fleet alert** is a Maestro ask filed through `maestro_ask_file` (its writer of record
    validates it) into `--alert-ledger` (`MAESTRO_ALERT_LEDGER`, default `bstack-fleet.yaml`): the
    owner's Decisions view lists open asks, while an escalation goes only to the requests journal.
    Its id is a digest of its subject (its records sorted), so one record or one failure class a
    day is one ask. Every alert carries a `summary`, which the validator of record requires when
    any of its words reads as a spec or design word (a session's name, a quoted error).
- **Verified writers only.** The writes act for a verified session. On the CLI the claim is a
  Direct launch token (`MAESTRO_DIRECT_TOKEN` with `MAESTRO_CALLER_CWD`) or a bridge credential
  (`MAESTRO_BRIDGE_CREDENTIAL`); over MCP it is the arguments `cwd`, `token`, `node` and
  `credential`, which every write tool's schema declares. The registries that check it
  (`MAESTRO_DIRECT_REGISTRY`, `MAESTRO_PASEO_AGENTS_DIR`, `MAESTRO_T3_HOME`,
  `MAESTRO_BRIDGE_SECRET`) are the server's configuration, never an argument. The HTTP
  daemon (`maestro serve --http`) serves every caller on the machine, so it reads a claim only from
  the call's arguments, never from its own environment, for every agent tool. An unverified
  caller is refused (`caller_unverified`), and a claim that does not verify too (`caller_refused`).
- **Attributed T3 writes (BRO-3846).** In a T3 thread a write needs no credential and no
  `session`: in the default `MAESTRO_IDENTITY=attributed` mode, the process making it (the CLI, or
  the stdio `maestro mcp` server) is attributed to the thread its own `T3CODE_THREAD_ID` names, or
  its `CODEX_THREAD_ID` through the thread's active provider row in T3's registry (found through
  `MAESTRO_T3_HOME`, `T3CODE_HOME` or `~/.t3`). Claude threads write over MCP and the CLI; Codex
  threads through the CLI, since Codex's MCP server carries no variable (BRO-3848). The refusals
  are their own codes: `attribution_missing`, `attribution_unresolved`, `thread_mismatch` (also a
  variable beside a credential for another session) and `registry_unavailable`. A presented
  credential is verified in full and never falls back to attribution, and the HTTP daemon never
  attributes. Every write event records `audit`: the identity mode, variable and thread, and the
  claiming process's pid, start time, uid and ancestors. `MAESTRO_IDENTITY=strict` is the
  credential rules alone. The design is `docs/specs/2026-11-17-auth-a-session-attestations.md`.
  `next`, `status` and `spine` read for anyone and write nothing.
- **Where.** The ledger is `.broomva/flows` in the workspace (the same root every reader uses). A
  workspace with no `.broomva` folder (`workspace_unready`) or that is a linked git worktree
  (`workspace_is_worktree`) is refused, and only `start` makes the ledger; the other verbs say
  `no_ledger`. It is bound to this machine's host name.

Every command takes `--json` (`delegation brief` prints its markdown block either way). Agents should use `--json`: it is the same data the MCP tools return,
because the CLI and the MCP server share one dispatch.

By default Maestro reads the workspace at `origin/main`. Ask ledgers overlay that tree with the
fetched `maestro/ledger` and legacy `maestro/answers` refs, so filed asks appear as open and answers
appear in effect before landing. A branch that cannot be read is reported as unread. `--tree worktree`
reads other sections from the local checkout explicitly; asks still use the main and ledger overlay.

- **Revisions.** A revision that does not resolve, or that starts with `-`, reads nothing. Every
  section is then unavailable, not empty. The MCP server resolves the revision again on each request,
  so a long-lived server follows `origin/main` as it moves.
- **HTTP.** `maestro serve --http` is meant to run once per machine (as `maestrod`, installed by node
  `deploy`); nothing stops a second instance on another port. A client on MCP 2026-07-28 is served
  statelessly; a client that opens with `initialize` gets a legacy session. It listens on loopback
  unless `--bind` names an address, and a named address must be loopback or on the tailnet
  (`100.64.0.0/10`, `fd7a:115c:a1e0::/48`); `0.0.0.0`, `::` and every other address are refused.
  Requests must name the bound address or a loopback name in `Host` (so a tailnet client uses the
  IP, not the MagicDNS name), and a request carrying a browser `Origin` is refused. SIGTERM or
  Ctrl-C stops it within `SHUTDOWN_GRACE` (3 s), so a stalled client cannot hold it. A request body has no read deadline yet (BRO-3302 tracks it). `crates/mcp/tests/transports.rs` holds stdio and HTTP to the same JSON.
- **Parity with the Paseo plugin.** Asks are read the way the plugin reads them:
  - Fields go through `text`, `textsOf` and `optionsOf`, and a flag counts only when it is `=== true`.
    So a numeric id, a string `blocking`, a single-string `gates` list or an option without a label
    never drops an entry.
  - Ledgers (`.yaml` or `.yml`, as the plugin's `LEDGER` names them) are read **exactly as the
    plugin's `yaml` package reads them, within a YAML subset**: the YAML that ledger writers produce
    (`ask_ledger.py`, PyYAML, the plugin) over the values they hold: strings, numbers, booleans,
    null, lists and maps. A document outside the subset is **refused**, with the
    feature named (`outside the YAML subset Maestro reads exactly: …`), and is never misread. The owner
    chose this scope on 2026-10-20: yaml-rust2 itself disagrees with the package at its edges (block
    scalars, NUL, byte-versus-char positions), so no rule over it reaches full parity. A Rust port of
    the package's parser is the follow-up that would.
    - **Inside the subset:**
      - block and flow collections, comments;
      - plain and quoted scalars, single- and multi-line;
      - block scalars `|`, `|-`, `>`, `>-`;
      - anchors and aliases, counted by the package's `maxAliasCount` and resolved to the anchor's value;
      - a leading BOM and `---`, CRLF, any Unicode, literal NEL/LS/PS included (`JSON.stringify`
        leaves them literal), and a literal U+FEFF inside a double-quoted scalar (likewise);
      - surrogate escapes: a pair decodes, and a lone half reads as text outside double quotes.

      Scalars resolve by the package's core-schema rules: `0004` is 4, `0b101` a string, big integers
      round, `.inf` is `Infinity`. Keys stringify as `toJS` makes them, and duplicates are an error.
    - **Outside the subset:**
      - tabs, lone CRs, NUL and other control characters, invalid UTF-8, and a U+FEFF past the start
        anywhere but inside a double-quoted scalar;
      - directives, `...`, a later `---`;
      - tags and explicit `?` keys. No writer emits a tag: both write JSON strings, and PyYAML
        writes `!!binary` only for `bytes`, which no ledger holds;
      - an implicit key whose `:` is over 1024 UTF-16 units past its start, as the package measures
        it (refused in a flow mapping too, which the package reads);
      - `+` chomping and indentation digits;
      - whitespace-only lines, and a missing final newline;
      - a lone surrogate escape in a double-quoted scalar;
      - collection keys, named as such inside a flow sequence pair too;
      - nesting past 256 levels, or past 255 in flow style (yaml-rust2's own limit, refused as
        nesting, not as a parser error);
      - more than 500,000 values (`MAX_NODES`). An aliased anchor's value is counted three times:
        for itself, for its cached copy and for each alias's copy. So an aliased value holds about a
        third of the cap: a 300,000-value anchor with one alias is refused, though the plugin reads it.

      The full list, in the rules' own words, is the module doc of `crates/store/src/yaml.rs`.
    - Every real ledger is inside it: `~/broomva/.control/asks` reads 237 asks with 0 errors.
  - Ledger entries are JavaScript values (`crates/core/src/js.rs`), so a non-finite number keeps
    `text(Infinity)` as `Infinity` while it hashes as `null`. Entry hashes are `JSON.stringify` byte for
    byte, including JavaScript number printing and object key order.
  - The ticks ledger is read by its tail, cut where the plugin's `readTail` cuts it: the last
    `STREAM_TAIL` (2,097,152) UTF-16 units, from the first whole line. A tick that started before
    the tail is not read, by either, so `no_tick_receipts` is raised only when the tail is the
    whole ledger. `fixtures/parity/tail-golden.json` is the plugin's cut expression run under bun on
    seeded byte cases (`scripts/tail-golden.ts`); `scripts/parity-check.sh` fails if the pinned
    plugin's line, or the generator's copy of it, changes. `scripts/tail-bench.sh` holds the hook
    under 200 ms on a 100 MB ledger with the release binary.
  - Work flags come from the plugin's `parseEvents`, and lines are read as `JSON.parse` reads them.
    So a torn last line, a huge number or a lone surrogate never hides or resurrects a flag.
  - **Proof:**
    - `fixtures/parity/plugin-golden.json` is the plugin's own reading of a 136-ledger edge corpus,
      written by `scripts/plugin-golden.ts`.
    - The test `every_ledger_reads_as_the_plugin_reads_it` holds each ledger to one class: read to the
      byte, refused by both, or refused as outside the subset. The class sizes are pinned.
    - `scripts/parity-fuzz.py` is a differential fuzz against the plugin. Anything Maestro reads must
      match, and anything the plugin refuses Maestro must refuse. A ledger drawn from the subset
      grammar that the plugin reads must be read, so a reader refusing everything cannot pass.
    - `scripts/lock-parity.sh` runs the plugin's own lock and answer code (bun, same pin) against
      the built binary. On the requests journal it meets Maestro's own lock port: each waits for the
      other's lock, a dead holder's or a reused pid's old lock is reclaimed, and 20 writers beside 20
      plugin holds write 20 whole lines. On the ledger it meets the writer of record, which holds that
      lock: `LOCK_PARITY_WRITER=<ask_ledger.py>` runs the real one; CI runs the stub, which proves
      Maestro's wiring only.
    - `scripts/parity-check.sh` regenerates the golden from the plugin at the revision pinned in
      `fixtures/parity/plugin-rev` and fails on any difference; CI runs it. To move the pin, edit
      `plugin-rev`, run `scripts/parity-check.sh --write`, and review the diff.
- **Limits.** `maestro asks` returns `total` and `truncated` alongside the page (`--limit`, default
  50).
- **Delegation and economy.** `maestro_core::delegation` and `maestro_core::economy` port the
  workspace's `scripts/delegation.py` (assessment, tier ladder, plan-graph rules, briefs) and the pure
  part of `scripts/fleet_economy.py` (capacity forecast, cadence modes, launch and resume gates, the
  economy by tier, and BRO-3223's spendable-account readiness, balancer bounds and resume gate), as of
  workspace `3395842d0` (ws#1112). The Python is the reference until the tick moves here (node `loops-port`).
  **Parity is claimed inside a typed schema** (`maestro_core::schema`), the shapes the real inputs hold:
  graph ids, kinds, repos, `done`, tiers and every list item are strings; signal counts are JSON integers
  within 64 bits (not bools, not floats, not digit strings), and so are tier counts; flags are bools;
  usage, sample and balancer numbers are numbers; timestamps are UTC strings
  `YYYY-MM-DDTHH:MM:SS[.ffffff]` ending `Z` or `+00:00` (the form the usage endpoint and the samples
  write), or epoch numbers, inside `datetime`'s years 1..9999. Inside it, messages, rounding, exit
  codes and uncaught-error kinds are the Python's for the same arguments (a runway past `datetime`'s
  years raises the same kind and decides nothing). **Outside it Maestro refuses** before any
  rule runs, naming the field (`graph.nodes[1].signals.est_loc: an integer within 64 bits, not a string
  (outside the schema Maestro reads exactly)`), where the Python would go on with Python's semantics on
  arbitrary input (`1` and `True` one dict key, `str.strip`'s separators, `int()` of any digit string):
  `plan` and `brief` exit 1, `economy` exits 1, a policy outside it is unreadable (classification fails
  closed). **The readers are held to Python's by measurement.** A JSON input (a `.json` graph, usage,
  state, samples, the tier file) is refused where serde_json and `json.loads` build different values: an
  integer no 64-bit integer holds, a float past f64's range, `NaN`/`Infinity`/`-Infinity`, and the
  integer `-0` (serde_json reads -0.0). A graph or policy is read within a YAML subset, the rule
  `maestro_store::yaml` follows for asks. These are refused with the reason and line named: a document
  the subset check cannot scan; a tab; a CR outside CRLF; a control character; U+0085, U+2028 and U+2029;
  a byte-order mark; anchors and aliases, tags and merge keys; a plain scalar holding `?`;
  a plain scalar PyYAML (YAML 1.1) and serde_yaml (YAML 1.2) read differently (`yes`, `off`, `0250`,
  `0o17`, `1e3`, `1:20`, `2026-10-23`, `.inf`); and a mapping key that is not a string. Quote the value
  to keep it. Each rule is there because a differential fuzz (`yaml_differential`, `json_differential` in
  `scripts/parity-delegation.py`) found documents the readers misread without it. The claim is that every
  document the CLI reads, PyYAML or `json.loads` reads to the same value, types strict. It is measured on
  each run (about 75,000 fuzzed YAML and 53,000 fuzzed JSON documents near the real inputs) and held by
  `cargo test` on goldens of PyYAML's and Python's readings. A refusal is always allowed: the CLI also
  refuses some documents Python reads. Known differences inside both: the CLI flags follow the
  subcommand (`maestro delegation plan G --repo N=P`, not `--repo N=P plan G`); JSON is printed with sorted
  keys and two-space indent; a duplicate YAML key is refused where PyYAML keeps the last value; `repr`
  escapes what the reference Python's `str.isprintable` refuses, from its Unicode tables (16.0, Python
  3.14; `crates/core/src/py_printable.rs`, generated and checked by the harness); a document serde_yaml cannot parse
  (a `%` directive among them) stops with its `YAMLError`; `maestro economy capacity` refuses a `--usage` that is not a list; a flag value outside its choices, or one `int()` refuses, prints argparse's error line, not its usage block (a repeated flag takes its last value, every occurrence checked against its choices, and `int()`'s Unicode digits are read, as in argparse). Argv argparse accepts that clap does not is refused with clap's error (exit 2), never read differently: an abbreviated flag (`--est` for `--est-loc`), a value starting with `-` (`--ticket -1`, `--files -1_000`) except an ASCII negative integer given to an int flag, a global flag given to a subcommand that does not take it (`plan --no-policy`), and an integer past 64 bits. A graph repo path in `~user/` form is refused by name (exit 1); only `~` and `~/` expand. The sample cache, transcript reading
  and the economy ledger stay in the Python. The tier ladder equals the plugin's `DEFAULT_TIER_LADDER`
  (maestro-paseo `shared/tiers.ts`).
  - `fixtures/delegation/golden.json` is the Python's output on deterministic cases, graph validation
    with files on disk among them; the test `crates/core/tests/parity_delegation.rs` holds the Rust to
    it, and `scripts/mutation-check.sh` breaks the guards listed under "Ports of delegation.py". Its
    type cases give every graph, usage-row, sample, balancer-state and tier field a value of each type;
    a case outside the schema holds the field the harness's own reading of the schema refuses
    (`refusal` in `scripts/parity-delegation.py`), and the Rust must refuse that same field.
  - `fixtures/delegation/yaml11-golden.json` is PyYAML's implicit resolver on 6,733 plain scalars; the
    CLI's YAML 1.1 reading (`yaml11` in `crates/cli/src/port.rs`) is held to it by its unit test.
  - `fixtures/delegation/yaml-golden.json` (6,000 fuzzed documents with PyYAML's reading) and
    `json-golden.json` (about 4,000 with `json.loads`'s) are replayed by `cargo test`
    (`the_cli_reads_yaml_as_pyyaml_or_refuses`, `the_cli_reads_json_as_python_or_refuses`): every
    document the CLI reads must read to Python's value.
  - `fixtures/delegation/cli-golden.json` is the Python CLIs' output on scratch repos (bindings, nested,
    absent and same-directory repos, policies); `crates/cli/tests/delegation.rs` rebuilds the
    layout and replays every case through the binary.
  - `python3 scripts/parity-delegation.py --workspace ~/broomva` fails unless both goldens are the
    Python's output at the workspace's `origin/main`, the same cases agree through `maestro
    parity-eval`, both CLIs agree on every real `docs/plans/*.graph.yaml` and on the scratch-repo
    scenarios, both forecasts agree on the live usage snapshot, 100,000 random runways agree to the
    microsecond, and the plugin's `tiers.ts` at `fixtures/delegation/tiers-rev` agrees. `--write`
    regenerates both goldens: review their diff.

## The owner surface (MCP App)

`crates/view` renders Maestro for people. An agent composes a screen from catalog blocks, and
Maestro decides every value on it:

- `maestro_ui_catalog` lists the block types (`stack`, `snapshot`, `needs`, `asks`, `ask`, `work`,
  `loops`, `initiatives`, `fleet`, and the Decisions screens `decisions` and `decision`) and their
  props. An open decision on these screens links to the secure web page that takes the owner's passkey-signed answer (BRO-4042): the bridge opens it through the host (`ui/open-link`), since the App's frame cannot run a passkey. The origin is `MAESTRO_WEB_ORIGIN`, else the one `maestro-web` records in `<owner dir>/web-origin` at start. Props are handles and filters only (a ledger
  name, an ask id, a project, a state, a limit); no block carries text, numbers or markup.
- `maestro_ui_render { root, blocks }` validates the spec, places what it can and reports every drop
  with its reason (an unknown type, a prop the type does not take, a cycle, a missing or unreachable
  block, more than 64 blocks or 6 levels). It reads every value from a Store built for that call and
  renders HTML with maud. A source that could not be read renders as unavailable, never as 0 (an ask
  card on a ledger that exists but did not read says so, not "no ledger"). Lists without a `limit`
  (loops, initiatives, fleet) stop at 50 rows and say how many more there are. In an MCP
  Apps host the result opens `ui://maestro/view.html`, which shows it and polls the app-only
  `maestro_ui_poll` with its revision every 15 s while visible; a poll returns html only when the
  revision (sha256 of the html) changed. `format: "snapshot"` returns a standalone HTML document with
  no script as the text result, for a host without MCP Apps (T3's `html_render` in Claude threads).
- The App page is the foundation CSS (`design-system/broomva`), `crates/view/assets/view.css` and one
  script, `assets/bridge.js`: the official MCP Apps client (`@modelcontextprotocol/ext-apps` 2.0.3),
  built with bun from `crates/view/bridge/src`. The build is checked in; `scripts/bridge-check.sh`
  (in `ci.sh`) fails unless it is what bun 1.4.3 builds from the source, and the crate's test pins its
  sha256. The page's Content-Security-Policy allows no fetch and no script but that bridge, by its
  hash, so markup in a forged tool result runs nothing (the e2e checks it). There is no WebAssembly:
  T3's CSP blocks it.
- The Flows pages (`/flows`, `/flows/kernel/<flow>`, `/flows/run/<instance>`) read the flow
  ledger as `maestro_flow_status` does, under one shared lock and writing nothing
  (`crates/mcp/src/flows_web.rs`), and state only what the kernel's reads report (status and the
  stop gate's assessment). The ledger is the catalog: a kernel is a flow name, a revision is the IR
  hash its runs pinned; its shape is drawn only once a run of it replayed. A kernel's page draws its shape
  (nodes by class, needs, switches, repeats, with the open runs at each node), its ontology and
  its lineage (each revision with what changed from the one before). A run's page shows where it
  is (held claims, ready nodes, waits, a pending repeat verdict), its shape coloured by replay,
  and its raw log with each event replay set aside marked. A wait on an ask links to the ask in
  Decisions, which says whether it is answered; these pages never say `Needs you`. Every count
  comes from one accounting (`flows::Tally`), and a run not read or not replayed is counted
  unknown, never open, finished or absent. While open, a page re-reads itself (every 2 s with a
  run going, `crates/view/assets/live.js`, tested by `crates/view/assets/live.test.js`) and swaps
  in place.
- The web pages (`maestro serve --http`: `/decisions`, `/decisions/<ledger>/<id>`, `/today`,
  `/flows`, `/health`) are the same blocks rendered on the server, laid out as the approved design
  (maestro#20, BRO-3783). They run one script, named in the policy by its hash: `crates/view/assets/owner.js`
  with `navigation.js` and `live.js` joined to it. An open decision takes the owner's answer in place (BRO-4042): choose an option, add a
  note, press Answer, confirm with Touch ID or Face ID. Maestro holds it 8 seconds for undo, writes
  it to `maestro/ledger` in its own checkout (`MAESTRO_ANSWERS_CHECKOUT`, else
  `~/.local/state/maestro/answers-checkout`) with the passkey's proof in the commit's
  `Maestro-Owner-Proof` trailer, tells the asking T3 thread (`origin.session`), and opens a
  landing PR into main set to merge when its checks pass. The answer takes effect when written
  to the branch after the undo window.
  Answering needs a secure origin, `MAESTRO_WEB_ORIGIN` (for example
  `https://<mac>.<tailnet>.ts.net` behind `tailscale serve`, or `http://localhost:<port>`), and a
  passkey set up once at `/owner` with the code Maestro prints at start. Passkeys live in
  `MAESTRO_OWNER_DIR` (else `~/.local/state/maestro/owner`), with `receipts.jsonl` beside them.
  `MAESTRO_T3_BIN` names the T3 CLI (else the CLI of the running T3 server, the version `~/.t3/runtime/service-state.json` records, since `~/.t3/bin/t3` runs the desktop app's and refuses a server of another version); `MAESTRO_ANSWERS_LOCAL=1` writes without
  pushing or landing. `view.css` holds the Liquid Dawn and Maestro Midnight tokens
  the App shares; `crates/view/assets/web.css` adds the shell (counts from the same read as the page),
  the queue beside the decision, and the phone pager. "Nothing needs you" shows only on a whole read.
- `today` is the Today screen (design page 10): a headline composed from one snapshot that names the
  commit read and its age, count pills (needs you, running, open asks, silent loops, landing), the
  top decision in queue order, work running now with the tier, model, thinking, harness, node and
  budget its frontmatter carries, and Nodes (unavailable until host adapters read a node census).
  Beside it, `health` (also a block on its own): the plan graphs (`docs/plans/*.graph.yaml`) whose
  ticket a live initiative links, with node state marked unavailable (it lives in Linear, which
  Maestro does not read yet); each loop's heartbeat (ok, drift, review overdue, no receipts, or not
  known when the ticks ledger did not read clean) with its last 24 ticks; the economy from core's
  capacity over the usage rows in `MAESTRO_USAGE`; and the last hour's tick receipts.
- `scripts/e2e.sh [view|decisions|today] [DIR]` runs the App in Playwright WebKit through a real MCP Apps host
  (the ext-apps `AppBridge`) against `maestro serve --http`: on the real ledgers at `origin/main`,
  and on a scratch copy of the fixture that it edits to prove the poll; it also sends a forged result
  whose inline handler must not run. It writes screenshots at 390
  and 1440 px, light and dark. It is not in `ci.sh` (it needs WebKit: `cd crates/view/bridge && bun
  install && bunx playwright install webkit`).

The catalog is a draft (`0-draft`) until node `catalog-freeze` publishes it as a versioned schema.

## Harness registration

| Harness | Registration |
|---|---|
| Claude Code (and T3 Code threads on the Claude provider) | `claude mcp add maestro -s local -- ~/.local/bin/maestro mcp` |
| Codex (and T3 Code threads on the Codex provider) | `[mcp_servers.maestro] command = "~/.local/bin/maestro"`, `args = ["mcp"]` in `~/.codex/config.toml` |
| Any MCP client | stdio: `maestro mcp`; Streamable HTTP: `http://127.0.0.1:7171/mcp` while `maestro serve --http` runs |

Context injection through a hook, for example Claude Code `SessionStart`:

```json
{ "type": "command", "command": "~/.local/bin/maestro context --format hook --stdin --event SessionStart" }
```

The hook path never fails a session. On any error it prints nothing and exits 0.

### The flow stop gate

A Stop hook that runs `maestro flow stop-gate` refuses a final message while the session's flow
work is open (see the stop gate under the flow commands). It reads the session from
`MAESTRO_SESSION` and the claim from the caller variables, which a hook process inherits from its
harness (Claude Code passes its environment to hooks; Codex 0.164 does too, measured). With no
session named, it binds the stop through `T3CODE_THREAD_ID` (Claude) or the stdin `session_id`
(Codex) as an attributed write does: no variable lets the stop through silently, and a binding
that is unavailable (variables that disagree or do not resolve, a registry that does not read)
lets it through, records `StopUnverified` on each candidate thread's unfinished instances, and
files the alert. One case files none: a process nested in a T3 thread (a `codex exec` an agent
starts there, or a harness started from that process's shell) carries the thread's
`T3CODE_THREAD_ID` beside a Codex id of its own that no thread ever carried, the stdin
`session_id` or `CODEX_THREAD_ID`. When that thread owns no unfinished instance, the stop can
leave no flow work, so it goes through with a note. Nothing in
this repository wires it into real settings; `--check-install` reports whether a file does.

| Harness | Stop hook | Blocks a stop | The gate |
|---|---|---|---|
| Claude Code | `Stop` in `.claude/settings.json`; stdin has `stop_hook_active`, `last_assistant_message` | yes: `{"decision": "block", "reason"}` or exit 2 (code.claude.com/docs/en/hooks); it overrides a block after 8 continuations in a row | refuses |
| Codex 0.164.0 | `Stop` in `hooks.json` (`$CODEX_HOME/hooks.json` or a project's `.codex/hooks.json`), feature `hooks` stable and on; the hook runs only once trusted (`/hooks`, or `hooks.state` in `config.toml`) | yes: the same JSON, or exit 2 with the prompt on stderr; its schema `stop.command.output` admits no other key | refuses |
| A turn-end program that cannot block | | no | `--cannot-block`: appends `StopUnblockable` (`harness_cannot_block`) and files the alert |

Codex's answer was measured on 0.164.0 (open question 1 of the flow kernel spec): its binary
embeds `stop.command.input` (with `stop_hook_active`) and `stop.command.output` (`decision:
"block"`, `reason`), and a trusted Stop hook that blocked once made `codex exec` continue: the
model answered, the hook said `Stop Blocked`, the model answered the hook's reason, and the
second stop came with `stop_hook_active: true`.

Claude Code, `.claude/settings.json`:

```json
{ "hooks": { "Stop": [ { "hooks": [ { "type": "command", "command": "~/.local/bin/maestro flow stop-gate --harness claude", "timeout": 60 } ] } ] } }
```

Codex, `~/.codex/hooks.json` (then trust it with `/hooks`):

```json
{ "hooks": { "Stop": [ { "hooks": [ { "type": "command", "command": "~/.local/bin/maestro flow stop-gate --harness codex", "timeout": 60 } ] } ] } }
```

Before 2026-10-18 both registrations pointed at the T3 MCP proof of concept,
`bun apps/maestro-paseo-t3-mcp-ui/mcp/server.ts`. The Claude Code entry also passed `--demo`.

## Environment

| Variable | Default |
|---|---|
| `BROOMVA_WORKSPACE`, then `MAESTRO_WORKSPACE`, then `BSTACK_WORKSPACE` | `~/broomva` (the registry's workspace root; `--workspace` overrides) |
| `MAESTRO_TREE` | `origin/main` |
| `MAESTRO_WORK_ROOT` | `workRoot` from `$BROOMVA_HOME/config/maestro/config.json`, then from `~/.config/maestro-paseo/config.json`, else the registry's `machine.work` (`~/.broomva/work`, or the legacy `~/maestro` while only it exists) |
| `BROOMVA_HOME` | `~/.broomva` |
| `MAESTRO_FLEET_STATE` | `~/.local/state/fleet-reconcile` |
| `MAESTRO_PASEO_ASK_LOCKS` | `~/.local/state/control-asks/locks` (the plugin's ask-ledger lock root) |
| `MAESTRO_ASK_LEDGER` | `<workspace>/scripts/ask_ledger.py` (the writer `ask file` runs: `ask_ledger.py file`) |
| `MAESTRO_REQUESTS_WAIT_MS` | `30000`: how long a request waits for the journal lock (1–60000 ms) |
| `MAESTRO_SESSION` | none: the session agent requests name (and the stop gate gates); optional for flow writes in a T3 thread |
| `MAESTRO_IDENTITY` | `attributed`: an unsigned T3 flow write is attributed by the process's thread variable; `strict` turns that off (any other value is strict) |
| `T3CODE_HOME` | set by T3: T3's registry root when `MAESTRO_T3_HOME` is unset, then `~/.t3` |
| `MAESTRO_ALERT_LEDGER` | `bstack-fleet.yaml`: the asks ledger the stop gate files fleet alerts into |
| `MAESTRO_USAGE` | unset: a file holding `provider_manager.py --json usage` output, which the economy reads; unset, the economy is unavailable |

Inside the workspace, each name is read from `.broomva/<name>` when the tree has it and from
`.control/<name>` otherwise, on disk and at a git revision alike; a tree holding both is a read
error for that name. Work under `$BROOMVA_HOME/work` is filed by kind,
`<initiative>/<slug>/_work.md` (`_unfiled` for none); any other work root is flat, `<slug>/_work.md`.

## Layout

| Directory | Package | Role |
|---|---|---|
| `crates/core` | `maestro-core` | Typed domain, no I/O: work states and transitions, asks, needs, loops and drift, ticks and due tiers, initiatives, grants, fleet, sessions namespaced by surface, surfaces, harnesses and nodes, authority, context packets, delegation tiers and plan graphs, the capacity economy |
| `crates/store` | `maestro-store` | Readers for the on-disk control plane (working tree or a git revision) and the shared views |
| `crates/flow` | `maestro-flow` | The flow ledger and its kernel: the one writer of `.broomva/flows` |
| `crates/mcp` | `maestro-mcp` | MCP server: read tools, agent request tools, the flow kernel's tools, the `maestro_context` prompt, and `maestro://` resources |
| `crates/cli` | `maestro` | The `maestro` binary |

## Develop

```bash
bash scripts/ci.sh             # the whole gate, as CI runs it (needs bun and network for parity)
cargo test                     # the suite alone
scripts/mutation-check.sh      # each guarded predicate's mutant must fail the suite (MUTANT_SHARD=i/N: every Nth)
python3 scripts/mutant-scope.py --base origin/main   # the mutants this branch can affect, as a PR runs them
MUTANT_SCOPE='crates/store/' scripts/mutation-check.sh   # only those mutants (MUTANT_PACK=k: k per shard)
python3 scripts/parity-delegation.py --workspace ~/broomva   # the delegation and economy ports against the workspace's Python
```

Tests run against `fixtures/machine/`, a miniature machine layout, so they never touch real ledgers.

### The legacy folder ratchet

The contract, in two sentences. The ratchet lists every code file that mentions the legacy folder
name `.control` at all; a pull request may not add a file to that list. New code spells neither
folder name and resolves paths through the generated path reader; existing mentions are
grandfathered in `scripts/control_readers_baseline.json`, and the list only shrinks.

`scripts/check_control_readers.py` reads the tracked code files (Rust, scripts, workflows, TOML)
and lists those with a mention: `.control` where the character before the dot is not a letter,
digit, `_`, `)` or `]` (so `self.control` is not a mention) and the character after is `/`, a
quote, a backtick or the end of the line. That is one pattern, `MENTION`, used for every file. Nothing
is paired: a file that also names `.broomva` is listed all the same. The count is of mentioning
files; it is not the workspace sensor's "unpaired" count, and the two do not compare. A file under a
directory named exactly `docs`, `research`, `archive`, `node_modules`, `.control` or `.broomva` is
skipped (whole path components: `crates/mydocs/x.rs` is code). It runs first in `scripts/ci.sh` and
in the `control-readers` workflow, on every pull request and on pushes to main, with
`scripts/test_control_readers_ratchet.py`, which proves on a fixture repository that it fails.

On a pull request the check is given `--base-ref origin/<base>` and also compares the PR's baseline
with the base branch's. A path the base's baseline does not list fails, so a PR cannot add a file
and regenerate the baseline to match. The exception is a rename: the new path passes when the same
PR removes the old path from the baseline and `git diff -M` reports the file as renamed. On a push
to main or in a local run that comparison is skipped and the check prints a note; it is also skipped,
with a note, when the base branch has no baseline file yet (the change that introduces it), and the
failure output says so.

What it does not catch. It is a ratchet against drift, not a defence against someone evading it:

- A mention assembled from pieces, such as `format!("{}{}", ".", "control/asks")`, is not found.
  Review covers constructed paths.
- A comment counts. A code file whose comment names the legacy folder is listed. Reword it.

```bash
python3 scripts/check_control_readers.py                    # exit 1 and the new files, if any
python3 scripts/check_control_readers.py --base-ref origin/main   # also: the baseline did not grow
python3 scripts/test_control_readers_ratchet.py             # the ratchet's own test
```

To resolve a failure, do not spell the folder name: resolve the path through the generated path
reader, `maestro_store::broomva_paths` (`crates/store/src/broomva_paths.rs`), which reads
`.broomva` or the legacy folder as the tree has it. It is generated in bstack by
`scripts/gen_paths.py` and vendored here byte for byte by `scripts/vendor-paths.sh`; it is the one
file meant to keep naming both folders. Do not add the file to the baseline. When a file leaves the
list the check passes and prints the lines to delete from the baseline. A change that adds a line
to it fails on a pull request, unless the line is a renamed file's new path.

Design system: `DESIGN.md` and `design-system/broomva/` are the Broomva foundation profile. Work-state
labels in `maestro-core::work::WorkState` are the canonical agentic-work vocabulary, and they are tested.


## Agent Skills over MCP

Opt in to the pilot catalog with `maestro serve --http --skills-dir skills/mcp` or
`maestro mcp --skills-dir skills/mcp` from this checkout. A catalog directory contains one
directory per skill. Maestro reads the full bundle at startup, and MCP 2026-07-28 clients
discover it with `server/discover`. A host without Skills over MCP can install the same
directories in its local Agent Skills location.

Set `--previous-skills-dir` to the exact bundle used by the preceding release during a
rollout. Previous URIs still resolve to the previous bytes. Drop that directory from the
configuration when its release is retired. Pass only release directories prepared by the
operator.

The `bstack`, `dogfood`, `handback`, and `disambiguate` packages in `skills/mcp` come from
`broomva/skills` at `5d11f9da35a120c0d097817392a221fbd18ae85f`. Their frontmatter
descriptions were shortened for the Agent Skills limit. The bundle includes each workflow's
local references and the license. The Maestro brief is maintained here.

For a host with a local skill of the same name, use the host's server-qualified
MCP skill identity when selecting the published copy. The companion workflows
expect the local Bstack tools when their instructions call for them.

## Durable MCP tasks and decision links

Run `maestro serve --http --task-db /private/path/mcp-tasks.sqlite` on loopback to
enable Tasks. Use a local, private state directory. The database holds temporary
protocol state and can be recreated if it is lost. Losing it also loses outstanding
handles. The report reads fleet health from the same telemetry as the Health page.

A verified client supplies `Maestro-Session`, `Maestro-Cwd`, and its bearer
credential as transport headers on every task request. Direct uses its registered
launch token. A bridge uses the base64url encoding, without padding, of the
signed credential JSON and includes `Maestro-Node` when the bridge requires it.
The current MCP client's per-request capabilities must declare
`io.modelcontextprotocol/tasks`. Set a stable UUIDv7 `retry_key` in
`maestro_health_report` to get a task handle. Reusing that key with different
arguments returns an error. Clients can otherwise read the report synchronously.

Enable `--task-decisions` to pilot `maestro_wait_for_decision` on the daemon with
the configured HTTPS Decisions relying party. A client that declares URL
Elicitation and Tasks can request `interactive: true` with a retry key. Accepting
the URL returns the task to working. It completes after Maestro reads the
authoritative answer. Decisions still owns passkey confirmation and the
eight-second undo window. An ordinary call gives the ask handle, Decisions URL
when available, and `maestro_ask_get` for clients that need to inspect it later.

Stop accepting new observers by removing `--task-decisions`. Use
`--drain-tasks` with the existing database to stop all new task creation and
keep serving stored handles. The daemon retains terminal results for 24 hours.
Reports have a five-minute deadline, and a decision observer has 30 minutes.

## MCP extension pilots

`maestro serve --http --fixture-file-transfer` offers the synthetic loop health
fixture to clients that declare Files download support. The result supplies
the file's size and SHA-256 digest in protocol metadata. Production evidence
transfer needs an approved storage and retention decision.

Run the isolated HTTP smoke check with
`cargo build --locked -p maestro` and `python3 scripts/acceptance/mcp-upgrades.py`.
It checks all bundle bytes, restart recovery, URL consent and fallback, and
the Files download. `python3 scripts/acceptance/t3-events.py --fixture` verifies
cursor and gap handling over 20 simulated T3 transitions. The Events pilot's
live mode runs one scoped poll against a local T3 endpoint with an external
client credential and records each observation before advancing the cursor.
Maestro continues to reconcile through its existing T3 source.

### Decision notifications in the installed web app

Web Push is opt-in per installation. When configured, an installation receives a
generic Maestro notification for a new open ask with options in Decisions. Tapping
it opens that decision. The sender reads the canonical `main` and `maestro/ledger`
refs, checks for answers waiting to land, and checks again on retry. Existing asks
are recorded as a baseline at opt-in. The worker checks about once a minute while
the daemon is running. Failed deliveries back off for up to an hour, and the push
service can hold an accepted delivery for five minutes. Maestro keeps a delivery
receipt per ask and installation and uses the same notification tag for retries.

**Server enablement**

1. Build the reviewed commit with `cargo build --release --locked -p maestro`.
   Deploy the resulting `target/release/maestro` through the existing HTTPS owner
   web daemon's binary path. Keep its origin, passkey data and workspace settings.
2. Generate a VAPID key pair with `web-push generate-vapid-keys --json` (the
   `web-push` npm CLI). Store just the URL-safe base64 `privateKey` in a private
   file owned by the daemon account with mode `0600`. Keep the file outside Git.
   Keep the same key across restarts so installed subscriptions continue to work.
3. Set `MAESTRO_PUSH_KEY_FILE` to that file's absolute path and
   `MAESTRO_PUSH_CONTACT` to an operator `mailto:` or HTTPS contact in the
   daemon's local service environment. The daemon derives the matching public
   key. Allow outbound HTTPS to the push provider and keep the workspace's
   existing Git read access. Restart the existing service. Leaving
   `MAESTRO_PUSH_KEY_FILE` unset disables delivery.
4. On iOS 16.4 or later, open the HTTPS Maestro origin in Safari and add it to the
   Home Screen. Open Maestro from the icon. In **Settings**, enroll an owner
   passkey if needed. Tap **Enable notifications**, allow the iOS prompt, then
   tap **Confirm with passkey to enable**. To revoke, use **Disable notifications**
   and confirm with the passkey. Revocation removes the server subscription
   before asking the browser to unsubscribe it.

For a delivery check, use an isolated workspace/remote, owner state directory,
HTTPS origin, VAPID key and test installation. Enroll a test passkey and file a
new ask with options after opting in. Exercise one ask with the app open and
another with the app closed. Confirm the generic copy and exact decision links,
then revoke and confirm a later fixture ask produces no push. Real delivery needs
a device that supports Web Push and can reach the HTTPS owner origin on tap.
