# `lmv agent run --pr`

- Pushes the current branch and opens a pull request against the repository's default branch, titling it from the task and including the agent's own summary as the description.
- Requires `contents:write` and `pull_requests:write` permissions on the GitHub App behind `--git-vendor`; when used with `--tasks`, each task opens its own pull request and the summary table includes the PR URL.
