# When afkd fits

afkd is one way to have work done while you are away. This page sets it beside the tools
you may already use, and says when each is the better pick.

The tools are cron and systemd timers, GitHub Actions, n8n and Zapier, and agent frameworks,
with LangGraph as the example. What the page says of each is taken from that tool's own docs,
linked where it is said, as they read in November 2026. afkd is pre-1.0, runs on Linux only
and is built from source ([Getting started](getting-started.md)).

---

## In short

| Tool | Pick it when | Pick afkd when |
|---|---|---|
| cron, systemd timers | One command runs on a schedule, and nothing new should be installed. | The job has several steps, calls a coding agent, or starts on a file change, a webhook or a tracker card. |
| GitHub Actions | The checks belong to a shared repository and run on its pull requests, on new machines GitHub hosts. | The work runs on your own machine, with your checkouts and logins, for longer than a hosted job may, or on events that are not the repository's. |
| n8n, Zapier | You connect SaaS apps through ready-made integrations, on a canvas or in a Zap, with code only where you want it. | A coding agent works in a repository, with shell steps around it, inside a sandbox, from a program you review as text. |
| LangGraph | You are building an agent of your own: its loop, its prompts, its state and its memory. | You want an existing coding agent, Claude Code or Codex, run unattended on a trigger. |

---

## What afkd is

