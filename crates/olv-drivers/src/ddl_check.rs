//! One round trip of `table_ddl` that every engine with keys runs: make a
//! parent, a child with a foreign key and an index, and a view; read their
//! DDL; drop them; run that DDL on the empty database; read it again. Both
//! readings must be the same text. Names get a per-process suffix (shared
//! lab servers).

use crate::types::*;

async fn run(s: &mut dyn Session, sql: &str) {
    s.execute(sql, &mut CollectSink::default())
        .await
        .unwrap_or_else(|e| panic!("{sql}: {}", e.message));
}

async fn quiet(s: &mut dyn Session, sql: &str) {
    let _ = s.execute(sql, &mut CollectSink::default()).await;
}

/// Runs a script from `table_ddl`: statements apart by a blank line.
async fn run_script(s: &mut dyn Session, script: &str) {
    for stmt in script.split(";\n\n") {
        let stmt = stmt.trim().trim_end_matches(';');
        if !stmt.is_empty() {
            run(s, stmt).await;
        }
    }
}

async fn drop_all(s: &mut dyn Session, n: &Names) {
    quiet(s, &format!("drop view {}", n.view)).await;
    quiet(s, &format!("drop table {}", n.child)).await;
    quiet(s, &format!("drop table {}", n.parent)).await;
}

pub struct Names {
    pub parent: String,
    pub child: String,
    pub view: String,
}

/// `text` is the engine's word for a short string column.
pub async fn check(s: &mut dyn Session, schema: Option<&str>, text: &str) -> (Names, [String; 3]) {
    let n = std::process::id();
    let names = Names {
        parent: format!("olv_dp_{n}"),
        child: format!("olv_dc_{n}"),
        view: format!("olv_dv_{n}"),
    };
    let Names {
        parent: p,
        child: c,
        view: v,
    } = &names;
    drop_all(s, &names).await;
    run(
        s,
        &format!(
            "create table {p} (a int not null, b int not null, \
             label {text}(20) not null default 'it''s', primary key (a, b))"
        ),
    )
    .await;
    run(
        s,
        &format!(
            "create table {c} (id int primary key, a int, b int, note {text}(50), \
             qty int check (qty > 0), \
             constraint {c}_fk foreign key (a, b) references {p} (a, b))"
        ),
    )
    .await;
    run(s, &format!("create index {c}_note on {c} (note)")).await;
    run(s, &format!("create view {v} as select id, note from {c}")).await;

    let t = |name: &str, kind: TableKind| TableRef {
        schema: schema.map(str::to_owned),
        name: name.to_owned(),
        kind,
    };
    let refs = [
        t(p, TableKind::Table),
        t(c, TableKind::Table),
        t(v, TableKind::View),
    ];
    let mut first: Vec<String> = Vec::new();
    for r in &refs {
        first.push(
            s.table_ddl(r)
                .await
                .unwrap_or_else(|e| panic!("{}: {}", r.name, e.message)),
        );
    }
    // What points at the parent, and the child's statistics.
    let inc = s.referencing(&refs[0]).await.unwrap();
    assert_eq!(inc.len(), 1, "{inc:?}");
    assert_eq!(inc[0].table.name, *c);
    assert_eq!(inc[0].key.columns, ["a", "b"]);
    assert_eq!(inc[0].key.ref_columns, ["a", "b"]);
    let stats = s.table_stats(Some(&refs[1])).await.unwrap();
    assert!(
        stats.len() <= 1 && stats.iter().all(|(t, _)| t.name == *c),
        "{stats:?}"
    );
    let all = s.table_stats(None).await.unwrap();
    assert!(stats.is_empty() || all.iter().any(|(t, _)| t.name == *c));
    if std::env::var("OLV_SHOW_DDL").is_ok() {
        eprintln!("{}", first.join("\n\n"));
    }
    let child = first[1].to_lowercase();
    assert!(
        child.contains("references"),
        "foreign key missing:\n{}",
        first[1]
    );
    assert!(
        child.contains(&format!("{c}_note")),
        "index missing:\n{}",
        first[1]
    );
    assert!(child.contains("qty"), "{}", first[1]);
    assert!(
        first[0].contains("it''s"),
        "default text quoted:\n{}",
        first[0]
    );
    assert!(first.iter().all(|d| d.ends_with(';')), "{first:?}");

    drop_all(s, &names).await;
    for d in &first {
        run_script(s, d).await;
    }
    for (r, before) in refs.iter().zip(&first) {
        let after = s.table_ddl(r).await.unwrap();
        assert_eq!(&after, before, "{} changed after a round trip", r.name);
    }
    let missing = s.table_ddl(&t("olv_no_such_table", TableKind::Table)).await;
    assert!(missing.is_err(), "a missing table is an error");
    drop_all(s, &names).await;
    (
        names,
        [first[0].clone(), first[1].clone(), first[2].clone()],
    )
}
