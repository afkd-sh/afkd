# ADR-0055 — A `webhook` doorbell trigger (the first inbound trigger)

Status: accepted; **implemented**; amended 2026-09-08, 2026-09-30 and 2026-11-02. Additive — a new core trigger kind and its own
`afkd-engine` port + `afkd-system` adapter; no existing config breaks and every other
trigger is untouched.

**Implements what [ADR-0031](0031-gitea-issue-trigger-and-pr-creation.md),
[ADR-0041](0041-gitlab-and-github-triggers.md), and [ADR-0045](0045-jira-integration.md)
deferred** — each of those rejected provider webhooks in favour of polling and listed
"webhooks as a low-latency layer … needs the inbound-listener seam afkd does not have"
under *Deferred*. This ADR builds that seam, but as a **first-class trigger** in its own
right (fire a service on an inbound request), not as a per-provider optimization. It
reuses the [ADR-0016](0016-watch-daily-hourly-triggers.md) §6/§7 port doctrine verbatim:
an effectful source behind a port defined in `afkd-engine`, satisfied in `afkd-system`,
faked in tests.

## Context

afkd has been **poll-only by design** since [ADR-0006](0006-provider-architecture.md) /
[ADR-0016](0016-watch-daily-hourly-triggers.md): every trigger is host-driven, works
behind NAT with no inbound port, and the ADRs repeatedly cite "no inbound-listener seam"
as an intentional property. The whole engine is **synchronous, `std::thread`-per-service**
— there is no async runtime, and outbound HTTP is the blocking `ureq`. Any inbound support
must fit that model, not import `tokio`.

The user need is a trigger that fires a service on demand from outside, just like the
interval trigger but on a request, with a hard constraint: **nothing from outside is
trusted without serious token auth.**

## Decision

A new core trigger kind, `webhook`:

- **Doorbell only.** A valid request fires the service's `on_trigger` body exactly as
  `interval` fires on a timer; the request **body is ignored entirely**. No external data
  ever reaches the agent — the smallest possible trust surface.
- **Authentication = capability URL; the `id` *is* the secret.** Config is just
  `trigger webhook { id "<long-unguessable-secret>" }`. A request to `/hook/<id>` whose
  `<id>` **constant-time** matches the configured id fires the trigger; any non-match is a
  uniform `404` with no side effect. afkd generates nothing and stores no separate token —
  possession of the unguessable path is the authorization. A `< 32`-char id earns a
  non-fatal `validate` warning (a weak id is an unauthenticated trigger).
- **Default loopback + reverse proxy.** `listen` binds an opaque `host:port` **as-is**
  (`127.0.0.1:8787` is the default when it is omitted), so a non-loopback `listen` such
  as `0.0.0.0:8787` binds publicly — the reverse proxy is the **recommended** deployment,
  not an enforced restriction. afkd speaks plain HTTP; TLS and public exposure are the
  operator's nginx/caddy, so the secret path never crosses the wire in cleartext.
- **`tiny_http`**, a small synchronous (no-async) server, is the **only** new dependency,
  in `afkd-system` alone. The engine stays fully synchronous `std::thread`. *(Superseded by
  the [2026-09-08 amendment](#amendment-2026-09-08--the-adapter-drops-tiny_http): the
  adapter now hand-rolls its accept loop and afkd has no HTTP-server dependency at all.)*

## Grammar

```conf
trigger webhook {
  id     "b7c1…64-random-hex-chars…9f2a"   # required, non-empty; the secret
  listen "127.0.0.1:8787"                   # optional; default 127.0.0.1:8787
}
```

`WEBHOOK_KEYS = ["id", "listen"]`. `id` is a required scalar; an empty id is a **fault**
(an open door any request fires); a short non-empty id is **not** a fault — it works, and
earns `ConfigWarning::WeakWebhookId` (the existing trigger-warning channel, built by the
app factory where the service name is known, `file` stamped at `collect_wiring_errors`,
exactly as the `monthly` overshoot is). `listen` is an opaque `host:port` (config names no
socket library; the default and the parse live in the app/adapter layer — a malformed
address is an `InvalidSetting` caught at `validate` too).

## Architecture / separation of concerns

The [ADR-0016](0016-watch-daily-hourly-triggers.md) §6/§7 placement, applied unchanged —
the webhook trigger is `watch` with an HTTP source instead of a filesystem one, **minus
the debounce**:

- **`afkd-engine`** — `WebhookSource` port + `DeliveryOutcome { Fired, Interrupted, Failed }`
  (`webhooksource.rs`, mirroring `FsWatch`/`WatchOutcome`); `WebhookTrigger` (`webhook.rs`)
  whose `drive` blocks on `source.next_delivery(&stop)` and runs once per `Fired`, reusing
  the `FireGate`/`FireSlot` for the operator `[t]` force-fire and the §4 single-slot
  no-overlap rule. No `Clock`, no quiet-window timer — a doorbell has no debounce. A
  `FakeWebhookSource` + `DeliveryScript` in `testutil` fakes it with no server.
- **`afkd-system`** — the real adapter (`webhook.rs`, over its own accept loop).
- **`afkd-config`** — `WEBHOOK_KEYS`, `WebhookConfig`, `webhook_config()`, the weak-id
  threshold (`MIN_STRONG_ID_LEN = 32`) and the `WeakWebhookId` warning variant.
- **`afkd-app`** — `WEBHOOK_KIND`, `webhook_trigger_factory`, and the shared-server wiring.

### The one deviation from `watch`: a single shared server

`watch` gives each trigger its own independent source. A webhook needs a **single bound TCP
port** that many triggers register their secret id against — a supervisor thread per trigger
cannot each bind the same port. So a `WebhookRegistry` owns the one socket and its accept
thread; each trigger gets a channel-backed `WebhookRegistration` handle keyed by its id. The
accept loop authenticates each request (constant-time id match against the shared routing
table) and rings the matching id's doorbell channel; the trigger's `next_delivery` receives
on that channel (drain-coalescing a burst to one `Fired`).

The registry is **keyed by bind address in a process-wide map** (`afkd-app`
`webhook_registries()`), not threaded through `build_first`/`build_reload`. This makes cold
reload correct for free: the same `listen` address resolves to the same **retained,
already-bound** server, so a reload just drops removed triggers' registrations (RAII
unregister) and registers new ids — the socket is never rebound. Services on different
addresses simply get their own server.

