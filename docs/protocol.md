# Network protocol

A binary protocol over TCP. All numbers are little-endian. Implementation: `emberkv-proto` and `HELLO` in stage 2; multi-shard routing in stage 8. Changing the protocol needs a `D-n`.

## 1. Frame

Each message is one frame: a 4-byte length, then the body.

```
frame_len : u32      number of bytes in the body, not counting these 4 bytes
body      : frame_len bytes
```

Protocol constants, declared in `emberkv-proto`:

| Name | Value | Meaning |
|---|---|---|
| `PROTO_VER` | 1 | Protocol version, returned in `HELLO` |
| `FRAME_REQ_MIN` | 12 | Smallest `frame_len` of a request: the size of the fixed part in section 2 |
| `FRAME_REQ_MAX` | 1,048,576 | Largest `frame_len` of a request |
| `FRAME_RESP_MIN` | 8 | Smallest `frame_len` of a response: the size of the fixed part in section 3 |

`KEY_MAX` and `VAL_MAX` come from `emberkv-hash`. `CONN_PENDING_MAX` is in the table in `formats.md` section 1.

If the `frame_len` of a request is smaller than `FRAME_REQ_MIN` or larger than `FRAME_REQ_MAX`, the server closes the connection. If the `frame_len` of a response is smaller than `FRAME_RESP_MIN` or larger than `FRAME_RESP_MIN + 65,536`, the client closes the connection.

In code, the request frame is `RequestFrame`, the response frame is `ResponseFrame`, the command code is the enum `Opcode`, and the status code is the enum `Status`. Both enums have `#[repr(u8)]` and the numeric codes of the tables in sections 2 and 3.

## 2. Request

| Offset in body | Size | Field | Meaning |
|---|---|---|---|
| 0 | 1 | `opcode` | See the command table |
| 1 | 1 | `class` | 0 = cache, 1 = durable. Commands that need no class use 0 |
| 2 | 2 | `key_len` | 0 for commands without a key |
| 4 | 4 | `req_id` | Chosen by the client; the server sends it back unchanged |
| 8 | 4 | `ttl_s` | Used only by PUT. 0 means no expiry. The expiry is counted from the moment the request reaches the shard. For other commands, the server ignores this field |
| 12 | `key_len` | key | |
| next | the rest | value | Present only in PUT. Its length is `frame_len - FRAME_REQ_MIN - key_len` |

| `opcode` | Command | Name in `Opcode` | Has key | Has value |
|---|---|---|---|---|
| 0 | `HELLO` | `Hello` | no | no |
| 1 | `GET` | `Get` | yes | no |
| 2 | `PUT` | `Put` | yes | yes (may be empty) |
| 3 | `DELETE` | `Delete` | yes | no |
| 4 | `STATS` | `Stats` | no | no |

## 3. Response

| Offset in body | Size | Field | Meaning |
|---|---|---|---|
| 0 | 1 | `status` | See the status table |
| 1 | 3 | reserved | Equal to 0 |
| 4 | 4 | `req_id` | Of the matching request |
| 8 | the rest | payload | Depends on the command |

| `status` | Name | Name in `Status` | When |
|---|---|---|---|
| 0 | `OK` | `Ok` | Success |
| 1 | `NOT_FOUND` | `NotFound` | GET did not find the key, or the key has expired |
| 2 | `ERR_FULL` | `ErrFull` | No space left for a write command. Only PUT (both classes) and durable-class DELETE receive this code |
| 3 | `ERR_TOO_LARGE` | `ErrTooLarge` | The frame is within the limits of section 1 but the key is longer than `KEY_MAX` or the value is longer than `VAL_MAX`. The connection is kept |
| 4 | `ERR_BAD_REQUEST` | `ErrBadRequest` | Unknown `opcode`, unknown `class`, `key_len` extends past the body, `key_len` is 0 for a command that needs a key, `key_len` is other than 0 for `HELLO` and `STATS`, extra bytes after the key for a command without a value (GET, DELETE, `HELLO`, `STATS`), or the durable class is used while the server runs with `--ram-only` |
| 5 | `ERR_WRONG_SHARD` | `ErrWrongShard` | The key does not belong to the shard that received the command |
| 6 | `ERR_CORRUPT` | `ErrCorrupt` | Only durable-class GET receives this code: a candidate record is still corrupt after being read again, and no other candidate matches the key |
| 7 | `ERR_SHUTTING_DOWN` | `ErrShuttingDown` | The request arrived after the shard began shutting down |
| 8 | `ERR_NOT_READY` | `ErrNotReady` | The request arrived before the shard reached `Ready` |

