# `scsh` — Scoped Skills Helper

**Run your repository's agent skills in parallel — each in its own throwaway
container, on a clean clone of your repo — with one command.** No Dockerfiles, no
`docker run`, and no agent access to your working tree.

```sh
scsh run
```

That's the whole interface. `scsh` reads a small `.scsh.yml` at your repo root,
builds one container image, and runs **every skill you listed at once** — each one
isolated, each producing a result file that `scsh` copies back into your repo.

**Understand this first:** `scsh` is a single Rust binary plus a tiny per-repo config.
You describe *what* to run (skills, with the environment they need); `scsh` owns *how* —
the clean clone, the container, running as you, collecting results. Agent steps never touch
your working tree, and a real run insists on a committed, clean repo so what runs is exactly
what you committed. An explicit workflow `run:` step is different: its configured command runs
in your checkout and has exactly the host-side effects that command requests.

**To see it in action:** clone this repo and `cargo build --release`, then — from **any
empty directory that is not yet a git repository** — start your favorite skills-aware
agent and ask it to *follow the steps in [`DEMO.md`](DEMO.md)*. (A second walkthrough,
[`GLOBAL-SKILLS-DEMO.md`](GLOBAL-SKILLS-DEMO.md), demos `--override-dot-scsh-yml`: an
external bundle's skill installed **globally inside the container** — claude and cursor
discover it natively in their user-level skills dirs — against a repo that ships no
`.scsh.yml` and no `.skills/` at all. A third, [`AGENT-FLEET-DEMO.md`](AGENT-FLEET-DEMO.md),
is agent-first: the agent you hand it to drives `scsh` itself — fanning "explain this
codebase" out to claude, codex, and cursor as three parallel agent jobs, waiting on the one
blocking `run`, then synthesizing the three JSON results. It needs no path at all: tell any
agent with `scsh` on its PATH to *run `scsh demo agent-fleet` and follow the steps it
prints* — `scsh help agent` is the compact contract behind it.) It will build a tiny
`scsh` project right there and run it: the `add` skill computes a sum (with defaults and
with values you pass), and `multiply` runs under its profile when given `X`/`Y` — and is
refused by `scsh` itself when they're missing.

---

## What is a "skill", and why would I want this?

A **skill** is a folder in your repo — `.skills/<name>/SKILL.md` — holding
plain-English instructions for an AI coding agent (the same `SKILL.md` format used by
Claude Code, Cursor, opencode, …). A skill might "summarize every open TODO",
"regenerate the changelog", or anything you can write down.

Skills are easy to *write*. Running them well is the hard part — you want each on a
**real checkout** of your repo (never your actual working tree), several **at once**
without stepping on each other, each **reproducible and disposable**, and running as
**you** (not root). `scsh` is the one command that does all of that: you describe
*what* to run, `scsh` owns *how*.

---

## Quick start

```sh
# 1. Build it (Rust toolchain required). Drop the binary on your PATH, or use it from
#    target/release/scsh, or run it via `cargo run -- <command>`.
cargo build --release

# 2. Inside any git repo, scaffold AND commit a demo project (config + example skills,
#    /tmp gitignored, all committed — leaving a clean, ready repo).
scsh init-demo-project

# 3. See what would happen — no containers, no network.
scsh list                  # list every skill by profile (add --verbose for the Dockerfile + plan)

# 4. Do it for real.
scsh run                   # build the image, run every default skill in parallel
```

Need to discover or gate on profiles from another tool? Two **runtime-free** commands
(just git + a valid `.scsh.yml`, no container runtime) make it scriptable:

```sh
scsh list --json           # {"profiles":[{"name":"default","skills":["add"]}, …]}  → pipe to jq
scsh check-profile multiply  # exit 0 iff that profile exists with ≥1 skill (else non-zero)
```

> **First time?** [`DEMO.md`](DEMO.md) is a guided, English walkthrough that builds a
> tiny `scsh` project from an empty directory and runs it — follow it yourself, or hand
> it to your AI assistant.

A real `scsh run` requires a **clean working tree** (it clones *committed* state into
the container), so commit or stash your changes first — `init-demo-project` does that
for you.

---

## The `.scsh.yml` config

You describe your project and its skills; you never write a container command.

The whole file is just your skills — no `version`/`project`/`image` boilerplate. scsh
builds them on built-in harness images (`scsh-opencode`, `scsh-claude`) from a shared Debian base.

```yaml
skills:                          # each key == .skills/<name>/ folder
  add:                           # direct run OR invocations: matrix (below)
    timeout: 600
    env:
      - A: ${A:-2}
      - B: ${B:-3}
    result: tmp/add_{name}_result.json   # {name} required when invocations: is set
    invocations:
      opencode-gpt-5.4-mini-fast:
        harness: opencode
        model: openai/gpt-5.4-mini-fast
        commits: true
      claude-sonnet-4-6:
        harness: claude
        model: sonnet
      opencode-glm-5.2:
        harness: opencode
        model: nebius-glm/zai-org/GLM-5.2
  multiply:
    profile: multiply
    env:
      - X: ${X}
      - Y: ${Y}
    result: tmp/multiply_{name}_result.json
    invocations:
      opencode-gpt-5.4-mini-fast:
        harness: opencode
        model: openai/gpt-5.4-mini-fast
      claude-sonnet-4-6:
        harness: claude
        model: sonnet
```

At run time, each `invocations:` route expands to an invocation named `{skill}-{route}` (for example `add-opencode-gpt-5.4-mini-fast`). A skill with direct `harness:` / `model:` fields runs as a single invocation named after its key.

### A skill's fields

- **`harness`** *(required for direct run)* — `claude`, `codex`, `grok`, `cursor`, `cline`, or `opencode`; or a headless type, `claude-headless`, `codex-headless`, or `cline-headless`. Omit at the skill level when using `invocations:`; each route supplies its own.
- **`invocations:`** *(optional matrix)* — named routes, each with `harness`, optional `model`, optional `profile` (overrides the skill-level default), optional `commits` (overrides the skill-level default). Mutually exclusive with top-level `harness` / `model`.
  By default every harness runs as a real interactive TUI recorded via tmux + asciinema (see
  [`DAEMON.md`](DAEMON.md)), pointed at the skill's `SKILL.md` — e.g. claude with
  `--permission-mode bypassPermissions` (host `CLAUDE_CODE_OAUTH_TOKEN` from `claude setup-token`, or
  `~/.claude/.credentials.json`), opencode via `opencode --prompt`, grok via its default Build TUI.
  The three **headless** types run the same CLI in its non-interactive JSON mode instead —
  `claude -p --output-format stream-json`, `codex exec --json`, `cline --json` — with no tmux
  and no asciinema. Each uses its agent's image and login and is counted from the same native
  session files, so its token usage compares directly with the TUI route's. The job page shows
  a live **transcript** in place of the player: agent messages, collapsible tool calls with
  their input and output, and the closing result. The raw event stream downloads as
  `events.jsonl`, and the offline job snapshot embeds the transcript.
