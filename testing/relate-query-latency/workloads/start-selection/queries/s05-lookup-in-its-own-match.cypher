// s05: the hand rewrite users apply today: the lookup in its own MATCH, then the
// expansion from the bound node
// source: IN-HOUSE (2026-12-22), written for the start-selection workload over
// the pinned graph-benchmark-ldbc SF0.1 store (see the workload README)
// oracle: oracle-sf0.1.json — the single row, identical for the five
// status: ok at SF0.1 (1 row, 2026-12-22)
UNWIND [3, 32484, 32693, 32756, 32782, 32833, 32843, 32903, 33041, 33042] AS id
MATCH (p:Post) WHERE p.ID = id
MATCH (f:Forum)-[:containerOf]->(p)
RETURN count(*) AS pairs, count(DISTINCT f) AS forums
