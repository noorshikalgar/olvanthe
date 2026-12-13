//! One test of `describe_table` that every engine runs: a parent with a
//! composite primary key and a default, a child with a foreign key to it
//! and a unique index. Tables get a per-process suffix (shared lab servers).

use crate::types::*;

async fn run(s: &mut dyn Session, sql: &str) {
    s.execute(sql, &mut CollectSink::default())
        .await
        .unwrap_or_else(|e| panic!("{sql}: {}", e.message));
}

pub async fn check(s: &mut dyn Session, schema: Option<&str>) {
    let n = std::process::id();
    let (p, c) = (format!("olv_p_{n}"), format!("olv_c_{n}"));
    let _ = s
        .execute(
            &format!("drop table if exists {c}"),
            &mut CollectSink::default(),
        )
        .await;
    let _ = s
        .execute(
            &format!("drop table if exists {p}"),
            &mut CollectSink::default(),
        )
        .await;
    run(
        s,
        &format!(
            "create table {p} (a int, b int, label varchar(20) not null default 'x', \
             primary key (a, b))"
        ),
    )
    .await;
    run(
        s,
        &format!(
            "create table {c} (id int primary key, a int, b int, note varchar(50), \
             foreign key (a, b) references {p} (a, b))"
        ),
    )
    .await;
    run(s, &format!("create unique index {c}_note on {c} (note)")).await;

    let table = |name: &str| TableRef {
        schema: schema.map(str::to_owned),
        name: name.to_owned(),
        kind: TableKind::Table,
    };

    let parent = s.describe_table(&table(&p)).await.unwrap();
    let names: Vec<_> = parent.columns.iter().map(|c| c.name.as_str()).collect();
    assert_eq!(names, ["a", "b", "label"]);
    let label = &parent.columns[2];
    assert!(!label.nullable, "label is not null");
    assert!(
        label.default.as_deref().unwrap_or("").contains('x'),
        "{label:?}"
    );
    assert!(label.data_type.contains("char"), "{label:?}");
    assert!(parent.columns[0].primary_key && parent.columns[1].primary_key);
    assert!(!label.primary_key);
    let pk = parent
        .indexes
        .iter()
        .find(|i| i.primary)
        .expect("primary index");
    assert_eq!(pk.columns, ["a", "b"]);

    let child = s.describe_table(&table(&c)).await.unwrap();
    let names: Vec<_> = child.columns.iter().map(|c| c.name.as_str()).collect();
    assert_eq!(names, ["id", "a", "b", "note"]);
    assert!(
        child.columns[0].primary_key && child.columns[0].data_type.to_lowercase().contains("int"),
        "{:?}",
        child.columns[0]
    );
    assert!(child.columns[3].nullable);
    assert!(
        child.indexes[0].primary,
        "primary key listed first: {:?}",
        child.indexes
    );
    let note = child
        .indexes
        .iter()
        .find(|i| i.columns == ["note"])
        .expect("note index");
    assert!(note.unique && !note.primary);
    assert_eq!(child.foreign_keys.len(), 1);
    let fk = &child.foreign_keys[0];
    assert_eq!(fk.columns, ["a", "b"]);
    assert_eq!(fk.ref_table, p);
    assert_eq!(fk.ref_columns, ["a", "b"]);

    // A missing table is empty, not an error.
    let none = s.describe_table(&table("olv_no_such_table")).await.unwrap();
    assert!(none.columns.is_empty());

    run(s, &format!("drop table {c}")).await;
    run(s, &format!("drop table {p}")).await;
}
