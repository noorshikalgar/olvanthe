//! Sorting and filtering the rows a result holds, in Olvanthe (not on the
//! server). The rows never move: a view is the list of row numbers to show,
//! in order.
//!
//! The order is Olvanthe's, not the database's collation: numbers by value
//! (also decimals that arrive as text), text without regard to case, NULLs
//! last in both directions, ties in the order the server sent them.

use std::cmp::Ordering;

use olv_drivers::{Column, Value};

/// Sort by one column.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Sort {
    /// Data column.
    pub col: usize,
    pub descending: bool,
}

/// How a filter matches a cell.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FilterOp {
    /// The cell's text contains the words, ignoring case.
    #[default]
    Contains,
    /// The cell is exactly this (ignoring case; numbers by value).
    Equals,
    /// The cell's text starts with this, ignoring case.
    StartsWith,
    IsNull,
    NotNull,
}

impl FilterOp {
    pub const ALL: [FilterOp; 5] = [
        FilterOp::Contains,
        FilterOp::Equals,
        FilterOp::StartsWith,
        FilterOp::IsNull,
        FilterOp::NotNull,
    ];

    pub fn label(self) -> &'static str {
        match self {
            FilterOp::Contains => "contains",
            FilterOp::Equals => "equals",
            FilterOp::StartsWith => "starts with",
            FilterOp::IsNull => "is NULL",
            FilterOp::NotNull => "is not NULL",
        }
    }

    /// Takes a value to compare with.
    pub fn takes_text(self) -> bool {
        !matches!(self, FilterOp::IsNull | FilterOp::NotNull)
    }
}

/// Which rows to keep.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Filter {
    /// Data column; `None` = any column.
    pub col: Option<usize>,
    pub op: FilterOp,
    pub text: String,
}

impl Filter {
    /// Filters nothing out (an empty search box).
    pub fn is_empty(&self) -> bool {
        self.op.takes_text() && self.text.trim().is_empty()
    }

    fn matches(&self, row: &[Value], numeric: &[bool]) -> bool {
        let needle = self.text.trim().to_lowercase();
        let cell = |c: usize, v: &Value| -> bool {
            match self.op {
                FilterOp::IsNull => v.is_null(),
                FilterOp::NotNull => !v.is_null(),
                _ if v.is_null() => false,
                FilterOp::Contains => v.to_string().to_lowercase().contains(&needle),
                FilterOp::StartsWith => v.to_string().to_lowercase().starts_with(&needle),
                FilterOp::Equals => {
                    let text = v.to_string();
                    if numeric.get(c).copied().unwrap_or(false) || is_number(v) {
                        if let (Some(a), Some(b)) = (number_of(&text), number_of(&needle)) {
                            return a == b;
                        }
                    }
                    text.to_lowercase() == needle
                }
            }
        };
        match self.col {
            Some(c) => row.get(c).is_some_and(|v| cell(c, v)),
            None => row.iter().enumerate().any(|(c, v)| cell(c, v)),
        }
    }
}

fn is_number(v: &Value) -> bool {
    matches!(v, Value::Int(_) | Value::Float(_))
}

fn number_of(s: &str) -> Option<f64> {
    s.trim().parse::<f64>().ok().filter(|f| f.is_finite())
}

/// The rows to show, in order: kept by `filter`, ordered by `sort`. `None`
/// when neither applies (every row, as sent).
pub fn view(
    rows: &[Vec<Value>],
    columns: &[Column],
    filter: Option<&Filter>,
    sort: Option<Sort>,
) -> Option<Vec<u32>> {
    let filter = filter.filter(|f| !f.is_empty());
    if filter.is_none() && sort.is_none() {
        return None;
    }
    let numeric: Vec<bool> = columns.iter().map(|c| c.numeric).collect();
    let mut keep: Vec<u32> = match filter {
        Some(f) => (0..rows.len())
            .filter(|&i| f.matches(&rows[i], &numeric))
            .map(|i| i as u32)
            .collect(),
        None => (0..rows.len() as u32).collect(),
    };
    if let Some(s) = sort {
        let numeric = numeric.get(s.col).copied().unwrap_or(false);
        let keys: Vec<Key> = rows
            .iter()
            .map(|r| Key::of(r.get(s.col).unwrap_or(&Value::Null), numeric))
            .collect();
        // Stable: equal keys keep the server's order.
        keep.sort_by(|&a, &b| {
            let (ka, kb) = (&keys[a as usize], &keys[b as usize]);
            match (ka.is_null(), kb.is_null()) {
                (true, true) => Ordering::Equal,
                // NULLs last, whichever way.
                (true, false) => Ordering::Greater,
                (false, true) => Ordering::Less,
                (false, false) if s.descending => kb.cmp(ka),
                (false, false) => ka.cmp(kb),
            }
        });
    }
    Some(keep)
}

