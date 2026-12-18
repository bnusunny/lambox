# An agent skill for lbx

The repository has an [Agent Skills](https://agentskills.io/specification) skill, [`skills/lambox`](https://github.com/bnusunny/lambox/tree/main/skills/lambox), that teaches a coding agent to drive `lbx` and the lambox SDKs: when to use them, the core workflow, `--json` and exit statuses, common errors, and what to never do (leave VMs running, print credentials).

A skill is a directory with a `SKILL.md` file, whose `name` and `description` the agent reads at startup. It loads the rest only when your request matches. The skill is not a plugin or a package: you copy the directory into your agent's skills folder.

```
skills/lambox/
├── SKILL.md                    the rules, the core workflow and the common errors (under 150 lines)
└── references/
    ├── workflows.md            images, tests in a VM, ports, suspend, home, ssh, agents
    ├── commands.md             every command and flag, from `lbx schema`
    ├── exit-codes.md           exit statuses, error codes and `--json` output
    ├── sdks.md                 the Rust, Python and Node.js SDKs
    └── troubleshooting.md      failures and what to do
```

## Install

One line, for Claude Code in every project. It downloads the repository archive and unpacks only `skills/lambox`:

```sh
mkdir -p ~/.claude/skills && curl -fsSL https://github.com/bnusunny/lambox/archive/refs/heads/main.tar.gz | tar -xz -C ~/.claude/skills --strip-components=2 lambox-main/skills/lambox
```

For Kiro, use `~/.kiro/skills` in both places. For Codex, use `~/.agents/skills`. For one repository, use that repository's `.claude/skills`, `.kiro/skills` or `.agents/skills` (run it from the repository root). Run it again to update. The line needs `curl` and `tar` and works in bash and zsh.

The archive URL serves `main`, so the line works once the skill is merged. Before that, replace `refs/heads/main` with `refs/heads/feat/agent-skill` and `lambox-main` with `lambox-feat-agent-skill`.

| Agent | For all your projects | For one repository |
|---|---|---|
| Claude Code | `~/.claude/skills/lambox` | `.claude/skills/lambox` |
| Kiro | `~/.kiro/skills/lambox` | `.kiro/skills/lambox` |
| Codex | `~/.agents/skills/lambox` | `.agents/skills/lambox` |

To follow later `git pull`s, clone the repository somewhere permanent and link the directory instead (Claude Code and Codex follow symlinked skill folders):

```sh
git clone --depth 1 --filter=blob:none --sparse https://github.com/bnusunny/lambox.git ~/lambox
git -C ~/lambox sparse-checkout set skills/lambox
ln -s ~/lambox/skills/lambox ~/.claude/skills/lambox
```

To share the skill with a team, commit the copy under `.claude/skills/`, `.kiro/skills/` or `.agents/skills/` in your repository.

Kiro can also import it: in the Kiro panel, Agent Steering & Skills, choose Import a skill from a repository URL and give it `https://github.com/bnusunny/lambox/tree/main/skills/lambox`. Kiro CLI 3.7.1 or later also reads `.agents/skills/`.

The locations are from each tool's own documentation: [Claude Code](https://code.claude.com/docs/en/skills), [Kiro](https://kiro.dev/docs/skills/) and [Codex](https://learn.chatgpt.com/docs/build-skills). Another tool that reads the Agent Skills format will work if you copy the directory to the folder it names. Restart the agent if the skill does not appear.

The skill on `main` describes the newest `lbx`. If your `lbx` is older, a flag it names may be missing: `lbx COMMAND --help` is what your version accepts.

## Skill or AGENTS.md?

The [instructions snippet](agent-files.md#instructions-for-your-agent) is always in the agent's context, because it sits in `AGENTS.md` or `CLAUDE.md`. A skill costs a few lines of context until the agent needs it, and carries more detail. Use either, or both.

## Keeping it current

`skills/lambox` is generated; do not edit it by hand. `SKILL.md` comes from `docs/book/skill/SKILL.template.md`, with the exit statuses from `lbx schema`. The files in `references/` are copied from `docs/book/skill/references/`, except `commands.md` (from `lbx schema`) and `exit-codes.md` (from [Exit codes and errors](../reference/exit-codes.md)).

```sh
python3 docs/book/agent_files.py          # regenerate
python3 docs/book/agent_files.py --check  # what CI runs, as part of `make check`
```

The generator also checks the skill against the specification's rules for `name` and `description`, and fails when `SKILL.md` grows past 150 lines.
