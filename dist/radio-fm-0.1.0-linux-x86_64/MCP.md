# radio-fm MCP guide

The `radio-fm` MCP server is a local Streamable HTTP endpoint that lets a local
agent manage the minimal timeline and the running service. It exposes one
generic tool, `radio_fm_command`, which runs the same CLI commands as an
operator, with bearer-token scopes and time/output limits.

## Server lifecycle

MCP is disabled by default. Configure and start it on the radio host:

```bash
radio-fm mcp configure --port 3333 --enabled true
radio-fm mcp enable
radio-fm mcp status --json
radio-fm mcp run
```

The server binds only `127.0.0.1:<port>` and serves `/mcp`. `mcp run` is a
long-running foreground process and is intentionally blocked from tool calls.
Disable it with `radio-fm mcp disable`.

## Authentication and token scopes

Every request needs `Authorization: Bearer <token>`. Tokens are stored only as
SHA-256 hashes; the plaintext token is printed once when created.

```bash
radio-fm mcp token create --name agent --scope read
radio-fm mcp token create --name operator --scope control
radio-fm mcp token create --name admin --scope admin
radio-fm mcp token list --json
radio-fm mcp token revoke <ID>
```

Scopes:

| Scope | Allowed CLI surfaces |
| --- | --- |
| `read` | `schedule list`, `service status`, `icecast status`, `mcp status` |
| `control` | `schedule` add/list/remove/clear/import/replace, `service` controls, `icecast` operations except long-running ones already blocked by the tool |
| `admin` | Every non-long-running command including MCP token management |

Long-running commands (`service run`, `icecast start`, `icecast stream`,
`mcp run`) cannot be started through MCP; start them directly on the host.
Requests cannot pass `--config`; config-aware commands receive the server's
config path automatically. In particular `schedule add` cannot choose a
different config.

Legacy stored tokens without a scope intentionally map to `admin` for
backward compatibility; rotate them if you want least privilege.

## Client connection

Use the MCP HTTP endpoint from a local client:

- URL: `http://127.0.0.1:3333/mcp`
- Method: `POST`
- Header: `Authorization: Bearer <token>`
- Protocol version: `2025-03-26`
- Body: JSON-RPC 2.0, single request or bounded batch (up to 32 requests)

The server accepts only local origins when an `Origin` header is present.

## MCP protocol

### Initialize

```json
{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26"}}
```

The server responds with its protocol version and `serverInfo`
(`{"name":"radio-fm","version":"..."}`). `notifications/initialized` is
accepted without a response, and `ping` returns an empty result.

### Discover tools

```json
{"jsonrpc":"2.0","id":2,"method":"tools/list"}
```

The server exposes `radio_fm_command`.

### `radio_fm_command`

Input schema:

```json
{
  "type": "object",
  "properties": {
    "arguments": {
      "type": "array",
      "items": { "type": "string" },
      "minItems": 1
    }
  },
  "required": ["arguments"],
  "additionalProperties": false
}
```

`arguments` are the CLI arguments that would follow `radio-fm`, for example
`["schedule", "list", "--json"]`.

Example call:

```json
{
  "jsonrpc": "2.0",
  "id": 3,
  "method": "tools/call",
  "params": {
    "name": "radio_fm_command",
    "arguments": {
      "arguments": ["schedule", "list", "--json", "--from", "2026-12-20", "--to", "2026-12-21"]
    }
  }
}
```

The result contains a `content` array with a text item and an `isError` flag.
Both stdout and stderr are returned as text, capped to protect the server.

## Timeline operations through MCP

The core timeline has only `file` and `stream` entries. All programming
decisions (folders, grids, ratios, programmes, promos, seasonal rules, streams)
are made externally and materialised into these generic operations.

### Inspect the timeline

```json
{"arguments": ["schedule", "list", "--json"]}
{"arguments": ["schedule", "list", "--json", "--day", "2026-12-20"]}
{"arguments": ["schedule", "list", "--from", "2026-12-20", "--to", "2026-12-27"]}
```

### Add one file or stream

```json
{
  "arguments": [
    "schedule", "add",
    "/media/radio/song.mp3",
    "--at", "2026-12-20T10:00:00+01:00",
    "--fade-in-ms", "300",
    "--fade-out-ms", "500"
  ]
}
```

