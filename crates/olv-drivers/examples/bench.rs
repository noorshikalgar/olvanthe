//! B2 bench runner: times what the app asks of a driver on a big database.
//!
//! ```text
//! OLV_BENCH_PG=postgres://postgres:olvbench@127.0.0.1:55433/bench \
//!   cargo run --release -p olv-drivers --example bench
//! ```
//!
//! Expects the tables of `tools/bench/gen.sql` (customers, orders, events).
//! Rows are counted and dropped as they arrive, so the numbers are the
//! driver and the wire, not the grid. Prints one Markdown table row per
//! step, ready for docs/BENCH.md.

use std::time::{Duration, Instant};

use olv_core::{ConnectionConfig, Engine, MemorySecrets, SecretStore};
use olv_drivers::{Column, ResultSink, Session, TableRef, Value};

/// Counts rows and keeps none.
#[derive(Default)]
struct Count {
    rows: u64,
    first: Option<Duration>,
    start: Option<Instant>,
}

impl ResultSink for Count {
    fn columns(&mut self, _: Vec<Column>) {}
    fn rows(&mut self, rows: Vec<Vec<Value>>) -> bool {
        if self.first.is_none() {
            self.first = self.start.map(|s| s.elapsed());
        }
        self.rows += rows.len() as u64;
        true
    }
}

fn config(url: &str) -> (ConnectionConfig, Option<String>) {
    let rest = url
        .strip_prefix("postgres://")
        .expect("OLV_BENCH_PG must be a postgres:// URL");
    let (auth, hostpart) = rest.split_once('@').expect("user@host in the URL");
    let (user, pass) = auth
        .split_once(':')
        .map(|(u, p)| (u, Some(p.to_owned())))
        .unwrap_or((auth, None));
    let (hostport, db) = hostpart.split_once('/').unwrap_or((hostpart, "postgres"));
    let (host, port) = hostport.split_once(':').unwrap_or((hostport, "5432"));
    let mut c = ConnectionConfig::new("bench", Engine::Postgres);
    c.host = Some(host.into());
    c.port = port.parse().ok();
    c.user = Some(user.into());
    c.database = Some(db.into());
    (c, pass)
}

#[cfg(windows)]
fn working_set() -> u64 {
    use windows_sys::Win32::System::ProcessStatus::{
        K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS,
    };
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    // SAFETY: plain-data counters sized by `cb`; the pseudo handle needs no
    // closing.
    unsafe {
        let mut c: PROCESS_MEMORY_COUNTERS = std::mem::zeroed();
        let cb = std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32;
        K32GetProcessMemoryInfo(GetCurrentProcess(), &mut c, cb);
        c.WorkingSetSize as u64
    }
}

#[cfg(not(windows))]
fn working_set() -> u64 {
    std::fs::read_to_string("/proc/self/statm")
        .ok()
        .and_then(|s| s.split_whitespace().nth(1)?.parse::<u64>().ok())
        .map_or(0, |p| p * 4096)
}

fn ms(d: Duration) -> String {
    format!("{:.0} ms", d.as_secs_f64() * 1000.0)
}

fn rate(rows: u64, d: Duration) -> String {
    let r = rows as f64 / d.as_secs_f64();
    if r >= 10_000.0 {
        format!("{:.0}k rows/s", r / 1000.0)
    } else {
        format!("{r:.0} rows/s")
    }
}

fn row(step: &str, time: String, note: String) {
    println!("| {step} | {time} | {note} |");
}

async fn count_rows(s: &mut dyn Session, table: &str) -> i64 {
    let mut c = olv_drivers::CollectSink::default();
    s.execute(&format!("select count(*) from {table}"), &mut c)
        .await
        .unwrap();
    match c.rows[0][0] {
        Value::Int(n) => n,
        ref v => panic!("count gave {v:?}"),
    }
}

