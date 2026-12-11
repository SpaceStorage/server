// Refusal probes against a live entrypoint (`026` T101, DoD item 4).
// Usage: mongosh "$MONGO_URI" --apiVersion 1 --file harness/refusals.js
//
// API version 1 is required for the same reason as `mongosh.js` (T106), and the
// probes run in the bound `demo` namespace (T107).
//
// Each probe must fail with an error that names the command, and the collection
// created by mongosh.js must be unchanged.
const db = db.getSiblingDB("demo");
// `countDocuments` returns a BSON Long in mongosh; compare numbers (T104 lab).
const before = Number(db.docs.countDocuments({}));

function expectNamed(label, command, name) {
  let error = null;
  try {
    db.adminCommand(command);
  } catch (caught) {
    error = caught;
  }
  if (error === null) {
    throw new Error(`${label} was accepted; expected not_supported:${name}`);
  }
  const message = String(error.message || error);
  if (!message.includes(name)) {
    throw new Error(`${label} error does not name ${name}: ${message}`);
  }
  print(`${label}: ${message}`);
}

expectNamed("replSetInitiate", { replSetInitiate: {} }, "replSetInitiate");
expectNamed("commitTransaction", { commitTransaction: 1 }, "commitTransaction");

if (Number(db.docs.countDocuments({})) !== before) {
  throw new Error("a refused probe changed the collection");
}

print("mongosh refusals: OK");
