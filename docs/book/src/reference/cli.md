# CLI reference

Generated from `lbx --help` by `docs/book/cli_reference.py`; do not edit by hand.

## `lbx`

```text
CLI for AWS Lambda MicroVMs

Usage: lbx [OPTIONS] <COMMAND>

Commands:
  run              Start a MicroVM from an image and wait until its daemon is ready. Prints the id
  list             List MicroVMs in the region
  get              Show one MicroVM
  health           Report the daemon's health and protocol version
  suspend          Suspend a MicroVM
  resume           Resume a suspended MicroVM
  terminate        Terminate a MicroVM
  exec             Run a command in a MicroVM. Exits with the command's status
  cp               Copy files or directories: `lbx cp ./src ID:/workspace` or `lbx cp ID:/out ./out`
  sync             Push a local directory into a VM, sending only what changed: `lbx sync ./src ID:/workspace`
  port-forward     Forward a port on this machine's loopback to a port inside the MicroVM
  agent            Run a coding agent on a task in a fresh MicroVM
  home             Make a directory in a MicroVM persist in an S3 Files file system
  image            Build and manage MicroVM images
  ssh              Open an SSH session in a MicroVM: a loopback-only sshd in the VM, reached through the daemon's tunnel, with a throwaway key. Arguments after `--` go to ssh (options or a remote command)
  plugin-manifest  Print the plugin manifest SAM CLI reads before it launches this binary
  schema           Print every command, flag, exit code and `--json` output shape as one JSON document
  help             Print this message or the help of the given subcommand(s)

Options:
      --region <REGION>    AWS region. Defaults to the AWS configuration
      --profile <PROFILE>  AWS profile
      --json               Print JSON instead of text: results as one JSON object per line on stdout, a failure as one JSON object on stderr. Also set by `SAM_OUTPUT_MODE=json` or `LAMBOX_OUTPUT_MODE=json`
      --context <FILE>     A SAM CLI plugin context file (schema 1) to take the project's settings from. SAM CLI passes its own as `SAM_CONTEXT_FILE`; `LAMBOX_CONTEXT_FILE` also works
  -h, --help               Print help
  -V, --version            Print version

Exit codes:
  0  success
  1  failure with no more specific code
  2  usage: the command line or a setting is wrong
  3  AWS credentials missing, expired or invalid
  4  access denied
  5  throttled: wait and run it again
  6  not found: the VM, image, version or path does not exist
  7  timed out waiting for a state
  8  the platform or the VM's daemon failed or could not be reached

`exec` and `agent run` exit with the remote command's own status when it ran
(124 for --timeout), so a status above can also be the command's. With --json an
`lbx` failure is one JSON object on stderr: code, message, retryable, hint.
```

### `lbx run`

```text
Start a MicroVM from an image and wait until its daemon is ready. Prints the id

Usage: lbx run [OPTIONS] [IMAGE]

Arguments:
  [IMAGE]  Image name or ARN, or in plugin mode the template's logical ID. Optional when the template has exactly one MicroVM image

Options:
      --payload <PAYLOAD>              The app's own run-hook payload, delivered to its /run hook
      --region <REGION>                AWS region. Defaults to the AWS configuration
      --idle-timeout <IDLE_TIMEOUT>    Seconds without outside traffic before the VM suspends [default: 900]
      --profile <PROFILE>              AWS profile
      --json                           Print JSON instead of text: results as one JSON object per line on stdout, a failure as one JSON object on stderr. Also set by `SAM_OUTPUT_MODE=json` or `LAMBOX_OUTPUT_MODE=json`
      --suspended-for <SUSPENDED_FOR>  Seconds a suspended VM is kept before it ends [default: 300]
      --context <FILE>                 A SAM CLI plugin context file (schema 1) to take the project's settings from. SAM CLI passes its own as `SAM_CONTEXT_FILE`; `LAMBOX_CONTEXT_FILE` also works
      --no-auto-resume                 Do not resume a suspended VM when a request arrives
      --max-duration <MAX_DURATION>    Most seconds the VM may live [default: 3600]
      --egress-connector <ARN>         A network connector ARN for outbound traffic. Repeatable. In plugin mode, defaults to the connectors the template's image declares
      --execution-role <ARN>           The IAM role the VM runs as. Its credentials reach the guest through the metadata service; without one the VM has no AWS access and no runtime logs. You need iam:PassRole on it [env: LAMBOX_EXECUTION_ROLE=]
      --no-wait                        Return once the platform accepts the VM, without waiting for the daemon
      --image-version <VERSION>        The image version to start. Default: the image's latest active version
  -h, --help                           Print help
```

### `lbx list`

```text
List MicroVMs in the region

Usage: lbx list [OPTIONS]

Options:
      --region <REGION>    AWS region. Defaults to the AWS configuration
      --profile <PROFILE>  AWS profile
      --json               Print JSON instead of text: results as one JSON object per line on stdout, a failure as one JSON object on stderr. Also set by `SAM_OUTPUT_MODE=json` or `LAMBOX_OUTPUT_MODE=json`
      --context <FILE>     A SAM CLI plugin context file (schema 1) to take the project's settings from. SAM CLI passes its own as `SAM_CONTEXT_FILE`; `LAMBOX_CONTEXT_FILE` also works
  -h, --help               Print help
```