/// What a cell sorts by.
#[derive(Debug, PartialEq)]
enum Key {
    Null,
    /// Booleans and numbers, by value.
    Num(Decimal),
    /// Lower-cased text, then the text itself (so "a" and "A" keep an order).
    Text(String, String),
    Bytes(Vec<u8>),
}

impl Key {
    fn of(v: &Value, numeric: bool) -> Key {
        match v {
            Value::Null => Key::Null,
            Value::Bool(b) => Key::Num(Decimal::Float(*b as u8 as f64)),
            Value::Int(i) => Key::Num(Decimal::Float(*i as f64).or_exact_int(*i)),
            Value::Float(f) => Key::Num(Decimal::Float(*f)),
            // Decimals and big numbers arrive as text.
            Value::Text(s) if numeric => match Decimal::parse(s) {
                Some(d) => Key::Num(d),
                None => Key::Text(s.to_lowercase(), s.clone()),
            },
            Value::Text(s) => Key::Text(s.to_lowercase(), s.clone()),
            Value::Bytes(b) => Key::Bytes(b.clone()),
        }
    }

    fn is_null(&self) -> bool {
        matches!(self, Key::Null)
    }

    fn rank(&self) -> u8 {
        match self {
            Key::Null => 0,
            Key::Num(_) => 1,
            Key::Text(..) => 2,
            Key::Bytes(_) => 3,
        }
    }
}

impl Eq for Key {}

impl PartialOrd for Key {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Key {
    fn cmp(&self, other: &Self) -> Ordering {
        match (self, other) {
            (Key::Num(a), Key::Num(b)) => a.cmp(b),
            (Key::Text(la, a), Key::Text(lb, b)) => la.cmp(lb).then_with(|| a.cmp(b)),
            (Key::Bytes(a), Key::Bytes(b)) => a.cmp(b),
            // Mixed kinds in one column (SQLite): numbers, then text, then bytes.
            _ => self.rank().cmp(&other.rank()),
        }
    }
}

/// A number to sort by: exact for integers and plain decimal text of any
/// length (numeric(38)), else a float.
#[derive(Debug, PartialEq, Clone)]
enum Decimal {
    /// Sign, integer digits without leading zeros, fraction digits without
    /// trailing zeros.
    Exact {
        negative: bool,
        int: String,
        frac: String,
    },
    Float(f64),
}

impl Decimal {
    fn or_exact_int(self, i: i64) -> Decimal {
        Decimal::parse(&i.to_string()).unwrap_or(self)
    }

    fn parse(s: &str) -> Option<Decimal> {
        let t = s.trim();
        let (negative, body) = match t.strip_prefix('-') {
            Some(b) => (true, b),
            None => (false, t.strip_prefix('+').unwrap_or(t)),
        };
        let (int, frac) = body.split_once('.').unwrap_or((body, ""));
        let digits = |x: &str| x.bytes().all(|b| b.is_ascii_digit());
        if (int.is_empty() && frac.is_empty()) || !digits(int) || !digits(frac) {
            // 1e10, NaN, Infinity: as a float when it is one.
            return t
                .parse::<f64>()
                .ok()
                .filter(|f| !f.is_nan())
                .map(Decimal::Float);
        }
        let int = int.trim_start_matches('0').to_owned();
        let frac = frac.trim_end_matches('0').to_owned();
        // -0 is 0.
        let negative = negative && !(int.is_empty() && frac.is_empty());
        Some(Decimal::Exact {
            negative,
            int,
            frac,
        })
    }

