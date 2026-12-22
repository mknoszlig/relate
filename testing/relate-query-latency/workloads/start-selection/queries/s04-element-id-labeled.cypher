// s04: s03 with the far node labeled; Post is the larger label, so its row count
// alone would keep the start at Forum
// source: IN-HOUSE (2026-12-22), written for the start-selection workload over
// the pinned graph-benchmark-ldbc SF0.1 store (see the workload README)
// oracle: oracle-sf0.1.json — the single row, identical for the five
// status: ok at SF0.1 (1 row, 2026-12-22)
MATCH (x:Post) WHERE x.ID IN [3, 32484, 32693, 32756, 32782, 32833, 32843, 32903, 33041, 33042]
WITH collect(elementId(x)) AS eids
UNWIND eids AS eid
MATCH (f:Forum)-[:containerOf]->(p:Post) WHERE elementId(p) = eid
RETURN count(*) AS pairs, count(DISTINCT f) AS forums
