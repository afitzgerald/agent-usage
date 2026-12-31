---
name: usage-limits
description: Check Claude Code, Codex, or Antigravity (agy) quota, remaining usage and reset times, or watch the five-hour and weekly limits to pause work at a threshold. Use when the user asks about quota, how much usage is left, when it resets, or whether a long run should stop near a rate limit.
---

# Usage limits

Use the provider doing the work, or the one the user names. Run `agent-usage quota claude`, `agent-usage quota codex`, or `agent-usage quota antigravity` (for Antigravity / `agy`). In an OpenCode session, ask which of those quotas the user means if it isn't clear; AgentUsage does not track an OpenCode quota. These commands read the collector's published snapshot. They do not refresh it or start a model turn. If you're using a nondefault agent profile, confirm the collector is tracking that profile: the published snapshot is shared and the last collector run wins.

Report the percentage used, or subtract it from 100 for percentage remaining (use 0% remaining if usage exceeds 100%). Include the reset times in the user's preferred time zone if known; the command prints UTC. An unavailable window or unknown reset time stays unknown. If the command reports `STALE` or `UNREADABLE` (for example, on pay-as-you-go plans with no quota windows), tell the user the reason instead of presenting cached numbers as current.

## Watch a long run

1. Read quota before starting a long run or starting a watcher. Agree on which thresholds to enforce, as **percent used**. If a requested window isn't available, tell the user and agree on what can be enforced. If a reading already meets the threshold, don't start the work.
2. Start one background watcher per run, for example `agent-usage quota claude watch 80 65`, `agent-usage quota codex watch - 65`, or `agent-usage quota antigravity watch 80 65`. The numbers are the five-hour and primary weekly limits (all-model for Claude and Codex, primary Gemini group for Antigravity), in that order. `-` skips that limit.
3. Monitor its output using the session's background task controls. It checks once a minute and prints changes. The watcher only reports quota; the session must act on its output. Stop the watcher when the work finishes.

| Final line | Exit | Action |
| --- | --- | --- |
| `THRESHOLD: …` | 0 | Stop the work using the session's task controls. If work is actively editing and the provider limit isn't hard yet, stop at a safe checkpoint if one is immediately available. Preserve partial edits and the run's journal. |
| `STALE: …` | 3 | Tell the user the limit can no longer be enforced. Check the collector and verify fresh readings before restarting the watcher. |
| `UNREADABLE: …` | 4 | Tell the user the limit can no longer be enforced. The snapshot or a requested window was unavailable for five consecutive checks. |

When pausing, report which threshold was reached, what finished, what was interrupted, and when the available windows reset. Use the run's own resume controls and wait for the user to resume unless they requested automatic resumption.