### Lifecycle & hermeticity

- **Lazy bind.** The socket is bound on the **first** `next_delivery` — the arm point,
  reached only under the supervisor's drive loop, never by hermetic `validate`/`doctor`
  (which build with `ServiceCtx.webhook_bind = false` and use a `DetachedWebhookSource` that
  never touches a socket). Mirrors `LazyFsWatch`.
- **Bind failure** (port in use) — and an endpoint that dies later — ends the delivery
  with `DeliveryOutcome::Failed`, which the trigger returns as `DriveOutcome::Faulted`:
  the supervisor parks those services **`crashed`** with the reason and a restart retries,
  byte-for-byte the file watcher's arm-failure park. The supervisor is not crashed, and no
  service reads `armed` behind a doorbell nobody can ring. *(This replaces the original
  sink-routed silent drain; see the [2026-09-08
  amendment](#amendment-2026-09-08--the-adapter-drops-tiny_http).)*
- **Shutdown.** Each trigger's `drive` returns when its stop flips (the `STOP_POLL` recv
  loop wakes). The shared accept thread is a background thread reclaimed at process exit;
  `WebhookRegistry::shutdown()` exists to stop it explicitly (and is exercised in tests),
  but reload deliberately keeps the socket up, so no teardown is wired into the reload path.

## Security

- **Constant-time id compare** (`ct_eq`): fast length-mismatch reject (length is not
  secret), then XOR-accumulate every byte and test once — never a `HashMap`/`==`
  short-circuit that would leak a byte-by-byte timing oracle.
- **Capability-URL caveat.** The id rides in the request path, so it can leak via the
  reverse proxy's access log. The docs advise disabling access logging for the hook
  location; afkd itself logs no id.
- **Body/method.** `POST` and `GET` are accepted on `/hook/<id>`; the body is never read
  into a decision; an over-cap `Content-Length` (> 64 KiB) is `413` before the id is
  matched, so the cap is not an id oracle and a large upload never gets a handler.
- **Bounded connections.** Every connection is served under one whole-connection read
  deadline, so a half-sent or dribbling request is evicted rather than pinning a thread and
  two fds (the 2026-09-08 amendment).
- **Uniform 404** for every non-match (absent/unknown id, wrong method, malformed path),
  so the endpoint is not an id-existence oracle. Low value at ≥32-char ids, but nearly free.
- **Flood absorption.** A valid delivery coalesces to at most one queued follow-up run
  (`FireSlot`) — the synchronous drive loop serializes fires, so an authenticated flood
  cannot spawn unbounded concurrent runs. Unauthenticated floods hit the cheap
  constant-time reject + 404. Rate limiting proper is the reverse proxy's job.

## Alternatives considered

- **A listener per trigger** — rejected: N triggers cannot each bind one port; the shared
  server is the only workable shape.
- **Passing the request body to the agent as (untrusted) input** — rejected: the doorbell
  keeps the trust surface at zero: nothing external is trusted, and the trigger is just like
  interval, which passes no external data either.
- **A generated bearer token / HMAC signature** — rejected: the `id` as a
  user-chosen capability-URL secret is simpler and afkd generates nothing. HMAC would matter
  for a *known signer* (GitHub/Gitea signing bodies); a generic "fire my trigger" webhook is
  better served by a long random path secret.
- **In-process TLS** — rejected: a large new dependency and cert-management surface in a
  ureq-only codebase; the operator's reverse proxy already terminates TLS.
- **async/tokio** — rejected: the entire engine is synchronous `std::thread`; a blocking
  accept loop fits that model with no runtime.

## Amendment (2026-09-08) — the adapter drops `tiny_http`

`afkd-system`'s adapter no longer uses `tiny_http`; it owns its accept loop. afkd now has
**no HTTP-server dependency**. Driven by the first project security audit
([`docs/security-review.md`](../security-review.md), *Webhook endpoint*), which found two
failures the vendored server could not be asked to fix:

- **No read-timeout knob.** `ServerConfig` carries exactly `addr` and `ssl`. The endpoint
  bounded only the body *size*, so a half-sent request pinned a reader thread and two fds
  indefinitely: 600 of them took a daemon from 17 threads / 9 fds to **613 / 1209**, with
  no eviction at 5s, 15s, 30s or 60s.
- **The fd ceiling was a panic, not an error.** `Server::from_listener` spawns its *own*
  accept thread, and `RefinedTcpStream::new` sits on its `Ok` arm cloning the socket through
  `try_clone().unwrap()`. Under `ulimit -n 64`, 30 half-sent requests were enough to unwind
  that thread — so no error ever reached afkd's queue, `recv_timeout` kept returning
  `Ok(None)` forever behind a dead server, and the endpoint never answered again. A liveness
  signal that waits for the accept loop to *exit* could never have fired.

Both are structural: 0.12.0 (October 2022) is the newest published release, nothing is
yanked, and nothing newer exists.

**Rejected alternatives.** *Fork or vendor a patched `tiny_http`* — a permanent maintenance
burden and a supply-chain surface for HTTP parsing afkd does not use (it needs a method, a
path, one header and a status line). *Set `SO_RCVTIMEO` on the listener and lean on Linux
inheriting it into accepted sockets* — cheapest, but it fixes only the pinning half, leaves
the panic, and rests on a platform detail rather than a contract.

**What replaced it** is the control plane's own shape (`afkd_app::host`): a non-blocking
`TcpListener`, a detached handler thread per accepted connection, the same `AcceptStream`-
shaped seam for tests, and the same errno classifier — only `EBADF`/`EINVAL`/`ENOTSOCK`/
`EOPNOTSUPP`/`EFAULT` end a loop, while `EMFILE` backs off one `STOP_POLL` and keeps
accepting. The classifier is a deliberate twin rather than a shared helper: `afkd-app`
depends on `afkd-system`, so the dependency cannot run the other way.

Four consequences, decided here:

1. **One request per connection**, answered with `Connection: close`. Keep-alive is not
   part of the doorbell's contract, and a single-request connection is what makes the read
   budget a bound on the connection's whole life.
2. **One read deadline per connection** (`REQUEST_READ_TIMEOUT`, 2s — the control plane's
   `HANDSHAKE_READ_TIMEOUT`), re-armed with the *remaining* budget before every read. This
   is strictly stronger than a per-read timeout: a peer dribbling one byte at a time is
   evicted at the deadline, not at the deadline times the byte count.
3. **A lingering close.** After the status line is written and flushed, the write half is
   shut down and any bytes still arriving are read into a scratch buffer and discarded until
   EOF, `MAX_BODY`, or the deadline. Closing a socket with unread data in its receive queue
   makes Linux send an RST, which would destroy the `200` a forge posting a JSON body just
   earned. "The body is never read" holds in the sense that binds it: no byte of a body is
   parsed, matched, logged, or allowed to influence the status code — the discard happens
   strictly *after* the response, and after the write half is closed, so it cannot.
4. **No transient-error logging in the adapter.** The control plane writes `deferred` /
   `recovered` lines into `daemon.log` when an accept error run starts and clears;
   `afkd-system` has no daemon-log seam (`DaemonLog` lives in `afkd-app`, which depends on
   system, not the reverse), so the webhook survives fd pressure **silently**. Only the
   endpoint's *death* is reported, through the fault park. A known limitation, not an
   oversight: the honest fix is a log seam the engine could offer downwards, which is a
   subsystem this change did not invent.

**A death is visible without a clean exit.** The loop records why it stopped — after
dropping its listener, so a rebind can never race a still-open listening fd — and the
liveness check *also* reports an accept thread that vanished without speaking (the panic
above). A registration polling its doorbell notices either within one `STOP_POLL` and
returns `DeliveryOutcome::Failed`, which faults the service. The next arm discards the dead
server and rebinds, so an operator restart brings the doorbell back.

## Amendment (2026-09-30) — the doorbell carries its request

Config language v2 passes a webhook's `on_run` the request that rang it (lang-design §12.6,
§13.6): `on_run(run, request)`, `request` an `afkd.Webhook_Request` with `method`, `path`,
`body` and `headers`. That reverses the *payload-to-agent* rejection above for v2 only, and
by the config author's choice: the request reaches a run only through a slot that names the
parameter, and a v1 service's `on_trigger` reads none of it. The body is untrusted text, and
the docs say so. What the adapter does to keep the trust surface as small as it was:

