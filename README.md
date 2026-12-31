# agent-usage

Tracks Claude Code, Codex, and Antigravity usage once per machine and writes it to a file that any app
can read. Apps that display it never touch a credential or a transcript.

- **Quota** — 5-hour, weekly and available per-model windows, from each provider’s usage endpoint (or `agy usage --json` for Antigravity).
- **Banked resets** — how many each agent holds, how many it can currently redeem, and grant details when available.
- **Tokens** — 30 days of input, output and cache tokens per day and per model,
  counted from local Claude, Codex, and Antigravity session logs. Counts only, nothing priced.
- **Models**: the models each agent currently offers, read from the catalog the agent
  caches (`~/.claude/cache/model-catalog`, `~/.codex/models_cache.json`) or queries (`agy models`).

Run one collector per user and agent installation. Anthropic rotates the
OAuth refresh token on use. `agent-usage` shares Claude Code's credential and
writes renewals back to the same store: Keychain or the local credentials file.
Collectors using different output directories still share a renewal lock when
they use the same Claude credential.

## Install

### macOS 14+

```sh
brew install afitzgerald/agent-usage/agent-usage
brew services start agent-usage
```

Or from a checkout with Rust 1.89 or newer (use one installer at a time):

```sh
make install     # builds, self-tests, signs, and loads the launchd job
make run         # refresh now instead of waiting for the next interval
make uninstall
```

Errors go to `~/Library/Logs/agent-usage.log`.
Claude's Keychain item is read and written through `/usr/bin/security`. If
`CLAUDE_CONFIG_DIR` is set, the collector looks up that profile's Keychain
item. If the matching item is absent, it uses that profile's credentials file.

### Ubuntu 22.04+ and Windows via WSL 2

