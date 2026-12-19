# afkd

afkd is a daemon that supervises AI agents — systemd for AI agents.

It is programmed in the afk language, a hybrid scripting language: one language for
scripts you run now, services the daemon runs on a schedule, agents you call with a
prompt, and the shell lines between them. You describe a job once — when it runs,
what it does, and which agent does it — and afkd carries it out while you are away from
keyboard: on a clock, on a file change, on an inbound webhook, or on a card landing
in a tracker's list. Every command it runs on your behalf goes through one
confinement seam, and every run leaves a log and a replayable trace behind. It is
for anyone who wants an agent to do recurring work unattended, without handing it
the whole machine.

Before you read further: afkd is Linux-only (its confinement backend is Bubblewrap),
it is built from source rather than installed from a package, it is pre-1.0
(`0.2.x`) and still moving, and two agent workers are wired today — Claude Code and
Codex.

## Install

You need Linux, a Rust toolchain (`cargo`), and `git`. Everything else is
per-feature rather than up front: the `claude` CLI only when a service actually
calls a Claude agent, Bubblewrap (`bwrap`) only when code runs under a
declared `jail`. `afk doctor` reports which of them *your* config wants.

```sh
git clone https://github.com/afkd-sh/afkd afkd
cd afkd
# Install the `afk` and `afkd` commands.
cargo install --path crates/cli
# Seed ~/.config/afkd/daemon.afk, then supervise its services.
afkd
```

That last line is the whole first run: with no config in place afkd writes one and
starts supervising it. Config lives under `~/.config/afkd/`, state and the run
corpus under `~/.local/state/afkd/`.

## A first config

Write this to `~/.config/afkd/daemon.afk`. Every morning at 06:00 the `daily`
service asks a Claude agent to review the last day of commits in a repository, and
the run fails if the agent does:

```conf
import "ai:claude"
import "svc:daily"

reviewer :: agent(claude) { permission_mode Auto }

morning_review :: service(daily) {
  work_dir "/path/to/repo"
  at       "06:00"

  // Run every slot on the host, with no jail.
  jail unconfined

  on_run proc(_run) {
    match ask reviewer("Review yesterday's commits and list anything risky.") {
      Ok(_) => {}
      Err(e) => fail(e.message)
    }
  }
}
```

Check it, see what it needs, then run it:

```sh
afk validate
afk doctor
afkd
```

[`examples/gallery/`](examples/gallery/) holds **26 focused, single-feature
configs** (`02`–`30`), one lesson per trigger and construct, each a directory
whose `daemon.afk` is a whole config you can run as it stands.

## Documentation

The manual is published at https://afkd.sh and lives in [`docs/`](docs/README.md).

- [`docs/concepts.md`](docs/concepts.md) — service, trigger, run, agent and jail: what the pieces are.
- [`docs/language/guide.md`](docs/language/guide.md) — the afk language taught task by task.
- [`docs/language/reference.md`](docs/language/reference.md) — the language specified construct by construct.
- [`docs/configuration.md`](docs/configuration.md) — afkd's own features: every key, kind and trigger.
- [`docs/cli.md`](docs/cli.md) — the commands, their options and the exit codes.
- [`llms.txt`](llms.txt) — the feature manual as one file an LLM can author configs from.

## Contributing

The workspace, the confinement seam, the gate and the house rules are in
[CONTRIBUTING.md](CONTRIBUTING.md).

## License

afkd is licensed under either of

- the Apache License, Version 2.0 ([LICENSE-APACHE](LICENSE-APACHE)), or
- the MIT License ([LICENSE-MIT](LICENSE-MIT)),

at your option.

Unless you explicitly state otherwise, any contribution intentionally submitted for
inclusion in afkd by you, as defined in the Apache-2.0 license, shall be dual-licensed as
above, without any additional terms or conditions.