    fn as_f64(&self) -> f64 {
        match self {
            Decimal::Float(f) => *f,
            Decimal::Exact {
                negative,
                int,
                frac,
            } => {
                let v: f64 = format!("{}.{}", if int.is_empty() { "0" } else { int }, frac)
                    .parse()
                    .unwrap_or(0.);
                if *negative {
                    -v
                } else {
                    v
                }
            }
        }
    }
}

impl Eq for Decimal {}

impl PartialOrd for Decimal {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Decimal {
    fn cmp(&self, other: &Self) -> Ordering {
        match (self, other) {
            (
                Decimal::Exact {
                    negative: na,
                    int: ia,
                    frac: fa,
                },
                Decimal::Exact {
                    negative: nb,
                    int: ib,
                    frac: fb,
                },
            ) => {
                let magnitude = ia
                    .len()
                    .cmp(&ib.len())
                    .then_with(|| ia.cmp(ib))
                    .then_with(|| fa.cmp(fb));
                match (na, nb) {
                    (false, false) => magnitude,
                    (true, true) => magnitude.reverse(),
                    (true, false) => Ordering::Less,
                    (false, true) => Ordering::Greater,
                }
            }
            _ => self.as_f64().total_cmp(&other.as_f64()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cols(numeric: &[bool]) -> Vec<Column> {
        numeric
            .iter()
            .enumerate()
            .map(|(i, &n)| {
                let mut c = Column::new(format!("c{i}"), if n { "numeric" } else { "text" });
                c.numeric = n;
                c
            })
            .collect()
    }

    fn rows(values: Vec<Value>) -> Vec<Vec<Value>> {
        values.into_iter().map(|v| vec![v]).collect()
    }

    fn sorted(rows: &[Vec<Value>], numeric: bool, descending: bool) -> Vec<String> {
        let order = view(
            rows,
            &cols(&[numeric]),
            None,
            Some(Sort { col: 0, descending }),
        )
        .unwrap();
        order
            .iter()
            .map(|&i| rows[i as usize][0].to_string())
            .collect()
    }

    #[test]
    fn numbers_by_value_and_nulls_last_both_ways() {
        let r = rows(vec![
            Value::Int(10),
            Value::Null,
            Value::Int(9),
            Value::Float(9.5),
            Value::Int(-3),
        ]);
        assert_eq!(sorted(&r, true, false), ["-3", "9", "9.5", "10", "NULL"]);
        assert_eq!(sorted(&r, true, true), ["10", "9.5", "9", "-3", "NULL"]);
    }

    #[test]
    fn decimals_as_text_sort_by_value_exactly() {
        let r = rows(
            [
                "10.50",
                "9",
                "-0.001",
                "123456789012345678901234567890.1",
                "123456789012345678901234567890.09",
                "0",
                "-12",
                "1e3",
            ]
            .map(|s| Value::Text(s.into()))
            .to_vec(),
        );
        assert_eq!(
            sorted(&r, true, false),
            [
                "-12",
                "-0.001",
                "0",
                "9",
                "10.50",
                "1e3",
                "123456789012345678901234567890.09",
                "123456789012345678901234567890.1"
            ]
        );
        // The same text in a text column sorts as text.
        assert_eq!(sorted(&r, false, false)[0], "-0.001");
    }

    #[test]
    fn text_ignores_case_and_ties_keep_the_servers_order() {
        let r: Vec<Vec<Value>> = [("b", 1), ("A", 2), ("a", 3), ("B", 4), ("a", 5)]
            .iter()
            .map(|(t, n)| vec![Value::Text((*t).into()), Value::Int(*n)])
            .collect();
        let order = view(
            &r,
            &cols(&[false, true]),
            None,
            Some(Sort {
                col: 0,
                descending: false,
            }),
        )
        .unwrap();
        let got: Vec<String> = order
            .iter()
            .map(|&i| format!("{}{}", r[i as usize][0], r[i as usize][1]))
            .collect();
        // "A" before "a" (case breaks the tie), the two "a" rows as sent.
        assert_eq!(got, ["A2", "a3", "a5", "B4", "b1"]);
    }

    #[test]
    fn mixed_kinds_and_bytes() {
        let r = rows(vec![
            Value::Bytes(vec![2]),
            Value::Text("x".into()),
            Value::Int(5),
            Value::Bytes(vec![1]),
            Value::Bool(true),
        ]);
        assert_eq!(sorted(&r, false, false), ["true", "5", "x", "0x01", "0x02"]);
    }

    #[test]
    fn filters() {
        let r: Vec<Vec<Value>> = vec![
            vec![Value::Int(1), Value::Text("Alice Smith".into())],
            vec![Value::Int(2), Value::Null],
            vec![Value::Int(10), Value::Text("bob".into())],
            vec![Value::Int(11), Value::Text("Smithers".into())],
        ];
        let c = cols(&[true, false]);
        let keep = |f: Filter| view(&r, &c, Some(&f), None).unwrap_or_else(|| (0..4).collect());
        let f = |col, op, text: &str| Filter {
            col,
            op,
            text: text.into(),
        };
        assert_eq!(keep(f(None, FilterOp::Contains, "SMITH")), [0, 3]);
        assert_eq!(keep(f(Some(1), FilterOp::StartsWith, "smith")), [3]);
        // Any column: "1" is in 1, 10 and 11.
        assert_eq!(keep(f(None, FilterOp::Contains, "1")), [0, 2, 3]);
        assert_eq!(keep(f(Some(0), FilterOp::Equals, "10.0")), [2], "by value");
        assert_eq!(keep(f(Some(1), FilterOp::Equals, "BOB")), [2]);
        assert_eq!(keep(f(Some(1), FilterOp::IsNull, "")), [1]);
        assert_eq!(keep(f(Some(1), FilterOp::NotNull, "")), [0, 2, 3]);
        // NULL never contains anything, not even "null".
        assert_eq!(
            keep(f(Some(1), FilterOp::Contains, "null")),
            Vec::<u32>::new()
        );
        // An empty box filters nothing.
        assert_eq!(
            view(&r, &c, Some(&f(None, FilterOp::Contains, "  ")), None),
            None
        );
        // Filter and sort together.
        let both = view(
            &r,
            &c,
            Some(&f(None, FilterOp::Contains, "1")),
            Some(Sort {
                col: 0,
                descending: true,
            }),
        );
        assert_eq!(both.unwrap(), [3, 2, 0]);
    }
}

#[cfg(test)]
mod bench {
    //! `cargo test --release -p olv-grid view_bench -- --ignored --nocapture`
    use super::*;

    #[test]
    #[ignore]
    fn view_bench() {
        let n = 200_000usize;
        let mut cols = vec![
            Column::new("id", "int8"),
            Column::new("name", "text"),
            Column::new("amount", "numeric"),
        ];
        cols[0].numeric = true;
        cols[2].numeric = true;
        let rows: Vec<Vec<Value>> = (0..n)
            .map(|i| {
                let k = (i * 7919) % n;
                vec![
                    Value::Int(k as i64),
                    Value::Text(format!("Customer {k:06} of Region {}", k % 97)),
                    Value::Text(format!("{}.{:02}", k % 100_000, k % 100)),
                ]
            })
            .collect();
        let time = |what: &str, f: &dyn Fn() -> Option<Vec<u32>>| {
            let t = std::time::Instant::now();
            let v = f();
            eprintln!(
                "{what}: {:?} ({} rows)",
                t.elapsed(),
                v.map_or(n, |v| v.len())
            );
        };
        let sort = |col| {
            Some(Sort {
                col,
                descending: false,
            })
        };
        time("sort int", &|| view(&rows, &cols, None, sort(0)));
        time("sort text", &|| view(&rows, &cols, None, sort(1)));
        time("sort decimal text", &|| view(&rows, &cols, None, sort(2)));
        let f = Filter {
            col: None,
            op: FilterOp::Contains,
            text: "region 42".into(),
        };
        time("filter any column", &|| view(&rows, &cols, Some(&f), None));
        time("filter + sort", &|| view(&rows, &cols, Some(&f), sort(1)));
    }
}