Install inside Ubuntu, or inside the Ubuntu WSL distro where Claude Code and
Codex run. Releases include x86_64 and arm64 builds. With
[Homebrew on Linux](https://docs.brew.sh/Homebrew-on-Linux):

```sh
brew install afitzgerald/agent-usage/agent-usage
brew services start agent-usage
```

`brew services` installs a systemd user timer that refreshes every minute.
View logs with `journalctl --user -u sh.brew.agent-usage`. WSL needs systemd
enabled (`[boot]` `systemd=true` in `/etc/wsl.conf`), and the timer runs only
while the distro is running. Windows apps can read the published JSON through
`\\wsl.localhost\<distro>\home\<user>\.local\share\agent-usage\`.

Without Homebrew, download `agent-usage-<version>-linux-<arch>.tar.gz` from the
[latest release](https://github.com/afitzgerald/agent-usage/releases/latest),
or build from a checkout with Rust 1.89 or newer and `build-essential`:

```sh
mkdir -p ~/.local/bin
tar -xzf agent-usage-*-linux-*.tar.gz -C ~/.local/bin
# or: cargo install --locked --path . --root "$HOME/.local"
mkdir -p ~/.config/systemd/user
cp Resources/systemd/agent-usage.service Resources/systemd/agent-usage.timer ~/.config/systemd/user/
systemctl --user daemon-reload
systemctl --user enable --now agent-usage.timer
```

Run immediately with `systemctl --user start agent-usage.service`; view logs
with `journalctl --user -u agent-usage.service`. Manual refresh
(`agent-usage refresh`) works without systemd. Use one installer at a time.

### Install the usage-limits skill

The `agent-usage` binary includes a skill for checking usage and watching a
long-running task near its quota. Install it for the agents you use:

```sh
agent-usage skill install claude
agent-usage skill install codex
agent-usage skill install opencode
agent-usage skill install antigravity   # alias: agy
```

Claude Code uses `~/.claude/skills/` (or `$CLAUDE_CONFIG_DIR/skills/` for a
custom profile). Codex, OpenCode, and Antigravity share `~/.agents/skills/`, so
installing for one makes the skill available to all of them. Re-running
`skill install` upgrades an unmodified older bundled skill in place and leaves
custom edits intact unless `--force` is passed. Run `agent-usage skill` to see
the bundled version or copy it to a custom location.

The commands also work directly in the terminal:

```sh
agent-usage quota claude
agent-usage quota codex watch 80 65
agent-usage quota antigravity           # alias: agy
```

Watch thresholds are percentages **used** in the five-hour and weekly
windows, respectively. Use `-` to skip a window. The watcher reports a
threshold but does not stop work itself. Both commands read the running
collector's `usage.json`; they do not contact providers or read credentials.

### Refresh and provider data

Each `agent-usage refresh` counts new transcript lines, publishes the snapshot,
and exits. It fetches quota when the last fetch is about five minutes old or
when a window reaches its reset time. If the provider still reports the old
window, the collector checks again once a minute has passed since the reset.
Every installer runs it once a minute. Scan progress is kept in
`claude-scan.json`, `codex-scan.json`, and `antigravity-scan.json` next
to `usage.json`. Missing scan state triggers a recount; `refresh --scan` forces
a recount and fetches quota immediately. The Rust collector can resume the
Swift collector's scan state and last quotas for the default agent directories.

Every profile publishes to the same `usage.json` and `models.json`; the last
run wins. Quota, renewal and scan state is private to each profile: when
`CLAUDE_CONFIG_DIR`, `CODEX_HOME`, or `ANTIGRAVITY_HOME` names a non-default home, those files get a
short profile suffix (`state-1a2b3c4d.json`), so alternating runs do not reset
each other. Fetch, renewal and credential errors are logged with their cause.

Claude reads `projects`, `cache/model-catalog`, and, for file-backed login,
`.credentials.json` under `~/.claude` or `$CLAUDE_CONFIG_DIR`. Codex reads
`auth.json`, `models_cache.json`, `sessions`, and `archived_sessions` under
`~/.codex` or `$CODEX_HOME`. Codex owns and renews its credential. API-key-only
authentication does not provide subscription quota. Its token counts use
cumulative deltas; `requests` counts recorded usage changes, which need not
correspond to API requests. Forked sessions with an inherited baseline can omit
their first event. Antigravity queries quota via `agy usage --json` and models
via `agy models` (using `AGY_BIN`, `PATH`, or common install locations), and
reads `transcript.jsonl` files under `antigravity-cli/brain`, `antigravity/brain`,
and `antigravity-ide/brain` in `~/.gemini` or `$ANTIGRAVITY_HOME`.

### Native Windows plan

WSL covers agents installed inside the distro. A native Windows build would
need to discover Windows-side agent homes and credential stores, use Windows
file IDs to resume transcript scans, verify locking and atomic replacement on
NTFS, and package a per-user Scheduled Task. The collectors and published
JSON formats can be reused; add native Windows CI before publishing binaries.

## The file

`usage.json` is written atomically to `~/Library/Application Support/AgentUsage/`
on macOS and `${XDG_DATA_HOME:-$HOME/.local/share}/agent-usage/` on Ubuntu and WSL:

```json
{
  "schema": 3,
  "generatedAt": "2026-09-30T17:05:00Z",
  "agents": [
    {
      "agent": "claude",
      "quota": {
        "status": "ok",
        "updatedAt": "2026-09-30T17:05:00Z",
        "windows": [
          { "kind": "session", "percentUsed": 30, "resetsAt": "2026-09-30T20:00:00Z" },
          { "kind": "weekly_all", "percentUsed": 37, "resetsAt": "2026-10-03T14:00:00Z" },
          { "kind": "weekly_scoped", "model": "Opus", "percentUsed": 62 }
        ],
        "spend": { "used": { "amountMinor": 4265, "currency": "USD", "exponent": 2 }, "enabled": true },
        "limitResets": {
          "availableCount": 1,
          "redeemableCount": 1,
          "grants": [
            { "name": "Full reset", "count": 1, "expiresAt": "2026-10-22T22:00:00Z",
              "windows": ["five_hour", "seven_day"], "isRedeemable": true }
          ]
        }
      },
      "tokens": {
        "updatedAt": "2026-09-30T17:00:00Z",
        "windowDays": 30,
        "days": [
          { "day": "2026-09-30", "usage": { "input": 0, "output": 0, "cacheWrite": 0, "cacheRead": 0, "requests": 0 } }
        ],
        "models": [
          { "model": "claude-opus-5-5", "usage": { "input": 0, "output": 0, "cacheWrite": 0, "cacheRead": 0, "requests": 0 } }
        ]
      }
    }
  ]
}
```

Reading it:

- **`agents`** has one entry per tracked agent, keyed by `agent` (only
  `"claude"`, `"codex"`, and `"antigravity"`). Look an agent up by that key, not by position, and skip
  ones you don't know.
- **Check `generatedAt`.** More than 15 minutes old means the job isn't
  running — say so rather than showing the numbers as current.
- **`quota.status`**: `ok`; `failed` (the last good quota data is kept); `signedOut`
  (sign the agent back in, `claude login`, `codex login`, or `agy login`; windows are empty); `idle`
  (no credential or installation for that agent).
- **`percentUsed`** is how much of a window is used up, not how much is left:
  `62` means 38% remains. `spend.percent`, when present, is likewise the
  share of `spend.limit` spent.
- **`quota.limitResets`** is present when the provider reports banked resets.
  `availableCount` counts all resets held. Zero means the provider reported none.
  `redeemableCount`, when present, counts those usable at the last quota fetch.
  `grants` lists names, counts and any reported expiration dates. Claude can also
  report covered window IDs, per-grant eligibility and an account cooldown.
  If the Codex details request fails, its usage endpoint can still supply the counts.
- **`tokens.days`** covers every day in the window, idle days as zeroes. Empty
  means no history at all.
- **Lead with input + output.** Cache reads are usually most of the total.
- **`schema`** only changes when a field is renamed or removed. New optional
  fields keep it as is.

### Models

`models.json`, next to `usage.json`, holds the models each agent offers. The
same job writes it, but only about once an hour, since models change rarely:

```json
{
  "schema": 1,
  "generatedAt": "2026-09-30T17:05:00Z",
  "agents": [
    {
      "agent": "claude",
      "models": [
        { "id": "claude-opus-5-5", "name": "Opus 5.5",
          "thinkingLevels": ["low", "medium", "high", "xhigh", "max"] },
        { "id": "claude-haiku-4-5-20251001", "name": "Haiku 4.5" }
      ]
    }
  ]
}
```

- **`agents`** uses the same `agent` keys as `usage.json`. An agent is absent
  when it hasn't cached a catalog locally.
- **`models`** is in the agent's own picker order, hidden ones left out.
- **`thinkingLevels`** are the model's thinking (reasoning effort) levels, lowest
  first. It is absent for a model with no such setting.
- **`schema`** follows the same rule as `usage.json`'s, counted separately.

Swift apps can link the `AgentUsageModel` product instead of decoding by hand:
`Snapshot.load()`, `agent(AgentUsage.claude)`, `agent(AgentUsage.codex)`, or `agent(AgentUsage.antigravity)`, `isStale()`, `windows.headline` / `.carveOuts`,
`QuotaWindow.label()`, `TokenCounts.format()`, `Day.label`, and `ModelCatalog.load()` for `models.json`.

## Checks

```sh
make selftest
```

The same checks run on macOS and Ubuntu in CI. `swift build` builds the
macOS reader library separately.

Nothing published less than 72 hours ago gets in: a crate that `Cargo.lock` adds or
changes, or an action in a workflow. Pin actions to a commit SHA with the version as a
trailing comment. CI runs `Scripts/dependency_age.sh`. An urgent security fix that cannot
wait goes through with `MIN_AGE_HOURS=0`, said out loud in the pull request.

## License

MIT, see [LICENSE](LICENSE). Not affiliated with or endorsed by Anthropic, OpenAI, or Google. The
quota endpoints may change without notice.
