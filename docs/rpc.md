# JSON-RPC control channel (`--rpc`)

`imagecropper crop --rpc` opens a scriptable control channel alongside
the interactive UI, so the essential crop workflow can be driven
programmatically: navigate, select, rotate, save, delete, quit.

## Transport

- **Protocol:** JSON-RPC 2.0, newline-delimited JSON (NDJSON) — one
  complete JSON object per line, no framing headers.
- **Address:** `127.0.0.1` only, **ephemeral port** (OS-assigned). The
  bound port is printed once at startup on stdout and in the log:

  ```text
  RPC control listening on 127.0.0.1:43447
  ```

- **Connections:** TCP. Multiple clients may connect concurrently; each
  connection is independent. Notifications are broadcast to **all**
  connected clients.
- **Direction:** full-duplex — a client may send requests at any time
  and must read responses/notifications continuously.

> The channel binds to localhost only and is never exposed on the
> network. It is strictly opt-in: without `--rpc` no socket is opened.

## Requests

Request shape:

```json
{"jsonrpc":"2.0","id":1,"method":"next"}
```

`id` may be any JSON value (number, string, …) and is echoed back in the
response. Notifications from client to server are not supported — every
message must carry a `method`.

Response shape:

```json
{"jsonrpc":"2.0","id":1,"result":{ ... }}
```

Errors:

```json
{"jsonrpc":"2.0","id":1,"error":{"code":-32603,"message":"unknown method foo"}}
```

## Commands

All commands run on the UI thread and mirror the corresponding
keyboard actions exactly (same code path).

| Method | Params | Result | Keyboard equivalent |
|---|---|---|---|
| `ping` | – | `{"pong":true}` | – |
| `status` | – | see below | – |
| `next` | – | `{"ok":true}` | **Space** |
| `back` | – | `{"ok":true}` | **Backspace** |
| `skip` | – | `{"ok":true}` | **S** |
| `save` | – | `{"saved":bool}` | **Enter** |
| `rotate` | `{"dir":"cw"}` or `{"dir":"ccw"}` (default `cw`) | `{"ok":true}` | **R** / **Shift+R** |
| `select` | `{"x","y","w","h"}` required, `{"append":bool}` optional | `{"ok":true,"selections":n}` | mouse drag |
| `select_all` | – | `{"ok":true}` | **A** |
| `clear` | – | `{"ok":true}` | **Esc** (with selection) |
| `delete` | – | `{"ok":true}` | **Delete** |
| `quit` | – | `{"ok":true}` | shutdown path |

### `status` result

```json
{
  "index": 3,
  "total": 293,
  "path": "/nastmp/flidone/campusrecreation_ucdavis/…_IMG_0522.jpg",
  "image_loaded": true,
  "pending_saves": 2,
  "status": "Loaded … (4/293)"
}
```

### `select` coordinates

`x`, `y`, `w`, `h` are **normalized** coordinates in the range `0..1`
relative to the displayed image:

- `x`,`y` = top-left corner, `w`,`h` = width/height as fractions.
- Example: center half of the image → `{"x":0.25,"y":0.25,"w":0.5,"h":0.5}`.
- By default all existing selections are replaced; pass
  `"append": true` to add a selection without clearing (equivalent to
  Ctrl+drag).
- Coordinates are clamped to image bounds; sub-pixel selections are
  rejected at save time ("Selections too small").

### Command semantics worth knowing

- `save` commits all current selections and advances to the next image
  (same as pressing Enter). With no selections it behaves like a plain
  advance under `--resave` semantics.
- `next` performs the regular advance — including `--resave`
  conversion of the image being left, exactly like Space.
- `skip` advances **without** resaving the current image.
- `delete` moves the current image to `.imagecropper-trash` (or unlinks
  with `--force-delete`) in the background.
- `quit` requests a graceful shutdown: pending saves/deletes finish
  first ("Finishing background tasks"), decode work is cancelled
  immediately.
- All commands are asynchronous on the wire: the response is sent once
  the command has been *executed* on the UI thread, not when any
  background save completes.

## Notifications (server → client)

Messages without `id`:

```json
{"jsonrpc":"2.0","method":"image/changed","params":{"index":4,"total":293,"path":"/…/IMG_0530.jpg"}}
```

Fired whenever the current image changes (advance, back, history,
auto-skip). `path` is the absolute file path.

## Example session

```bash
imagecropper crop --rpc -r -o size- /nastmp/flidone/campusrecreation_ucdavis
# → RPC control listening on 127.0.0.1:43447
```

```python
import json, socket

s = socket.create_connection(("127.0.0.1", 43447))
f = s.makefile("rw")

def call(method, params=None, i=[0]):
    i[0] += 1
    msg = {"jsonrpc": "2.0", "id": i[0], "method": method}
    if params is not None:
        msg["params"] = params
    f.write(json.dumps(msg) + "\n")
    f.flush()
    return json.loads(f.readline())

# crop the center of every image until the list is done
while True:
    st = call("status")["result"]
    if st["index"] >= st["total"] - 1:
        break
    call("select", {"x": 0.2, "y": 0.2, "w": 0.6, "h": 0.6})
    call("save")          # save + advance; blocks until UI processed it

call("quit")
```

A robust client should read lines continuously (notifications arrive
between responses) and match `id`s rather than assuming strict
ordering across concurrent requests.

## Notes

- The channel shares the app's single UI thread: a flood of requests
  is processed one per frame, in arrival order.
- Diagnostics are timestamped when logging is enabled (`-v`,
  `--benchmark`, or `RUST_LOG`); see the main README for the log
  format. `status.pending_saves` plus `image/changed` give a complete
  picture of pipeline progress for automation.
- Only `crop` mode supports `--rpc`. Album mode and the embedded crop
  view do not open the channel.