```json
{
  "arguments": [
    "schedule", "add",
    "https://example.org/live.ogg",
    "--at", "2026-12-20T13:00:00+01:00",
    "--fade-in-ms", "500",
    "--fade-out-ms", "1000"
  ]
}
```

Add an exact programme file that interrupts music at its scheduled time:

```json
{
  "arguments": [
    "schedule", "add",
    "/media/radio/programme.mp3",
    "--at", "2026-12-20T18:00:00+01:00",
    "--hard",
    "--fade-in-ms", "200",
    "--fade-out-ms", "5000"
  ]
}
```

Add a generic overlay file that plays on top of current audio without replacing
it (for example a skill-generated time signal):

```json
{
  "arguments": [
    "schedule", "add",
    "/media/radio/pips.ogg",
    "--at", "2026-12-20T18:00:00+01:00",
    "--overlay",
    "--fade-in-ms", "0",
    "--fade-out-ms", "0"
  ]
}
```

### Import or replace a generated timeline

```json
{"arguments": ["schedule", "import", "--file", "/path/to/timeline.json"]}
```

Preview then atomically replace a range:

```json
{
  "arguments": [
    "schedule", "replace",
    "--from", "2026-12-20T00:00:00+01:00",
    "--to", "2026-12-27T00:00:00+01:00",
    "--file", "/path/to/timeline.json",
    "--dry-run"
  ]
}
```

Repeat without `--dry-run` to commit. Validation happens before any deletion;
the range `[from, to)` is replaced in one SQLite transaction, so an invalid
entry or duplicate `key` rolls the whole operation back.

### Clear or remove

```json
{
  "arguments": [
    "schedule", "clear",
    "--from", "2026-12-20T00:00:00+01:00",
    "--to", "2026-12-21T00:00:00+01:00"
  ]
}
```

```json
{"arguments": ["schedule", "remove", "42"]}
```

## Service controls through MCP

```json
{"arguments": ["service", "status"]}
{"arguments": ["service", "set-volume", "0.5"]}
{"arguments": ["service", "fade-out", "2"]}
{"arguments": ["service", "fade-in", "1"]}
{"arguments": ["service", "mute"]}
{"arguments": ["service", "unmute"]}
{"arguments": ["service", "skip"]}
{"arguments": ["service", "stop"]}
{"arguments": ["service", "play"]}
```

Manual controls take priority over timeline playback and are never overwritten
by the skill or the scheduler.

## Direct HTTP example

```bash
TOKEN="[REDACTED]"
curl -sS http://127.0.0.1:3333/mcp \
  -H "Authorization: Bearer $TOKEN" \
  -H 'Content-Type: application/json' \
  -d '{
    "jsonrpc":"2.0",
    "id":1,
    "method":"tools/call",
    "params":{
      "name":"radio_fm_command",
      "arguments":{"arguments":["schedule","list","--json"]}
    }
  }'
```

Never paste real token values into logs, prompts, tickets or chat histories.

## Limits and error handling

- Request line/header/body sizes and request counts are bounded.
- Concurrent connections are capped; excess connections receive HTTP 503.
- `arguments` is limited to 64 entries and 8 KiB total.
- Commands run in a separate process group and are killed when the 30-second
  MCP limit expires.
- Child stdout/stderr capture is capped at 256 KiB and remaining output is
  drained; truncated output is marked.
- Invalid token/scopes return an error; commands that fail return their output
  with `isError: true`.
- Socket/MCP client disconnects never stop the radio service; a dropped stream
  reconnects with backoff while continuing to check timeline events.

## Agent operating checklist

1. Read the current timeline first (`schedule list --json`) and confirm the
   exact time range you will touch.
2. Generate or validate the complete JSON timeline before applying it.
3. Use `schedule replace --dry-run` to check the range if replacing more than
   one entry.
4. Apply one range at a time with `schedule replace`; keep entries outside the
   range untouched.
5. Use `--hard` only for files that must interrupt current audio at an exact
   timestamp; streams are always exact. Use `overlay: true`/`--overlay` only for
   local files that should play on top of current audio without replacing it
   (not streams or XSPF).
6. For normal songs, keep `fade_in_ms`/`fade_out_ms` short and remember that
   files are played complete to natural EOS.
7. After applying, verify with `schedule list --from ... --to ... --json` and
   `service status`.
8. Never expose tokens, Icecast passwords or other credentials in responses,
   logs or prompts.