### `lbx get`

```text
Show one MicroVM

Usage: lbx get [OPTIONS] <ID>

Arguments:
  <ID>  

Options:
      --region <REGION>    AWS region. Defaults to the AWS configuration
      --profile <PROFILE>  AWS profile
      --json               Print JSON instead of text: results as one JSON object per line on stdout, a failure as one JSON object on stderr. Also set by `SAM_OUTPUT_MODE=json` or `LAMBOX_OUTPUT_MODE=json`
      --context <FILE>     A SAM CLI plugin context file (schema 1) to take the project's settings from. SAM CLI passes its own as `SAM_CONTEXT_FILE`; `LAMBOX_CONTEXT_FILE` also works
  -h, --help               Print help
```

### `lbx health`

```text
Report the daemon's health and protocol version

Usage: lbx health [OPTIONS] <ID>

Arguments:
  <ID>  

Options:
      --region <REGION>    AWS region. Defaults to the AWS configuration
      --profile <PROFILE>  AWS profile
      --json               Print JSON instead of text: results as one JSON object per line on stdout, a failure as one JSON object on stderr. Also set by `SAM_OUTPUT_MODE=json` or `LAMBOX_OUTPUT_MODE=json`
      --context <FILE>     A SAM CLI plugin context file (schema 1) to take the project's settings from. SAM CLI passes its own as `SAM_CONTEXT_FILE`; `LAMBOX_CONTEXT_FILE` also works
  -h, --help               Print help
```

### `lbx suspend`

```text
Suspend a MicroVM

Usage: lbx suspend [OPTIONS] <ID>

Arguments:
  <ID>  

Options:
      --region <REGION>    AWS region. Defaults to the AWS configuration
      --wait               
      --profile <PROFILE>  AWS profile
      --json               Print JSON instead of text: results as one JSON object per line on stdout, a failure as one JSON object on stderr. Also set by `SAM_OUTPUT_MODE=json` or `LAMBOX_OUTPUT_MODE=json`
      --context <FILE>     A SAM CLI plugin context file (schema 1) to take the project's settings from. SAM CLI passes its own as `SAM_CONTEXT_FILE`; `LAMBOX_CONTEXT_FILE` also works
  -h, --help               Print help
```

### `lbx resume`

```text
Resume a suspended MicroVM

Usage: lbx resume [OPTIONS] <ID>

Arguments:
  <ID>  

Options:
      --region <REGION>    AWS region. Defaults to the AWS configuration
      --wait               
      --profile <PROFILE>  AWS profile
      --json               Print JSON instead of text: results as one JSON object per line on stdout, a failure as one JSON object on stderr. Also set by `SAM_OUTPUT_MODE=json` or `LAMBOX_OUTPUT_MODE=json`
      --context <FILE>     A SAM CLI plugin context file (schema 1) to take the project's settings from. SAM CLI passes its own as `SAM_CONTEXT_FILE`; `LAMBOX_CONTEXT_FILE` also works
  -h, --help               Print help
```

### `lbx terminate`

```text
Terminate a MicroVM

Usage: lbx terminate [OPTIONS] <ID>

Arguments:
  <ID>  

Options:
      --region <REGION>    AWS region. Defaults to the AWS configuration
      --profile <PROFILE>  AWS profile
      --json               Print JSON instead of text: results as one JSON object per line on stdout, a failure as one JSON object on stderr. Also set by `SAM_OUTPUT_MODE=json` or `LAMBOX_OUTPUT_MODE=json`
      --context <FILE>     A SAM CLI plugin context file (schema 1) to take the project's settings from. SAM CLI passes its own as `SAM_CONTEXT_FILE`; `LAMBOX_CONTEXT_FILE` also works
  -h, --help               Print help
```

### `lbx exec`

```text
Run a command in a MicroVM. Exits with the command's status

Usage: lbx exec [OPTIONS] <ID> -- <COMMAND>...

Arguments:
  <ID>          
  <COMMAND>...  The program and its arguments

Options:
  -i, --interactive        Forward this terminal's stdin to the command
      --region <REGION>    AWS region. Defaults to the AWS configuration
      --cwd <CWD>          
      --profile <PROFILE>  AWS profile
  -e, --env <KEY=VALUE>    KEY=VALUE, added to an otherwise empty environment. Repeatable
      --json               Print JSON instead of text: results as one JSON object per line on stdout, a failure as one JSON object on stderr. Also set by `SAM_OUTPUT_MODE=json` or `LAMBOX_OUTPUT_MODE=json`
      --context <FILE>     A SAM CLI plugin context file (schema 1) to take the project's settings from. SAM CLI passes its own as `SAM_CONTEXT_FILE`; `LAMBOX_CONTEXT_FILE` also works
      --inherit-env        Start from the image's environment instead of an empty one
  -u, --user <USER>        
      --timeout <TIMEOUT>  Seconds before the daemon stops the command
  -h, --help               Print help
```

