//! DX-1 on real servers: the SELECT built for each UPDATE / DELETE runs on
//! the engine it was written for and reads exactly the rows it would touch.
//! Every engine seeds `po` (3 orders) and `pc` (customers 1 = vip, 2 = not).

use crate::types::*;

pub async fn check(s: &mut dyn Session, setup: &[&str], changes: &[(&str, usize)]) {
    for sql in setup {
        s.execute(sql, &mut CollectSink::default())
            .await
            .unwrap_or_else(|e| panic!("{sql}: {}", e.message));
    }
    for (change, expected) in changes {
        let select =
            olv_sql::preview_select(change).unwrap_or_else(|e| panic!("{change}: {}", e.message()));
        let mut sink = CollectSink::default();
        s.execute(&select, &mut sink)
            .await
            .unwrap_or_else(|e| panic!("{change}\n→ {select}\n: {}", e.message));
        assert_eq!(sink.rows.len(), *expected, "{change}\n→ {select}");
    }
}