- **The secret never leaves the adapter.** The path a run sees is `/hook/***`, plus the
  query string when one was sent; "the engine never sees the id" still holds.
- **The body is bounded and read before the id is matched.** The 64 KiB cap is still
  checked first, from `Content-Length`, and still answers `413` for a right and a wrong id
  alike. The declared body is then read under the same whole-connection deadline as the
  head, **after** the `/hook/` prefix is stripped and **before** the id is matched, for
  every request that got that far — so whether the server waits on a body says nothing
  about the id. A peer that stops mid-body is evicted without an answer, as a half-sent head
  is. A chunked body declares no length and arrives empty: it is not decoded. The
  lingering close now discards only what arrives past the declared body.
- **What an id retains is bounded at dispatch.** Each id's route holds one latest request
  and a one-deep ring (`Doorbell`): an authenticated request overwrites the request and
  rings, and a ring already pending is the ring for it. However many requests arrive while
  a run is in flight — a busy repo, a retry storm, a leaked secret — the id holds one
  request (≤ 64 KiB of body plus a ≤ 16 KiB head) and runs once more, with the latest. An
  unbounded channel of requests coalesced by the consumer was rejected: it holds every
  request of a burst until the run ends.
- **Headers** reach the run by lower-cased name, values trimmed, repeats joined with `", "`.