### `lbx cp`

```text
Copy files or directories: `lbx cp ./src ID:/workspace` or `lbx cp ID:/out ./out`

Usage: lbx cp [OPTIONS] <SOURCE> <DESTINATION>

Arguments:
  <SOURCE>       
  <DESTINATION>  

Options:
  -p, --parents            Create missing parent directories of a file's destination in the VM
      --region <REGION>    AWS region. Defaults to the AWS configuration
      --profile <PROFILE>  AWS profile
      --json               Print JSON instead of text: results as one JSON object per line on stdout, a failure as one JSON object on stderr. Also set by `SAM_OUTPUT_MODE=json` or `LAMBOX_OUTPUT_MODE=json`
      --context <FILE>     A SAM CLI plugin context file (schema 1) to take the project's settings from. SAM CLI passes its own as `SAM_CONTEXT_FILE`; `LAMBOX_CONTEXT_FILE` also works
  -h, --help               Print help
```

### `lbx sync`

```text
Push a local directory into a VM, sending only what changed: `lbx sync ./src ID:/workspace`.

The contents of LOCAL go into the VM's directory (like `rsync -a LOCAL/ DEST`), which is created when missing. Files matched by `.gitignore` files in the tree, and `.git`, are left out. A symlink is sent as a symlink; one that points outside LOCAL is skipped.

Usage: lbx sync [OPTIONS] <LOCAL> <DESTINATION>

Arguments:
  <LOCAL>
          The local directory

  <DESTINATION>
          `ID:/absolute/dir` in the VM

Options:
      --region <REGION>
          AWS region. Defaults to the AWS configuration

  -w, --watch
          Keep running: sync again after each change, until Ctrl-C

      --debounce <MS>
          Wait this long after the last change before syncing, in milliseconds
          
          [default: 200]

      --profile <PROFILE>
          AWS profile

      --delete
          Remove files in the VM's directory that LOCAL does not have (never anything outside it)

      --json
          Print JSON instead of text: results as one JSON object per line on stdout, a failure as one JSON object on stderr. Also set by `SAM_OUTPUT_MODE=json` or `LAMBOX_OUTPUT_MODE=json`

      --context <FILE>
          A SAM CLI plugin context file (schema 1) to take the project's settings from. SAM CLI passes its own as `SAM_CONTEXT_FILE`; `LAMBOX_CONTEXT_FILE` also works

  -n, --dry-run
          Show what would be sent and removed, and change nothing

  -c, --checksum
          Compare file contents (SHA-256) instead of size and modification time

      --exclude <PATTERN>
          Leave out paths matching this .gitignore-style pattern. Repeatable

      --include <PATTERN>
          Send paths matching this pattern even when .gitignore or --exclude leaves them out. To bring back a path inside an ignored directory, include the directory too

      --no-gitignore
          Do not read .gitignore files (`.git` and --exclude still apply)

      --executable <PATTERN>
          Send paths matching this pattern with mode 0755. Only where files have no permission bits (Windows), which sends `.exe`, `.com`, `.bat`, `.cmd`, `.ps1` and `.sh` files as 0755 and the rest as 0644. On Linux and macOS it has no effect

  -h, --help
          Print help (see a summary with '-h')
```

### `lbx port-forward`

```text
Forward a port on this machine's loopback to a port inside the MicroVM

Usage: lbx port-forward [OPTIONS] <ID> <PORTS>

Arguments:
  <ID>     
  <PORTS>  `[LOCAL:]REMOTE`, for example `5432` or `15432:5432`. LOCAL 0 picks a free port

Options:
      --reconnect          Stay up across a suspend and resume of the VM, report each failed connection as a `reconnecting` event, and exit (status 6) when the VM is terminated
      --region <REGION>    AWS region. Defaults to the AWS configuration
      --profile <PROFILE>  AWS profile
      --json               Print JSON instead of text: results as one JSON object per line on stdout, a failure as one JSON object on stderr. Also set by `SAM_OUTPUT_MODE=json` or `LAMBOX_OUTPUT_MODE=json`
      --context <FILE>     A SAM CLI plugin context file (schema 1) to take the project's settings from. SAM CLI passes its own as `SAM_CONTEXT_FILE`; `LAMBOX_CONTEXT_FILE` also works
  -h, --help               Print help
```

### `lbx agent`

```text
Run a coding agent on a task in a fresh MicroVM

Usage: lbx agent [OPTIONS] <COMMAND>

Commands:
  run   Start a VM, run a coding agent (Claude Code, Codex or Kiro) on the task in a fenced session (with the repository cloned when --repo is given), stream what it does, then push its branch or save its changes as a patch, and terminate the VM
  help  Print this message or the help of the given subcommand(s)

Options:
      --region <REGION>    AWS region. Defaults to the AWS configuration
      --profile <PROFILE>  AWS profile
      --json               Print JSON instead of text: results as one JSON object per line on stdout, a failure as one JSON object on stderr. Also set by `SAM_OUTPUT_MODE=json` or `LAMBOX_OUTPUT_MODE=json`
      --context <FILE>     A SAM CLI plugin context file (schema 1) to take the project's settings from. SAM CLI passes its own as `SAM_CONTEXT_FILE`; `LAMBOX_CONTEXT_FILE` also works
  -h, --help               Print help
```

