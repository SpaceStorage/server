// mongosh round trip against a live spacestoraged MongoDB entrypoint.
// Usage: mongosh "$MONGO_URI" --apiVersion 1 --file harness/mongosh.js
//
// `--apiVersion 1` is required (T106): without it mongosh opens with the
// legacy `OP_QUERY isMaster`, which the entrypoint refuses by name.
//
// The daemon binds `demo` to the `demo` namespace, so all work happens there
// (T107).
//
// Covers quickstart.md §3: standalone hello, SCRAM session (by connect), create,
// insert with a generated ObjectId, find/update/delete, a unique index and a
// closed aggregation.
const db = db.getSiblingDB("demo");

// Step 1: standalone, writable primary, no replica-set name.
const hello = db.adminCommand({ hello: 1 });
if (hello.isWritablePrimary !== true || hello.setName !== undefined) {
  throw new Error(`hello is not a standalone: ${JSON.stringify(hello)}`);
}

// Step 3: create.
db.docs.drop();
db.createCollection("docs");

// Step 4: generated ObjectId round trip.
const insert = db.docs.insertOne({ a: 1 });
if (!(insert.insertedId instanceof ObjectId)) {
  throw new Error(`insertedId is not an ObjectId: ${JSON.stringify(insert)}`);
}
const byId = db.docs.findOne({ _id: insert.insertedId });
if (!byId || byId.a !== 1) {
  throw new Error(`find by _id mismatch: ${JSON.stringify(byId)}`);
}

// Step 5: update then delete (delete runs after the aggregation below).
const updated = db.docs.updateOne(
  { _id: insert.insertedId },
  { $set: { a: 2 }, $inc: { rev: 1 } },
);
if (updated.matchedCount !== 1 || updated.modifiedCount !== 1) {
  throw new Error(`update mismatch: ${JSON.stringify(updated)}`);
}
const afterUpdate = db.docs.findOne({ _id: insert.insertedId });
if (afterUpdate.a !== 2 || afterUpdate.rev !== 1) {
  throw new Error(`update result mismatch: ${JSON.stringify(afterUpdate)}`);
}

// Step 6: unique index; the duplicate is 11000 and the second row is absent.
db.docs.createIndex({ a: 1 }, { unique: true });
db.docs.insertOne({ _id: "u1", a: 100 });
let duplicate = null;
try {
  db.docs.insertOne({ _id: "u2", a: 100 });
} catch (error) {
  duplicate = error;
}
if (!duplicate || duplicate.code !== 11000) {
  throw new Error(`duplicate did not fail with 11000: ${String(duplicate)}`);
}
if (db.docs.findOne({ _id: "u2" }) !== null) {
  throw new Error("the duplicate write was stored");
}

// Step 7: closed aggregation only ($match, $group with $sum, $sort).
db.docs.insertMany([
  { _id: "g1", a: 5, grp: "x" },
  { _id: "g2", a: 7, grp: "x" },
]);
const aggregated = db.docs
  .aggregate([
    { $match: { grp: "x" } },
    { $group: { _id: "$grp", total: { $sum: "$a" } } },
    { $sort: { _id: 1 } },
  ])
  .toArray();
if (aggregated.length !== 1 || aggregated[0].total !== 12) {
  throw new Error(`aggregation mismatch: ${JSON.stringify(aggregated)}`);
}

// Step 5 (continued): delete.
const deleted = db.docs.deleteOne({ _id: insert.insertedId });
if (deleted.deletedCount !== 1) {
  throw new Error(`delete mismatch: ${JSON.stringify(deleted)}`);
}
if (db.docs.findOne({ _id: insert.insertedId }) !== null) {
  throw new Error("the deleted document is still visible");
}

// Cursor walk across more than one batch: the 101-document default batch would
// never issue `getMore`, so ask for five at a time (T108).
db.walk.drop();
db.walk.insertMany(Array.from({ length: 60 }, (_, i) => ({ _id: i, n: i })));
const walkCursor = db.walk
  .find({ n: { $gte: 10 } })
  .sort({ n: 1 })
  .limit(30)
  .batchSize(5);
const walked = walkCursor.toArray();
if (walked.length !== 30 || walked[0]._id !== 10) {
  throw new Error(`cursor mismatch: ${JSON.stringify(walked.slice(0, 2))}`);
}

print("mongosh interop: OK");
