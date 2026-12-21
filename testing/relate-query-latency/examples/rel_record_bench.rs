//! What a relationship's stored properties cost: resident bytes of a
//! restored store, and read and write timings over payment-shaped
//! relationships (`{id, amount, ts}`). A dev tool, never a documented
//! surface, never CI-gated; it uses the public API only, so one source file
//! measures two engine builds.
//!
//! ```text
//! rel_record_bench build <store>          # 20,000 accounts, 400,000 payments
//! rel_record_bench run <store> [rounds]   # read-only open, then a timed copy in memory
//! ```
//!
//! Every number prints as `metric <name> <value>`. A timing is the median of
//! `rounds` executions (default 15) after three unrecorded ones, in
//! microseconds. Each read answers a digest, printed as `answer`, so two
//! builds can be checked to have computed the same thing.

use std::path::Path;
use std::time::{Duration, Instant};

use relate::{Connection, DurabilityMode, OpenMode, OpenOptions};
use relate_query_latency::{measured, open_store as open};
use relate_test_support::sampling::{process_peak_rss_bytes, process_rss_bytes};

const ACCOUNTS: usize = 20_000;
const DEGREE: usize = 20;
const BATCH: usize = 20_000;
const WARMUP: usize = 3;

/// The timed statements. `$`-free on purpose: the plan cache serves every
/// round alike.
const READS: [(&str, &str); 6] = [
    (
        "scan_sum_amount",
        "MATCH ()-[t:PAID]->() RETURN sum(t.amount) AS v",
    ),
    (
        "expand_filter_amount",
        "UNWIND range(0, 1999) AS i MATCH (a:Account {i: i})-[t:PAID]->(b) \
         WHERE t.amount > 500 RETURN count(b) AS v",
    ),
    (
        "read_id_string",
        "UNWIND range(0, 1999) AS i MATCH (a:Account {i: i})-[t:PAID]->() \
         RETURN sum(size(t.id)) AS v",
    ),
    (
        "read_three",
        "UNWIND range(0, 1999) AS i MATCH (a:Account {i: i})-[t:PAID]->() \
         WITH t.id AS id, t.amount AS amount, t.ts AS ts \
         RETURN sum(size(id) + amount + ts) AS v",
    ),
    (
        "whole_relationship",
        "UNWIND range(0, 1999) AS i MATCH (a:Account {i: i})-[t:PAID]->() \
         RETURN sum(size(keys(properties(t)))) AS v",
    ),
    (
        "latest_five",
        "UNWIND range(0, 1999) AS i MATCH (a:Account {i: i}) \
         CALL (a) { MATCH (a)-[t:PAID]->() RETURN t.ts AS ts ORDER BY t.ts DESC LIMIT 5 } \
         RETURN sum(ts) AS v",
    ),
];

const WRITES: [(&str, &str); 2] = [
    (
        "set_amount",
        "UNWIND range(0, 999) AS i MATCH (a:Account {i: i})-[t:PAID]->() \
         SET t.amount = t.amount + 1 RETURN count(t) AS v",
    ),
    (
        "set_new_key",
        "UNWIND range(1000, 1999) AS i MATCH (a:Account {i: i})-[t:PAID]->() \
         SET t.note = 'reviewed' RETURN count(t) AS v",
    ),
];

type Result<T> = std::result::Result<T, String>;

fn opts(mode: OpenMode) -> OpenOptions {
    OpenOptions {
        mode,
        durability_mode: Some(DurabilityMode::Snapshot),
        checkpoint_interval: Some(Duration::ZERO),
        ..OpenOptions::default()
    }
}

fn exec(conn: &mut Connection, text: &str) -> Result<String> {
    let rows = conn.query(text).map_err(|e| format!("{text}: {e}"))?;
    Ok(format!("{:?}", rows.rows))
}