- **`model`** *(optional)* — the model the harness passes to its tool. Cursor defaults to
  `cursor-grok-4.6-high-fast` (Grok 4.6 High Fast); an explicit model overrides it.
  Every Claude Code, Codex, Cursor, Grok, and Cline attempt, interactive or headless, normalizes its native token counters into
  one strict schema, shown below the finished recording or transcript and stored beside the result.
  See [harness usage accounting](HARNESS-USAGE.md).

Claude routes accept `prompt_contract: standard|compact|verbatim` while retaining the interactive TUI and asciinema recording. `effort` is forwarded to Claude. Use `scsh inspect-prompt --def <name>` to inspect the exact prompt without a model call; use `scsh inspect-claude-usage <directory>` to reconcile direct-Claude transcripts with the same accounting parser. See [Claude prompts and controlled comparisons](CLAUDE-PROMPTS.md).

  Native token counters are required by default for every harness. After the result appears and the turn has gone quiet, ordinary watchdogs yield to a dedicated accounting wait (up to 600 seconds for every harness; override with `SCSH_USAGE_ACCOUNTING_TIMEOUT`); only then does `scsh` request a graceful exit, never automatic Ctrl-C. A still-running generation does not start that wait. Missing counters fail with `usage_accounting_timeout` or `usage_accounting_unavailable`. Set `SCSH_NO_USAGE=1` to explicitly skip this requirement and wait. Grok records native per-turn usage, including folded subagent spend. OpenCode reports through a usage plugin scsh installs into the container's config home.

  The terminal launcher writes its pane command to a private temporary script and passes only the script path to tmux. Long prompts therefore avoid tmux's command-message limit. The script is removed after recording, and tmux/recorder failures propagate through log capture instead of appearing as missing usage counters.

  Startup watchdogs check native model-usage records and completed tool calls before killing a quiet agent. Once those confirm work has started, the short startup timeout is permanently disabled for that attempt; the configured `inactivity_timeout` still applies. This also works with `SCSH_NO_USAGE=1`: proving that work started does not require complete token accounting. Without native evidence, the existing startup watchdog remains in effect.

  The session browser shows the runner's next recovery action and deadline beside each
  attempt: startup checks, inactivity stops, quota waits, result/accounting waits,
  cleanup, and retry backoff. These are backend-owned deadlines; screen activity,
  quota pauses, and resumed generation update or cancel them. A recording's playback
  clock still measures recorded output, so it can stop while these wall-clock countdowns continue.

  A fresh Claude terminal snapshot showing “Connection lost mid-response” or
  “Connection dropped (ECONNRESET)” followed by its completed-turn marker and empty
  input prompt gets a 15-second grace period. Cursor’s terminal “PING timed out”
  error at its follow-up prompt gets the same grace period.
  Continued work cancels that grace; provider retries and quota waits keep their own
  policies. A disconnect on the first attempt retries immediately after cleanup;
  subsequent failures retain exponential backoff, retry budgets, and the repeated-failure
  breaker. A valid result still follows the normal completion and validation path.

- **`result`** *(required)* — a **repo-relative** path the skill must create (keep it
  under the gitignored `tmp/`). A missing result fails the skill. When it appears,
  `scsh` parses it as JSON and prints the message — a `result`/`message` field, or a
  lone single field — on the skill's line (not just the path). Optional `results_markdown`,
  `log_markdown`, and `errors_markdown` strings (plain `error` counts too) are shown on the
  job page — results above the job graph, the log below it, errors above everything — under
  the skill's name; `scsh advertise` has the contract.
- **`profile`** *(optional)* — groups a skill under a named profile. `scsh run` (no
  `--profile`) runs the reserved **`default`** profile: the skills with no `profile:`.
  `scsh run --profile <name>` runs **only** that profile's skills; pass a
  comma/semicolon list to run several (`--profile default,<name>` adds the default ones
  back in). If every skill is profiled, a bare `scsh run` is an intentional no-op — `scsh`
  prints the available profiles and their skills.
- **`commits`** *(optional, default `false`)* — when `true`, a skill may **commit to
  its clone**, and `scsh` brings those commits back: after the run it **rebases** the
  skill's new commits onto your current branch. Several commit-enabled skills compose
  (each rebases onto the branch the previous one advanced — no fast-forward assumed).
  If a skill's commits don't apply cleanly, `scsh` leaves your branch alone and saves
  them to a distinct **`scsh/incoming/<skill>-<utc>-<short>`** branch for you to inspect
  and merge. Bringing commits in is a real side effect: **run twice and you get the
  commit twice** — `scsh` never dedups or skips it. (The image includes `git`, and each
  clone gets a local commit identity so the skill can commit.) Those commits are authored
  by a deliberately unmistakable bot — **`dkorolev-neon-elon-bot`** — and are **local-only
  by design** (`scsh` rebases, never pushes); if that author ever turns up in a code
  review or a pushed commit list, you pushed something you shouldn't have. See
  `scsh help cache`.
- **`env`** *(optional)* — host variables to forward. `scsh` resolves each value:
  - `${VAR}` / `$VAR` — **require** `VAR`; refuse the skill if it's unset (a bare
    `KEY: VAR` is a *literal* — to forward a variable write `KEY: ${VAR}`).
  - `${VAR:-default}` — forward `VAR`, or inject `default` when unset (`${VAR:-}` =
    empty).
  - `${VAR:?message}` — **require** `VAR`, refusing with your `message`.

`scsh` validates `.scsh.yml` **strictly and all at once** — every problem (unknown keys,
a missing `skills` block, a malformed env spec, a result path that escapes the repo) is
reported together, so you fix them in one pass.

---

## Commands

```
scsh                       Show help (the default — a bare scsh is safe and never runs).
scsh run [--profile X]     Preflight, then build the image & run the selected skills in parallel.
scsh run --def <name>      Run a harness definition (built-in, ~/.harness/, or repo .harness/).
scsh list  (alias: ls)     List every skill by profile — result, commits, env (--verbose: + internals).
scsh probe [profile]       Which harness·model routes are runnable here (exit 0 iff at least one is).
scsh init-demo-project     Scaffold AND commit a demo: .scsh.yml + example skills + tmp/ ignore.
scsh installskills [url]   Install skills — bundled, or a git repo's (merges its .scsh.yml).
                           --global installs machine-wide under ~/.scsh instead (no repo needed).
scsh updateskills  [url]   Reinstall skills, overwriting files — bundled or a git repo's (--global too).
scsh help                  Show help (includes the schema).
scsh advertise             Print the agent-facing contract (= scsh help agent) — hand this to an agent.
scsh version               Show the version (with the build's git short hash, +`-dirty`).
scsh daemon start|stop|restart|status
                           Session browser on http://127.0.0.1:7274 (override with SCSH_DAEMON_PORT).
                           scsh run auto-starts an ephemeral daemon and prints a session URL.
scsh export-job <id>       Download a job's complete offline HTML snapshot from the running daemon
                           (recordings, annotations, results, whole-job commits diff) — the file the
                           job page's export link serves. -o <file> | -o - (stdout), --nowait, --json.
```

