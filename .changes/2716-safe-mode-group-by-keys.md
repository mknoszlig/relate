### Security

- Safe mode refused `RETURN n.name, count(*)` as an unbounded read but admitted the same result written `RETURN count(*) AS c GROUP BY n.name`, one row per distinct key with no `LIMIT`. An explicit `GROUP BY` key list now counts as a grouping key: the statement is refused unless a `LIMIT` bounds it, a later aggregate folds the groups, or no key splits the rows (`GROUP BY ()`, `GROUP BY ALL` over aggregate-only items, a literal key) (ADR-0477).
