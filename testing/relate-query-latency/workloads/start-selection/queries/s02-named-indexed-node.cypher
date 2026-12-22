// s02: s01 with the far node named: the two must run the same plan
// source: IN-HOUSE (2026-12-22), written for the start-selection workload over
// the pinned graph-benchmark-ldbc SF0.1 store (see the workload README)
// oracle: oracle-sf0.1.json — the single row, identical for the five
// status: ok at SF0.1 (1 row, 2026-12-22)
UNWIND [3, 32484, 32693, 32756, 32782, 32833, 32843, 32903, 33041, 33042] AS id
MATCH (f:Forum)-[:containerOf]->(p:Post {ID: id})
RETURN count(*) AS pairs, count(DISTINCT f) AS forums
