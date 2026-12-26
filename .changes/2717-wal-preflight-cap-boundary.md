### Notes

- A boundary test for the WAL payload cap: a stamped payload exactly at the cap is admitted and one byte over is refused with the capacity error naming both numbers. A re-run of the earlier WAL mutation batches with one job and no shared build directory found that `replace > with >= in Wal::preflight_after` had been marked killed by a run that shared a build directory between two jobs; the line stays off the known-missed list and the test now kills it (ADR-1014).