A daemon on your Linux machine runs **services**. Each has one trigger (`interval`, `hourly`,
`daily`, `monthly`, `fswatch`, `webhook`, `manual`, or an issue tracker's, from a plugin) and
code written in the afk language, where shell lines, agent calls and ordinary code sit in one
file ([Concepts](concepts.md), [Triggers](configuration.md#triggers)). The agents are Claude
Code and Codex, and a plugin can add others ([Agents](configuration.md#agents)).
`afkd validate` checks the whole config before anything runs
([CLI](cli.md#afkd-validate-path--check-a-config-offline)). A sandbox, Bubblewrap on Linux,
confines every command in its region to the paths and network hosts it lists, and with no
backend installed the command fails rather than run unconfined
([Sandboxes](configuration.md#sandboxes)). A run leaves a `run.log` and a trace that
`afkd trace` draws as a tree, and `afkd top` shows the services live
([CLI](cli.md#afkd-trace-path--re-render-a-run)).

---

## cron and systemd timers

**What they do well.** A crontab line has five time and date fields and a command, which
runs through `/bin/sh`, and its output is mailed to the owner or to the address `MAILTO` names
([crontab(5)](https://man7.org/linux/man-pages/man5/crontab.5.html)). anacron runs jobs with a
period in days on a machine that is not on all the time
([anacron(8)](https://man7.org/linux/man-pages/man8/anacron.8.html)). A systemd timer starts a
unit on calendar events (`OnCalendar=`), runs one it missed while it was off
(`Persistent=`), spreads similar timers over a window (`RandomizedDelaySec=`), and leaves a
unit that is still running as it is rather than start it again
([systemd.timer(5)](https://www.freedesktop.org/software/systemd/man/latest/systemd.timer.html)).
The unit's own settings can sandbox what it runs
([systemd.exec(5)](https://www.freedesktop.org/software/systemd/man/latest/systemd.exec.html)).

**Where afkd is the better pick.** The job is more than one command. A run's steps can branch
on what a coding agent answered, and read what the agent cost
([Calls, results and spend](configuration.md#calls-results-and-spend)). A run can start on a
file change or a webhook as well as a clock ([Triggers](configuration.md#triggers)), or on a
card in an issue tracker ([Issue trackers](configuration.md#issue-trackers)). Each sandbox
lists the network hosts it reaches, and nothing else is reached
([Sandboxes](configuration.md#sandboxes)). A failed run's tree can be read back days later
([`afkd trace`](cli.md#afkd-trace-path--re-render-a-run)).

**Where they are the better pick.** One command on a schedule is one crontab line or one timer
unit, with no language to learn and no daemon of afkd's to keep running. afkd itself runs
unattended as a systemd service
([Running under a service manager](cli.md#running-under-a-service-manager)). A machine that is
not Linux cannot run afkd at all.

---

## GitHub Actions

**What it does well.** It runs on a repository's events, such as `push`, `pull_request` and
`issues`, and by hand with `workflow_dispatch`
([events](https://docs.github.com/en/actions/reference/workflows-and-actions/events-that-trigger-workflows)).
A GitHub-hosted runner is a new virtual machine, on Ubuntu, Windows or macOS
([GitHub-hosted runners](https://docs.github.com/en/actions/concepts/runners/github-hosted-runners)),
and a self-hosted runner is a machine you run yourself
([self-hosted runners](https://docs.github.com/en/actions/concepts/runners/self-hosted-runners)).
For a repository on GitHub, it is already there.

**Where afkd is the better pick.** The work runs on your own machine, with your own
checkouts, credentials and agent logins. It runs long: a job on a GitHub-hosted runner stops
after 6 hours ([limits](https://docs.github.com/en/actions/reference/limits)). It runs on a
clock: a `schedule` runs at most every 5 minutes, can be delayed when Actions is busy, runs on
the default branch only, and is turned off in a public repository idle for 60 days
([`schedule`](https://docs.github.com/en/actions/reference/workflows-and-actions/events-that-trigger-workflows#schedule)).
Or it starts on something that is not a repository event, such as a file change on the
machine or a local webhook ([Triggers](configuration.md#triggers)).

**Where it is the better pick.** CI for a shared repository: runs on its pull requests, a new
machine for each, on Ubuntu, Windows or macOS, and nothing for you to keep running. afkd runs
on one Linux machine that you keep.

---

## n8n and Zapier

**What they do well.** n8n is fair-code licensed automation that combines AI features with
business process automation ([n8n docs](https://docs.n8n.io/)). You build on a canvas of
nodes, each doing one job and passing its result to the next
([tutorial](https://docs.n8n.io/build-your-first-workflow)).
It runs on n8n Cloud or on your own machines, where the Community edition is free
([choose how to use n8n](https://docs.n8n.io/choose-how-to-use-n8n)). Its Code node runs
JavaScript or Python
([Code node](https://docs.n8n.io/integrations/builtin/core-nodes/n8n-nodes-base.code/)), and
its AI Agent node connects a chat model and tools and lets the agent decide which tools to
call ([AI Agent](https://docs.n8n.io/integrations/builtin/cluster-nodes/root-nodes/n8n-nodes-langchain.agent/)).
Its licence lets you use it to run your own business, but not host it as a service for
clients to build in
([licence FAQ](https://docs.n8n.io/n8n-community-license/community-license/license-faq)).
Zapier connects thousands of apps ([apps](https://zapier.com/apps)). A Zap is a trigger and
the actions it runs, and a trigger is either polled, at an interval that depends on your plan
and the app, or instant
([key concepts](https://help.zapier.com/hc/en-us/articles/8496181725453-Learn-key-concepts-in-Zaps),
[when your Zap runs](https://help.zapier.com/hc/en-us/articles/8495924437005-Control-when-your-Zap-runs)).
Its code steps run Python or JavaScript, sandboxed and limited in time and memory
([code steps](https://help.zapier.com/hc/en-us/articles/8496310939021-Use-JavaScript-code-in-Zap-workflows)).

**Where afkd is the better pick.** The work is a coding agent working in a repository: shell
lines and an agent with its tools in the same program, confined by a sandbox, with afkd on the
machine that holds the code ([Sandboxes](configuration.md#sandboxes)). n8n's Execute Command
node runs on the host that runs n8n, and is disabled by default from n8n 2.0
([Execute Command](https://docs.n8n.io/integrations/builtin/core-nodes/n8n-nodes-base.executecommand/)).
The program is text you review, diff and check with `afkd validate`
([CLI](cli.md#afkd-validate-path--check-a-config-offline)).

**Where they are the better pick.** Connecting SaaS apps, such as a CRM, a spreadsheet and
mail, through ready-made integrations: Zapier's thousands of apps, n8n's nodes. Building on a
canvas rather than in text. And, on n8n Cloud or Zapier, hosting that someone else runs.
afkd's plugins cover issue trackers, a Telegram bot and a browser dashboard, not thousands of
apps ([Plugins](configuration.md#plugins)).

---

## Agent frameworks such as LangGraph

**What they do well.** LangGraph is "a low-level orchestration framework and runtime for
long-running, stateful agents", and "does not prescribe prompts or agent architecture"
([overview](https://docs.langchain.com/oss/python/langgraph/overview)), in Python and
JavaScript ([JavaScript](https://docs.langchain.com/oss/javascript/langgraph/overview)). It
saves a thread's state as checkpoints, so a run can pause for a human and resume after a
failure ([persistence](https://docs.langchain.com/oss/python/langgraph/persistence)).
Deployed on LangSmith Agent Server, an assistant can run on a schedule
([cron jobs](https://docs.langchain.com/langsmith/cron-jobs)).

**Where afkd is the better pick.** You want an existing coding agent, Claude Code or Codex,
run unattended on a trigger, not an agent of your own to build. afkd starts the agent's CLI
with a prompt, can hand it procs as its tools, and gives back its reply, whether it worked,
and for Claude what it cost ([Agents](configuration.md#agents)), all inside the sandbox and
the run log.

**Where it is the better pick.** Building an agent: your own loop, prompts, state and memory,
in your own code. afkd starts agents that already exist, and builds none.

---

## When afkd is the wrong pick

- One command on a timer: one crontab line or one timer unit does it.
- CI on a shared repository: GitHub Actions runs it on its pull requests, on new machines
  GitHub hosts.
- Glue between SaaS apps: n8n and Zapier have the integrations.
- An agent of your own inside a product: LangGraph gives you the parts.
- A machine that is not Linux: afkd does not run there.
