### Notes

- The WAL state's contracts are checked from outside: four tests over which paging hints survive a recycle and the directory sync of the first barrier after a reopen, so the five listed `wal/state.rs` mutants are killed and leave the weekly mutation lane's known-missed list (ADR-1014).
