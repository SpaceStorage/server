// Official Node.js driver round trip against a live spacestoraged entrypoint.
// Usage: MONGO_URI=... node harness/driver.js
//
// `serverApi: { version: "1" }` is required (T106): without it the driver opens
// with the legacy `OP_QUERY isMaster`, which the entrypoint refuses by name
// (`not_supported:OP_QUERY`), so it never reaches the OP_MSG handshake.
//
// The daemon binds `demo` to the `demo` namespace, so all work happens there
// (T107).
//
// Covers quickstart.md §3 through the driver's command builders: create,
// ObjectId insert/find, update/delete, a unique index (11000), and a closed
// aggregation, plus a cursor that crosses more than one batch.
const { MongoClient } = require("mongodb");

async function main() {
  const uri = process.env.MONGO_URI;
  if (!uri) throw new Error("MONGO_URI is required");

  const client = new MongoClient(uri, { serverApi: { version: "1" } });
  await client.connect();
  try {
    const db = client.db("demo");
    const collection = db.collection("driver_round_trip");
    await collection.drop().catch(() => {});

    // Create, then insert with a generated ObjectId.
    await db.createCollection("driver_round_trip");
    const insert = await collection.insertOne({ a: 1 });
    if (!insert.insertedId || insert.insertedId._bsontype !== "ObjectId") {
      throw new Error(`insertedId is not an ObjectId: ${JSON.stringify(insert)}`);
    }
    const byId = await collection.findOne({ _id: insert.insertedId });
    if (!byId || byId.a !== 1) throw new Error("find by _id mismatch");

    const updated = await collection.updateOne(
      { _id: insert.insertedId },
      { $set: { a: 2 }, $inc: { rev: 1 } },
    );
    if (updated.matchedCount !== 1 || updated.modifiedCount !== 1) {
      throw new Error(`update mismatch: ${JSON.stringify(updated)}`);
    }

    // Unique index: the duplicate is 11000 and nothing is stored.
    await collection.createIndex({ a: 1 }, { unique: true });
    await collection.insertOne({ _id: "u1", a: 100 });
    let duplicate = null;
    try {
      await collection.insertOne({ _id: "u2", a: 100 });
    } catch (error) {
      duplicate = error;
    }
    if (!duplicate || duplicate.code !== 11000) {
      throw new Error(`duplicate did not fail with 11000: ${String(duplicate)}`);
    }
    if ((await collection.findOne({ _id: "u2" })) !== null) {
      throw new Error("the duplicate write was stored");
    }

    // Closed aggregation only.
    await collection.insertMany([
      { _id: "g1", a: 5, grp: "x" },
      { _id: "g2", a: 7, grp: "x" },
    ]);
    const aggregated = await collection
      .aggregate([
        { $match: { grp: "x" } },
        { $group: { _id: "$grp", total: { $sum: "$a" } } },
        { $sort: { _id: 1 } },
      ])
      .toArray();
    if (aggregated.length !== 1 || aggregated[0].total !== 12) {
      throw new Error(`aggregation mismatch: ${JSON.stringify(aggregated)}`);
    }

    const removed = await collection.deleteOne({ _id: insert.insertedId });
    if (removed.deletedCount !== 1) throw new Error("delete mismatch");

    // Cursor walk across more than one batch: batchSize 5 forces `getMore`
    // instead of one 101-document default batch (T108).
    const walk = db.collection("driver_walk");
    await walk.drop().catch(() => {});
    await walk.insertMany(Array.from({ length: 60 }, (_, i) => ({ _id: i, n: i })));
    const found = await walk
      .find({ n: { $gte: 10 } })
      .sort({ n: 1 })
      .limit(30)
      .batchSize(5)
      .toArray();
    if (found.length !== 30 || found[0]._id !== 10) {
      throw new Error(`cursor mismatch: ${JSON.stringify(found.slice(0, 2))}`);
    }

    console.log("driver interop: OK");
  } finally {
    await client.close();
  }
}

main().catch((error) => {
  console.error(error);
  process.exit(1);
});
