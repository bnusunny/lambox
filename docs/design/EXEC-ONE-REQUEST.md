# One request per command: start and stream an exec on one WebSocket

Status: built, 2026-12-12. `lambox-init` serves it and the Rust, Python and Node.js SDKs use it when the daemon lists `exec-start-stream`. The wire contract is in `PROTOCOL-DRAFT.md` §6, "Start and stream on one socket". Its one open question about the platform, whether WebSocket frames count against the request rate, is answered: they do not (§5).

Related: `PROTOCOL-DRAFT.md` §6 (exec), §5 ("Client retries"); `PLATFORM-FINDINGS.md`, "The endpoint's request rate".

## 1. Problem

A MicroVM's endpoint accepts a limited number of requests per second, and the limit cannot be raised: 40 at 4 vCPU / 8 GB and 160 at 16 vCPU / 32 GB. A 512 MiB VM sustained about 8 to 11 per second with a burst of about 30. Over the limit the platform answers 429.

Each command costs three requests today:

1. `POST /v1/exec`, to start it;
2. `GET /v1/exec/{id}/stream`, the WebSocket for its output;
3. `POST /v1/exec/{id}/ack`, to release its buffers.

So a 512 MiB VM runs about three short commands a second before the platform starts refusing. Ten at once overran it in every 10-way round of the probe. Since PR #18 the SDKs retry the refusals, and ten or twenty at once succeed, but slowly: at 20 at once, full runs took a median of 2 to 7 s, up to 11.5 s, for commands that take 2 s.

The goal is one request per command, with the same guarantees as today: a retry after an uncertain start is the same exec, output survives a dropped connection and a suspend, and buffers are released only once the client has the result.

## 2. Design

A new query flag on the existing stream route lets one WebSocket both start the exec and carry its output:

```
GET /v1/exec/{id}/stream?start=1&stdout=0&stderr=0     (WebSocket upgrade)
```

1. **Upgrade.** With `start=1`, the daemon upgrades even when no exec has this `id` yet. Authentication and the peer check are as for every route. Without `start=1`, the route behaves as today (404 `E_EXEC_NOT_FOUND` for an unknown id).
2. **Start frame.** The client's first frame is a control frame (channel 0x05) carrying the same body as `POST /v1/exec`:
   ```json
   {"op":"start","request":{"id":"01JX...","argv":["/bin/sh","-c","make test"],"stdin":false,"timeout_sec":300}}
   ```
   The daemon applies exactly the `POST /v1/exec` rules: `request.id` must equal the path's `id`; the same `id` with an identical request is the existing exec; the same `id` with a different request is `E_EXEC_CONFLICT`; admission and `E_NOT_READY` as today. If no start frame arrives within 10 s, the daemon closes with 1008.
3. **Stream.** From then on the socket is today's stream: output frames from the offsets in the query, a `gap` event when the ring overwrote them, stdin on 0x04, `stdin_close` and `signal` on 0x05, and the `exit` event at the end.
4. **Ack.** After the `exit` event, the client sends `{"op":"ack"}`. The daemon releases the exec's buffers, as `POST /v1/exec/{id}/ack` would, and closes with 1000. A client that closes without acking leaves the exec in the retention window, as an un-acked exec is today.

**Errors** that `POST /v1/exec` returns as an HTTP status now arrive after the upgrade, as a new event on channel 0x03, followed by close 1000:

```json
{"event":"error","status":429,"error":{"code":"E_EXEC_LIMIT","message":"...","retryable":true}}
```

`status` is the HTTP status the POST would have returned. The SDKs turn the event into the same `ApiError` the POST would have raised, retryable or not, so callers see no difference.

**Reconnect.** A dropped connection, before or after the exit, is handled by opening the same URL again with the offsets consumed so far and sending the same start frame. The `id` rule makes that an attach to the running or finished exec, not a second start. So a client never needs to know whether its first start frame arrived. That is the same property `POST /v1/exec` gives today.

**Discovery.** `GET /v1/health` lists a new feature, `exec-start-stream`. An SDK reads `features` once per daemon handle: it already calls health in `wait_ready`. It uses the new path when the feature is there and the three-request path otherwise. Old daemons keep working with new SDKs, and old SDKs with new daemons. This is an additive change within protocol 1 (§4).

## 3. What it costs and saves

| | Requests per command | Commands per second on a 512 MiB VM (at about 10 requests per second) |
|---|---|---|
| Today | 3 | about 3 |
| One request | 1 | about 10 |

