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

### With lbx

If you already have `lbx`, this is the shortest route. `lbx` carries the skill inside its binary, so it needs neither Node.js nor a network connection, and no AWS credentials:

```sh
lbx skill install --agent claude-code      # Claude Code, all your projects: ~/.claude/skills/lambox
lbx skill install --agent kiro-cli      # ~/.kiro/skills/lambox
lbx skill install --agent codex         # ~/.agents/skills/lambox
lbx skill install --project             # the current repository's .claude/skills/lambox (add --agent for another agent)
lbx skill install --dir ~/my/skills     # any skills folder: ~/my/skills/lambox
```

The skill that lands is the one generated for your `lbx` version, so its flags match your binary. An existing copy that differs (your own edits, or the copy of an older `lbx`) is left alone and the command exits 1 and lists the files that differ. `--force` replaces the whole `lambox` folder. After you upgrade `lbx`, refreshing the copy needs `--force`. A copy that already matches is reported as unchanged. `--print` writes the files to stdout and nothing to disk. `--json` prints one object with the version, the folder and every file written. `--dir` uses the folder you name as given, absolute paths and symlinks included; it refuses only a path with `..` in it, which usually is a typo.

### With npx

If you do not have `lbx` yet, or want a different agent, use the [`skills`](https://github.com/vercel-labs/skills) installer (needs Node.js). It installs `skills/lambox` from this repository for every project you open:

```sh
npx skills add bnusunny/lambox --skill lambox -g -a claude-code -y
```

`-a` picks the agent: `claude-code`, `kiro-cli` or `codex`. `--skill lambox` names the skill (the repository holds one), `-g` installs to your home directory instead of the current project, and `-y` skips the prompts. Without `-a` the installer asks which agents to use. Leave out `-g` to install into the current repository. Run the line again to update. The flags are from `npx skills add --help` and the [command reference](https://github.com/vercel-labs/skills/blob/main/docs/commands.md#skills-add). The installer reports installs (telemetry); add `--no-telemetry` to turn that off.

| Agent | `-a` value | Installed to (`-g`) | Installed to (no `-g`) |
|---|---|---|---|
| Claude Code | `claude-code` | `~/.claude/skills/lambox` | `.claude/skills/lambox` |
| Kiro | `kiro-cli` | `~/.kiro/skills/lambox` | `.kiro/skills/lambox` |
| Codex | `codex` | `~/.agents/skills/lambox` | `.agents/skills/lambox` |

Each line was run against `main` in bash and zsh with an empty home directory, and left `SKILL.md` and `references/` in the folder shown.

### Clone and link, share, import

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
