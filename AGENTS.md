# Maestro: agent rules

## What this repo is

Typed governance metalayer: the `maestro` CLI and MCP server over the workspace control plane. See
`README.md` for commands and `docs/specs/2026-10-18-maestro-rust.html` for design and phases.

## Boundaries

- **One writer per ledger.** Maestro is read-only in phase 0. Do not add a write path to
  the asks or initiatives folders (`.broomva/`, legacy `.control/`), `.broomva/loops`, the work root or the loops ledger
  without the phase that transfers ownership. A second writer is the defect the BRO-3186 contract
  forbids. The one exception is the flow ledger (`.broomva/flows/` and the coordination files
  the ADR allows beside it), a new family with no prior
  writer. `crates/flow` is its only writer, and nothing else writes there
  (`docs/adrs/2026-11-06-flow-ledger.md`).
  The second exception is the ledger fast lane (BRO-4042 and BRO-4093, owner decisions
  2026-11-20 and 2026-11-22): Maestro files asks through `ask_ledger.py` and writes them only
  in its own checkout on `maestro/ledger`. The web pages take an answer only with a passkey
  assertion over the ask's ledger, handle, entry hash, option and note (`crates/store/src/passkey.rs`),
  and `crates/mcp/src/answers.rs` writes it to that branch, never to the owner's checkout or main.
  Its edit is `maestro_store::answer`, which inserts the answer keys and refuses unless every other
  ask reads back unchanged. Nothing else in Maestro writes an answer.
  Known limit, accepted by the owner on 2026-11-21 until Maestro runs under its own macOS user: a
  passkey stops a forged click and an answer by curl, but not an agent running as the owner's OS
  user that deliberately attacks Maestro's own files or first passkey setup.
- **No owner verb on a model-visible surface** until an authenticated owner path exists.
  `crates/mcp/tests/dispatch.rs` enforces this, so keep it green and do not weaken it.
- **Unread is not empty.** Every reader returns a `Section` with its source and errors. Never collapse
  a failed read into an empty list.
- **Validator of record.** `scripts/ask_ledger.py` in the workspace validates asks. Do not
  reimplement its rules here. `maestro asks validate` delegates to it.
- **Vocabulary.** Work-state labels are exact: `Queued`, `Running`, `Stuck`, `Needs you`, `Done`,
  `Standing`. `Needs you` is used only for a concrete hold on the owner.
- **The fleet skill acts, Maestro reads.** Do not send agent mail or spawn sessions from here. That
  stays in the fleet skill until a host adapter phase lands. The one exception: once the owner's
  signed answer is written, Maestro tells the session the ask names in `origin.session` (a T3
  thread), with `t3 thread send`, as that thread's next turn (BRO-4042).

## Gates

```bash
bash scripts/ci.sh   # fmt, clippy, tests, mutation check, plugin parity; CI runs it as the `ci` check,
                     # after fifty-six `mutants` jobs split the mutation check (MUTANT_SHARD=i/N)
```

On a pull request those jobs run only the mutants the change can affect, as
`scripts/mutant-scope.py` picks them: the mutants of each crate whose `src/` or `tests/` it
changes; for audited runtime assets under `crates/view/assets/` (verified by `--selftest` to be
embedded only by `crates/view/src/` and not read directly by any crate's `tests/`), the mutants of
`crates/view/` and its transitive reverse workspace dependents; also those crates' dependencies and
every mutant outside the crates when it changes an existing file in a touched crate's `tests/` in
any way (only a new test target keeps its crate alone); and every mutant when it changes anything
else that could move a verdict (the mutation script, whose list is shell code, the workflow, Cargo
files, a crate's manifest or build script, any unaudited asset or other folder compiled into the
crates, the scripts, any path not known to be inert). A push to main runs every mutant, so a
regression only the whole list sees surfaces there (BRO-4350, owner decision 2026-12-03).

A behaviour change ships with a test. A guard, such as an authority check, a drift rule or a
degraded-source rule, ships with a test that fails when the guard is removed, and a line in
`scripts/mutation-check.sh` that proves it.

A PR touching one of the workspace policy's eight governance paths (here `CLAUDE.md`, `AGENTS.md`
and `.control/rcs-parameters.toml`; also `METALAYER.md`, `.control/policy.yaml` and three
`docs/references/` files, should a PR add one) runs the `stability-check` job
(`.github/workflows/l3-stability.yml`, BRO-3702). It runs bstack's scripts, pinned to one commit, in
a cleared environment bound to this checkout: `compute-lambda.sh` recomputes the RCS lambda from
this checkout's `.control/rcs-parameters.toml`, passed by path, and fails on drift, and
`l3-rate-gate.sh` reports the L3 rate. It runs `scripts/governance-check.py`: `CLAUDE.md` points to
this file, the shard count above equals the length of the `ci.yml` shard list (3 to 83 shards, the
range its selftest models), all eight paths trigger the job and count toward the rate when a commit
modifies them (the pinned `l3-rate-gate.sh` does not count additions or deletions), and the
backticked paths in `CLAUDE.md` (a token with a slash or a file extension) exist in exact case and
trigger it too; prose and links in `CLAUDE.md` are not read. The shard check is count consistency
only: whether `ci.yml` actually runs the mutation check (its job and step conditions,
`MUTANT_SHARD`, `continue-on-error`, the `ci` job's needs) is guarded by the required `ci` check and
by P20 review of `ci.yml` changes, not by this check. The workspace policy's governance tier needs
this check to pass before p9 merges such a PR. The checker reads YAML with mikefarah yq v4 and
checks that the pinned `compute-lambda.sh` reads exactly the level parameters it holds (locally, set
`BSTACK` to a bstack checkout at the pin). Every refusal is a registered guard, except the input
readers' (a file or document the checker cannot read). Each guard, disabled alone, fails its own
case built from the live values. A completeness scan is registry hygiene: it fails on any refusal
outside the registry, and it runs before any check, in every mode. Its data tables (the governance
paths, the refused characters and byte classes, the step order) are part of the reviewed contract:
deleting an entry removes its guard and its case together. The checker and the workflow come from
the PR they judge; they catch mistakes, not a PR that rewrites them, which is P20 review's job. A
guard's predicate logic is verified by review, not proven correct for all inputs. After changing the
checker, run `python3 scripts/governance-check.py --selftest` (the scan, then every case) and
`--mutation-proof` (the scan, then each guard disabled alone).

## Copy

Sentence case. No emoji, no em dashes, no title case. Follow `DESIGN.md` voice rules for any
user-facing text, including CLI output.
