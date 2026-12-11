# Contract: closed operators

**Feature**: `026-mongodb-protocol` | FR-MDB-051 … FR-MDB-073

A name not in a table is `not_supported:<name>` and the command writes nothing. Update operators are applied to the BSON document in memory, then the document is `put` with index maintenance. A mix of a listed operator and an unlisted one refuses the whole update.

## Find predicates

Lowered into `Filter` / `Expr`. Dotted paths are field paths (`a.b`, and `a.0` for an array index). `$elemMatch` does not nest.

| Operator | IR |
| --- | --- |
| equality, `$eq` | `BinaryOp::Eq` |
| `$gt` `$gte` `$lt` `$lte` | `Gt` `GtEq` `Lt` `LtEq` |
| `$ne` | `NotEq` |
| `$in` `$nin` | `InList` (`negated` for `$nin`) |
| `$and` `$or` | `And` `Or` |
| `$nor` | `UnaryOp::Not` of `Or` |
| `$not` | `UnaryOp::Not` |
| `$exists` | `Call` `mdb_exists` |
| `$type` | `Call` `mdb_type` (BSON type number or alias: `double`, `string`, `object`, `array`, `binData`, `objectId`, `bool`, `date`, `null`, `regex`, `int`, `timestamp`, `long`, `decimal`, `minKey`, `maxKey`) |
| `$regex` | `Call` `mdb_regex`. Flags `i`, `m`, `s`, `x` only. An unknown flag or a pattern the `regex` crate rejects is an error naming `$regex`, not a non-match. |
| `$size` | `Call` `mdb_size` |
| `$elemMatch` | `Call` `mdb_elem_match`, one level. A nested `$elemMatch` is `not_supported:$elemMatch`. |

Comparison uses BSON order ([`data-model.md`](../data-model.md) section 8, research R8). Literals the existing `LiteralValue` enum cannot hold without losing the BSON type are `LiteralValue::Bson`.

`sort` is `Sort`. `skip` and `limit` are `Limit` (`offset`, `limit`). Projection is `Project`: inclusion or exclusion, not both, except `_id` may be excluded from an inclusion projection. A mix is an error naming `projection`.

## Update operators

| Operator | Effect |
| --- | --- |
| replacement document | Replace every field except `_id`. A replacement that contains an operator key (`$…`) is not a replacement; it is parsed as operators. `_id` in the replacement must equal the stored `_id` or the update is an error and the document is unchanged. |
| `$set` | Set dotted paths. |
| `$unset` | Remove dotted paths. |
| `$inc` | Add a number. Non-numeric stored values are an error; the document is unchanged. |
| `$mul` | Multiply a number. |
| `$min` `$max` | Keep the smaller or larger value under BSON comparison, with numeric comparison across numeric types. |
| `$rename` | Move a field. Missing source is a no-op for that path. |
| `$push` | Append to an array. `$each` is supported. `$slice`, `$sort`, and `$position` are `not_supported` naming that modifier. |
| `$pull` | Remove array elements equal to the value, or matching a one-level predicate of the find operators. |
| `$pop` | Remove the first (`-1`) or last (`1`) element. |
| `$addToSet` | Append when no equal element exists. `$each` is supported. |

`upsert: true` inserts one document built from the equality predicates in `q` plus the update, with a generated `_id` when `q` has no `_id`. `multi: true` applies to every match. `multi` with a replacement is an error naming `multi` (MongoDB rejects replacement multi-updates).

## Aggregation stages

| Stage | IR |
| --- | --- |
| `$match` | `Filter` (find predicates only) |
| `$project` | `Project`. Inclusion or exclusion, same mix rule as find. Computed expressions are field paths, literals, and the find comparison operators used as booleans. Any other expression operator is `not_supported`. |
| `$addFields` | `Project` that keeps existing fields and sets the named ones. |
| `$unset` | `Project` that drops the named paths. |
| `$group` | `Aggregate`. `_id` is the group key. Accumulators below only. |
| `$sort` | `Sort` |
| `$limit` `$skip` | `Limit` |
| `$unwind` | `ArrayJoin`. Default MongoDB behaviour: null, missing, and empty arrays drop the row. `preserveNullAndEmptyArrays` and `includeArrayIndex` are `not_supported` naming the option. |
| `$lookup` | `Join` inner equi-join. Fields `from`, `localField`, `foreignField`, `as` only. `from` MUST name a **`document_store` container in the same database** as the pipeline. Another database, a non-document foreign collection, `let`, or `pipeline` are `not_supported:$lookup` and execute nothing. |
| `$count` | `Aggregate` of `AggFn::Count`, one output field |
| `$sortByCount` | `Aggregate` count, then `Sort` descending |

### `$group` accumulators

| Accumulator | `AggFn` |
| --- | --- |
| `$sum` | `Sum`, or `Count` when the argument is the literal `1` |
| `$avg` | `Avg` |
| `$min` | `Min` |
| `$max` | `Max` |
| `$first` | `First` (additive variant) |
| `$last` | `Last` |
| `$push` | `Push` |
| `$addToSet` | `AddToSet` |

`$sum` / `$avg` of a non-numeric value ignore that value, matching MongoDB, except that a missing field contributes nothing rather than failing the pipeline.

## Explicitly not in any table

Examples, each refused by name: `$expr`, `$where`, `$jsonSchema`, `$geoWithin`, `$near`, `$text`, `$facet`, `$graphLookup`, `$merge`, `$out`, `$lookup` with `pipeline`, `$function`, `$accumulator`, `$redact`, `$replaceRoot`, `$bucket`, `$sample`. The full refusal behaviour is [`refusals.md`](refusals.md).