#### `lbx agent run`

```text
Start a VM, run a coding agent (Claude Code, Codex or Kiro) on the task in a fenced session (with the repository cloned when --repo is given), stream what it does, then push its branch or save its changes as a patch, and terminate the VM

Usage: lbx agent run [OPTIONS] --execution-role <ARN> <IMAGE>

Arguments:
  <IMAGE>
          Image name or ARN: one with lambox-init and git, created with `additionalOsCapabilities: ["ALL"]` so the daemon can fence a session. An agent the image lacks is installed first (npm, or Kiro's installer)

Options:
      --agent <AGENT>
          The coding agent

          Possible values:
          - claude: Claude Code on Bedrock, through the session role
          - codex:  OpenAI Codex CLI on Bedrock (`amazon-bedrock-runtime`), through the session role
          - kiro:   Kiro CLI, on Kiro's own service, with `KIRO_API_KEY` from this machine's environment
          
          [default: claude]

      --region <REGION>
          AWS region. Defaults to the AWS configuration

      --profile <PROFILE>
          AWS profile

      --task <TASK>
          The task: the prompt the agent gets

      --json
          Print JSON instead of text: results as one JSON object per line on stdout, a failure as one JSON object on stderr. Also set by `SAM_OUTPUT_MODE=json` or `LAMBOX_OUTPUT_MODE=json`

      --task-file <FILE>
          Read the task from a file

      --context <FILE>
          A SAM CLI plugin context file (schema 1) to take the project's settings from. SAM CLI passes its own as `SAM_CONTEXT_FILE`; `LAMBOX_CONTEXT_FILE` also works

      --tasks <FILE>
          Run many tasks, each in its own VM: a JSON array of tasks (a string, or an object with `task` and optional `name`, `branch`, `agent`, `model`), or a text file with one task per line (`#` lines skipped). The other options apply to every task

      --parallel <PARALLEL>
          With --tasks, how many run at once (1 to 16)
          
          [default: 3]

      --repo <OWNER/NAME>
          A GitHub repository to clone into the agent's workspace: OWNER/NAME

      --git-vendor <FUNCTION>
          The token vendor for github.com: a Lambda function name or ARN. Needed with --repo
          
          [env: LAMBOX_GIT_VENDOR=]

      --branch <BRANCH>
          The branch the agent works on, created from the default branch. Default `lbx/agent-<VM id prefix>`

      --push
          Commit the agent's changes and push the branch. The session's token then gets `contents: write`; otherwise read only, and the changes are saved as a patch

      --pr
          Push the branch and open a pull request against the repository's default branch, with the task and the agent's summary as its description. The session's token gets `pull_requests: write` too, so the GitHub App behind --git-vendor needs that permission; the pull request is opened by the App

      --patch <FILE>
          Where to save the agent's changes as a patch. Default `./<branch with / as ->.patch`, for example `./lbx-agent-5bb53452.patch`

      --execution-role <ARN>
          The VM's execution role. It must be allowed to assume --session-role and to invoke --git-vendor
          
          [env: LAMBOX_EXECUTION_ROLE=]

      --session-role <ARN>
          The role the agent's AWS calls use. Narrowed to Bedrock InvokeModel unless --session-policy is given. Needed for the Bedrock agents (claude, codex)
          
          [env: LAMBOX_SESSION_ROLE=]

      --session-policy <FILE>
          An IAM policy document (JSON file) that narrows --session-role instead

      --egress <EGRESS>
          Possible values:
          - allow: Only the allow list: Bedrock, github.com with --repo, and each --allow
          - open:  Everything except the metadata service
          
          [default: allow]

      --allow <ENTRY>
          Another host, `*.domain`, address or network the agent may reach, optionally with `:port`. Repeatable. For example `registry.npmjs.org` or `pypi.org`

      --model <MODEL>
          The model. Default: `us.anthropic.claude-sonnet-4-6` for claude, `us.openai.gpt-6-astra` for codex (Bedrock inference profiles), Kiro's own default for kiro

      --small-model <SMALL_MODEL>
          Claude Code's model for small, fast calls
          
          [default: us.anthropic.claude-haiku-4-5-20251001-v1:0]

      --max-turns <MAX_TURNS>
          Most turns (claude only)
          
          [default: 50]

      --timeout <TIMEOUT>
          Seconds the agent may run before it is stopped
          
          [default: 1800]

      --keep
          Leave the VM running at the end, and print its id, instead of terminating it

  -h, --help
          Print help (see a summary with '-h')
```

### `lbx home`

```text
Make a directory in a MicroVM persist in an S3 Files file system

Usage: lbx home [OPTIONS] <COMMAND>

