//! The start-selection workload's own facts: five IN-HOUSE
//! queries over the pinned graph-benchmark-ldbc SF0.1 store asking one
//! question whose far node is known by id or by an indexed property. The
//! lane is the shared rows-oracle store lane
//! ([`super::oracle_store::RowsOracleStoreLane`]); this module owns the
//! workload's tests, never a second copy of the lane.

#[cfg(test)]
mod tests {
    use super::super::Workload;

    #[test]
    fn the_committed_oracle_covers_every_executable_entry() {
        super::super::fixtures::the_oracle_covers(Workload::StartSelection, 5, 1);
    }

    #[test]
    fn the_lane_routes_every_committed_entry() {
        super::super::oracle_store::assert_test_lane_routes(Workload::StartSelection);
    }
}
