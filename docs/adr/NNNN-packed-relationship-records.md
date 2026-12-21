---
type: adr
area: engine
date: 2026-12-21
deciders: Relate maintainers
name: NNNN-packed-relationship-records
status: proposed
tags:
  - memory
  - perf
  - storage
title: Relationships store their properties as the packed record nodes use, and no type name
REFERENCES:
  - "[[adr/0033-compact-live-records-typed-csr]]"
  - "[[adr/0035-ordered-expand-ts]]"
  - "[[adr/0042-graph-memory-limit]]"
  - "[[adr/0202-graph-floor-memory]]"
  - "[[adr/0529-inline-single-version-rows]]"
  - "[[adr/0665-vortex-columnar-property-store]]"
  - "[[adr/0900-token-dictionaries-and-label-sets]]"
  - "[[adr/0909-packed-row-property-records]]"
  - "[[adr/0910-short-adjacency-chunks-stay-delta-at-restore]]"
---

# NNNN: Relationships store their properties as the packed record nodes use, and no type name

## Context

Graphs usually hold several relationships per node, so the fixed cost of a relationship sets the size of the store. [ADR-0909](./0909-packed-row-property-records.md) packed node properties and left relationships out of scope.

A heap census of restored stores (Linux arm64, glibc; live bytes are the allocator's in-use total, in decimal MB):

| Store | Relationships | Live MB | Relationship slots | Adjacency, charged |
| --- | --- | --- | --- | --- |
| LDBC SF0.1 | 1,477,965 | 523.8 | 201.6 MB (38%) | 103.9 MB |
| Synthetic, 20 per node | 300,000 | 51.5 | 39.8 MB (77%) | 5.1 MB |
| Synthetic, 5 per node | 300,000 | 81.5 | 39.8 MB (49%) | 16.5 MB |
| Synthetic, 1 per 2 nodes | 300,000 | 169.0 | 39.8 MB (24%) | 67.2 MB |

A slot is 128 B whether or not the relationship has properties, for three reasons:

- The payload is an enum with an inline variant for exactly `{id: STRING, amount: NUMBER, ts: INTEGER}` ([ADR-0033](./0033-compact-live-records-typed-csr.md)). Every relationship reserves its 64 B; every other shape needs only a 16 B handle to a packed record.
- That variant embeds a `Value`, whose UUID case is 16-byte aligned, so the payload, the record and the slot are all padded to 16.
- The record holds a 16 B shared handle to its type name beside the 4 B type id that already determines it.

The inline variant is the edge schema of the synthetic fraud graph, `(Account)-[:TRANSFER {id, amount, ts}]->(Account)` ([datasets](../datasets.md)). It was chosen when the alternative was a general property list costing far more per relationship; the packed record has since removed that gap. The memory gates run the fraud and identity loadtests, so the shape the variant serves is the one they measure, and the reserved bytes on every other shape have never been gated.

The variant stores the three values but not their names, so building a relationship in it never registers `id`, `amount` and `ts` in the property-key dictionary. Unless another entity carries those names, a later read by name answers `null` and a filter on them matches nothing. A second form is a second place for such an invariant to be missed.

The memory account is also out of step: a relationship's properties are still charged as the two vectors ADR-0909 replaced. One integer property is charged 44 B, whatever its packed size.

## Decision

1. **One payload form.** A relationship holds its properties as the packed record of ADR-0909, same encoder and borrowed view. The inline variant goes, with its promotion rules and separate property-count arms. This replaces point 3 of ADR-0033; the rest of that decision stands.
2. **No type name in the record.** A reader that needs the name resolves the type id through the relationship-type dictionary ([ADR-0900](./0900-token-dictionaries-and-label-sets.md)).
3. **The slot is 56 B, and pinned.** That holds the endpoints, type id, record handle, birth timestamp and version tag ([ADR-0529](./0529-inline-single-version-rows.md)) on 64-bit targets. A compile-time assertion guards it, as one does for nodes.
4. **Charge the real record.** The live account and the admission estimate both use the packed record's length, as they do for nodes ([ADR-0042](./0042-graph-memory-limit.md), [ADR-0202](./0202-graph-floor-memory.md)).

Nothing durable or public changes: the WAL, checkpoints and wire formats carry names and values, never this layout.

## Alternatives considered

- **Drop only the type name.** The slot is still 112 B, because the inline payload stays. Rejected.
- **Box the inline variant.** Gives a 48 B slot, but keeps two payload forms and adds a second pointer chase for every other shape. Rejected.
- **A one-word record handle.** Also 48 B, but the length must move into the record behind a hand-written allocation. Rejected for now; it can follow without changing this decision.
- **Per-type relationship columns.** Denser, but it needs its own answer for versioning and copy-on-write, the question the columnar experiment ([ADR-0665](./0665-vortex-columnar-property-store.md)) is testing for nodes. Deferred.
- **Adjacency first.** It outweighs the slots only on very sparse stores (last row above), where it becomes the next cost to address. Its fixes are named in [ADR-0910](./0910-short-adjacency-chunks-stay-delta-at-restore.md) and are independent of this one. Not taken here.

## Consequences

- Measured on LDBC SF0.1 (Linux arm64, read-only reopen): resident memory falls from 522 to 420 MiB (−20%), charged memory from 473 to 350 MiB (−26%), and relationship slots from 201.6 to 88.2 MB. On a store of 400,000 `{id, amount, ts}` relationships, resident memory falls by 26% and charged memory by 37%.
- The three-key shape loses inline reads: `amount`, `id` and `ts` become a key search and a decode, and an owned `id` read copies the string. Measured on that store, reads cost 5–11% more, and `SET` is 6–13% faster, since a record rewrite replaces the promotion between forms. The fraud loadtest runs 6% faster and uses 30% less logical memory; the query-latency suite keeps every query within its bands and peaks 18% lower.
- Ordering hops by an integer `ts` ([ADR-0035](./0035-ordered-expand-ts.md)) is unchanged: it reads the property by key, whatever the record's form.
- A relationship-heavy memory measurement whose relationships are not fraud-shaped belongs beside the existing gates, so this cost class is caught when it returns. Adding a gate is its own decision.
- Before acceptance, the implementation reports the census above, before and after; resident memory, point-read, `SET` and expand-with-filter timings on a store of only three-key relationships; and the fraud loadtest and query-latency suite against their existing gates. A missed gate returns this decision for review; the inline variant is not quietly kept beside the packed one.
- Logical memory usage drops for every store with relationships, so a store under a configured limit admits more data. Pinned byte counts and frozen memory baselines are re-frozen in the same change.