Commands:
  up      Mount an S3 Files file system and make a directory in the VM persistent
  status  Show the home the VM has set up
  flush   Write a new generation of the home now
  help    Print this message or the help of the given subcommand(s)

Options:
      --region <REGION>    AWS region. Defaults to the AWS configuration
      --profile <PROFILE>  AWS profile
      --json               Print JSON instead of text: results as one JSON object per line on stdout, a failure as one JSON object on stderr. Also set by `SAM_OUTPUT_MODE=json` or `LAMBOX_OUTPUT_MODE=json`
      --context <FILE>     A SAM CLI plugin context file (schema 1) to take the project's settings from. SAM CLI passes its own as `SAM_CONTEXT_FILE`; `LAMBOX_CONTEXT_FILE` also works
  -h, --help               Print help
```

#### `lbx home up`

```text
Mount an S3 Files file system and make a directory in the VM persistent.

The newest verified generation of the home is restored before anything else. A home is either a plain local directory flushed as one archive (`tar`) or an overlay whose base lives on the mount and whose changes are flushed (`overlay`). `auto` picks an overlay from --auto-threshold bytes. A home that already has generations keeps its layout. The image needs amazon-efs-utils 4.0.0 or later and `additionalOsCapabilities: ["ALL"]`.

Usage: lbx home up [OPTIONS] --fs <FS> --home-id <NAME> --path <PATH> <ID>

Arguments:
  <ID>
          

Options:
      --fs <FS>
          The S3 Files file system id, `fs-...`

      --region <REGION>
          AWS region. Defaults to the AWS configuration

      --ap <AP>
          The access point id, `fsap-...`. Its POSIX user owns the files on the mount

      --profile <PROFILE>
          AWS profile

      --home-id <NAME>
          Names the home on the mount: `homes/NAME/`

      --json
          Print JSON instead of text: results as one JSON object per line on stdout, a failure as one JSON object on stderr. Also set by `SAM_OUTPUT_MODE=json` or `LAMBOX_OUTPUT_MODE=json`

      --context <FILE>
          A SAM CLI plugin context file (schema 1) to take the project's settings from. SAM CLI passes its own as `SAM_CONTEXT_FILE`; `LAMBOX_CONTEXT_FILE` also works

      --path <PATH>
          The absolute directory in the VM to make persistent

      --mode <MODE>
          [default: auto]
          [possible values: auto, overlay, tar]

      --auto-threshold <BYTES>
          With --mode auto, the size in bytes from which a new home is an overlay

      --mount-path <MOUNT_PATH>
          Where the file system is mounted in the VM
          
          [default: /mnt/lambox-home]

      --state-dir <STATE_DIR>
          Local directory for the overlay's upper and work directories and archive staging
          
          [default: /var/lib/lambox-home]

      --exclude <PATTERN>
          A `tar --exclude` pattern for a tar home's flush. Repeatable

      --flush-interval <FLUSH_INTERVAL>
          Seconds between automatic flushes, skipped when nothing changed. 0 turns them off
          
          [default: 300]

      --keep <KEEP>
          Generations kept on the mount after a flush
          
          [default: 3]

  -h, --help
          Print help (see a summary with '-h')
```

#### `lbx home status`

```text
Show the home the VM has set up

Usage: lbx home status [OPTIONS] <ID>

Arguments:
  <ID>  

Options:
      --region <REGION>    AWS region. Defaults to the AWS configuration
      --profile <PROFILE>  AWS profile
      --json               Print JSON instead of text: results as one JSON object per line on stdout, a failure as one JSON object on stderr. Also set by `SAM_OUTPUT_MODE=json` or `LAMBOX_OUTPUT_MODE=json`
      --context <FILE>     A SAM CLI plugin context file (schema 1) to take the project's settings from. SAM CLI passes its own as `SAM_CONTEXT_FILE`; `LAMBOX_CONTEXT_FILE` also works
  -h, --help               Print help
```

#### `lbx home flush`

```text
Write a new generation of the home now

Usage: lbx home flush [OPTIONS] <ID>

Arguments:
  <ID>  

Options:
      --region <REGION>    AWS region. Defaults to the AWS configuration
      --profile <PROFILE>  AWS profile
      --json               Print JSON instead of text: results as one JSON object per line on stdout, a failure as one JSON object on stderr. Also set by `SAM_OUTPUT_MODE=json` or `LAMBOX_OUTPUT_MODE=json`
      --context <FILE>     A SAM CLI plugin context file (schema 1) to take the project's settings from. SAM CLI passes its own as `SAM_CONTEXT_FILE`; `LAMBOX_CONTEXT_FILE` also works
  -h, --help               Print help
```

### `lbx image`

```text
Build and manage MicroVM images

Usage: lbx image [OPTIONS] <COMMAND>

Commands:
  init      Write a starter Dockerfile for an lbx image into DIR
  build     Build DIR (a Dockerfile and its build context) into an image, or a new version of it
  ensure    Like build, but reuse an ACTIVE version of NAME built from the same inputs instead of building a new one
  list      List the account's images, or with --managed the platform's base images
  get       Show one image and the builds of its latest version
  versions  List an image's versions
  logs      Print an image's build log from CloudWatch
  retire    Mark a version INACTIVE
  restore   Mark a version ACTIVE again
  delete    Delete an image, or one of its versions
  help      Print this message or the help of the given subcommand(s)

