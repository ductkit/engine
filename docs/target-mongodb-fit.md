# Target contract: fit check for MongoDB

Design section 7.3 asks for proof, before the `Target` trait is frozen, that every operation (including the fetch-time guard, the snapshot comparison and the deadline) can be one atomic MongoDB command. This document is that proof. Contract: `crates/core/src/ports/target.rs`, suite: `crates/core/src/contract/target.rs`.

**Result: every operation is expressible as one atomic command (unverified against a live server); for RemoveDeleted that is one removing command, atomic per document, which is what the port asks of it.** Two points need care and are called out below: the deadline of the two ops that may insert, Upsert and MarkDeleted (they use an aborting expression, 2.1), and the label on a no-match of Restamp (4.1). RemoveDeleted (5) reads up to `limit` candidate `_id`s, then removes them in one `deleteMany` that checks the condition again on each document as it removes it; the port asks for exactly that (the condition checked atomically with each row's removal, not all-or-nothing across rows). Nothing here was run against a live server (none is available in this build); a MongoDB driver must pass the contract suite before these shapes are trusted.

## 1. Document layout

One collection per mapped table, one document per row. The reserved and mapped columns are top-level fields named exactly as in the mapping. Below, `account`, `id`, `fetched_at`, `generation`, `snapshot`, `changed_at`, `deleted_at` and `delete_confirmed` stand for the mapping's configured column names.

- Unique index on `{ account: 1, id: 1 }`. A missing index is reported as `KeyNotUnique`. The compound index also gives the `(account, id)` scan order.
- Timestamps are BSON dates, millisecond precision. The port carries microseconds and lets a driver truncate finer values, so the driver truncates every incoming timestamp (`fetched_at`, `deleted_at`) to milliseconds before it builds the pipeline AND before it feeds the same value to the Rust-side `decide_upsert` (2, Outcome). Both sides then compare the same millisecond values, and two fetches that differ only below a millisecond tie (a tie is older).
- `snapshot` is stored as the **canonical JSON string** of the snapshot (object keys sorted recursively, numbers written as serde_json writes them). This matters: MongoDB's `$eq` on embedded documents is key-order sensitive, and on numbers it treats `1` and `1.0` as equal, while the guard (`decide_upsert`) treats key order as irrelevant and `1` and `1.0` as different. A canonical string makes plain string equality agree with the guard exactly.
- A live row has `deleted_at: null` and `delete_confirmed: false`. A deleted row has a non-null `deleted_at`; `delete_confirmed` says whether the delete is confirmed (final) or provisional (restored by a newer sighting, rule 3). A row is never removed by a delete.
- A stub is the row a delete of an entity never written inserts: the key, the reserved fields and `snapshot: null` (BSON null, read back as JSON `null`). The op names no mapped field and the stub sets none, so every mapped field is absent from the document; the driver reads an absent field back as null. (The driver is never given the mapped field names in a `MarkDeleted`, and needs none.)
- Values inside pipelines are wrapped as `{ $literal: v }` so a string starting with `$` is not read as a field path. The wrapper is left out below for readability.

Notation: `K = { account: "acct_1", id: "cus_1" }`, `F` = the op's `fetched_at`, `G` = generation, `S` = canonical snapshot string, `D` = batch deadline, `DA` = `deleted_at`, `C` = the mark's `confirmed`.

## 2. Upsert (all five decisions)

One `findOneAndUpdate` with `upsert: true`, `returnDocument: "before"`, and an update pipeline. Filter is just `K` (equality on both indexed fields, so an inserted document starts as `K`). The target decides inside this one command; the engine reads nothing first and the op carries no restore flag.

```js
db.customers.findOneAndUpdate(
  K,
  [ { $replaceWith: { $switch: { branches: [
      // deadline: abort the whole command (see 2.1)
      { case: { $gte: ["$$NOW", D] },
        then: { $toInt: { $concat: ["DUCTKIT_PAST_DEADLINE:", { $toString: "$$NOW" }] } } },

      // Insert: the document was just created from K and has no fetched_at
      { case: { $eq: [{ $type: "$fetched_at" }, "missing"] },
        then: { $mergeObjects: ["$$ROOT", FULL] } },

      // SkipDeleted: a confirmed delete is final
      { case: { $eq: ["$delete_confirmed", true] },
        then: "$$ROOT" },

      // SkipOlder: ties count as older
      { case: { $lte: [F, "$fetched_at"] },
        then: "$$ROOT" },

      // Update: the restore of a provisional delete, or a changed snapshot
      { case: { $or: [ { $ne: [{ $ifNull: ["$deleted_at", null] }, null] },
                       { $ne: ["$snapshot", S] } ] },
        then: { $mergeObjects: ["$$ROOT", FULL] } },
    ],
    // TouchOnly: same snapshot, newer fetch; the mapped columns are still rewritten
    default: { $mergeObjects: ["$$ROOT", TOUCH] } } } } ],
  { upsert: true, returnDocument: "before" }
)
```

where

```js
FULL = { email: "a@b.c", created: ISODate("..."), /* every mapped column */
         snapshot: S, fetched_at: F, generation: G,
         changed_at: "$$NOW",      // only when the mapping has a changed-at column
         deleted_at: null, delete_confirmed: false }

TOUCH = { email: "a@b.c", created: ISODate("..."), /* every mapped column */
          fetched_at: F, generation: G }
```

The branch order is the order of `decide_upsert`: insert, skip-deleted (confirmed), skip-older, update-when-provisionally-deleted, touch-on-equal-snapshot, update. `changed_at` and `snapshot` are in `FULL` (insert, update) and not in `TOUCH`, so changed-at moves only when the snapshot changes or a row is restored. Its value is `$$NOW`, the server's clock at the write, which is the clock `now` reads (4.1), not the op's `fetched_at`. `TOUCH` still carries every mapped column, so an entity unchanged in Stripe picks up new or re-pathed columns after a mapping change.

**The restore is this same command.** A provisional mark set the row's `fetched_at` to that of its evidence (3), so the skip-older branch alone decides which sighting restores it: one no newer than the evidence is skipped, a newer one takes the update branch, whose `FULL` writes every column, the snapshot, `deleted_at: null` and `delete_confirmed: false` in one atomic update. A provisional stub is restored the same way (its `snapshot: null` never equals `S`, and it is deleted anyway).

**Outcome.** The command returns the document as it was before the update. The driver feeds that pre-image to the same `decide_upsert` (its delete mark: none when `deleted_at` is null, else `Confirmed` or `Provisional` by `delete_confirmed`) and maps the decision: `null` pre-image is `Inserted`; otherwise `Updated`, `Unchanged` (TouchOnly), `SkippedOlder`, `SkippedDeleted`. The update is atomic on one document, so the pre-image is exactly what the pipeline saw; nothing is added to the user's document to carry the outcome. A concurrent first insert of the same key loses on the unique index with E11000; the driver re-runs the identical command, which then takes the update path (the idempotence rules make that safe).

### 2.1 Deadline for an op that may insert

**Unverified against a live MongoDB server.** Nothing in this document has been run; the aborting expression below is the least certain part.

`$$NOW` in the pipeline is the server time of the command. Past the deadline the first branch evaluates `$toInt` on a string that is not a number, which raises a conversion error (code 241, message containing `DUCTKIT_PAST_DEADLINE`). A write error aborts the statement, including the insert half of an upsert, so nothing is created or changed. The driver maps exactly that error to `PastDeadline` and every other error to a `PortError`. The check and the write are one command because the check is inside it.

**The input to `$toInt` is deliberately not a constant.** MongoDB's expression optimizer folds operators whose inputs are all constants, and `$switch` optimizes every branch's `then`, not only the branch that is taken. `{ $toInt: "DUCTKIT_PAST_DEADLINE" }` with a literal string could therefore raise the conversion error while the pipeline is being optimized, before any `case` is evaluated, and every upsert would fail with code 241 and be reported as `PastDeadline`. Building the string from `$$NOW` (`$concat` with `$toString: "$$NOW"`) makes the input depend on a runtime variable, so it cannot be folded and the error is raised only when the branch is evaluated. The driver matches the code and the `DUCTKIT_PAST_DEADLINE` marker; the appended time is just noise.

A filter-based check does not work for upserts: if the filter fails because of the deadline, MongoDB tries to insert, either creating the row or failing with a duplicate key. The aborting expression is what makes the deadline atomic for an insert. This is the one place the design leans on engine behavior that is observable but unusual, so the MongoDB driver's tests must include both:

- a **past-deadline** upsert on a missing key, asserting the error maps to `PastDeadline` and the collection is still empty; and
- a **before-deadline** upsert on the same key shape, asserting it returns `Inserted` and the row exists. This guards against the constant-folding failure above, which the past-deadline test alone would not reveal (it would pass while every upsert was refused).

MarkDeleted (3) inserts a stub on a missing key, so it uses the same aborting branch and its tests need the same pair (a past-deadline mark leaves the collection empty; a before-deadline mark returns `Deleted` and the stub exists).

If either does not hold, the fallback is a multi-document transaction (needs a replica set) or a change to the contract; it would not require changing Restamp.

## 3. MarkDeleted (stub, mark, confirm, touch)

One `findOneAndUpdate` with `upsert: true`, `returnDocument: "before"`, and an update pipeline; filter `K`, deadline as in 2.1:

```js
db.customers.findOneAndUpdate(
  K,
  [ { $replaceWith: { $switch: { branches: [
      // deadline: abort the whole command (2.1)
      { case: { $gte: ["$$NOW", D] },
        then: { $toInt: { $concat: ["DUCTKIT_PAST_DEADLINE:", { $toString: "$$NOW" }] } } },

      // InsertStub: no row; the document was just created from K
      { case: { $eq: [{ $type: "$fetched_at" }, "missing"] },
        then: { $mergeObjects: ["$$ROOT", STUB] } },

      // Mark: a live row
      { case: { $eq: [{ $ifNull: ["$deleted_at", null] }, null] },
        then: { $mergeObjects: ["$$ROOT", { deleted_at: DA, delete_confirmed: C,
                                            fetched_at: { $max: ["$fetched_at", F] }, generation: G,
                                            changed_at: "$$NOW" }] } },   // changed_at only when mapped

      // Confirm: a provisional delete and a confirmed mark (only emitted when C = true)
      { case: { $ne: ["$delete_confirmed", true] },
        then: { $mergeObjects: ["$$ROOT", { delete_confirmed: true,
                                            fetched_at: { $max: ["$fetched_at", F] }, generation: G,
                                            changed_at: "$$NOW" }] } },   // changed_at only when mapped
    ],
    // Touch: any other mark on a deleted row
    default: { $mergeObjects: ["$$ROOT", { fetched_at: { $max: ["$fetched_at", F] }, generation: G }] }
  } } } ],
  { upsert: true, returnDocument: "before" }
)
```

where

```js
STUB = { snapshot: null, fetched_at: F, generation: G,     // no mapped field: each stays absent
         deleted_at: DA, delete_confirmed: C,
         changed_at: "$$NOW" }      // only when the mapping has a changed-at column
```

The branch order is the order of `decide_mark`: insert a stub, mark a live row, confirm a provisional delete, touch. There is no fetched-at guard: a delete applies whatever the row's `fetched_at` is, and `fetched_at` only moves forwards (`$max`), so a provisional mark lifts it to its evidence's and rule 3 then decides the restore (2). The stub insert, the mark and the confirm are each this one atomic command: the stub branch merges `STUB` into the document just created from `K`, so the inserted document holds the key, the reserved fields and the snapshot and nothing else, built from the op's values alone. A later restore (2) writes every mapped field through `FULL`. `changed_at` is `$$NOW`, the server's clock at the write, not `DA`; the confirm moves it, since a field the user can see changed, and keeps `deleted_at`; the touch leaves `deleted_at`, `delete_confirmed` and `changed_at` alone.

**Outcome.** From the pre-image, by the same `decide_mark`: no pre-image (stub inserted), a live row (marked) or a provisional row with `C` true (confirmed) is `Deleted`; anything else is `Unchanged`. A mark never answers `NotFound`. Past the deadline the command fails with the error of 2.1, mapped to `PastDeadline`. A concurrent first insert is retried on E11000 as for the upsert.

## 4. Restamp

```js
db.customers.findOneAndUpdate(
  { account: "acct_1", id: "cus_1", $expr: { $lt: ["$$NOW", D] } },
  [ { $set: { fetched_at: { $max: ["$fetched_at", F] }, generation: G } } ],
  { returnDocument: "before" }
)
```

A pre-image means `Unchanged` (`fetched_at` only moves forward, the generation is set, a deleted row stays deleted); none means `NotFound` or `PastDeadline` by 4.1.

### 4.1 Telling NotFound from PastDeadline

With the deadline in the filter, "no document matched" has two causes. The driver then asks the server for its time (`aggregate` on the database: `[{ $documents: [{}] }, { $project: { now: "$$NOW" } }]`) and reports `PastDeadline` if it is at or past `D`, else `NotFound`. Both labels mean nothing changed, so the label never affects data. Time only moves forward, so the answer is never `NotFound` for a command that really ran past the deadline; the only error is a conservative `PastDeadline` when the deadline passed between the command and this check.

## 5. RemoveDeleted (bounded)

The only operation that removes a document; a delete never does (3). `DB` = the batch's `deleted_before`, `L` = its `limit`. `deleteMany` takes no limit, so the driver first reads the `_id`s of at most `L` documents deleted before the cut-off, then removes them in one `deleteMany` that states the whole condition again:

```js
const ids = db.customers.find(
  { deleted_at: { $lt: DB } },                // a date only: a live row's null never matches
  { projection: { _id: 1 } }
).limit(L).toArray().map(d => d._id)

db.customers.deleteMany({
  _id: { $in: ids },
  deleted_at: { $lt: DB },                    // still deleted before the cut-off
  $expr: { $lt: ["$$NOW", D] }                // deadline, as in Restamp (4)
})
```

The removal is the one `deleteMany`; the `find` only chooses candidates and changes nothing. The port asks that the condition be checked on each row atomically with its removal, and that the removal need not be atomic across rows; a `deleteMany` is exactly that (atomic per document). Because it repeats the condition, a document restored between the two commands (an upsert sets `deleted_at: null`, 2) no longer matches and stays. `$$NOW` is fixed for the whole command, so past the deadline the filter matches nothing and nothing is removed; at most `L` documents are removed because at most `L` `_id`s are named. Confirmed and provisional deletes, stubs included, are removed alike: the filter reads only `deleted_at`.

**Outcome.** The count is the command's `deletedCount`. When that is 0 (or `ids` is empty and no `deleteMany` is sent), the driver asks the server for its time as in 4.1 and fails with `Unavailable` if it is at or past `D` (nothing was removed either way, so a conservative `Unavailable` when the deadline passed between the commands only delays the removal); otherwise the count is 0. A part-way failure of the `deleteMany` can leave some of the named documents removed, each of them qualifying when it was removed; the port allows this, and a repeat counts only what is left. `$$NOW` is the time the command started, so, as for Restamp (4), the deadline is checked once at the start of the command, not again for each document; a driver that must bound this tightly can lower `L`. An index on `deleted_at` keeps the `find` from scanning the collection; the driver does not need one to be correct.

## 6. Deadline summary

| Op | Where the deadline is checked | Past deadline |
|---|---|---|
| Upsert, MarkDeleted | first pipeline branch, aborts the command | write error, mapped to `PastDeadline` |
| Restamp | `$expr` in the filter, same command | no match, resolved by 4.1 |
| RemoveDeleted | `$expr` in the filter, same command | nothing removed, resolved as in 4.1, mapped to `Unavailable` |

## 7. Scan leftovers (read only)

```js
db.customers.find(
  { $and: [
      { delete_confirmed: { $ne: true } },                                     // a confirmed delete is never a leftover
      { $or: [ { generation: { $lt: G } }, { fetched_at: { $lt: T } } ] },   // only the given criteria
      { $or: [ { account: { $gt: "acct_1" } },
               { account: "acct_1", id: { $gt: "cus_1" } } ] } ] },           // only when `after` is given
  { projection: { account: 1, id: 1, deleted_at: 1 } }
).sort({ account: 1, id: 1 }).limit(limit + 1)
```

When neither criterion is given the driver returns an empty page without querying. Rows with a confirmed delete are left out, so they cost a sweep nothing; a returned row is `deleted` when `deleted_at` is non-null, which therefore means provisionally deleted. If `limit + 1` documents come back, the page is the first `limit` and `next` is the last returned key.

## 8. Validate (read only)

MongoDB has no column catalogue, so the contract's Validate line is met through a precondition: the user creates a `$jsonSchema` validator on the collection that names the reserved and mapped fields (the user's equivalent of DDL, which they own). The driver reads it with `listCollections` (the `options.validator.$jsonSchema`) and `listIndexes`, and reports per table:

- `MissingTable` when the collection does not exist;
- `MissingColumn` for each reserved or mapped field that the validator's `properties` does not name; with no validator at all, every column is missing;
- `IncompatibleColumn { column, expected, found }` when the validator's `bsonType` for a field cannot hold the mapped column type (`found` is that `bsonType`);
- `KeyNotUnique` when there is no unique index on (account, id);
- `NotNullable { column }` for the snapshot field when its `bsonType` does not admit `"null"` (a stub writes it null), and for each mapped field the validator lists in `required` (a stub leaves it absent, which such a validator refuses).

## 9. Differences the MongoDB driver must handle, none changing the contract

- The `$jsonSchema` validator precondition of section 8: without it `validate` reports every column missing, as the contract requires.
- Millisecond date precision: the driver truncates timestamps to milliseconds before both the pipeline and `decide_upsert` (section 1).
- Snapshot stored as canonical string (section 1), so the stored snapshot is not queryable as a sub-document unless the user adds a second field.
- RemoveDeleted reads its candidates before its one removing command (section 5); that command repeats the condition, so a document restored in between stays.
- E11000 on a concurrent first insert (an upsert or a stub) is retried once.
- Idempotent retries (contract): an upsert repeats as `SkippedOlder` (`SkippedDeleted` onto a confirmed delete), a MarkDeleted (stub, mark or confirm) as `Unchanged`, a Restamp as `Unchanged`; an upsert replayed onto a row the same batch marked with a confirmed delete gives `SkippedDeleted`, and onto one it marked provisionally `SkippedOlder`.
