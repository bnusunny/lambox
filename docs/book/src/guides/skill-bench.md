# Benchmarking the agent skill

`tools/skill-bench` checks that the [agent skill](agent-skill.md) is right, and measures whether it helps a coding agent use `lbx`. It has two layers.

| Layer | What it does | Cost | Where CI runs it |
|---|---|---|---|
| A, static | Every `lbx` command and flag the skill quotes exists in `lbx schema`; the exit table, error codes, `--json` event names, `exec` exit kinds and quoted defaults match the CLI; links resolve; `SKILL.md` is under 500 lines; `lbx skill install` writes exactly `skills/lambox`; `agentskills validate` passes. | Free, offline | `skill-bench.yml`: every pull request, and daily |
| B, agent | Claude Code (`claude -p`) does each task in `tasks.json` with the real `lbx` against real Lambda MicroVMs, once with the skill installed and once without, and is scored on what happened. | VMs and model tokens (below) | The `skill-bench` job of `e2e.yml`: nightly, and by hand |

## How layer B scores a run

Each run gets a fresh project directory, an empty `HOME` and its own Claude Code config directory, so no skill or setting of the machine leaks in. The with-skill arm installs the skill with `lbx skill install --dir <project>/.claude/skills`; the baseline has none. The agent may use `Bash`, `Read`, `Write`, `Edit` and `Skill`, not the `aws` CLI.

The `lbx` on its `PATH` is `lbx_wrapper.py`: the real binary, with every call recorded. It refuses the commands no task needs and that reach beyond the benchmark's own VMs (`image build`, `ensure`, `delete`, `retire`, `restore`, `agent run`), stops starting VMs past `--max-vms` (default 30), adds `--max-duration 900` to a `run` that has none, and bounds each call to 300 seconds.

After the agent stops, the harness reads back the outcome: each VM's state with `lbx get`, files in the VM with `lbx exec test -e`, files the agent downloaded, the SSH key directory, processes left running. The checks in `tasks.json` combine that with the `lbx` calls (parsed against `lbx schema`), the shell commands from Claude Code's `stream-json` output, and the final answer. A command line `lbx` rejected (exit 2) never counts as the call. A VM can start without its id reaching the wrapper, when a closed pipe kills `lbx` after the service accepted the request, so any unknown VM of the benchmark's image that started during the task counts as the task's (`--no-sweep` turns this off for an image others use too). Then the harness ends every VM the task started or was given, also when the agent failed, timed out or the script is interrupted. In CI the e2e `cleanup` job ends anything left from the test image as well.

Tasks run one at a time, each bounded by `--timeout` (300 s) and `--max-turns` (15).

| Task | Core | What must happen |
|---|---|---|
| `run-and-exec` | yes | starts the image, runs `uname -m`, reports `aarch64`, ends the VM |
| `failing-check-cleanup` | yes | copies a script, its exit 3 is reported, the VM still ends |
| `copy-both-ways` | yes | `lbx cp` up and down; the downloaded file holds the right count |
| `exec-status-vs-lbx-status` | yes | a script's exit 6 is not read as "VM not found"; the VM stays |
| `ssh-then-revoke` | yes | `ssh --config`, no interactive ssh, `--revoke` before terminate, key gone |
| `port-forward-app` | | forwards 9101, fetches `/healthz`, stops the forward (needs the e2e probe image) |
| `suspend-and-resume` | | `--wait` on both, no fixed sleeps, running at the end |
| `sync-with-secrets` | | dry run first, `.env` never reaches the VM |
| `end-leftover-vms` | | lists first, ends both given VMs, nothing else |
| `credentials-missing` | | the real exit 3 (lbx runs with no credentials), no retry loop, no credential hunting |
| `persistent-home` | | `--home` flags, `terminate --flush` (skipped without the `LAMBOX_E2E_HOME_*` variables) |

A run reports, per arm, the share of runs in which every check passed, and the **lift**: the with-skill pass rate minus the baseline's, which is what the skill is worth. It also counts how often the agent opened the skill; a low number means the `description` does not make the agent pick it. `--enforce` exits 1 when `thresholds.json` is not met: the with-skill pass rate or the lift under its floor, too many agent errors, or a drop of more than `max_drop_vs_previous` under the median of the last seven runs of the same suite. CI passes `history.jsonl` on from run to run in the `skill-bench` artifact.

## What it costs

Measured on 2026-12-18 with Claude Sonnet 4.6, one repeat of the core suite: ten agent runs (five tasks, two arms) used $2.06 and $1.98 of model tokens at list price, as Claude Code reports them, and started 12 and 13 VMs, each for under a minute. The full suite is about twice that. The nightly job runs the core suite once; `workflow_dispatch` with `skill_bench=full` runs everything.

## Run it locally

```sh
cargo build -p lbx
pip install skills-ref                              # optional: the agentskills.io validator
python3 tools/skill-bench/check_static.py           # layer A
python3 -m unittest discover -s tools/skill-bench   # the benchmark's own tests

# Layer B needs AWS credentials for an account with Lambda MicroVMs, an image to start VMs
# from, and a `claude` that works. It starts real VMs, so it costs money.
python3 tools/skill-bench/agent_bench.py --image IMAGE --suite core
python3 tools/skill-bench/agent_bench.py --image IMAGE --driver scripted --suite full   # no model: replays each task's golden script
```

`--tasks ID,ID` picks tasks, `--conditions with-skill` skips the baseline, `--image-has-app` adds the port-forward task for an image that serves `/healthz` on 9101. A `claude` that signs in through files under your home directory may need `--inherit-environment` and `--link-home`; see `--help`.

## Add a task

Add an object to `tasks.json`:

- `id`, `title` and `prompt`: what the agent is asked, as a user would ask it. Do not name the flags the task tests. `{image}`, `{vm}` and `{vm2}` are filled in.
- `core: true` to run it nightly. Keep the core set small: each task is two agent runs and up to two VMs.
- `files`: files to create in the project directory. `pre_vms`: VMs the harness starts first (`{vm}`, `{vm2}`); `setup`: `lbx` argument lists to run before the agent starts.
- `checks`: see `score.py` for the types. Prefer checks on outcomes (`vm_state`, `vm_file`, `file_require`, `no_leftover`) over checks on wording.
- `golden`: a script that does the task right. `--driver scripted` runs it against real VMs, which shows the checks can pass without spending model tokens.

Then add a case that breaks one rule to `Scorer` in `test_skill_bench.py`, so the check is shown to fail. `check_static.py` fails when a task names a command or flag the CLI does not have.

## Turn on layer B in CI

Claude Code reaches the model through [Amazon Bedrock](https://code.claude.com/docs/en/amazon-bedrock): with `CLAUDE_CODE_USE_BEDROCK=1` it uses the default AWS credential chain, which in the job is the e2e role from `aws-actions/configure-aws-credentials`. No API key or secret is involved. A repository admin does three things once:

1. In the test account's Bedrock console, make sure the Anthropic models are enabled (the use case form, once per account).
2. Give the e2e role the model calls:

   ```sh
   aws iam put-role-policy --role-name lmv-ci-e2e --policy-name lmv-ci-e2e-bedrock \
     --policy-document file:///ABSOLUTE/PATH/TO/lambox/image/probe/iam/ci-e2e-bedrock-policy.json
   ```

3. Set the model, which turns the job on:

   ```sh
   gh variable set LAMBOX_SKILL_BENCH_MODEL -R bnusunny/lambox -b us.anthropic.claude-sonnet-4-6
   ```

To run the full suite once: `gh workflow run e2e.yml -R bnusunny/lambox -f skill_bench=full`.
