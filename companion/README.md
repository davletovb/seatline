# Shared Seatline companion

Seatline remains a provider-neutral runtime. The companion exposes the same
provider contract to multiple independently authorized apps. It contains no
Conclave orchestration, product storage, website hosting, or JavaScript runtime.

The per-user broker uses a private Unix socket on Linux/macOS and a Windows
named pipe. The companion opens no listening port; websites reach it only through
outbound, encrypted relay connections. App grants control providers,
tool policy and exact extension/website origins. Sessions, cancellation and
cleanup are scoped to the authenticated app; all apps share bounded scheduling.

Build with `cargo build --release --locked -p seatline-companion`, then run the
resulting executable with `install` once. CI attaches native binaries for review;
signed installers and automatic updates are not included in this change. Users
still install and sign in to their chosen provider CLIs separately.

```sh
seatline-companion install
seatline-companion authorize my_app codex,claude https://app.example.com --relay=https://relay.example.com
```

Then link each browser once (see [linked browsers](#linked-browsers-and-the-web-service)):

```sh
seatline-companion link my_app --open
```

`pair` still works for a one-off connection:

```sh
seatline-companion pair my_app https://relay.example.com https://app.example.com --open
```

`authorize` accepts extension origins (`chrome-extension://<32 letters a-p>/`),
bare `https://` website origins, and the options `--relay=ORIGIN`,
`--cache-title=TITLE` and `--allow-provider-default`. Anything else, including
an `http://` origin or an origin with a path, is an error, so a typo cannot
silently authorize nothing. Reauthorizing replaces the app's whole grant, so
repeat every origin and option you still want; `authorize` names whatever the new
grant no longer allows. `seatline-companion list` shows every app's grant and
linked browsers, without any credential or key.

Apps may not ask for the provider's own tool configuration (`tools:
"provider_default"`) unless `--allow-provider-default` is given; without it the
request fails with `PROVIDER_DEFAULT_TOOLS_DENIED`. Grant it only to apps whose
own prompts you trust, since the provider's usual tools then apply.

`pair` opens the hosted app with a private link and keeps an outbound encrypted
connection active. It never opens a local HTTP port. Keep that process running
while using the website. Pairing authorization is scoped to the exact approved
website and relay origins. Treat pairing links as secrets; do not share them.
`--open` hands the link to your browser through a private one-shot page that is
removed after a minute, so the link never appears in a process list.

The helper reconnects with growing delays (1 s up to 60 s) and stops when the
pairing cannot work any more: the relay refuses it (HTTP 401/403/404/410 or a
1008 close, as for an expired pairing), or the app is revoked or reauthorized.
A stored link outlives 401, 403 and 404, which a proxy or a relay being replaced
can also answer: it is tried again every minute and ends only after a day of
them. A relay that knows a pairing is gone should answer 410 or close with 1008.
A message from the website may be as long as any request to the broker (1 MiB
before encryption, so about 1.4 MB on the wire, if the relay takes that much);
a longer one ends the connection with close code 1009.
It sends `{"type":"ping"}` every 25 s once authenticated and treats 75 s
without any frame as a dead link, so a relay must answer `ping` with
`{"type":"pong"}`. A relay otherwise only has to forward `data` envelopes
between the two roles; it never needs to understand them.

### Linked browsers and the web service

`seatline-companion link APP [SITE_ORIGIN] [--relay=RELAY_ORIGIN] [--open]`
makes a pairing for one browser on one of the app's authorized websites (the
grant's only website and relay unless named) and prints its link. Open it in
that browser, or paste it into the website; `--open` opens it in the default
browser through the same private one-shot page `pair --open` uses. The link is
stored in `web/APP.json` in the data directory (owner-only). Each browser gets a
link of its own (the relay lets one browser at a time use a pairing); linking a
ninth browser to a website ends its oldest link.

`seatline-companion web` keeps the helper side of every stored link connected to
the relay, as `pair` keeps its one, so a linked browser finds Seatline whenever it
opens the website, with nothing to click. It probes every 15 s and backs off for
at most 15 s, so a website finds Seatline again soon after sleep or a network
change. It opens no port: its only connections are outbound, to the relay and to
the local broker, which it uses only while a browser is connected. It notices
links made, ended or revoked within two seconds.

A link ends when the relay refuses it (expired or unknown), when the app is
revoked or reauthorized, or with `seatline-companion unlink APP`, which ends all
of the app's links. Because the service keeps connecting, a link does not lapse
while it runs: it is a long-lived session credential for that website's origin.
Treat a printed link as a secret, and remember that script injection on the
website's origin can read the browser's copy.

`install`, and `authorize` for an app with a website, register the service to
start at login: a launch agent (`~/Library/LaunchAgents/com.seatline.web.plist`)
on macOS, a systemd user service (`seatline-web.service`, or an XDG autostart
entry without systemd) on Linux, a `Run` entry on Windows. It runs the installed
copy with the `PATH` of the terminal `install` or `authorize` ran in; `install`
restarts it on the new copy (on macOS and with systemd; elsewhere at the next
login). `revoke` removes the registration once no app has a website left, and
`seatline-companion autostart off` removes it at any time (`autostart on` adds it
back). Nothing is registered for a data directory named with `SEATLINE_DATA_DIR`,
or when `SEATLINE_NO_AUTOSTART=1`.

### Web transport protocol 2

The relay is not trusted: it can delay, drop, reorder, replay or forge frames,
and the transport makes each of those visible. Frames are AES-256-GCM under the
key generated by `pair`, which only ever travels in the pairing link's fragment.

* **Handshake per relay connection.** The browser sends a `hello` with a fresh
  16-byte nonce; the helper answers with its own fresh nonce and an echo of the
  browser's. The two nonces are the *epoch*. A browser starts a new handshake
  whenever the relay reports the helper (re)connected, and the helper resets
  when it receives one, cancelling anything the previous epoch had running.
* **Strict order.** Data frame sequence numbers start at 1 in each epoch and
  must increase by exactly one. A gap (a lost frame), a repeat (a replay) or
  data before a handshake ends the connection; the browser then handshakes again
  and both counters restart, so a dropped frame costs a reconnect, never a stuck
  pairing.
* **Replay across connections is impossible** because every additional
  authenticated data string contains both nonces, and each side's nonce is fresh
  for its epoch.
* **Lengths are blurred, not hidden.** The helper pads each plaintext with
  spaces to a multiple of 256 bytes, so that the relay can't read the length of
  each piece of streamed text. JSON allows the spaces, so a browser needs no
  change to read them, and may pad what it sends in the same way. The relay
  still sees when frames pass and roughly how much is said.

Envelopes are `{"type":"data","seq","iv","body"}` throughout (a hello has `seq`
0), so existing relays need no change. The AAD is
`seatline:2:hello:{direction}` for a hello and
`seatline:2:{direction}:{helper nonce}:{browser nonce}:{seq}` for data, with
nonces in lowercase hex and `direction` `browser` or `helper`. The format is
specified in `companion/src/secure.rs`, and
`companion/tests/vectors/web-protocol-v2.json` gives exact bytes, produced by an
independent AES-GCM implementation, for other implementations to check. A
protocol 1 peer is refused: it never handshakes, so its data frames are rejected.

Extensions use the same installation:

```sh
seatline-companion authorize my_extension codex chrome-extension://abcdefghijklmnopabcdefghijklmnop/
```

Chrome uses `com.seatline.host`; the registry selects the app by its exact
extension origin. Product-specific adapters remain in their own repositories.
`register-native` is an optional compatibility adapter for a product's existing
native protocol. Apps using the neutral protocol need no native adapter.
`revoke APP` removes authorization, closes active requests, frees the app's
stored sessions, and deletes its linked browsers' credentials and keys. Reauthorizing an app rotates its credentials and resets any
compatibility adapter registration; a running `pair` for it stops and asks you
to pair again.

IPC protocol 1 (local socket or pipe) uses four-byte little-endian length-prefixed UTF-8 JSON, max 1 MiB.
Authenticate with `{version:1,app,token}`; receive `{type:"ready",version:1}`.
Requests carry `id`, `provider`, `method`, `params`; responses carry `id`, `event`.
`forget` completes only once nothing of the sessions is left. If what a provider
saved can't be read, or doesn't say whose it is, it fails with the retryable
`CLEANUP_FAILED` and the sessions keep their handles, so the same request can be
made again.

Methods: `status`, `send` (neutral Turn), `forget` (`sessions`), `cleanup`
(`group`), `cancel` (`target`, confined to the same connection). Random broker
session tokens replace raw provider handles and cannot cross app/provider scope.

The limits are 8 running operations, 2 per app and 2 per provider (an owner can raise
these two, up to 8, in `scheduling.json`; see `docs/shared-hub-and-scheduling.md`), 64 queued
requests (8 per app), 32 connections (24 per app), 2,000 stored sessions per app (10,000 in
all), and 15 minutes per turn. Output is bounded; slow/disconnected clients are
cancelled. The broker never waits for a client: output its connection cannot
take yet waits in the broker, in order, with adjacent text of one request
joined, so a turn that prints many deltas at once (or two that stream
together) costs a slower client such as the web helper or the native-messaging
bridge fewer frames, not its connection. The bridge itself likewise waits for an
extension that reads its output slowly. A client is closed as not reading once 4 MiB of its output waits,
or once it takes no frame for two minutes: longer than the web helper waits for
its relay (at most 75 s), so a stalled network ends the helper's relay
connection there, and its broker connection only with it.
A client that connects when all 32 slots are taken receives
`{"type":"busy"}` and the Rust client reports it as a retryable `QUEUE_FULL`. Revoking a
grant cancels its connected requests within one second.

Provider adapters still launch one process per turn. This change centralizes
installation and execution; it does not change warming or provider sign-in. A
Claude turn that succeeded and keeps no session ends when Claude prints its
final result, and the process finishes leaving on its own in the background
(at most 8 at a time across applications), so an application does not wait through the half second
Claude spends on its way out. A broker that is asked to stop waits for those
processes like any other work, and stops and reaps any that has not left by the
time it goes, so none outlives it.

## Reasoning effort and ephemeral completion

The optional generic `turn.reasoning_effort` field accepts `none`, `low`,
`medium`, `high`, `xhigh` or `max`. Omit it (or use null) for the provider's
configured default. `status.capabilities.reasoning_effort` reports whether
the adapter can honor an explicit choice; older status records deserialize
as unknown. Codex supports the override and passes it directly in argv as
`-c 'model_reasoning_effort="low"'` for that invocation only. The model may
reject a budget it does not support. This capability describes the adapter's
override support, not every budget's compatibility with every model or CLI
version.

Claude supports `low`, `medium`, `high`, `xhigh` and `max`, passed as one
argument, `--effort=<level>`, for that invocation only. Claude has no `none`,
and a level its CLI does not know is not an error there but a warning, after
which it answers with its own default, which would silently replace the choice.
So `none` is refused with `REASONING_EFFORT_UNSUPPORTED` before anything
launches, readiness probes on checked-send paths included, although the
capability is `Supported`: the capability is one flag for the adapter, not a
list of levels, so an application offers `none` for Codex only. A Claude CLI
from before `--effort` exits with `error: unknown option` before it starts; that
is reported as the same non-retryable `REASONING_EFFORT_UNSUPPORTED` (one
process was started and nothing ran) rather than as a vague process failure.
Whether the installed CLI and the chosen model use a level is theirs to say,
and for Claude nothing reports it. Claude Code 2.1.296 exited 0 without a
warning for `low`, `xhigh` and `max` on its default model, for `xhigh` on Haiku
and for `max` on Sonnet, and the `init` and `result` messages of its stream
name no effective level, only a `per_turn_effort_active` flag. So an effort
sent to Claude is a request and not a promise: a level the model does not use
may run as a lower one, an account's setting may cap it, and Seatline cannot
see which happened or check the level against the model. An application should
word the setting as a preference; one that has to know what ran cannot learn it
from Claude's CLI today.

Gemini (`agy`) supports `low`, `medium`, `high`, `xhigh` and `max`, passed via
`--effort <level>`. Like Claude, Antigravity has no `none`, so `none` is refused
with `REASONING_EFFORT_UNSUPPORTED` before launching anything, including
readiness probes on checked-send paths. Antigravity's `agy models` catalog also
lists effort-qualified slugs such as `gemini-3.8-flash-medium`: when a turn
specifies both an effort-qualified slug and a conflicting `reasoning_effort`,
Seatline refuses it with `REASONING_EFFORT_UNSUPPORTED` before launching
anything (when they agree, the redundant `--effort` flag is omitted). Older
`agy` CLIs that reject `--effort` and models that reject a specific effort
level are normalized to `REASONING_EFFORT_UNSUPPORTED`.

Grok supports `none`, `low`, `medium`, `high`, `xhigh` and `max`, passed via
`--reasoning-effort <level>`. Both older `grok` CLIs that reject
`--reasoning-effort` and newer CLIs or models that reject an effort level via
stderr or a terminal JSON error result are normalized to
`REASONING_EFFORT_UNSUPPORTED`.
Applications own whether this comes from a saved setting and which default
they choose; Seatline does not impose a writing-specific budget.

JSON requests that omit the field keep their existing behavior. Rust callers
updating this pre-release dependency must add `reasoning_effort: None` to full
`Turn` literals and state the new field in full `Capabilities` literals.
Older companions deny unknown turn fields, so applications must check the
capability and send an explicit budget only when it is `Supported` (`true` on
the wire); omit it for `Unknown` or `Unsupported`. See the official [Codex config
reference](https://learn.chatgpt.com/docs/config-file/config-reference).

The optional generic `turn.service_tier` accepts `standard`, `fast`, or
`ultrafast`. Omission/null retains the provider's configured tier. An explicit
Standard request overrides a globally configured Fast or Ultrafast preference.
Codex receives `-c 'service_tier="default"' -c 'features.fast_mode=false' -c 'features.ultrafast_mode=false'`
for Standard, `-c 'service_tier="fast"' -c 'features.fast_mode=true' -c 'features.ultrafast_mode=false'`
for Fast, or `-c 'service_tier="ultrafast"' -c 'features.fast_mode=false' -c 'features.ultrafast_mode=true'`
for Ultrafast. These invocation-only overrides leave model, reasoning effort
and user config unchanged; Codex maps Fast to its priority request tier.

`status.capabilities.service_tier` describes adapter forwarding support, not
availability for every installed CLI, model, plan or workspace. Applications
must require Supported (`true`) before sending an explicit tier; older
status records deserialize as Unknown and older companions reject the new
turn field. Because `PROTOCOL_VERSION` stays `1`, a shared companion built
before `ultrafast` was added already reports `service_tier: true` for Codex
and will reject `"ultrafast"` as an unknown tier value; applications sending
`"ultrafast"` should require a companion built with `ServiceTier::Ultrafast`
support (or handle an invalid-request refusal from an older companion).
Claude/Gemini/Grok refuse any explicit tier with `SERVICE_TIER_UNSUPPORTED`
before executable discovery or readiness probes.
Rust callers updating their pin add `service_tier: None` to full `Turn`
literals and the field to full `Capabilities` literals. There is no automatic
retry using another tier. See the official [Codex speed documentation](https://learn.chatgpt.com/docs/agent-configuration/speed)
for availability and usage multipliers; a requested tier is not confirmation
of the tier served or a measured speedup.

After Codex reports successful completion, ephemeral turns stop and reap the
CLI promptly instead of granting its session-save exit grace. The answer and
usage updates are preserved. Terminal delivery still follows process reaping,
and persistent turns retain their save/exit grace; cancellation, process
ownership and scheduler slot release follow the existing lifecycle. This is
not provider process reuse or token streaming.

## Lifecycle and upgrades

Clients start the broker on demand from the installed binary. When several
clients need one at once, exactly one of them, the holder of the start claim (a
lock on `start.lock` in the data directory, released by the operating system
when its holder exits), starts the companion; the others keep trying to
connect, and one takes over a claim whose holder goes away or never starts a
broker. Clients look for a starting broker every millisecond at first, backing
off to a hundred, within a five-second budget; no single try may outlast the
budget, and one that hangs for a second is given up on so the client can go on
to start the broker itself. It exits after ten
minutes with no connections (`SEATLINE_BROKER_IDLE_SECS` changes this; `0` keeps
it running), but an app that stays connected, or reconnects within ten minutes,
keeps it running indefinitely, so an upgrade must not depend on that.

`install` keeps the new copy and the one registered before it and removes older
ones, then ends the broker that is running, which is an older copy: the next use
starts the one just installed. `seatline-companion stop` does the same on its own.
The broker stops taking connections, leaves as soon as nothing is queued or
running (a process that a finished Claude turn left to exit on its own counts as
running), and otherwise waits up to ten seconds (`SEATLINE_STOP_GRACE_MS` changes
this) before ending what is still running; providers are stopped and reaped, those
processes included, and each app sees a lost connection and reconnects by itself. Run `install` from the
new build (`target/release/seatline-companion install`): it installs the program
that runs it. Only a broker that is running can be asked: it publishes a random
control token in `broker-control` in the data directory, readable by the current
user only, and accepts a stop request carrying that token in place of the app
authentication frame, even when every connection slot is taken. An app's own token
cannot stop it. A broker that has only just started gets a few seconds to publish its
token and listen before `stop` takes its silence for an older version. A broker started by a
Seatline before `stop` existed does not understand the request, and `stop` says so
instead of waiting for it; end that one process by hand once (macOS and Linux:
`pkill -f "seatline-companion serve"`; Windows: end `seatline-companion.exe` in Task
Manager). Native-host processes that Chrome started for extensions are separate
from the broker and keep running until Chrome closes their port.

## How a client knows the broker

On Windows anyone on the computer can create a pipe with a name that is free, so
what answers there may be another user's program. Before a client sends its app's
token it asks for proof: `{"version":1,"identify":NONCE}` with 64 random hexadecimal
digits. The broker answers `{"type":"identity","proof":...}`, the HMAC-SHA-256 (in
hexadecimal) of `seatline broker identity 1:` and the nonce, under a random secret
it makes at every start and keeps in `broker-identity`, readable by the current user
only. The secret itself is never sent. A client that gets no valid proof sends
nothing else. On macOS and Linux the socket is in a directory only this user can
enter, so clients there do not ask, though the broker answers if they do.

On Windows a broker from before this check is refused, so an application that was
updated cannot use it until it has ended: `install` and `stop` end it.

## Codex's usage upload

Codex uploads its own usage analytics after each answer, before it exits, and a
turn that keeps its conversation ends only when Codex has exited. On a network
where that upload fails slowly, this took over four seconds. So the broker runs
Codex with `analytics.enabled=false`. To let Codex report the usage of Seatline's
turns, set `"codex_skip_usage_upload": false` in `scheduling.json` (read when the
broker starts). Codex runs outside Seatline are not affected. A metrics exporter set
up in Codex's own `[otel]` settings is not touched.

## Claude launch isolation

Off by default. With `"claude_isolation": true` in `scheduling.json` (read when
the broker starts), the turns that give Claude no tools start with `claude
--safe-mode`, so the user's hooks, plugins, skills and `CLAUDE.md` are not loaded
at every start; a turn with `tools: provider_default` keeps them. Claude still
reads the settings that carry authentication and network configuration, and a
Claude that does not know the option is started again without it, once. What it
keeps and drops, how that was observed, and how to measure it on your own
machine are in [shared hub and scheduling](../docs/shared-hub-and-scheduling.md#claude-launch-isolation-i-06).

## Phase telemetry

The broker records nothing about requests unless `SEATLINE_TELEMETRY_FILE`
names a file when it starts (a broker that is already running must restart; it
exits when idle). It then appends one JSON line per request with durations
for each phase (queue wait, sign-in probe, provider initialization, first text,
completion, cleanup), the tail from the provider's final result to the
terminal update and the token counts the provider reported (how many of the
input came from its prompt cache, how many of the output were reasoning), and
per connection for the handshake, and no prompt, answer, credential, account
name, path or session handle. The file is created
readable only by its owner (one that already exists is tightened to that),
written off the request path through a bounded queue, and stops growing at
16 MiB. See [phase telemetry](../docs/telemetry.md)
for the exact boundaries, what is missing per provider, and the format.

## What Seatline does and does not guarantee

* **Apps are isolated from each other, not from local malware.** A process that
  runs as the same user can read `apps/*.json` and speak the IPC protocol.
  Grants keep honest apps apart; they do not sandbox malicious local code.
* **Account policy belongs to the app.** Explicit `prepare`/`readiness` and
  `send_ready` use bounded verified readiness; apps choose freshness and which
  billing modes to accept. Legacy `send` keeps each adapter's existing
  `check_sign_in` behavior. An app that must refuse API-key sign-ins, as
  Conclave does, checks the classification and enforces that itself. See the
  [readiness and preparation contract](../docs/readiness-and-preparation.md).
* **A pairing link is a session credential.** Anyone holding the relay id, the
  browser token and the key can take the browser role (displacing the open tab)
  and use the app's grant for as long as the pairing lasts. Keep the link
  private, and remember that script injection on the hosted origin has the same
  reach. The relay cannot read or alter frames, but it can drop connections and,
  unless it limits them, hand out pairings; rate-limiting `/pair` is the relay
  operator's job.
* **Windows named pipe.** The broker sets no explicit access list on its pipe,
  so it has Windows' default one, which lets other users open the pipe for
  reading. They still cannot authenticate: the pipe name is random and kept in a
  private per-user directory, every connection must present the app's token
  within five seconds, and before that the broker sends nothing except the
  `busy` notice when it is full. Restricting the
  pipe to the current user needs that user's SID, which cannot be obtained
  without `unsafe` code, so it is not done yet; treat shared Windows machines
  accordingly.

## Using the client from another program

An app that only talks to the local broker (a native host, for example) can
depend on `seatline-companion` with `default-features = false` and use
`remote::RemoteClient` (below) or `client::RemoteProvider`. That build has no pairing command and links none of
the hosted transport's TLS, WebSocket or crypto dependencies; CI checks the
dependency tree. The `seatline-companion` executable itself needs the default
`web` feature.

### One client for the whole app

`client::RemoteProvider::new` gives every exchange a thread, a runtime and a
connection of its own, authenticated for one request: it is the compatibility
path and is unchanged. An app that makes many requests wants one
`remote::RemoteClient`, which keeps **one runtime and one authenticated
connection** for all of them (`RemoteProvider::with_client` routes a provider's
status, turns and cleanups through it):

```rust
let client = RemoteClient::new("my_app");          // connects on the first request
let mut exchange = client.send("codex", &turn);    // a `Box<dyn Exchange>`, as ever
```

- Requests get IDs no other request on the client has used, are sent in the
  order they are made, and their events are routed to their own exchange.
  `exchange.cancel()` stops that request and no other.
- The client keeps at most 64 requests in flight (`Limits::max_in_flight`); one
  more fails at once with a retryable `QUEUE_FULL`. A request holds its place
  until its terminal event is read or its exchange is dropped, so a finished
  exchange that is kept does not count. A request too big for a
  frame fails alone with `INVALID_REQUEST`.
- Each request queues at most 4 MiB of unread events
  (`Limits::max_unread_bytes`). The connection is shared, so the client never
  waits for one request's consumer; a consumer that falls further behind has
  **its own request** cancelled, receives everything queued so far whole and in
  order, and then one `CONSUMER_TOO_SLOW` failure. Other requests are
  unaffected. (The in-process service applies the same policy to a turn's
  handle.)
- If the connection is lost, every request in flight on it ends as a retryable
  `COMPANION_DISCONNECTED`. **Nothing is replayed**: the broker may already
  have started the generation, so repeating it is the app's decision. The next
  request connects again and reads the grant afresh. A grant that was rotated
  or revoked makes the broker close the connection at its next request, which
  ends what was in flight on it; after a revocation new requests fail with
  `APP_NOT_AUTHORIZED`. Only that app's connection is affected.
- A broker that refuses to run, for example because of a mistake in
  `scheduling.json`, ends requests with `COMPANION_START_FAILED`, which is not
  retryable: the same start would fail again. The reason is in `startup-error`
  in the data directory, and `seatline-companion connect` prints it. (A damaged
  `sessions.json` does not stop the broker. It is kept as
  `sessions.damaged-*.json`, and conversations start afresh.)
- `client.close()` ends everything in flight as stopped. Dropping every handle,
  and every exchange, closes the connection. While a client is open its
  connection keeps the broker running.