Each error code may be returned only in exactly the circumstances listed in the table (INV-23).

Payload:

- `GET` with `OK`: the value.
- `HELLO` with `OK`: see section 4.
- `STATS` with `OK`: UTF-8 text, one `name=value` per line, with names and order as in the table in `architecture.md` section 19.
- All other cases: empty.

## 4. HELLO

`HELLO` is answered by the control layer (`emberkv-uring`) from the `Hello` that `emberkv-server` passes in; the core takes no part. Any shard can answer it. `emberkv-server` builds `Hello` from the superblock of each shard. When running with `--ram-only`, `nshards` is 1 and `hash_seed` comes from `--hash-seed`, default 0 (`architecture.md` section 17).

The payload is 24 bytes long and matches the `Hello` struct of `emberkv-proto`:

| Offset in payload | Size | Field |
|---|---|---|
| 0 | 4 | `proto_ver`, equal to `PROTO_VER` |
| 4 | 2 | `shard_id` of the shard that answers |
| 6 | 2 | `nshards` |
| 8 | 8 | `hash_seed` |
| 16 | 2 | `key_max`, equal to `KEY_MAX` |
| 18 | 2 | reserved, equal to 0 |
| 20 | 4 | `val_max`, equal to `VAL_MAX` |

## 5. Rules

1. **Ordering.** The server may answer out of request order on one connection, because some commands must wait for the SSD. The client matches answers to requests by `req_id`.
2. **Ordering per key.** Two commands on the same key sent on the same connection are applied in the order they were sent.
3. **One request, one response.** Each request that is valid at the framing level receives exactly one response, unless the connection closes first.
4. **Pipelining.** The client may send many requests back to back without waiting. The server stops reading a connection when it has `CONN_PENDING_MAX` unanswered requests, and resumes reading when this number drops. A request is "unanswered" once it has been fed into the machine and the last byte of its response has not yet been written to the socket. A frame that the driver answers itself (`HELLO`, a frame rejected at the framing layer) also counts as unanswered until the last byte of its response is written (D-23).
5. **Routing.** The client computes `h` per `formats.md` section 2 and sends to shard `(hs * nshards) >> 16`. Shard `i` listens on port `port_base + i`.
6. **Bad frame.** If the `frame_len` of a request is outside the limits of section 1, the server closes the connection. For errors in the inner fields, the server returns `ERR_BAD_REQUEST` or `ERR_TOO_LARGE` per the table in section 3 and keeps the connection.

The Rust client sends a pipeline in rounds with at most `CONN_PENDING_MAX` requests per shard per round. It checks every participating connection before sending, starts all of the round's writes before reading replies, and completes the round before sending another. A write can continue while the client reads replies when socket buffers fill.

If a connection check fails, the client sends no requests in that round. If starting a group's write fails, the client skips the remaining groups of that round. It drains the other groups it already started and closes any connection that fails, including on an invalid response length. Earlier rounds received all their replies. Later rounds are never sent after a pipeline I/O error. In the failed round, any write sent without a valid reply may have taken effect, including a fully transmitted request in a partially transmitted group. Section 6 gives the outcome for each valid reply. The pipeline returns the I/O error without partial results.

## 6. What "acknowledged" means

| Command | `OK` means |
|---|---|
| Cache-class PUT | The record is in RAM. It may be lost at any time |
| Durable-class PUT | The record has been fsynced. It survives every crash |
| Cache-class DELETE | The key can no longer be returned, until it is written again |
| Durable-class DELETE | The delete command has been fsynced. `OK` is returned whether or not the key existed |
| GET | The value is the latest acknowledged version at the moment the shard processes the command |

A write command that receives a code other than `OK` has no effect. A write command that receives no response because the connection closed has an unknown result: it may have taken effect, or may not.