See [`DAEMON.md`](DAEMON.md) for the session browser API and demo script.

**Harness definitions & starting a job from the browser.** Besides `.scsh.yml` skills, `scsh`
runs **harness definitions** — parameterized jobs in `.harness/<name>.yml` (in the repo or
`~/.harness/`) plus built-ins (`doctor`, `add`, `research`, and the `fruits`, `fruits-host-sort`,
`code-review`, `arith`, `commit-summary`, `greet`, and `gh-gorgeous-review` workflows — `fruits` fans out into two agent
sorters, while `fruits-host-sort` makes both sorters typed commands on the host; both feed a final
agent that commits `README.md`, `FRUITS.md`, and `VEGGIES.md`; `greet` is the multi-step fake-PR demo:
scaffold a broken `greet()`,
fix it, commit `PR-DESCRIPTION.md` — plus the flat `demo-pr` definition: one shot that commits a
tiny feature note + `PR-DESCRIPTION.md` on claude/codex/cursor/grok). A flat
definition declares a `description`, typed `params` (which become environment variables), a
`task` body, and an `invocations:` agent matrix. A **workflow** definition instead declares
`steps:` — a DAG where each step runs an agent, writes typed `output` (plus any declared
`artifacts:` — plain files copied back beside its result, e.g. a `summary.txt`), optional
`commits: true` (same as a skill — rebase the step's commits onto your branch / packdiff), optional
`memory: 8G` (an explicit run-container limit; positive integer with an `M` or `G` suffix), optional
`tmpfs: 256M` (cap for the container's ephemeral `/tmp`, smaller than that memory limit), and feeds later steps
whose `inputs` bind to `params.NAME` or `stepid.field` (`needs:` gives the edges, `when:` gates a
step). A step declaring `run: <command>` instead of an `agent` is a **host step**: `scsh` runs that
command on the host, in your own repository, with no container — the escape hatch for checks that
cannot work inside a run container, such as a docker-compose end-to-end suite that needs the real
docker daemon, the real paths, and the real `localhost`. Declaring no `output:` makes it a **check**:
scsh publishes `passed`, `exit_code`, and a tail-bounded `output`, and a non-zero exit is a *result*,
not a failure — the workflow continues, so a `do-while` loop can bind `output` into the next agent
step and have it fix what the check caught, in one job with the failure text carried across, instead
of a second run that starts cold. Declaring an `output:` block instead makes it a **decision**: the
command writes `$SCSH_RESULT` and scsh validates it against that schema exactly as it validates an
agent's result, so a deterministic script can steer a loop (`break: true`, `SCSH_DO_WHILE_REPEAT`)
where you would otherwise spend a model call. Bound either form with `timeout:` (overrunning fails
the job — a check that hangs is what this replaces; scsh kills the whole process group). The command
is fixed by the definition, so a workflow's host surface is auditable by reading its repo or
`~/.harness/` `.yml` — but quote your expansions, because an input bound to an agent step's output carries
model-written text into a host shell. See `scsh help def`, "Host steps".

A decision step's schema-valid result is its verdict even if the command exits non-zero. If it writes no result file, `scsh` fails the step and saves a diagnostic card containing `passed: false` and an `error` with the exit and captured output tail. Stdout is never parsed as the verdict. Unreadable result files are preserved, with diagnostics saved separately.

Workflow `string` and `string_list` outputs accept either a JSON string or an array of strings. A scalar becomes one list item with all punctuation and whitespace preserved; an array used for a `string` field joins with newlines. ID tokenization, when needed, belongs in the producing step.

The Rust host runner also mirrors each command's captured stdout/stderr into a durable asciicast
v3 recording for the session browser. It does not put the command under tmux, asciinema, or even
a PTY: `isatty()` behavior, exit status, timeouts, and process-tree cleanup stay exactly as they
are for a direct shell command, while the browser gets the same live terminal player and `.cast`
download as an agent step.
Run one from the console with `scsh run --def <name>` (params from the environment), or,
when the daemon is up, open a repository in the browser (type/paste a path or use the native
folder picker) and start a job from a rendered parameter form — the daemon runs at most one job
per directory. Here the word "harness" means the runnable definition; the CLI it dispatches to
(claude/codex/opencode/…) is the definition's *agent*. See [`DAEMON.md`](DAEMON.md) and
[`DAEMON-JOBS.md`](DAEMON-JOBS.md).

`commit-summary` is the file-handoff example: Claude, Codex, and Grok independently analyze
commits from the past `DAYS` days (`7` by default), commit three reports, then each reads all
three files and corrects its own report. Cursor Composer reads the corrected files and commits
one `COMMIT-SUMMARY.md`. Run it with the default window or override it from the environment:

```sh
scsh run --def commit-summary
DAYS=30 scsh run --def commit-summary
```

Failed tasks retry automatically up to five times under a wall-clock budget with
exponential backoff (see `scsh help def`, "Retries and resume"), and every job is presumed worth finishing: on
terminal failure the daemon's supervisor restarts it — resuming completed workflow steps —
up to the job's restart budget (25 by default; `scsh run --retries N`, or 0 to opt out).
A failed workflow job also restarts by hand from the
browser — "Restart remaining" reuses every completed step's result — or from the console
with `--resume-from <session>`. See [`RESILIENCE-DEMO.md`](RESILIENCE-DEMO.md) for the
agent-followable walkthrough.

After a harness run fails, `scsh` inspects its recording for possible causes.
A login rejection adds a “Likely expired credentials” diagnosis in the session browser;
an exhausted tool-call parsing retry adds a likely parsing-failure diagnosis.
These messages may be incidental or quoted: they never stop a run or change its
watchdogs or retry policy. The API preserves the observed `fail_reason` and adds
nullable `suspected_cause` metadata (`expired_credentials` or
`tool_call_parse_failure`), with an explanation in `detail`. Successful runs
receive no diagnosis.

One login screen is definitive rather than a hint: Claude Code's own status line saying the
session is logged out ("Not logged in · Run /login", "Login expired · Please run /login"). The
credentials `scsh` forwarded were refused, typically a keychain copy whose refresh token another
run already used. The run ends as `harness_auth_rejected` rather than a startup stall, with a
detail saying how to fix it: refresh the host login, or give `scsh` a long-lived
`CLAUDE_CODE_OAUTH_TOKEN` from `claude setup-token`, which does not rotate. A refused token
never reaches that screen, only Claude's "API error · Retrying" banner, which an outage shows
too. So when a run fails on that banner with a forwarded token, `scsh` asks the provider once
(`GET /v1/models`, no usage): only an HTTP 401 makes it `harness_auth_rejected`, and any other
answer keeps the ordinary verdict. Handing the same
credentials over again is refused the same way, so the route is retried only when the login the
host would forward has changed since the refused attempt, judged by a SHA-256 of the forwarded
token and credentials, never the secret itself.

A logged-out `claude` can leave its keychain item, or `~/.claude/.credentials.json`, in place
with both tokens blank. `scsh` never forwards such a login: with `CLAUDE_CODE_OAUTH_TOKEN` set
the token is used instead, and without it the claude routes are unavailable, and `scsh probe`
and Setup say the host login expired or was logged out rather than reporting it found.

For browser-started jobs, export `CLAUDE_CODE_OAUTH_TOKEN` before starting the `scsh` daemon. If the daemon was already running when you exported or changed it, run `scsh daemon restart` from that same shell after active jobs finish, then rerun the failed job. The daemon retains its startup environment; `scsh daemon start` reuses it without refreshing credentials. Verify that Setup says **Found via CLAUDE_CODE_OAUTH_TOKEN**, rather than **Found via keychain**. `scsh daemon status`, and `scsh daemon start` when a daemon is already up, warn when this shell holds a `CLAUDE_CODE_OAUTH_TOKEN`, `OPENAI_API_KEY`, `XAI_API_KEY`, `CURSOR_API_KEY`, or `CLINE_API_KEY` that the daemon lacks or holds with another value. They compare a salted SHA-256 fingerprint the daemon reports at `/api/v1/version`, never the value, and a variable only the daemon holds is not reported, since restarting from this shell would drop it. `--json` lists them as `stale_credentials`.

For macOS with credentials supplied by zsh, follow the [recommended login setup](HUMAN-CONFIG.md#recommended-macos-setup-zsh-credentials-at-login): a LaunchAgent starts the daemon through `/bin/zsh -lic`, loading your existing exports automatically after reboot and login. The guide includes the launcher command, a LaunchAgent example, verification, and exactly when a manual restart is needed.

The Claude image pins Claude Code `2.1.287` with Node.js 22 and supports `claude-opus-5-5`. The updated Dockerfile changes the build fingerprint, so existing images rebuild automatically on the next use.

An account's usage limit is handled apart from that machinery, because it is not a failure
and no backoff can outlast it. Claude containers arm Claude Code's own limit wait
(`autoContinueAtUsageLimit`), so a limited session waits for the reset and continues **the
same conversation** — the only outcome that keeps what the agent had worked out, since every
retry is otherwise a fresh clone and a fresh session. `scsh` reads the harness's screen to
see it happening: while a limit banner is up, the inactivity and wall-clock watchdogs are
frozen rather than widened, the job page shows the task as **Awaiting limits** with the
reset time, and the two screens that stop dead waiting for a keypress get one. If the wait
never arms or the harness gives up on it, the run ends as `harness_usage_limit` and its
retry is scheduled for the reset instant instead of spending a backoff that could never
reach it. Claude accepts in-session waits whose reset is no more than 24 hours away; `scsh`
honors that full window plus reset grace, while farther or missing deadlines stay bounded.
See [`USAGE-LIMIT-DEMO.md`](USAGE-LIMIT-DEMO.md).

Grok has no wait to arm: a spent account raises its "You hit your weekly limit" dialog (Upgrade
tier / Buy more credits / Try Again) and sits there. `scsh` recognizes that dialog — the limit
line together with one of its options, on a grok run only — and ends the run as
`harness_usage_limit` rather than a startup stall, with the reset read live from grok's billing
endpoint (the same one `scsh quota grok` uses). A limit whose reset is past the longest in-run
wait (a weekly window days away) is not retried at all: the route stops at once and the reset
stays on its row for the job supervisor.

The built-in `big-beautiful-build` workflow is the browser's complete feature factory: open an existing clean repository or create a new project, paste the full feature brief into its multiline form, and start the job. Cursor Auto executes the canonical `big-beautiful-build` skill — which lives in [dkorolev/beautiful-skills](https://github.com/dkorolev/beautiful-skills), not in the binary: the definition resolves it from the repo's `.skills/` or the machine-wide install, and is listed only where it is installed — commits working code, a runnable demo, documentation, and verification. The job page preserves the structured result and commits diff; the full report is copied into the repository's job scratch directory. No terminal is required to start or follow the build; see [`DEMO-BIG-BEAUTIFUL-BUILD.md`](DEMO-BIG-BEAUTIFUL-BUILD.md).

The built-in `gorgeous-pipeline` workflow prepares the current branch, runs the five-specialty Opus/Codex/Cursor review fleet, and loops through fixes until the score bar passes: Opus 4.8 orchestrates the loop, applies the fixes, and journals the decisions, while Opus 4.8, Codex Spark, and Cursor Auto grade every profile independently. Whatever a fix cycle deliberately declines is journaled as a `PR-DECISION-<topic>.md` note that the next cycle's reviewers read before grading, so a settled question is argued once instead of re-litigated every round. When, from the third round on, everything still holding a route below the bar is a journaled human-adjudication item (split-the-PR requests, product direction) with no poor grades and nothing blocking, the loop exits honestly as `approved_with_reservations` — listing each reservation for the human — instead of grinding the iteration backstop. Every one of its 30 review steps references the same canonical reviewer body embedded for `scsh installskills` from this repository's `.skills/` (originally derived from [dkorolev/code-review-skills](https://github.com/dkorolev/code-review-skills)); `scsh` appends only the workflow's grade/comments output contract. The reviewers inspect commits, diffs, source, tests, documentation, and repository guidelines statically — they never build, run, lint, format, test, execute repository scripts, or invoke the product.

`gh-gorgeous-review` has two entry points. Invoke `$gh-gorgeous-review <PR URL>` in an agent session for the complete conversational workflow, or use **Start gh-gorgeous-review** on scsh's Run page. The browser kickoff requires `gh auth login` plus one-time global installs of [dkorolev/beautiful-skills](https://github.com/dkorolev/beautiful-skills) and [dkorolev/code-review-skills](https://github.com/dkorolev/code-review-skills). The daemon creates or safely refreshes the same scsh-owned replica under `~/.scsh/github-reviews/`, pins local `main` to the PR's actual base, reconstructs `PR-DESCRIPTION.md`, snapshots the fleet harness quotas before and after, and starts the explicit machine-wide `code-gorgeous-review` fleet. An untrusted repo-local `.scsh.yml` cannot replace that fleet. Starting the browser job authorizes publication of one GitHub review after every planned route succeeds. Findings on diff lines become inline comments; other findings go into the summary. The event is COMMENT unless the approval bar is met. Publication appears as the final job step, and a failed publication keeps its error and completed results available. The publisher rechecks the PR head and base and reconciles existing reviews before posting. The checkout receipt records `published` or `publication_failed`, so a later `$gh-gorgeous-review <PR URL>` can report or recover that outcome without running the fleet twice.

The built-in workflow reserves 25% of a session window and 10% of a long window.
Cursor's reviewers and publisher explicitly use `cursor-grok-4.5-high`, so eligibility
checks its native-model pool (`auto_pool`, the endpoint's legacy name). An exhausted
named-model pool or aggregate billing gauge does not exclude that route. Grok checks
shared weekly credits and GrokBuild, not unrelated voice/chat gauges. Cursor's
[usage documentation](https://prod.cursor.com/help/models-and-usage/usage-limits)
distinguishes native models from Auto, which can draw from either pool.

Cursor and Grok provide one Grok 4.5 lane: at most one runs. Cursor takes it whenever
the plan clears Cursor, however much quota either has left. Grok runs only when Cursor
sits out for missing credentials or low quota. Missing quota keeps the run-anyway behavior,
with an explicit note. The unselected route reports `alternative_selected`, and the raw
quota readings remain in the plan. The two-lane minimum is checked afterward, so Cursor
plus Grok alone cannot count as two independent opinions.

Globally installed skill profiles may also declare required environment inputs. The Run page renders those inputs as form fields and forwards their values to the spawned profile.

**Installing skills.** With no arguments, `scsh installskills` installs all five code-review specialties, their 15-route `code-review` profile, and `scsh-harness-demo-and-selftest` into the repo's `.skills/` — and deliberately nothing more: the delivery-pipeline skill families live in their own repositories and install from source, so the bundle can never drift from them. Give the command one or more **git URLs** to install another repository's skills (installed in order, as if you ran the command once per repo):

```sh
scsh installskills https://github.com/dkorolev/beautiful-skills
# several at once — installed in order, landing as one reviewable diff:
scsh installskills https://github.com/dkorolev/beautiful-skills https://github.com/dkorolev/code-review-skills
```

Like a real run, `installskills`/`updateskills` insist on a **clean working tree** (so the install
is a reviewable diff, not mixed into unrelated work) and make sure **`/tmp` is gitignored** before
writing, so the repo is run-ready afterward.

**Installing machine-wide.** `scsh installskills --global` needs no git repo at all: skills land
under **`$SCSH_HOME/.skills/`** (default `~/.scsh/.skills/`), their profile blocks merge into the
**global manifest** `$SCSH_HOME/.scsh.yml`, and each installed skill is symlinked into the
user-level skills dir of every coding agent already present on the machine (`~/.claude/skills`,
`~/.cursor/skills`, `~/.codex/skills`, ... — detected by their home dot-dirs; none are planted).
Both global install commands refuse to proceed when one of those agent directories contains a
real local copy of an `scsh`-managed skill: move or remove the shadow copy and rerun, and `scsh`
will create a per-skill symlink to the canonical `$SCSH_HOME/.skills/` copy. This preflight occurs
before the canonical skill files or manifest are changed.
From then on, `scsh run`/`list`/`check-profile` in **any** git repo fall back to the global
manifest for profiles the repo's own `.scsh.yml` does not declare (skill bodies are injected into
the run clone, exactly like `--override-dot-scsh-yml` — the target repo stays clean), so the full
machine setup for the review fleet is just:

```sh
cargo install scsh
scsh installskills --global
cd ~/any/repo && scsh probe code-review && scsh run code-review
```

**Pinning the base commit.** A skill that reads the committed range `origin/main..HEAD`
inside its container — every code reviewer does — sees an `origin/main` that is whatever
your **local** `main` points at. When local `main` is stale, or you want the range measured
from some other commit entirely, pass **`scsh run … --base <ref>`**: the run clone's `main`
(or `master`, when that is the repo's mainline) is repointed at `<ref>` for that run only,
so the range is exactly base-vs-`HEAD`. Your own repository is never touched; nothing is
fetched. The ref is resolved once, up front, so a typo fails the run instead of fifteen
containers, and it is refused when the repo has neither a `main` nor a `master` branch or
when you are standing on that branch (whose diff against itself is empty). A pinned base is
part of the result cache key, and it survives a daemon job restart.

`<ref>` is **any git revision this repository already has**: a commit sha (full or short), a
branch, a tag (annotated tags are peeled to their commit), or a form like `HEAD~3`. Nothing
is fetched, so `origin/main` is only as fresh as your last `git fetch`.

```sh
scsh run code-review --base origin/main      # the upstream tip, as of your last fetch
scsh run code-review --base 5b8a5e7          # a specific commit
scsh run --def gorgeous-pipeline --base v1.38.0   # a release tag
```

`scsh probe [profile]` is the runtime-free companion: it reports which of the selected skills'
harness·model routes are actually runnable on this host (agent CLI installed and authenticated,
opencode models listed), deduped across skills, and exits 0 iff at least one route is — so agents
and scripts gate a fleet run on it instead of hand-rolling per-CLI auth checks.

**If the source repo has its own `.scsh.yml`, that manifest drives the install.** `scsh`
validates it first (and stops if it's malformed), then for every skill it lists — except
the **authoring-only** ones (marked **`autoinstall: false`**, *or* named with the
**`internal-`** prefix, e.g. a repo's own self-check skill) — it copies the skill folder
*and* merges that skill's YAML block verbatim into **your** `.scsh.yml` (same schema,
including `invocations:` matrix skills). `installskills` leaves existing skill keys
untouched and warns when one conflicts; the explicitly overwriting `updateskills` refreshes
existing source blocks too, so profile and route changes migrate with the skill files. The skills are then runnable
immediately: a default skill on `scsh run`, a profiled one on `scsh run --profile
<name>`. Matrix skills expand to `{skill}-{route}` invocations at run time. Skills the manifest doesn't list are skipped
(the manifest is the shipping list). Without a source `.scsh.yml`, `scsh` simply installs every `.skills/<name>/`
folder it finds (no manifest merge).

Either way it wires up the five host symlinks (`.claude/skills`, `.codex/skills`,
`.cursor/skills`, `.opencode/skills`, `.agents/skills` → `../.skills`), and never clobbers
a file that differs from the source (an identical one is simply "already installed"). Both
commands refuse before changing the repository when one of those host paths is a real local
copy instead of a symlink; move or remove the conflicting path and rerun. Use
`scsh updateskills [url]` to overwrite skill files and their existing manifest blocks with the source's version.

The legacy flags `--help`/`-h`, `--version`/`-V`, and `--init-demo-project` still work as
aliases. (`ls` is an alias for `list`.)

Set **`SCSH_RUNTIME=<docker|podman|container>`** to force a container runtime instead
of auto-detection (handy when the auto-picked one can't reach the system temp dir —
e.g. snap-packaged Docker, where `SCSH_RUNTIME=podman` is the fix; `scsh` already
prefers Podman over a snap Docker automatically).

---

## Cleaning up container images

When a build replaces a `scsh-*:latest` image, `scsh` captures the old image ID and removes it after confirming the new image's build fingerprint. Failed builds and skipped builds do not delete images. Cleanup errors are reported without discarding a successful build; retry deferred cleanup with `scsh gc-images --apply`.

```sh
scsh gc-images                  # Preview unused images owned by scsh
scsh gc-images --apply          # Recheck and remove eligible images
SCSH_RUNTIME=docker scsh gc-images --json
```

Ownership requires both `scsh.generated=true` and a valid `scsh.build.fingerprint` label. A name beginning with `scsh-` is insufficient. Current tags, other tags or digest references, and images referenced by any running or stopped container are protected. Inspections that fail or return incomplete data prevent deletion. Docker and Podman images are deleted by full ID, without force and without pruning their untagged parents. No system-wide image, volume, or builder prune is run.

Apple's CLI cannot address an image by its old ID once its reference is lost, so `scsh` retains it as `scsh-retired:<full-id>` before retagging. This reference also makes cleanup retryable after a crash or an in-use image. Only an owned image with no remaining ordinary references is eligible for deletion. Apple's image deletion command may itself garbage-collect unreachable runtime blobs and snapshots; `scsh` never edits Apple's storage directories. Historical snapshots whose image metadata is already lost cannot be safely attributed to `scsh` and are not enumerated as cleanup candidates. Shared builder cache and the buildkit VM remain managed by the runtime.

Runs use host bind mounts and ephemeral tmpfs, not persistent named volumes. Explicit Docker/Podman container teardown also removes anonymous volumes attached to that run; named volumes and host bind mounts are preserved. `scsh gc` remains session-artifact cleanup, and `scsh prune` remains run-directory cleanup.

## Watching a run (the live board)

On a terminal, `scsh run` shows an **interactive live board**: the image build and every skill
are **collapsible rows**, each a `▶`/`▼` triangle, a status glyph (spinner → `✓`/`✗`), the label,
a smart elapsed clock, and the latest output line.

- **Press `0` … `9`, then `A` … `Z`** — image builds appear first, then skill rows in manifest order; each labelled on the left (`[0]`, `[1]`, …). Press
  the row's shortcut to **expand/collapse** it. This is the reliable path when the mouse isn't forwarded:
  scsh turns on the terminal's keyboard-enhancement protocol so Ctrl+digit works too (on a
  terminal without it, the plain digit toggles instead). You can also **click the row** if your
  terminal forwards the mouse.
- Expanding shows that process's full output beneath it, **every line stamped with its time relative
  to when that process started** (`+1.2s`). Open shows it all; closed tucks it away.
- **Scroll** with the **mouse wheel**, **↑/↓**, **PgUp/PgDn**, or **Home/End**. It follows the tail
  until you scroll up, and resumes following at the bottom. **`e`/`c`** expand/collapse every row.
- **`Ctrl-C`** aborts the run — SIGTERM on every child and container, then SIGKILL after one second.

The board is drawn **inline** in the normal terminal buffer — **not** a full-screen takeover — so
your terminal's own scrollback keeps working during the run. When the run finishes, `scsh` **wipes
the live region and leaves a compact `✓`/`✗` summary** in its place: one line per process, nothing
more. Off a TTY (a pipe, a file, CI) there's no board — each step prints a plain `▶` then `✓`/`✗`
line, so logs stay readable.

When the session browser daemon is running, the same events also appear in a browser at a
deep link `http://127.0.0.1:7274/job/abcdef` URL printed at the end of `scsh run`.
Workflow jobs also get a live **dependency graph** on that page (nodes + edges from declared
`needs`), above the usual step panels.

> **See it without a container or a model:** `scsh __ui-demo` runs the real board over a few
> scripted subprocesses (click the rows, scroll), and `scsh __ui-demo --frames` prints a few static
> frames of it — handy in a doc or a pipe.

---

## Caching

`scsh` caches each skill's result. Before running a skill it computes a **SHA-256** over
a deterministic blob of:

- the repo's **committed content** (the git `HEAD` tree),
- the **skill's own files** (`SKILL.md` + scripts), and
- the **resolved environment** forwarded to the skill (sorted).

Same content + same skill + same env → same key → a **cache hit**: `scsh` restores the
result instantly and prints `(cached)` — no clone, no container, no model call. A miss
runs the skill and stores its result. The cache lives in the repo's gitignored
**`tmp/.sccache/<sha256>.json`**, and nowhere else. `scsh run --no-cache` (or
`SCSH_NO_CACHE=1`) runs every skill fresh, for example to measure a model again; each fresh
result still replaces its cache entry.

A commit-enabled skill's run **also journals the commits it made** into that cache entry.
When it commits, the repo's tree changes, so the *next* run is a miss (it runs again). But
get back to the same committed state (e.g. `git reset --hard`) and re-run: it's a hit that
restores the result **and replays the journaled commits** — so the commit reappears on top.
A cache hit reproduces the full side effect, not just the result file. `scsh help cache`
has the details.

---

## What's in the container image

`scsh` builds **one image** (a glibc **Debian-slim** base) shared by every skill, baked with
a broad dev/CLI toolchain so skills can do real work with no setup step:

- **Languages & build:** `python3` (+ **`uv`**), **Go**, **Rust** (`cargo`), C/C++
  (`gcc`/`g++`, `make`, `cmake`, `pkg-config`, `libssl-dev`), `perl`, `gawk`, `node` (+
  `opencode`, the harness).
- **Data & CLI:** `jq`, `yq`, `ripgrep`, `shellcheck`, `git` (+ `git-lfs`), **`gh`** (GitHub
  CLI), `sqlite3`, `postgresql-client` (`psql`), `protobuf-compiler` (`protoc`),
  `curl`/`wget`, `tar`/`gzip`/`xz`/`zip`/`unzip`, `patch`/`diffutils`, `tree`, `less`, `file`.
- **Cloud:** **`aws`** (AWS CLI v2), **`gcloud`** + `gsutil`, **`kubectl`**.
- **Networking:** `ping`, `traceroute`, `dig`/`nslookup`, `nc` (netcat), `ss`/`ip`, `whois`, `socat`.
- **Base:** `ca-certificates`, `gnupg`, `openssh-client`, a UTF-8 locale (`C.UTF-8`).

**Java is intentionally _not_ installed** — nothing in scsh or the example skills is JVM, and
a JDK adds ~300 MB. If you need it, that's a deliberate future add (a per-repo image override).

**Timezone:** the image is built with the **timezone of the machine that builds it** (scsh
passes the host's `TZ` as a build arg), so timestamps a skill produces line up with your
machine. (`scsh run` does the build; see `scsh help internals`.)

**Platform-agnostic:** the image builds on **`x86_64` and `arm64`** (Apple Silicon, arm
servers) alike — every architecture-specific download resolves the target arch at build time,
so there are no hardcoded-arch URLs. The Dockerfile is a single static file,
[`src/Dockerfile`](src/Dockerfile), embedded into the binary at compile time.

**Apple Containers (macOS default):** Apple's `container build` sends the Dockerfile in a gRPC header with a **16 KB hard limit** ([apple/container#735](https://github.com/apple/container/issues/735)). Larger files fail with the opaque `Stream unexpectedly closed` / `Transport became inactive`. `scsh` keeps `src/Dockerfile` under 15 KB, **comment-strips** it before every Apple build, refuses to start a doomed build with a clear error, and rewrites those opaque failures into a builder-reset hint. Prefer a healthy BuildKit (`container builder start --cpus 6 --memory 8G`) for the large base image. If Apple Containers is installed but its service stopped after a reboot, the first run or image build starts it with `container system start` and verifies liveness before continuing. If Apple Containers is unavailable, `scsh` automatically falls back to Docker and then Podman.

The base is glibc Debian (not musl Alpine) precisely so these prebuilt toolchains install and
run without friction. The image is large (a few GB) and **built once, then cached** and reused
across runs — the first `scsh run` (or any change to the Dockerfile) rebuilds it.

## What you need

- A **Rust toolchain** (`cargo`) **1.98 or newer** to build the binary — install via
  [rustup](https://rustup.rs). Distro-packaged toolchains (e.g. Ubuntu's `apt install cargo`)
  are typically older and fail the build.
- **`git`** on your `PATH`.
- A **container runtime** for workflows or profiles with agent steps: Apple `container` → Docker
  → Podman on macOS; Docker → Podman on Linux. A host-only `run:` workflow needs none.
- **Network** only for an agent run that must pull or build an image. Host-only workflows,
  `list`, and `init-demo-project` need none.
- For skills to do real work, the container's opencode needs a configured model;
  `scsh` forwards your host opencode login into each run for its duration.

---

## Safety & guarantees

- **Agent steps never touch your working tree.** Containers only ever see a throwaway clone
  bind-mounted from the host (**push IN**). Skills must not `git fetch`, `git pull`, or
  `git clone` inside the container. After each skill, scsh **pulls OUT** on the host: the
  `result` file always; new commits only when `commits: true` and the skill committed
  (local fetch from the run clone — not GitHub). scsh never pushes to any remote.
  in the system temp dir; the only thing written back is each skill's `result`, into
  the gitignored `tmp/` (existing files backed up, never clobbered).
- **Host steps are an explicit exception.** A workflow `run:` command executes in your checkout
  with your permissions, so it may modify files, the index, refs, services, or anything else the
  command itself can reach. Review the repo or `~/.harness/` definition before running it.
- **A real run refuses unless the repo is clean and `/tmp` is gitignored**, so scratch
  and results can never be committed by accident.
- **Least privilege.** The container runs as a non-root `agent` user whose UID/GID
  match yours, so files it writes are owned by you.
- **Secrets don't linger.** Harness credentials and the GitHub CLI's `hosts.yml` are copied into a run only for its duration and removed afterward. Opt out of GitHub credential forwarding with `SCSH_NO_GH_AUTH=1`.
- **Scratch is cleaned up.** Each skill's container is `--rm`, and `/tmp` inside it is an
  ephemeral tmpfs. The throwaway clone in the system temp dir is removed after every outcome,
  once results, logs, and commits have been copied out. Each attempt has an ownership record
  under `$SCSH_HOME/cleanup/`; the daemon recovers interrupted attempts after their runner
  exits, preserving selected artifacts and a commit recovery bundle before removing scratch.
  A failed copy or unverifiable container leaves cleanup pending with its error recorded.
  Inspect or retry it with `scsh prune` / `scsh prune --now`. Active runners remain protected
  while they integrate commits. Legacy unregistered clones still use the stale sweep.
  `SCSH_KEEP_RUNS` is accepted and ignored.
- **`scsh` itself does nothing outward for you.** It never pushes or publishes. A host step may
  do either when its configured command explicitly says to, just as running that command yourself would.

> **A note on `tmp/`.** Throughout `scsh`, **`tmp/` means the gitignored `tmp/`
> subdirectory of your repo** — never the operating system's temp dir (which we call
> "the system temp dir"). The `/tmp` line in `.gitignore` is anchored to the repo
> root, so it matches `<repo>/tmp/` and has nothing to do with the OS `/tmp`.

---

## Building & repo conventions

- **Build:** a Rust toolchain — `cargo build --release`. The crate is std-only; its only
  dependencies are `crossterm` + `console` (the live UI) and `signal-hook` (signals).
- **Formatting:** `rustfmt.toml` pins the house style — run `cargo fmt` before committing.
- **`Cargo.lock` is committed** on purpose: `scsh` is a binary, so the lockfile pins exact
  dependency versions for reproducible builds.
- **The image installs a pinned `opencode` via `npm`** (`OPENCODE_VERSION` in `src/Dockerfile`) —
  more reliable than the upstream curl installer. Run accounting reads opencode's plugin
  events, so bumping that ARG is how opencode moves.
- **The root `.scsh.yml` is bundle authoring input, not an application configuration.** `scsh` embeds it as the manifest for the no-URL `scsh installskills` bundle and also uses it to exercise the bundled reviewer and harness-smoke profiles in this repository. `scsh init-demo-project` writes the separate `src/demo.scsh.yml` manifest into a new demo repository; URL-based `installskills` merges the selected source repository's manifest into its target.

## Environment variables

The one place they are all listed. Host-side knobs, all optional:

| Variable | Default | Meaning |
| --- | --- | --- |
| `SCSH_HOME` | `~/.scsh` | scsh's durable home: the daemon session store, permanent per-session artifacts (`sessions/<session>/casts/` + `logs/` — recordings, build casts, harness logs, keyed by the run that made them), and browser-created `projects/`. Created on demand (by the daemon too) wherever it points. |
| `SCSH_DAEMON_PORT` | `7274` | Session browser port (localhost only). |
| `SCSH_RUNTIME` | auto | Force the container runtime: `container` (Apple), `docker`, or `podman`. |
| `SCSH_GIT_TRANSPORT` | auto | `1` forces the git push/clone transport, `0` forces the bind-mount clone (ignored on Apple Containers, which always use the transport). |
| `SCSH_GIT_HOST` | route gateway | Git-daemon host IP as seen from inside the container. |
| `SCSH_GIT_PORT` | ephemeral | Git-daemon port on the host. |
| `SCSH_KEEP_RUNS` | ignored | Accepted so older commands still run. Run clones are removed on every outcome; recordings stay under `SCSH_HOME`. |
| `SCSH_NO_USAGE` | off | `1` skips required native token accounting and its bounded completion wait. |
| `SCSH_USAGE_ACCOUNTING_TIMEOUT` | `600` | Maximum seconds to wait for native counters after the turn goes quiet; proceeds as soon as accounting completes. |
| `SCSH_REPAIR_RESULT_JSON` | on | `0` requires strict result JSON. Default (or `1`) repairs undefined escapes before schema validation — the same rescue used for agent-authored writes. |
| `SCSH_RUN_DIR_ROOT` | `/tmp` | Existing absolute directory for host per-skill clones. On machines where system scratch is RAM-backed, set this to a dedicated disk-backed directory writable by the scsh user. Use the same value for the runner and its session daemon, and restart the daemon after changing it. Keep the directory available until its outstanding cleanup records have finished. |
| `SCSH_REAP_CONTAINERS` | on | `0` disables the daemon's zombie-container reaper: it destroys `scsh-*-run-*` containers that stay unclaimed by any live job for ~30 consecutive minutes of once-a-minute sweeps — orphans left by a killed `scsh run`. |
| `SCSH_NO_CACHE` | off | `1` runs every skill fresh instead of replaying a cached result (same as `scsh run --no-cache`); fresh results still refresh the cache. |
| `SCSH_NO_RETRY` | off | `1` disables the single automatic retry of transient failures. |
| `SCSH_QUIET` | off | `1` runs harnesses at their default log level (output is still teed to the run log). |
| `SCSH_NO_CLAUDE_AUTH` / `SCSH_NO_OPENCODE_AUTH` / `SCSH_NO_CODEX_AUTH` / `SCSH_NO_GROK_AUTH` / `SCSH_NO_CURSOR_AUTH` / `SCSH_NO_CLINE_AUTH` | off | `1` skips forwarding that harness's host login files into containers. Its environment key (`CLAUDE_CODE_OAUTH_TOKEN`, `OPENAI_API_KEY`, `XAI_API_KEY`, `CURSOR_API_KEY`) is still forwarded, so the harness stays available only while that key is set; Cline's opt-out withholds `CLINE_API_KEY` too. opencode has no key of its own; on a `cline-pass/` model it gets `CLINE_API_KEY` for the quota snapshots, which its opt-out withholds. |
| `SCSH_NO_GH_AUTH` | off | `1` skips forwarding `GH_TOKEN`/`GITHUB_TOKEN` and the host GitHub CLI `hosts.yml` into containers. |
| `SCSH_ANNOTATE_MODEL` | `gpt-5.6-luna` | Model `scsh annotate-cast` drives via Codex. |
| `SCSH_STATS_FILE` | `~/.scsh/stats.jsonl` | Where run statistics are journaled. |
| `SCSH_HARNESS_HOME` | `~/.harness` | User-level harness-definition directory. |
| `SCSH_BIN` | self | Path to the scsh binary the daemon re-execs (tests/packaging override). |

Host credentials `scsh` reads (never stored, forwarded per-run): `CLAUDE_CODE_OAUTH_TOKEN`, `OPENAI_API_KEY`, `XAI_API_KEY`, `CURSOR_API_KEY`, `CLINE_API_KEY`, `GH_TOKEN`, `GITHUB_TOKEN` — plus each CLI's own login files.

Inside every container, scsh sets the skill contract: `SCSH=1`, `SCSH_RESULT` (the result
file path), and `SCSH_RUN_LOG` (the teed harness log). A workflow host step additionally gets
`SCSH_RESULTS_MD`, `SCSH_LOG_MD`, and `SCSH_ERRORS_MD` — files to append markdown to for the
job page's results, log, and errors sections.

## Learn more

- **[DEMO.md](DEMO.md)** — the invocation test suite in plain English: follow it (or
  ask your AI to) to watch `scsh` explain every failure mode from its own output.
- **[CONTRIBUTING.md](CONTRIBUTING.md)** — house style and conventions.
- **`scsh help`** — the full command list and the `.scsh.yml` schema.

### Image-build downloads through SSH

Use `--ssh-proxy HOST` when HTTP or HTTPS downloads inside the local image builder cannot reach package repositories or tool download sites. Downloads travel from the local build through an SSH tunnel and a temporary proxy on the remote Linux host. Builds still execute locally, and their images stay local.

```sh
scsh build-images --ssh-proxy build-proxy
scsh run harness-smoke --ssh-proxy build-proxy
```

**Recommended:** define a host alias and its username in the host machine's `~/.ssh/config`, so the command needs only the alias:

```sshconfig
Host build-proxy
    HostName linux.example.com
    User alice
    IdentityFile ~/.ssh/id_ed25519
```

An explicit username also works: `scsh build-images --ssh-proxy alice@linux.example.com`. SSH resolves keys, ports, and jump hosts from the normal host configuration. The destination must support noninteractive SSH authentication, TCP forwarding, and Python 3 with its standard library. Establish host trust and verify access with `ssh build-proxy python3 --version` first.

The proxy starts only for images that need building and stops after each build, including failures and interruptions. It installs no remote files, persists no proxy configuration, and leaves image fingerprints unchanged. Only HTTP/HTTPS requests made by build steps that honor standard proxy variables use it. Runtime image pulls, remote build execution, agent containers, and model calls keep their normal network paths. There is no automatic fallback to a direct connection; fix SSH or rerun without the flag if proxy startup fails.

Supported local builders are Apple Containers and rootful Docker/Podman on Linux with a host-accessible bridge. The listener binds only to that bridge address. Docker Desktop, remote container engines, and rootless runtimes whose gateway cannot be bound on the host are not supported. See [SSH-BUILD-PROXY.md](SSH-BUILD-PROXY.md) for lifecycle and download verification.

Codex review routes use `gpt-6.1-sol` with high reasoning. The recorded Codex harness dismisses the optional “Try new model / Use existing model” picker by retaining the configured model, so model announcements do not stall unattended reviews.