fn load(conn: &mut Connection) -> Result<()> {
    exec(conn, "CREATE INDEX FOR (a:Account) ON (a.i)")?;
    // One node carrying the three names: an engine whose relationship
    // payload never interns them answers a read by name with `null` unless
    // another entity carries them, and the timings would measure that
    // shortcut instead of the read.
    exec(conn, "CREATE (:Meta {id: 'meta', amount: 0, ts: 0})")?;
    exec(
        conn,
        &format!(
            "UNWIND range(0, {}) AS i CREATE (:Account {{i: i}})",
            ACCOUNTS - 1
        ),
    )?;
    let total = ACCOUNTS * DEGREE;
    for from in (0..total).step_by(BATCH) {
        let to = (from + BATCH).min(total) - 1;
        exec(
            conn,
            &format!(
                "UNWIND range({from}, {to}) AS n \
                 MATCH (a:Account {{i: n % {ACCOUNTS}}}) \
                 MATCH (b:Account {{i: (n * 7 + n / {ACCOUNTS}) % {ACCOUNTS}}}) \
                 CREATE (a)-[:PAID {{id: 'tx-' + toString(n), amount: n % 1000, ts: n}}]->(b)"
            ),
        )?;
    }
    Ok(())
}

fn build(store: &Path) -> Result<()> {
    let db = open(store, opts(OpenMode::Writable), "creating")?;
    let started = Instant::now();
    load(&mut db.connect().map_err(|e| e.to_string())?)?;
    println!("metric load_ms {}", started.elapsed().as_millis());
    db.checkpoint().map_err(|e| format!("checkpoint: {e}"))
}

fn timed(conn: &mut Connection, name: &str, text: &str, rounds: usize) -> Result<()> {
    let mut micros = Vec::with_capacity(rounds);
    let mut answer = String::new();
    for round in 0..WARMUP + rounds {
        let started = Instant::now();
        answer = exec(conn, text)?;
        if round >= WARMUP {
            micros.push(started.elapsed().as_micros());
        }
    }
    micros.sort_unstable();
    println!("metric {name}_us {}", micros[rounds / 2]);
    println!("answer {name} {answer}");
    Ok(())
}

fn run(store: &Path, rounds: usize) -> Result<()> {
    let baseline = measured(process_rss_bytes(), "baseline")?;
    let started = Instant::now();
    let db = open(store, opts(OpenMode::ReadOnly), "opening read-only")?;
    println!("metric open_ms {}", started.elapsed().as_millis());
    let steady = measured(process_rss_bytes(), "steady")?;
    println!("metric graph_rss_bytes {}", steady.saturating_sub(baseline));
    println!(
        "metric peak_rss_bytes {}",
        measured(process_peak_rss_bytes(), "peak")?
    );
    println!(
        "metric charged_bytes {}",
        db.memory_usage().map_err(|e| e.to_string())?.0
    );
    let mut conn = db.connect().map_err(|e| e.to_string())?;
    for (name, text) in READS {
        timed(&mut conn, name, text, rounds)?;
    }
    drop(conn);
    drop(db);

    let db = open(Path::new(":memory:"), opts(OpenMode::Writable), "opening")?;
    let mut conn = db.connect().map_err(|e| e.to_string())?;
    let started = Instant::now();
    load(&mut conn)?;
    println!("metric memory_load_ms {}", started.elapsed().as_millis());
    for (name, text) in WRITES {
        timed(&mut conn, name, text, rounds)?;
    }
    Ok(())
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let done = match args.as_slice() {
        ["build", store] => build(Path::new(store)),
        ["run", store] => run(Path::new(store), 15),
        ["run", store, rounds] => match rounds.parse() {
            Ok(rounds) if rounds > 0 => run(Path::new(store), rounds),
            _ => Err(format!("rounds must be a positive integer, got {rounds}")),
        },
        _ => Err("usage: rel_record_bench build <store> | run <store> [rounds]".into()),
    };
    if let Err(e) = done {
        eprintln!("rel_record_bench: {e}");
        std::process::exit(2);
    }
}