Options:
      --region <REGION>    AWS region. Defaults to the AWS configuration
      --profile <PROFILE>  AWS profile
      --json               Print JSON instead of text: results as one JSON object per line on stdout, a failure as one JSON object on stderr. Also set by `SAM_OUTPUT_MODE=json` or `LAMBOX_OUTPUT_MODE=json`
      --context <FILE>     A SAM CLI plugin context file (schema 1) to take the project's settings from. SAM CLI passes its own as `SAM_CONTEXT_FILE`; `LAMBOX_CONTEXT_FILE` also works
  -h, --help               Print help
```

#### `lbx image init`

```text
Write a starter Dockerfile for an lbx image into DIR

Usage: lbx image init [OPTIONS] <DIR>

Arguments:
  <DIR>  

Options:
      --region <REGION>    AWS region. Defaults to the AWS configuration
      --profile <PROFILE>  AWS profile
      --json               Print JSON instead of text: results as one JSON object per line on stdout, a failure as one JSON object on stderr. Also set by `SAM_OUTPUT_MODE=json` or `LAMBOX_OUTPUT_MODE=json`
      --context <FILE>     A SAM CLI plugin context file (schema 1) to take the project's settings from. SAM CLI passes its own as `SAM_CONTEXT_FILE`; `LAMBOX_CONTEXT_FILE` also works
  -h, --help               Print help
```

#### `lbx image build`

```text
Build DIR (a Dockerfile and its build context) into an image, or a new version of it

Usage: lbx image build [OPTIONS] --name <NAME> --build-role <ARN> --bucket <BUCKET> <DIR>

Arguments:
  <DIR>  The directory with the Dockerfile; its contents are the build context

Options:
      --name <NAME>                   The image's name. An existing image of this name gets a new version
      --region <REGION>               AWS region. Defaults to the AWS configuration
      --build-role <ARN>              The IAM role the platform builds the image with: trusted by lambda.amazonaws.com, may read the bucket and write the build log [env: LAMBOX_BUILD_ROLE=]
      --profile <PROFILE>             AWS profile
      --bucket <BUCKET>               The S3 bucket the build context goes to [env: LAMBOX_IMAGE_BUCKET=]
      --json                          Print JSON instead of text: results as one JSON object per line on stdout, a failure as one JSON object on stderr. Also set by `SAM_OUTPUT_MODE=json` or `LAMBOX_OUTPUT_MODE=json`
      --context <FILE>                A SAM CLI plugin context file (schema 1) to take the project's settings from. SAM CLI passes its own as `SAM_CONTEXT_FILE`; `LAMBOX_CONTEXT_FILE` also works
      --prefix <PREFIX>               The key prefix in the bucket [default: lambox-images]
      --arch <ARCH>                   The CPU architecture to build the image for. --lambox-init must be a static build for it [default: arm64] [possible values: arm64, x86_64]
      --lambox-init <PATH>            The lambox-init binary to add to the build context, as ./lambox-init: a static build for --arch [env: LAMBOX_INIT_BIN=]
      --no-lambox-init                Add no lambox-init: the Dockerfile gets it itself. Wins over --lambox-init and LAMBOX_INIT_BIN
      --memory <MEMORY>               Minimum memory, in MiB [default: 512]
      --privileged                    additionalOsCapabilities ["ALL"]: lambox-init's root may then fence sessions (`lbx agent run` needs it)
      --env <KEY=VALUE>               KEY=VALUE baked into the image. Repeatable
      --egress-connector <ARN>        A network connector ARN for the image's egress. Repeatable
      --base-image <ARN>              The base image. Default: the platform's Amazon Linux 2023 base
      --base-image-version <VERSION>  
      --description <DESCRIPTION>     
      --tag <KEY=VALUE>               KEY=VALUE tag, on a new image. Repeatable
      --kms-key <ARN>                 
      --no-wait                       Return once the platform has the request, without waiting for the build
  -h, --help                          Print help
```

#### `lbx image ensure`

```text
Like build, but reuse an ACTIVE version of NAME built from the same inputs instead of building a new one

Usage: lbx image ensure [OPTIONS] --name <NAME> --build-role <ARN> --bucket <BUCKET> <DIR>

Arguments:
  <DIR>  The directory with the Dockerfile; its contents are the build context

