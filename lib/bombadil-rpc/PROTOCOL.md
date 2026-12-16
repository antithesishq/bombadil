# External driver protocol, version 0

An external driver lets Bombadil test an app it can't drive itself, such
as a SwiftUI, Jetpack Compose or Flutter app. `bombadil external` is
experimental. Bombadil runs the driver as a child process, one process per
test run:

```bash
bombadil external test --specification app.spec.ts -- <driver> [args...]
bombadil external fuzz --specification app.spec.ts --time-limit-fuzz 10m -- <driver> [args...]
bombadil external shrink --specification app.spec.ts --trace run.bin -- <driver> [args...]
```

Reproducing and shrinking work as for the other drivers. Bombadil and the
driver exchange messages as **newline-delimited JSON**:

- Bombadil writes to the driver's **stdin**.
- The driver writes to its **stdout**, and only protocol messages (and the
  bytes of blobs, see below). Logs go
  to **stderr**, which Bombadil passes through.

Every message is an object with a `"type"` field. Bombadil sets the
environment variable `BOMBADIL_RUN_ID` to the run's ID.

Write UTF-8 and end each message with a newline. Either side may send at
most 16 MiB per JSON line, excluding the newline and any binary payload.
Bombadil replaces escaped lone UTF-16 surrogates with U+FFFD before it
processes or records a message. Keep state trees shallow: the JSON decoder
can reject deeply nested arrays and objects (around 128 levels).

## Session

```
driver → {"type":"initialized","protocol":0,"name":"my-swiftui-driver"}
driver → {"type":"state","state":{...}}            initial state
Bombadil → {"type":"apply_action","action":{...}}
driver → {"type":"state","state":{...}}            state after the action
  ... apply_action / state, repeated ...
Bombadil → {"type":"terminate"}
driver exits
```

1. The driver launches the app and sends `initialized` within 60 seconds.
   `protocol` must be `0`; Bombadil refuses other versions.
2. Once the app has settled, the driver sends its first `state`.
3. For every `apply_action`, the driver performs the action, waits for the
   app to settle, and sends exactly one `state`. Bombadil considers the
   driver stalled if no `state` arrives within the stall timeout: 30
   seconds, or `stall_timeout_ms` from `initialized`. This also bounds the
   wait for the first `state`, so drivers of slow-starting apps should
   raise it. The timeout includes writing the action and receiving any
   blobs. Do not send another state before reading the entire action.
   Messages carry no request IDs, so Bombadil can't tell a late reply to
   an earlier action from the reply to the current one.
4. On `terminate`, the driver shuts the app down and exits successfully.
   The driver must wait for `terminate` even after its last state. Bombadil
   rejects an exit it observes before sending `terminate`. Version 0 has no
   acknowledgement, so a successful write cannot prove the driver read it:
   a driver that exits cleanly after its last state without reading
   `terminate` can still pass.
   A shutdown error, nonzero exit or timeout fails the run. The driver
   runs in its own process group. Once the driver has exited, or after 5
   seconds if it hasn't, Bombadil sends SIGTERM to that group, then SIGKILL
   5 seconds later, and waits until the group is gone before the next
   session starts or Bombadil exits. The same happens if a session ends
   any other way. An interrupted or stalled session can skip graceful
   shutdown, for example when only part of an action was written.
   Processes that should outlive a session, such as an
   emulator or an adb server, must leave the group (for example with
   `setsid`) or be started outside the driver.

If the driver can't continue, it sends `{"type":"error","message":"..."}`
and exits. Bombadil ends the run with that error. Exiting without an
error, or writing a line that isn't a valid message, also ends the run.

## Messages

### From the driver

| Message | Fields |
| --- | --- |
| `initialized` | `protocol`: integer, `name`: string, `stall_timeout_ms`: optional integer |
| `state` | `state`: any JSON value, `settled`: optional boolean, `not_applied`: optional string, `timestamp_us`: optional integer, `blobs`: optional array, `coverage`: optional object |
| `error` | `message`: string |

