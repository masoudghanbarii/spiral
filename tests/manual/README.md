# Which event ID does the browser send on reconnect?

This is a manual check for #3398. Leave it out of automated test discovery.
Run `node tests/manual/event-id-probe.mjs` with Node.js 20 or later and open
the printed address. Choose **Run first three** for a quick check or **Run
nine cases and control** for the whole table. Stop the server with Ctrl+C.
The experiment uses only loopback and the browser's native EventSource.

The first response sends message A with ID 7, appends the bytes in the first
column and ends. Each trial has a fresh URL. On the next request for that
URL the server reports the actual Last-Event-ID header in a named event.
This lets the page distinguish a missing header from a missing request.
An eight-second timeout is inconclusive.

## Observations on 2027-01-01

Each build produced the same results in three full runs. The browser columns
show the header on request two. WebKit was a test build. The listener column
lists the IDs delivered to onmessage, including an empty ID after a reset.

| Final bytes | Listener IDs | Chrome 159.0.8154.113 | Firefox 151.0 | WebKit 26.5 |
|---|---|---|---|---|
| `id: 8\ndata: B\n` | 7 | 7 | 7 | 7 |
| `id: 8\n\n` | 7 | 8 | 7 | 7 |
| `id: 8\ndata: B\n\n` | 7, 8 | 8 | 8 | 8 |
| `id: 8` | 7 | 7 | 7 | 7 |
| `id: 8\n` | 7 | 7 | 7 | 7 |
| `id:\n\n` | 7 | absent | 7 | 7 |
| `id\n\n` | 7 | absent | 7 | 7 |
| `id:\ndata: B\n\n` | 7, "" | absent | absent | absent |
| `: ping\n\n` | 7 | 7 | 7 | 7 |
| `id: 8\ndata:\n\n` (control) | 7, 8 | 8 | 8 | 8 |

Compare the second row with the control. With the ID alone, no listener
received message 8. Only Chrome sent 8 on reconnect. Add one empty
`data:` line and all three builds deliver a message with an empty payload
and send 8. A comment kept the cursor at 7 in all three builds.

For a producer that needs a heartbeat, use a comment and reserve each ID
for the event a reader can replay. This experiment measures browser behavior
only. It does not exercise Spiral's relay or require a running workspace.