Options:
      --name <NAME>                   The image's name. An existing image of this name gets a new version
      --region <REGION>               AWS region. Defaults to the AWS configuration
      --build-role <ARN>              The IAM role the platform builds the image with: trusted by lambda.amazonaws.com, may read the bucket and write the build log [env: LAMBOX_BUILD_ROLE=]
      --profile <PROFILE>             AWS profile
      --bucket <BUCKET>               The S3 bucket the build context goes to [env: LAMBOX_IMAGE_BUCKET=]
      --json                          Print JSON instead of text: results as one JSON object per line on stdout, a failure as one JSON object on stderr. Also set by `SAM_OUTPUT_MODE=json` or `LAMBOX_OUTPUT_MODE=json`
      --context <FILE>                A SAM CLI plugin context file (schema 1) to take the project's settings from. SAM CLI passes its own as `SAM_CONTEXT_FILE`; `LAMBOX_CONTEXT_FILE` also works
      --prefix <PREFIX>               The key prefix in the bucket [default: lambox-images]
      --arch <ARCH>                   The CPU architecture to build the image for. --lambox-init must be a static build for it [default: arm64] [possible values: arm64, x86_64]
      --lambox-init <PATH>            The lambox-init binary to add to the build context, as ./lambox-init: a static build for --arch [env: LAMBOX_INIT_BIN=]
      --no-lambox-init                Add no lambox-init: the Dockerfile gets it itself. Wins over --lambox-init and LAMBOX_INIT_BIN
      --memory <MEMORY>               Minimum memory, in MiB [default: 512]
      --privileged                    additionalOsCapabilities ["ALL"]: lambox-init's root may then fence sessions (`lbx agent run` needs it)
      --env <KEY=VALUE>               KEY=VALUE baked into the image. Repeatable
      --egress-connector <ARN>        A network connector ARN for the image's egress. Repeatable
      --base-image <ARN>              The base image. Default: the platform's Amazon Linux 2023 base
      --base-image-version <VERSION>  
      --description <DESCRIPTION>     
      --tag <KEY=VALUE>               KEY=VALUE tag, on a new image. Repeatable
      --kms-key <ARN>                 
      --no-wait                       Return once the platform has the request, without waiting for the build
  -h, --help                          Print help
```

#### `lbx image list`

```text
List the account's images, or with --managed the platform's base images

Usage: lbx image list [OPTIONS]

Options:
      --managed            
      --region <REGION>    AWS region. Defaults to the AWS configuration
      --profile <PROFILE>  AWS profile
      --json               Print JSON instead of text: results as one JSON object per line on stdout, a failure as one JSON object on stderr. Also set by `SAM_OUTPUT_MODE=json` or `LAMBOX_OUTPUT_MODE=json`
      --context <FILE>     A SAM CLI plugin context file (schema 1) to take the project's settings from. SAM CLI passes its own as `SAM_CONTEXT_FILE`; `LAMBOX_CONTEXT_FILE` also works
  -h, --help               Print help
```

#### `lbx image get`

```text
Show one image and the builds of its latest version

Usage: lbx image get [OPTIONS] <NAME>

Arguments:
  <NAME>  

Options:
      --region <REGION>    AWS region. Defaults to the AWS configuration
      --profile <PROFILE>  AWS profile
      --json               Print JSON instead of text: results as one JSON object per line on stdout, a failure as one JSON object on stderr. Also set by `SAM_OUTPUT_MODE=json` or `LAMBOX_OUTPUT_MODE=json`
      --context <FILE>     A SAM CLI plugin context file (schema 1) to take the project's settings from. SAM CLI passes its own as `SAM_CONTEXT_FILE`; `LAMBOX_CONTEXT_FILE` also works
  -h, --help               Print help
```

#### `lbx image versions`

```text
List an image's versions

Usage: lbx image versions [OPTIONS] <NAME>

Arguments:
  <NAME>  

Options:
      --region <REGION>    AWS region. Defaults to the AWS configuration
      --profile <PROFILE>  AWS profile
      --json               Print JSON instead of text: results as one JSON object per line on stdout, a failure as one JSON object on stderr. Also set by `SAM_OUTPUT_MODE=json` or `LAMBOX_OUTPUT_MODE=json`
      --context <FILE>     A SAM CLI plugin context file (schema 1) to take the project's settings from. SAM CLI passes its own as `SAM_CONTEXT_FILE`; `LAMBOX_CONTEXT_FILE` also works
  -h, --help               Print help
```

#### `lbx image logs`

```text
Print an image's build log from CloudWatch

Usage: lbx image logs [OPTIONS] <NAME>

Arguments:
  <NAME>  

Options:
      --region <REGION>    AWS region. Defaults to the AWS configuration
      --since <SINCE>      Minutes of log to print, back from now [default: 60]
      --lines <LINES>      Lines at most [default: 200]
      --profile <PROFILE>  AWS profile
      --follow             Keep printing new lines until interrupted
      --json               Print JSON instead of text: results as one JSON object per line on stdout, a failure as one JSON object on stderr. Also set by `SAM_OUTPUT_MODE=json` or `LAMBOX_OUTPUT_MODE=json`
      --context <FILE>     A SAM CLI plugin context file (schema 1) to take the project's settings from. SAM CLI passes its own as `SAM_CONTEXT_FILE`; `LAMBOX_CONTEXT_FILE` also works
  -h, --help               Print help
```

#### `lbx image retire`

```text
Mark a version INACTIVE

Usage: lbx image retire [OPTIONS] <NAME> <VERSION>

Arguments:
  <NAME>     
  <VERSION>  