### From Bombadil

| Message | Fields |
| --- | --- |
| `apply_action` | `action`: any JSON value |
| `terminate` | |

## State

`state` is whatever JSON describes the app well enough for properties to
check it, typically a tree of visible views with their identifiers, roles,
labels, values and frames. The specification reads states with `extract`
from `@antithesishq/bombadil/external`, so its state type must match what
the driver sends.

Besides `state`, the message says how the driver got it. Bombadil records
these fields in the trace, but specifications don't see them:

- `settled`: `false` if the driver gave up waiting for the app to settle
  (for example on a cap for endless animations) and reports the state as
  it was. Defaults to `true`.
- `not_applied`: the reason, if the driver didn't perform the action it
  was sent, for example because the node it names is gone or the system
  refused the input. The state is then the current one, unchanged by the
  action. Not allowed on the first state.
- `timestamp_us`: when the driver read the state, in microseconds since
  the Unix epoch, on the clock of the machine Bombadil runs on. Timing
  properties such as `within(...)` use it, so a driver that reads a
  device's clock must convert to the host's. Bombadil enforces execution
  limits using its own clock, including while it waits for `initialized`
  under a test or campaign limit. The reported timestamp must not go
  backwards within a session. Defaults to when Bombadil receives the
  state.
- `blobs`: the binary data sent with the state. See below.
- `coverage`: optional gray-box code coverage collected since the previous
  state (or during startup for the first state). An object with optional
  `edges` and `blocks` arrays of unsigned 32-bit integers (both default to
  `[]` if omitted; `null` is treated as omitted):

  ```json
  "coverage": {
    "edges": [12345, 67890],
    "blocks": [111, 222]
  }
  ```

  Bombadil forwards newly hit `edges` to the Antithesis fuzzer (mapped into a
  65,536-slot edge map) and records the reported `coverage` in the trace.
  Specifications don't see it.

## Binary data

`state` is JSON and never contains binary data. Binary data, such as a
screenshot, is sent as a blob. The `state` message declares each blob in
`blobs`, with its `name` (a string), `media_type` (a string) and `bytes`
(its length, an integer). The driver writes exactly that many bytes right
after the newline that ends the message. The next message starts right
after the last byte, with no separator:

```
{"type":"state","state":{...},"blobs":[{"name":"screenshot","media_type":"image/png","bytes":48213}]}\n
<48213 bytes of PNG>{"type":"state","state":{...}}\n
```

Bombadil stores blobs in the trace. Specifications don't see them.

In this version a `state` can carry at most one blob, and its
`media_type` must be `image/png` or `image/jpeg`.

The bytes are the data as it is: not base64, not escaped. A driver must
write them to stdout as binary, and flush after them, not after the
newline. Bombadil ends the run if a blob has another media type, doesn't
start with the matching image signature, or is longer than 256 MiB. A driver that
writes fewer bytes than it declared stalls, since Bombadil reads the
following messages as blob data.

## Actions

An action is JSON chosen by the specification. `null` is a concrete
action and requires a state response just like any other action.
The driver and specification only need to agree on its shape. A
convention that SDKs should follow is an externally tagged object, such
as `{"Tap":{"id":"submit"}}`, `{"TypeText":{"id":"name","text":"..."}}` or
`"Back"`.

Specifications generate actions from templates, in which some leaves are
generators:

```ts
import { actions, extract, integer, string } from "@antithesishq/bombadil/external";

export const tapAndType = actions(() => [
  { Tap: { id: "submit" } },
  { Scroll: { by: integer([1, 10]) } },
  { TypeText: { id: "name", text: string({ Text: [0, 20] }) } },
]);
```

Bombadil replaces generators with values before sending `apply_action`, so the
driver only ever receives concrete JSON. Generation happens in Bombadil
with its own random seed, which keeps runs reproducible and shrinkable.
