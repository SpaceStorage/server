# MongoDB driver interop (`026` FR-MDB-112)

Manual / optional-CI lab that points **stock** MongoDB clients at a running
`spacestoraged`. The images here never build the server binary: the harness
expects an already-running entrypoint and fails with a clear message when none
is reachable.

## What runs

| Client | Transport | Covered surface |
|--------|-----------|-----------------|
| `mongosh` | `mongodb://` with API version 1 | `hello` (standalone), SCRAM-SHA-256, `createCollection`, `insertOne` with a generated ObjectId, `find` by `_id`, `updateOne` (`$set`/`$inc`), `deleteOne`, unique index (11000), closed aggregation (`$match`/`$group`/`$sort`), cursor walk with `batchSize: 5` |
| Official driver (Node.js `mongodb`) | `mongodb://` with `serverApi: { version: "1" }` | the same flow through the driver's command builders, plus a `getMore` walk at `batchSize 5` |
| Refusal probes (`refusals.js`) | `mongodb://` with API version 1 | `replSetInitiate` and `commitTransaction` fail and name the command; the collection is unchanged |

## API version 1 is required

Stock clients open a connection with the legacy `OP_QUERY isMaster` handshake.
This feature speaks `OP_MSG` only and refuses that opcode by name
(`not_supported:OP_QUERY`, FR-MDB-003), so a client without API version 1 never
reaches authentication. Pass `--apiVersion 1` to `mongosh` and
`serverApi: { version: "1" }` to the Node driver; the request fields
`apiVersion` / `apiStrict` are accepted and ignored by the handler (FR-MDB-006),
which is what lets an unmodified driver work.

## Bound namespace

The shipped daemon (`crates/node/src/handler/mongodb.rs`) binds the `demo` login
to the `demo` namespace only. Both `authSource` and the data database must be
`demo`; `authSource=admin` fails SASL and any other database returns
`unauthorized:<db>`.

## Usage

```bash
# terminal 1 — a complete-product node with the mongodb entrypoint
spacestoraged --config node.conf

# terminal 2 — the lab (uses whichever clients are installed)
MONGO_URI='mongodb://demo:demo@127.0.0.1:27017/?authSource=demo' \
  tests/mongodb-interop/harness/run.sh
```

`run.sh` runs `harness/mongosh.js` then `harness/refusals.js` when `mongosh` is
installed, and `harness/driver.js` when Node has the `mongodb` package. Missing
clients are skipped loudly; if neither is available the harness exits non-zero.

The containerised equivalent:

```bash
MONGO_URI='mongodb://demo:demo@127.0.0.1:27017/?authSource=demo' \
  docker compose -f tests/mongodb-interop/docker-compose.yml up --abort-on-container-exit
```

`docker-compose.yml` defines only clients (`mongosh`, `driver`, `refusals`).
Images are pinned, contain no server code, and every `mongosh` service passes
`--apiVersion 1`. The `driver` service mounts `harness/` read-only and installs
the `mongodb` package into its writable `/app` working directory, found through
`NODE_PATH`, so the lab never writes into the mounted harness. If `MONGO_URI` is
unset the compose file refuses to start rather than defaulting to an internet
address.

## Refusal probes (DoD item 4)

`harness/refusals.js` asserts that `replSetInitiate` and `commitTransaction`
come back as `not_supported:<command>` and that `demo.docs` keeps its row count.
On its own:

```bash
mongosh "$MONGO_URI" --apiVersion 1 --quiet \
  --file tests/mongodb-interop/harness/refusals.js
```

`hello` in the same lab advertises a standalone (`isWritablePrimary: true`, no
`setName`), so a client never treats the entrypoint as a replica set.

## Cursor batches

The default `find` batch is 101 documents, so `limit(30)` alone never issues
`getMore`. Both scripts request `batchSize 5` over a 30-document result so the
walk really crosses batches (T108).