Options:
      --region <REGION>    AWS region. Defaults to the AWS configuration
      --profile <PROFILE>  AWS profile
      --json               Print JSON instead of text: results as one JSON object per line on stdout, a failure as one JSON object on stderr. Also set by `SAM_OUTPUT_MODE=json` or `LAMBOX_OUTPUT_MODE=json`
      --context <FILE>     A SAM CLI plugin context file (schema 1) to take the project's settings from. SAM CLI passes its own as `SAM_CONTEXT_FILE`; `LAMBOX_CONTEXT_FILE` also works
  -h, --help               Print help
```

#### `lbx image restore`

```text
Mark a version ACTIVE again

Usage: lbx image restore [OPTIONS] <NAME> <VERSION>

Arguments:
  <NAME>     
  <VERSION>  

Options:
      --region <REGION>    AWS region. Defaults to the AWS configuration
      --profile <PROFILE>  AWS profile
      --json               Print JSON instead of text: results as one JSON object per line on stdout, a failure as one JSON object on stderr. Also set by `SAM_OUTPUT_MODE=json` or `LAMBOX_OUTPUT_MODE=json`
      --context <FILE>     A SAM CLI plugin context file (schema 1) to take the project's settings from. SAM CLI passes its own as `SAM_CONTEXT_FILE`; `LAMBOX_CONTEXT_FILE` also works
  -h, --help               Print help
```

#### `lbx image delete`

```text
Delete an image, or one of its versions

Usage: lbx image delete [OPTIONS] <NAME>

Arguments:
  <NAME>  

Options:
      --region <REGION>    AWS region. Defaults to the AWS configuration
      --version <VERSION>  
      --profile <PROFILE>  AWS profile
      --yes                Do not ask first
      --json               Print JSON instead of text: results as one JSON object per line on stdout, a failure as one JSON object on stderr. Also set by `SAM_OUTPUT_MODE=json` or `LAMBOX_OUTPUT_MODE=json`
      --context <FILE>     A SAM CLI plugin context file (schema 1) to take the project's settings from. SAM CLI passes its own as `SAM_CONTEXT_FILE`; `LAMBOX_CONTEXT_FILE` also works
  -h, --help               Print help
```

### `lbx ssh`

```text
Open an SSH session in a MicroVM: a loopback-only sshd in the VM, reached through the daemon's tunnel, with a throwaway key. Arguments after `--` go to ssh (options or a remote command)

Usage: lbx ssh [OPTIONS] <ID> [-- <SSH_ARGS>...]

Arguments:
  <ID>           
  [SSH_ARGS]...  

Options:
      --region <REGION>    AWS region. Defaults to the AWS configuration
  -u, --user <USER>        The user to log in as [default: root]
      --port <PORT>        The guest port sshd listens on, on 127.0.0.1 [default: 2222]
      --profile <PROFILE>  AWS profile
      --config             Print a `Host` entry for ~/.ssh/config (for ssh, scp and VS Code Remote-SSH) instead of connecting. Its key, in ~/.lambox/ssh/ID/, stays authorized until --revoke
      --json               Print JSON instead of text: results as one JSON object per line on stdout, a failure as one JSON object on stderr. Also set by `SAM_OUTPUT_MODE=json` or `LAMBOX_OUTPUT_MODE=json`
      --context <FILE>     A SAM CLI plugin context file (schema 1) to take the project's settings from. SAM CLI passes its own as `SAM_CONTEXT_FILE`; `LAMBOX_CONTEXT_FILE` also works
      --revoke             Remove the --config key from the VM and delete it here
  -h, --help               Print help
```

### `lbx plugin-manifest`

```text
Print the plugin manifest SAM CLI reads before it launches this binary

Usage: lbx plugin-manifest [OPTIONS]

Options:
      --region <REGION>    AWS region. Defaults to the AWS configuration
      --profile <PROFILE>  AWS profile
      --json               Print JSON instead of text: results as one JSON object per line on stdout, a failure as one JSON object on stderr. Also set by `SAM_OUTPUT_MODE=json` or `LAMBOX_OUTPUT_MODE=json`
      --context <FILE>     A SAM CLI plugin context file (schema 1) to take the project's settings from. SAM CLI passes its own as `SAM_CONTEXT_FILE`; `LAMBOX_CONTEXT_FILE` also works
  -h, --help               Print help
```

### `lbx schema`

```text
Print every command, flag, exit code and `--json` output shape as one JSON document

Usage: lbx schema [OPTIONS]

Options:
      --region <REGION>    AWS region. Defaults to the AWS configuration
      --profile <PROFILE>  AWS profile
      --json               Print JSON instead of text: results as one JSON object per line on stdout, a failure as one JSON object on stderr. Also set by `SAM_OUTPUT_MODE=json` or `LAMBOX_OUTPUT_MODE=json`
      --context <FILE>     A SAM CLI plugin context file (schema 1) to take the project's settings from. SAM CLI passes its own as `SAM_CONTEXT_FILE`; `LAMBOX_CONTEXT_FILE` also works
  -h, --help               Print help
```
