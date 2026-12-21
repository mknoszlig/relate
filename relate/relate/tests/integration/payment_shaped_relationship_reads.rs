//! A relationship whose properties are exactly `{id, amount, ts}` reads
//! them by name in a later statement, in memory and after a reopen, and a
//! filter on them matches. When no other entity carried those names, the
//! dedicated payload form never put them in the property-key dictionary,
//! and a read by name answered `null`.

use crate::common;

use common::rows::{rows, run};
use common::values::{int, string};
use relate::{Connection, Database, Value};

const CREATE: &str = "CREATE (:A)-[:PAID {id: 'tx-1', amount: 5, ts: 1}]->(:A)";

const READ: &str = "MATCH ()-[t:PAID]->() RETURN t.id, t.amount, t.ts";

const FILTER: &str = "MATCH ()-[t:PAID]->() WHERE t.amount = 5 AND t.id = 'tx-1' \
                      AND t.ts = 1 RETURN count(t)";

fn assert_reads(c: &mut Connection) {
    assert_eq!(rows(c, READ), vec![vec![string("tx-1"), int(5), int(1)]]);
    assert_eq!(rows(c, FILTER), vec![vec![int(1)]]);
}

#[test]
fn a_later_statement_reads_the_three_keys_by_name() {
    let mut c = common::fixtures::connection();
    run(&mut c, CREATE);
    assert_reads(&mut c);
}

#[test]
fn a_reopened_store_reads_the_three_keys_by_name() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("store");
    let path = path.to_str().unwrap();
    {
        let db = Database::open(path).unwrap();
        run(&mut db.connect().unwrap(), CREATE);
    }
    let db = Database::open(path).unwrap();
    let mut c = db.connect().unwrap();
    assert_reads(&mut c);
    assert_eq!(
        rows(&mut c, "MATCH ()-[t:PAID]->() RETURN t.missing"),
        vec![vec![Value::Null]]
    );
}
