//! A small sample database, so a fresh install has something to query.

use std::path::Path;

use olv_core::{ConnectionConfig, ConnectionStore};

const SEED: &str = "
create table if not exists customers (
    id integer primary key,
    email text,
    city text
);
create table if not exists orders (
    id integer primary key,
    customer_id integer references customers(id),
    status text not null,
    amount real not null,
    created_at text not null
);
insert into customers (email, city)
with recursive n(x) as (select 1 union all select x + 1 from n where x < 500)
select 'user' || x || '@example.com',
       case x % 5 when 0 then 'Pune' when 1 then 'Mumbai' when 2 then 'Bengaluru' when 3 then 'Delhi' else null end
from n;
insert into orders (customer_id, status, amount, created_at)
with recursive n(x) as (select 1 union all select x + 1 from n where x < 20000)
select (x % 500) + 1,
       case when x % 97 = 0 then 'pending' when x % 13 = 0 then 'cancelled' else 'paid' end,
       round((x % 400) * 1.37 + 5, 2),
       datetime('2026-01-01', '+' || (x * 23) || ' minutes')
from n;
";

/// Adds `demo.sqlite` when there are no connections yet.
pub fn ensure(store: &mut ConnectionStore, dir: &Path) {
    if !store.all().is_empty() {
        return;
    }
    let path = dir.join("demo.sqlite");
    if !path.exists() {
        if let Err(e) = seed(&path) {
            eprintln!("could not create the demo database: {e}");
            return;
        }
    }
    let mut c = ConnectionConfig::sqlite("demo.sqlite", path.to_string_lossy());
    c.folder = Some("Local".into());
    let _ = store.upsert(c);
}

fn seed(path: &Path) -> rusqlite::Result<()> {
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let conn = rusqlite::Connection::open(path)?;
    conn.execute_batch(SEED)
}