## Amendment (2026-11-02) — a short secret is the checker's warning

The checker warns about a webhook `secret` shorter than 32 characters once, at the secret's
span (lang-design §11.7, `webhook secret is shorter than 32 characters`), on every load and
validate path: `afkd validate`, a remote `@host validate`, `doctor`, `--install`, the run
path and a reload. The factory's `ConfigWarning::WeakWebhookId` said the same thing a second
time, as an aligned row on the `validate` card, the remote card, `doctor` and `--install`,
and as a second record under `--log-format json`. So the variant is removed, with
`WebhookConfig`'s `is_weak_id` and `id_line`, which only it read. The *Grammar* and
*Architecture* bullets above that name it describe the design as first built.

## Amendment (2026-11-03) — an empty secret is the checker's error

An empty `secret` is the checker's error at the secret's span, worded as the trigger's own
fault, `` Invalid webhook setting `secret`: setting `secret` must not be empty (…) ``, with a
hint to set a random secret of at least 32 characters; the short-secret warning does not join
it. The in-process check (`fence::check`, the conformance runner, afkd.sh's checker) runs the
checker but builds no triggers, so it used to pass a config `afkd validate` refused. Every load
and validate path stops at a checker error before the factory, so the error is reported once.
`webhook_config` keeps its own fault, built by the same function, for a settings tree the
checker did not see.

## Deferred / open questions

- ~~**Bind-failure placement**~~ — **resolved 2026-09-08.** The lazy route stands (parity
  with `watch`, and hermetic `validate` stays socket-free), but the failure is no longer a
  silent sink-routed drain: it is a fault park, so the services behind an unbindable
  address are `crashed` with the reason instead of armed and mute. An eager
  `build_first` probe remains a possible refinement and is no longer load-bearing.
- **Duplicate ids on one address** — two triggers registering the same id on the same
  address now **share** that id's doorbell queue, so each delivery goes to whichever of them
  is polling for it and the two split the stream non-deterministically. (It used to mean the
  last registration wins, with the first silently disconnected; that had to go, because a
  cold reload legitimately registers a live id a second time: the registry refcounts each id
  instead of replacing it, so a reload's rebuild no longer evicts the running trigger's
  doorbell or takes the route out of the table.) A validate-time uniqueness check across
  webhook services could reject the duplicate outright; still deferred.
- ~~**Slow-body hardening**~~ — **resolved 2026-09-08.** Per-request worker threads under
  a whole-connection read deadline is what ships (see the amendment), so no connection
  holds its thread past the 2s deadline.
- **`GET` support** — accepted alongside `POST` for convenience; could be narrowed to
  `POST` only if a bare `GET` proves too easy to fire by accident (browsers, prefetchers).