#[tokio::main]
async fn main() {
    let url = std::env::var("OLV_BENCH_PG").expect("set OLV_BENCH_PG (see the file header)");
    let (cfg, pass) = config(&url);
    let secrets = MemorySecrets::default();
    if let Some(p) = &pass {
        secrets.set(cfg.id, p).unwrap();
    }

    println!("| Step | Time | Notes |");
    println!("|---|---|---|");

    let t = Instant::now();
    let mut s = olv_drivers::connect(&cfg, &secrets).await.unwrap();
    row("Connect", ms(t.elapsed()), "local Docker, no TLS".into());
    let s: &mut dyn Session = &mut *s;

    let t = Instant::now();
    let tables = s.list_tables().await.unwrap();
    let columns = s.list_columns().await.unwrap();
    row(
        "Schema tree (tables + columns)",
        ms(t.elapsed()),
        format!("{} tables, {} columns", tables.len(), columns.len()),
    );

    let orders: TableRef = tables
        .iter()
        .find(|t| t.name == "orders")
        .expect("orders table: run tools/bench/gen.sql")
        .clone();
    let t = Instant::now();
    let d = s.describe_table(&orders).await.unwrap();
    row(
        "Describe orders",
        ms(t.elapsed()),
        format!("{} columns, {} indexes", d.columns.len(), d.indexes.len()),
    );

    let t = Instant::now();
    let n_orders = count_rows(s, "orders").await;
    let n_events = count_rows(s, "events").await;
    row(
        "count(*) orders + events",
        ms(t.elapsed()),
        format!("{n_orders} + {n_events} rows (server scan time)"),
    );

    // What a click on a table or a plain select does: the first page.
    for page in [500usize, 5000] {
        let mut c = Count::default();
        let t = Instant::now();
        c.start = Some(t);
        let sum = s
            .execute_paged("select * from orders", page, &mut c)
            .await
            .unwrap();
        row(
            &format!("First page of orders ({page} rows)"),
            ms(t.elapsed()),
            format!("{} rows, more waiting: {}", c.rows, sum.more),
        );
        s.close_paged().await.unwrap();
    }

    // Fetch next / Fetch all: a paged read continued in big steps.
    let target = 1_000_000u64.min(n_orders as u64);
    let stream: u64 = std::env::var("OLV_BENCH_ROWS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(10_000_000)
        .min(n_orders as u64);
    let mut c = Count::default();
    let t = Instant::now();
    let mut sum = s
        .execute_paged("select * from orders", 500, &mut c)
        .await
        .unwrap();
    while sum.more && c.rows < target {
        sum = s.fetch_more(50_000, &mut c).await.unwrap();
    }
    s.close_paged().await.unwrap();
    let el = t.elapsed();
    row(
        "Fetch all, orders (paged, 50k steps)",
        ms(el),
        format!("{} rows, {}", c.rows, rate(c.rows, el)),
    );

    // Run all without paging: one stream.
    let mut c = Count::default();
    let t = Instant::now();
    c.start = Some(t);
    s.execute(&format!("select * from orders limit {stream}"), &mut c)
        .await
        .unwrap();
    let el = t.elapsed();
    row(
        "Stream orders, unpaged",
        ms(el),
        format!(
            "{} rows, {}, first rows after {}",
            c.rows,
            rate(c.rows, el),
            ms(c.first.unwrap_or_default())
        ),
    );

    // Memory: 1M orders held in memory, as the grid holds a fetched result.
    let before = working_set();
    let t = Instant::now();
    let mut held = olv_drivers::CollectSink::default();
    s.execute(&format!("select * from orders limit {target}"), &mut held)
        .await
        .unwrap();
    let el = t.elapsed();
    let after = working_set();
    let per_row = after.saturating_sub(before) / held.rows.len().max(1) as u64;
    row(
        "Hold 1M orders in memory",
        ms(el),
        format!(
            "{} rows, +{} MB working set ({per_row} bytes/row, 7 columns)",
            held.rows.len(),
            after.saturating_sub(before) / (1024 * 1024)
        ),
    );
    drop(held);

    // Wide jsonb rows.
    let mut c = Count::default();
    let t = Instant::now();
    s.execute("select * from events limit 500000", &mut c)
        .await
        .unwrap();
    let el = t.elapsed();
    row(
        "Stream events (jsonb), unpaged",
        ms(el),
        format!("{} rows, {}", c.rows, rate(c.rows, el)),
    );

    // Cancel: a whole-table read stopped after one second.
    let cancel = s.cancel_handle();
    let stopper = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(1)).await;
        let at = Instant::now();
        cancel.cancel();
        at
    });
    let mut c = Count::default();
    let r = s.execute("select * from events", &mut c).await;
    let ended = Instant::now();
    let asked = stopper.await.unwrap();
    row(
        "Cancel a full events read after 1 s",
        ms(ended.saturating_duration_since(asked)),
        format!(
            "stopped after {} rows ({})",
            c.rows,
            if r.is_err() {
                "cancelled"
            } else {
                "finished first"
            }
        ),
    );
}