Everything that starts a command gains: the SDKs' `run()`, and in the CLI `lbx exec`, `lbx agent run` and `lbx ssh`'s setup commands, which call `exec_start` and `exec_follow` and would call the new combined start instead. The rate of other requests (file transfers, tunnels, health) is unchanged.

Signals and kills on a running exec can already go over its socket (`{"op":"signal"}`), so a client holding the socket needs no extra request for them. `POST /v1/exec/{id}/kill` stays for clients that do not hold one.

## 4. Alternatives

- **A batch start (`POST /v1/execs` with several requests).** It saves start requests only for callers that start several commands together, and each still needs its own stream and ack. It is two requests per command at best, and a new kind of partial failure.
- **A streaming HTTP response (`POST /v1/exec?stream=1`, output as a chunked body).** One request, and simpler than a WebSocket for clients. But it has no channel for stdin or signals, so commands with input would still need the WebSocket, and two paths for one operation are more to keep right than one.
- **Connection reuse (keep-alive, HTTP/2).** It saves TCP and TLS handshakes, not requests. The platform limits requests, so it does not help.
- **Leaving it to retries.** Since PR #18 the commands succeed, but concurrent commands on a small VM take several times their own length, and every refused request still counts against the limit.

## 5. Risks

- **Does the platform count WebSocket frames as requests? No, measured.** A stream carrying up to 138 output frames a second, or 200 stdin frames a second, for 30 s, left a detector at 3 health requests a second answered 90 of 90 times, as with no stream (`PLATFORM-FINDINGS.md`, "The endpoint's request rate"). The limit counts requests and WebSocket upgrades, so the saving in §3 holds however much a command prints. Byte volume and many streams at once were not tested.
- **Errors move from HTTP statuses to an event.** Every SDK has to map the event to the same error type, or callers see different errors on the two paths. A conformance vector for each error case covers that (`schema/vectors`).
- **A start frame that never comes.** A client that upgrades and then stalls holds a connection, and connections are limited too (at least 150 per VM). The 10 s deadline bounds it.

## 6. Plan

0. **Measure whether frames count. Done:** they do not (§5). No frame batching is needed first.
1. **Protocol. Done.** `start=1`, the `start` and `ack` control ops, the `error` event and the `exec-start-stream` feature are in `PROTOCOL-DRAFT.md` §6. The frames are not schema types, like the stream's other frames (`exit`, `gap`, `signal`); the start frame's `request` is the existing `ExecStartRequest`, and the error event's `error` is the existing `ApiError`. Each SDK's tests check that the error event raises the same error as the POST.
2. **Daemon. Done.** `lambox-init` serves it, sharing the start path with `POST /v1/exec` so the two cannot drift. Tests: an identical start frame attaches, a different one conflicts, a first frame that is not a start closes with 1008, ack releases (also an early ack, and an ack followed at once by a close), no ack keeps the exec, an error event matches the POST's error, and a suspending VM refuses.
3. **SDKs. Done.** Rust (`Daemon::exec_run`, and the CLI's `exec`, `agent run` and `ssh` setup), Python (sync and asyncio) and Node.js use it when the feature is listed, and fall back otherwise. A reconnect sends the start frame again until a frame shows the exec started, then only attaches. A retryable error event (`E_EXEC_LIMIT`, `E_NOT_READY`) is retried as the POST is. Each SDK's run tests run on both paths, the fallback by overriding the feature the handle learned from health.
4. **Verify. Done for the probe**, 2026-12-12, on two 512 MiB VMs at once, three rounds each of `sleep 2` run N at once through the Python asyncio SDK's `run`. One VM had a daemon built from this change, the other the released 0.0.1 daemon, which lacks the feature, so its runs took the fallback path:

   | At once | One request: median, slowest (s) | Fallback: median, slowest (s) |
   |---|---|---|
   | 10 | 2.15 to 2.16, 2.59 | 2.19 to 4.58, 23.41 |
   | 20 | 2.24 to 2.26, 8.16 | 2.07 to 7.68, 23.11 |

   Every run succeeded on both. Ten at once no longer slows down; at twenty, the slowest run of a round still waits a few seconds on retried upgrades. The e2e suites run the new path on their next run.

## 7. Open points

- An `ack` sent before the exit is allowed and applies at the exit, but only while the socket stays open: a client that closes early leaves the exec retained, as without an ack.
- Whether the CLI should warn when a VM's memory gives it a request rate below what a command such as `agent run --parallel` needs.
