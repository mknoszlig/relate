### Notes

- The WAL segment rotation's contracts are checked from outside: five tests over rotation, the closing of the active segment and the new segment's magic, killing the seven listed `wal/rotation.rs` mutants on the weekly mutation lane's known-missed list (ADR-1014). The list shrinks by those seven lines.
