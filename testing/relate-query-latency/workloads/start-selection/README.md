# start-selection — where a pattern walk starts

Five IN-HOUSE queries over the SAME pinned graph-benchmark-ldbc SF0.1 store
the `graph-benchmark-ldbc` lane runs (`workloads/graph-benchmark-ldbc/`,
ADR-0243 — no new data). All five ask one question, which forums contain
ten given posts, and differ only in how the known post is written. They are
the measuring net for start selection: a node known by id or by an indexed
property is where the walk starts, whatever its spelling.

## Provenance and license

- Source: IN-HOUSE (2026-12-22), written for this workload. No external
  query was translated or copied.
- Data: the pinned graph-benchmark-ldbc store at SF0.1 (CC BY 4.0,
  `workloads/graph-benchmark-ldbc/data.sha256`), of which this workload
  touches `Forum` (13,750 nodes), `Post` (135,701 nodes) and `containerOf`.

## Why these queries

`(:Forum)-[:containerOf]->(:Post)` puts the known node on the side with the
larger label, so label row counts alone keep the start at `Forum` and read
every forum's posts once per looked-up id. The value comes from an `UNWIND`
row, so the planner cannot orient the pattern ahead of time either.

| Entry | The known post is written as |
| --- | --- |
| s01-anonymous-indexed-node | `(:Post {ID: id})` |
| s02-named-indexed-node | `(p:Post {ID: id})` |
| s03-element-id-unlabeled | `(p) WHERE elementId(p) = eid` |
| s04-element-id-labeled | `(p:Post) WHERE elementId(p) = eid` |
| s05-lookup-in-its-own-match | its own `MATCH`, then the expansion |

s02 is the control for s01, and s05 is the hand rewrite.

## Oracle

`oracle-sf0.1.json` records the one row all five return. The ids are fixed
in the query text, so the oracle exists for SF0.1 only.

## Running it

```sh
cargo run --release -p relate-query-latency -- corpus start-selection --sf 0.1
```

The lane reports timings and never gates on them. The plan shape is gated by
`relate/relate/tests/integration/start_selection_plan_shape.rs`, which
asserts store reads across the spellings.
