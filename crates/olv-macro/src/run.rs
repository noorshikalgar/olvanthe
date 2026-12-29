//! Running a macro: the step functions a script calls, the run log, Stop.

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use rhai::{Array, Dynamic, Engine, EvalAltResult, Map, NativeCallContext, Position};

use crate::*;

/// How a run ended.
#[derive(Clone, Debug, PartialEq)]
pub enum Outcome {
    Finished {
        ms: u64,
    },
    Failed {
        error: String,
        line: Option<usize>,
        ms: u64,
    },
    Stopped {
        ms: u64,
    },
}

struct Runner {
    host: Arc<dyn Host>,
    emit: Arc<dyn Fn(Event) + Send + Sync>,
    stop: Stop,
    steps: usize,
    vars: HashMap<String, String>,
    /// Where each terminal's output starts for the next `wait_for`.
    marks: HashMap<u64, u64>,
    home: Option<std::path::PathBuf>,
}

type R<T> = Result<T, Box<EvalAltResult>>;

fn err<T>(msg: impl Into<String>, pos: Position) -> R<T> {
    Err(Box::new(EvalAltResult::ErrorRuntime(
        Dynamic::from(msg.into()),
        pos,
    )))
}

/// Runs one step: logs it, times it, and turns a failure into a script
/// error at the call's line. `f` returns the value and the log output.
fn step<T>(
    run: &Rc<RefCell<Runner>>,
    ctx: &NativeCallContext,
    name: &'static str,
    detail: String,
    f: impl FnOnce(&mut Runner) -> Result<(T, String), String>,
) -> R<T> {
    let pos = ctx.call_position();
    let (index, emit, stop) = {
        let mut r = run.borrow_mut();
        r.steps += 1;
        (r.steps - 1, r.emit.clone(), r.stop.clone())
    };
    if stop.stopped() {
        return Err(Box::new(EvalAltResult::ErrorTerminated(Dynamic::UNIT, pos)));
    }
    emit(Event::Step {
        index,
        name,
        detail,
        line: pos.line(),
    });
    let t = Instant::now();
    let result = f(&mut run.borrow_mut());
    let ms = t.elapsed().as_millis() as u64;
    match result {
        Ok((value, output)) => {
            emit(Event::StepDone {
                index,
                status: Status::Ok,
                ms,
                output,
            });
            Ok(value)
        }
        Err(e) => {
            let stopped = stop.stopped();
            emit(Event::StepDone {
                index,
                status: if stopped {
                    Status::Stopped
                } else {
                    Status::Failed
                },
                ms,
                output: e.clone(),
            });
            if stopped {
                Err(Box::new(EvalAltResult::ErrorTerminated(Dynamic::UNIT, pos)))
            } else {
                err(e, pos)
            }
        }
    }
}

fn to_dynamic(v: &Value) -> Dynamic {
    match v {
        Value::Null => Dynamic::UNIT,
        Value::Bool(b) => (*b).into(),
        Value::Int(i) => (*i).into(),
        Value::Float(f) => (*f).into(),
        Value::Text(s) => s.clone().into(),
        Value::Bytes(b) => Dynamic::from_blob(b.clone()),
    }
}

fn row_map(columns: &[Column], row: &[Value]) -> Map {
    columns
        .iter()
        .zip(row)
        .map(|(c, v)| (c.name.as_str().into(), to_dynamic(v)))
        .collect()
}

fn short(s: &str) -> String {
    let one = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if one.chars().count() > 80 {
        format!("{}…", one.chars().take(79).collect::<String>())
    } else {
        one
    }
}

fn result_word(sql: &str, d: &RowsData) -> String {
    // CREATE, ALTER, GRANT…: no rows to count.
    let first = sql
        .split_whitespace()
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    let schema = matches!(
        first.as_str(),
        "create" | "alter" | "drop" | "truncate" | "grant" | "revoke" | "comment" | "set"
    );
    match (d.affected, d.columns.is_empty()) {
        (_, true) if schema => "done".to_owned(),
        (Some(n), true) => format!("{} changed", rows_word(n)),
        _ if d.truncated => format!("first {} kept", rows_word(d.rows.len() as u64)),
        _ => rows_word(d.rows.len() as u64),
    }
}

/// How often `wait_for` looks at the terminal.
const POLL: Duration = Duration::from_millis(100);

fn wait_for(
    r: &mut Runner,
    t: &TermId,
    pattern: &str,
    secs: f64,
) -> Result<(String, String), String> {
    let re = regex::Regex::new(pattern).map_err(|e| format!("bad pattern: {e}"))?;
    let mark = match r.marks.get(&t.id) {
        Some(m) => *m,
        None => r.host.term_mark(t)?,
    };
    let secs = if secs.is_finite() && secs > 0.0 {
        secs
    } else {
        WAIT_DEFAULT_SECS
    };
    let until = Instant::now() + Duration::from_secs_f64(secs);
    loop {
        let text = r.host.term_text_since(t, mark)?;
        if let Some(m) = re.find(&text) {
            // The line it is on, for the log and the script.
            let start = text[..m.start()].rfind('\n').map_or(0, |i| i + 1);
            let end = text[m.end()..]
                .find('\n')
                .map_or(text.len(), |i| m.end() + i);
            let line = text[start..end].trim().to_owned();
            return Ok((line.clone(), short(&line)));
        }
        if r.stop.stopped() {
            return Err("stopped".into());
        }
        if Instant::now() >= until {
            return Err(format!(
                "\"{pattern}\" did not appear on {} within {secs} s",
                t.name
            ));
        }
        std::thread::sleep(POLL);
    }
}

fn export_rows(
    r: &mut Runner,
    rows: &Rows,
    format: &str,
    path: &str,
) -> Result<(String, String), String> {
    let format = format_named(format)?;
    if rows.0.truncated {
        return Err(format!(
            "this result was cut at {}: use save_query(db, sql, format, path) to write every row",
            rows_word(ROW_CAP as u64)
        ));
    }
    let dest = expand_path(
        path,
        &r.vars,
        r.home.as_deref(),
        chrono::Local::now().naive_local(),
    )?;
    if let Some(dir) = dest.parent() {
        std::fs::create_dir_all(dir)
            .map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
    }
    let n = olv_grid::export::save_rows(
        &dest,
        format,
        rows.0.columns.clone(),
        std::sync::Arc::new(rows.0.rows.clone()),
        None,
        &olv_grid::export::Progress::default(),
    )
    .map_err(|e| format!("cannot write {}: {e}", dest.display()))?;
    let shown = dest.display().to_string();
    Ok((shown, format!("{} → {}", rows_word(n), file_name(&dest))))
}

/// The log names the file; the step's detail has the folder.
fn file_name(p: &std::path::Path) -> String {
    p.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| p.display().to_string())
}

fn engine(run: Rc<RefCell<Runner>>) -> Engine {
    let mut e = Engine::new();
    // Security review 2026-12-29: a shared macro must not take the app down
    // or reach outside itself. Stop ends loops; these end runaway memory
    // (a string doubled in a loop is gigabytes before anyone presses Stop),
    // and `import "file"` may not load other scripts from disk.
    e.set_max_string_size(64 << 20)
        .set_max_array_size(5_000_000)
        .set_max_map_size(1_000_000)
        .set_max_call_levels(128)
        .set_module_resolver(rhai::module_resolvers::DummyModuleResolver::new());
    let stop = run.borrow().stop.clone();
    e.on_progress(move |_| stop.stopped().then_some(Dynamic::UNIT));
    let emit = run.borrow().emit.clone();
    e.on_print(move |s| emit(Event::Print(s.to_owned())));
    let emit = run.borrow().emit.clone();
    e.on_debug(move |s, _, _| emit(Event::Print(s.to_owned())));

    e.register_type_with_name::<ConnId>("Connection")
        .register_get("name", |c: &mut ConnId| c.name.clone())
        .register_fn("to_string", |c: &mut ConnId| {
            format!("Connection({})", c.name)
        });
    e.register_type_with_name::<TermId>("Terminal")
        .register_get("name", |t: &mut TermId| t.name.clone())
        .register_fn("to_string", |t: &mut TermId| {
            format!("Terminal({})", t.name)
        });
    e.register_type_with_name::<Rows>("Rows")
        .register_get("count", |r: &mut Rows| r.0.rows.len() as i64)
        .register_get("truncated", |r: &mut Rows| r.0.truncated)
        .register_get("affected", |r: &mut Rows| match r.0.affected {
            Some(n) => Dynamic::from(n as i64),
            None => Dynamic::UNIT,
        })
        .register_get("columns", |r: &mut Rows| -> Array {
            r.0.columns.iter().map(|c| c.name.clone().into()).collect()
        })
        .register_get("rows", |r: &mut Rows| -> Array {
            r.0.rows
                .iter()
                .map(|row| Dynamic::from_map(row_map(&r.0.columns, row)))
                .collect()
        })
        .register_indexer_get(|r: &mut Rows, i: i64| -> R<Map> {
            usize::try_from(i)
                .ok()
                .and_then(|i| r.0.rows.get(i))
                .map(|row| row_map(&r.0.columns, row))
                .ok_or_else(|| format!("row {i} of {}", r.0.rows.len()).into())
        })
        .register_fn("to_string", |r: &mut Rows| {
            format!("Rows({})", r.0.rows.len())
        });

    let r = run.clone();
    e.register_fn(
        "connect",
        move |ctx: NativeCallContext, name: &str| -> R<ConnId> {
            step(&r, &ctx, "connect", format!("\"{name}\""), |r| {
                let c = r.host.connect(name)?;
                let out = c.summary.clone();
                Ok((c, out))
            })
        },
    );
    let r = run.clone();
    e.register_fn(
        "run_sql",
        move |ctx: NativeCallContext, c: ConnId, sql: &str| -> R<Rows> {
            step(
                &r,
                &ctx,
                "run_sql",
                format!("{}: {}", c.name, short(sql)),
                |r| {
                    let d = r.host.run_sql(&c, sql)?;
                    let out = result_word(sql, &d);
                    Ok((Rows(Arc::new(d)), out))
                },
            )
        },
    );
    let r = run.clone();
    e.register_fn(
        "save",
        move |ctx: NativeCallContext, rows: Rows, format: &str, path: &str| -> R<String> {
            step(&r, &ctx, "save", format!("{format} → {path}"), |r| {
                export_rows(r, &rows, format, path)
            })
        },
    );
    let r = run.clone();
    e.register_fn(
        "save_query",
        move |ctx: NativeCallContext,
              c: ConnId,
              sql: &str,
              format: &str,
              path: &str|
              -> R<String> {
            step(
                &r,
                &ctx,
                "save_query",
                format!("{}: {} → {path}", c.name, short(sql)),
                |r| {
                    if !olv_sql::is_read_only(sql) {
                        return Err("save_query only runs reads (SELECT, WITH, SHOW…)".into());
                    }
                    let f = format_named(format)?;
                    let dest = expand_path(
                        path,
                        &r.vars,
                        r.home.as_deref(),
                        chrono::Local::now().naive_local(),
                    )?;
                    if let Some(dir) = dest.parent() {
                        std::fs::create_dir_all(dir)
                            .map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
                    }
                    let n = r.host.export_query(&c, sql, f, &dest)?;
                    let shown = dest.display().to_string();
                    Ok((shown, format!("{} → {}", rows_word(n), file_name(&dest))))
                },
            )
        },
    );
    let r = run.clone();
    e.register_fn(
        "open_terminal",
        move |ctx: NativeCallContext, name: &str| -> R<TermId> {
            step(&r, &ctx, "open_terminal", format!("\"{name}\""), |r| {
                let t = r.host.open_terminal(name)?;
                let mark = r.host.term_mark(&t)?;
                r.marks.insert(t.id, mark);
                Ok((t, String::new()))
            })
        },
    );
    let r = run.clone();
    e.register_fn(
        "run_shell",
        move |ctx: NativeCallContext, t: TermId, command: &str| -> R<()> {
            step(
                &r,
                &ctx,
                "run_shell",
                format!("{}: {}", t.name, short(command)),
                |r| {
                    // wait_for reads what this command prints, not what was there.
                    let mark = r.host.term_mark(&t)?;
                    r.marks.insert(t.id, mark);
                    r.host.term_write(&t, &format!("{command}\r"))?;
                    Ok(((), String::new()))
                },
            )
        },
    );
    for timed in [false, true] {
        let r = run.clone();
        let detail = |t: &TermId, p: &str| format!("{}: /{p}/", t.name);
        if timed {
            e.register_fn(
                "wait_for",
                move |ctx: NativeCallContext, t: TermId, p: &str, secs: Dynamic| -> R<String> {
                    let secs = secs
                        .as_float()
                        .or_else(|_| secs.as_int().map(|i| i as f64))
                        .map_err(|_| "wait_for: the timeout is a number of seconds")?;
                    step(&r, &ctx, "wait_for", detail(&t, p), |r| {
                        wait_for(r, &t, p, secs)
                    })
                },
            );
        } else {
            e.register_fn(
                "wait_for",
                move |ctx: NativeCallContext, t: TermId, p: &str| -> R<String> {
                    step(&r, &ctx, "wait_for", detail(&t, p), |r| {
                        wait_for(r, &t, p, WAIT_DEFAULT_SECS)
                    })
                },
            );
        }
    }
    for with_default in [false, true] {
        let r = run.clone();
        let f =
            move |ctx: NativeCallContext, q: &str, d: &str| -> R<String> {
                step(&r, &ctx, "prompt", format!("\"{}\"", short(q)), |r| match r
                    .host
                    .prompt(q, d)?
                {
                    Some(answer) => {
                        let out = format!("\"{}\"", short(&answer));
                        Ok((answer, out))
                    }
                    None => {
                        r.stop.stop();
                        Err("cancelled at the question".into())
                    }
                })
            };
        if with_default {
            e.register_fn("prompt", f);
        } else {
            e.register_fn("prompt", move |ctx: NativeCallContext, q: &str| {
                f(ctx, q, "")
            });
        }
    }
    let r = run.clone();
    e.register_fn(
        "set_var",
        move |ctx: NativeCallContext, name: &str, value: Dynamic| -> R<()> {
            let value = value.to_string();
            step(
                &r,
                &ctx,
                "set_var",
                format!("{name} = \"{}\"", short(&value)),
                |r| {
                    r.vars.insert(name.to_owned(), value);
                    Ok(((), String::new()))
                },
            )
        },
    );
    let r = run.clone();
    e.register_fn("get_var", move |name: &str| -> Dynamic {
        r.borrow()
            .vars
            .get(name)
            .map_or(Dynamic::UNIT, |v| v.clone().into())
    });
    let r = run.clone();
    e.register_fn(
        "notify",
        move |ctx: NativeCallContext, text: Dynamic| -> R<()> {
            let text = text.to_string();
            step(&r, &ctx, "notify", short(&text), |r| {
                r.host.notify(&text);
                Ok(((), String::new()))
            })
        },
    );
    for titled in [false, true] {
        let r = run.clone();
        let f = move |ctx: NativeCallContext, rows: Rows, title: &str| -> R<()> {
            step(
                &r,
                &ctx,
                "open_tab",
                format!("{} rows", rows.0.rows.len()),
                |r| {
                    r.host.open_tab(&rows, title)?;
                    Ok(((), String::new()))
                },
            )
        };
        if titled {
            e.register_fn("open_tab", f);
        } else {
            e.register_fn("open_tab", move |ctx: NativeCallContext, rows: Rows| {
                f(ctx, rows, "")
            });
        }
    }
    for with_msg in [false, true] {
        let r = run.clone();
        let f = move |ctx: NativeCallContext, ok: bool, msg: &str| -> R<()> {
            let what = if msg.is_empty() { "check" } else { msg };
            step(&r, &ctx, "assert", short(what), |_| {
                if ok {
                    Ok(((), String::new()))
                } else {
                    Err(format!("assert failed: {what}"))
                }
            })
        };
        if with_msg {
            e.register_fn("assert", f);
        } else {
            e.register_fn("assert", move |ctx: NativeCallContext, ok: bool| {
                f(ctx, ok, "")
            });
        }
    }
    e
}

/// Runs `script` to the end, a failure, or Stop. Call it on its own thread:
/// it blocks while steps run.
pub fn run(
    script: &str,
    host: Arc<dyn Host>,
    emit: Arc<dyn Fn(Event) + Send + Sync>,
    stop: Stop,
    home: Option<std::path::PathBuf>,
) -> Outcome {
    let t = Instant::now();
    let runner = Rc::new(RefCell::new(Runner {
        host,
        emit,
        stop: stop.clone(),
        steps: 0,
        vars: HashMap::new(),
        marks: HashMap::new(),
        home,
    }));
    let engine = engine(runner);
    let result = engine.run(script);
    let ms = t.elapsed().as_millis() as u64;
    match result {
        Ok(()) => Outcome::Finished { ms },
        Err(_) if stop.stopped() => Outcome::Stopped { ms },
        Err(e) => {
            let line = e.position().line();
            let error = match *e {
                EvalAltResult::ErrorRuntime(v, _) => v.to_string(),
                EvalAltResult::ErrorInFunctionCall(name, _, inner, _) => {
                    let inner_line = inner.position().line();
                    let msg = match *inner {
                        EvalAltResult::ErrorRuntime(v, _) => v.to_string(),
                        other => other.to_string(),
                    };
                    return Outcome::Failed {
                        error: format!("in {name}: {msg}"),
                        line: inner_line.or(line),
                        ms,
                    };
                }
                other => other.to_string(),
            };
            Outcome::Failed { error, line, ms }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    /// A host that remembers calls and answers from a script of its own.
    #[derive(Default)]
    struct Fake {
        calls: Mutex<Vec<String>>,
        screen: Mutex<String>,
        answer: Mutex<Option<String>>,
    }

    impl Host for Fake {
        fn connect(&self, name: &str) -> Result<ConnId, String> {
            self.calls.lock().unwrap().push(format!("connect {name}"));
            if name == "missing" {
                return Err("no connection named \"missing\"".into());
            }
            Ok(ConnId {
                id: 1,
                name: name.into(),
                summary: "Fake 1 · Local".into(),
            })
        }
        fn run_sql(&self, c: &ConnId, sql: &str) -> Result<RowsData, String> {
            self.calls
                .lock()
                .unwrap()
                .push(format!("sql {}: {sql}", c.name));
            if sql.starts_with("update") {
                return Ok(RowsData {
                    affected: Some(3),
                    ..Default::default()
                });
            }
            Ok(RowsData {
                columns: vec![Column::new("id", "int"), Column::new("name", "text")],
                rows: vec![
                    vec![Value::Int(1), Value::Text("a".into())],
                    vec![Value::Int(2), Value::Null],
                ],
                affected: None,
                truncated: sql.contains("huge"),
            })
        }
        fn export_query(
            &self,
            c: &ConnId,
            sql: &str,
            _: Format,
            path: &Path,
        ) -> Result<u64, String> {
            self.calls.lock().unwrap().push(format!(
                "export_query {}: {sql} → {}",
                c.name,
                path.display()
            ));
            Ok(7)
        }
        fn open_terminal(&self, name: &str) -> Result<TermId, String> {
            self.calls.lock().unwrap().push(format!("terminal {name}"));
            *self.screen.lock().unwrap() = "old ERROR line\n$ ".into();
            Ok(TermId {
                id: 9,
                name: name.into(),
            })
        }
        fn term_write(&self, _: &TermId, text: &str) -> Result<(), String> {
            self.calls.lock().unwrap().push(format!("type {text:?}"));
            let mut s = self.screen.lock().unwrap();
            s.push_str(text.trim_end());
            s.push_str("\nworker started\nERROR: queue full\n$ ");
            Ok(())
        }
        fn term_mark(&self, _: &TermId) -> Result<u64, String> {
            Ok(self.screen.lock().unwrap().len() as u64)
        }
        fn term_text_since(&self, _: &TermId, mark: u64) -> Result<String, String> {
            Ok(self.screen.lock().unwrap()[mark as usize..].to_owned())
        }
        fn prompt(&self, q: &str, _: &str) -> Result<Option<String>, String> {
            self.calls.lock().unwrap().push(format!("prompt {q}"));
            Ok(self.answer.lock().unwrap().clone())
        }
        fn notify(&self, text: &str) {
            self.calls.lock().unwrap().push(format!("notify {text}"));
        }
        fn open_tab(&self, rows: &Rows, title: &str) -> Result<(), String> {
            self.calls
                .lock()
                .unwrap()
                .push(format!("tab {title} {}", rows.0.rows.len()));
            Ok(())
        }
    }

    fn go(script: &str, host: Arc<Fake>) -> (Outcome, Vec<Event>) {
        let events = Arc::new(Mutex::new(Vec::new()));
        let sink = events.clone();
        let home = std::env::temp_dir();
        let out = run(
            script,
            host,
            Arc::new(move |e| sink.lock().unwrap().push(e)),
            Stop::default(),
            Some(home),
        );
        let ev = events.lock().unwrap().clone();
        (out, ev)
    }

    fn log(events: &[Event]) -> Vec<String> {
        events
            .iter()
            .map(|e| match e {
                Event::Step { name, detail, .. } => format!("{name} {detail}"),
                Event::StepDone { status, output, .. } => format!("  {status:?} {output}"),
                Event::Print(s) => format!("print {s}"),
            })
            .collect()
    }

    #[test]
    fn database_steps_log_and_feed_the_script() {
        let host = Arc::new(Fake::default());
        let (out, ev) = go(
            r#"
            let db = connect("local-pg");
            let r = run_sql(db, "select id, name from t");
            assert(r.count == 2, "two rows");
            assert(r.rows[0].name == "a");
            assert(r[1].name == (), "NULL is ()");
            assert(r.columns == ["id", "name"]);
            let u = db.run_sql("update t set x = 1");
            assert(u.affected == 3);
            set_var("who", db.name);
            print(`hello ${get_var("who")}`);
            notify(`${r.count} rows`);
            open_tab(r, "check");
            "#,
            host.clone(),
        );
        assert!(matches!(out, Outcome::Finished { .. }), "{out:?}");
        assert_eq!(
            log(&ev),
            [
                "connect \"local-pg\"",
                "  Ok Fake 1 · Local",
                "run_sql local-pg: select id, name from t",
                "  Ok 2 rows",
                "assert two rows",
                "  Ok ",
                "assert check",
                "  Ok ",
                "assert NULL is ()",
                "  Ok ",
                "assert check",
                "  Ok ",
                "run_sql local-pg: update t set x = 1",
                "  Ok 3 rows changed",
                "assert check",
                "  Ok ",
                "set_var who = \"local-pg\"",
                "  Ok ",
                "print hello local-pg",
                "notify 2 rows",
                "  Ok ",
                "open_tab 2 rows",
                "  Ok ",
            ]
        );
        let calls = host.calls.lock().unwrap().clone();
        assert!(calls.contains(&"notify 2 rows".to_string()));
        assert!(calls.contains(&"tab check 2".to_string()));
    }

    /// Security review 2026-12-29: a runaway macro fails, it does not eat
    /// the machine's memory, and it cannot load scripts from disk.
    #[test]
    fn a_runaway_or_importing_macro_fails() {
        let host = Arc::new(Fake::default());
        let (out, _) = go(r#"let s = "x"; loop { s += s; }"#, host.clone());
        assert!(matches!(out, Outcome::Failed { .. }), "{out:?}");
        let (out, _) = go(r#"import "other" as o;"#, host);
        assert!(matches!(out, Outcome::Failed { .. }), "{out:?}");
    }

    #[test]
    fn a_failing_step_stops_the_macro_at_its_line() {
        let host = Arc::new(Fake::default());
        let (out, ev) = go(
            "let a = 1;\nlet db = connect(\"missing\");\nnotify(\"never\");",
            host.clone(),
        );
        match out {
            Outcome::Failed { error, line, .. } => {
                assert_eq!(error, "no connection named \"missing\"");
                assert_eq!(line, Some(2));
            }
            other => panic!("{other:?}"),
        }
        assert!(matches!(
            ev.last(),
            Some(Event::StepDone {
                status: Status::Failed,
                ..
            })
        ));
        assert!(!host
            .calls
            .lock()
            .unwrap()
            .iter()
            .any(|c| c.contains("never")));

        let (out, _) = go("assert(1 > 2, \"one is more\");", Arc::new(Fake::default()));
        assert!(
            matches!(out, Outcome::Failed { ref error, .. } if error == "assert failed: one is more")
        );
        // A plain script error says what and where.
        let (out, _) = go("let x = 1;\nlet y = x.nope;", Arc::new(Fake::default()));
        assert!(
            matches!(out, Outcome::Failed { line: Some(2), .. }),
            "{out:?}"
        );
    }

    #[test]
    fn terminal_steps_wait_for_new_output_only() {
        let host = Arc::new(Fake::default());
        let (out, ev) = go(
            r#"
            let t = open_terminal("bastion-1");
            run_shell(t, "systemctl restart worker");
            let line = wait_for(t, "ERROR: \\w+", 2);
            assert(line == "ERROR: queue full", line);
            "#,
            host.clone(),
        );
        assert!(matches!(out, Outcome::Finished { .. }), "{out:?}");
        assert!(log(&ev).contains(&"  Ok ERROR: queue full".to_string()));
        assert!(host
            .calls
            .lock()
            .unwrap()
            .contains(&"type \"systemctl restart worker\\r\"".to_string()));

        // Text that was already on screen does not count.
        let (out, _) = go(
            "let t = open_terminal(\"b\");\nwait_for(t, \"ERROR\", 0.3);",
            Arc::new(Fake::default()),
        );
        assert!(
            matches!(out, Outcome::Failed { ref error, .. } if error.contains("did not appear on b within 0.3 s")),
            "{out:?}"
        );
    }

    #[test]
    fn exports_write_files_and_refuse_cut_results() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("out-{date}.csv");
        let host = Arc::new(Fake::default());
        let script = format!(
            "let db = connect(\"x\");\nlet r = run_sql(db, \"select 1\");\nlet p = save(r, \"csv\", {:?});\nset_var(\"p\", p);",
            path.display().to_string()
        );
        let (out, ev) = go(&script, host.clone());
        assert!(matches!(out, Outcome::Finished { .. }), "{out:?}");
        let today = chrono::Local::now().format("%Y-%m-%d").to_string();
        let file = dir.path().join(format!("out-{today}.csv"));
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            "id,name\r\n1,a\r\n2,\r\n"
        );
        assert!(log(&ev).iter().any(|l| l.starts_with("  Ok 2 rows → ")));

        let (out, _) = go(
            "let r = run_sql(connect(\"x\"), \"select huge\");\nsave(r, \"csv\", \"x.csv\");",
            Arc::new(Fake::default()),
        );
        assert!(
            matches!(out, Outcome::Failed { ref error, .. } if error.contains("save_query")),
            "{out:?}"
        );
        let (out, _) = go(
            "save_query(connect(\"x\"), \"delete from t\", \"csv\", \"x.csv\");",
            Arc::new(Fake::default()),
        );
        assert!(
            matches!(out, Outcome::Failed { ref error, .. } if error.contains("only runs reads"))
        );
        let (out, _) = go(
            "let r = run_sql(connect(\"x\"), \"select 1\");\nsave(r, \"xlsx\", \"x\");",
            Arc::new(Fake::default()),
        );
        assert!(
            matches!(out, Outcome::Failed { ref error, .. } if error.contains("unknown export format"))
        );
    }

    #[test]
    fn stop_ends_a_wait_and_cancel_at_a_prompt_stops() {
        let host = Arc::new(Fake::default());
        let stop = Stop::default();
        let s = stop.clone();
        let h: Arc<dyn Host> = host.clone();
        let th = std::thread::spawn(move || {
            run(
                "let t = open_terminal(\"b\");\nwait_for(t, \"never\", 60);",
                h,
                Arc::new(|_| {}),
                s,
                None,
            )
        });
        std::thread::sleep(Duration::from_millis(300));
        stop.stop();
        let out = th.join().unwrap();
        assert!(matches!(out, Outcome::Stopped { .. }), "{out:?}");

        // An endless loop stops too.
        let stop = Stop::default();
        let s = stop.clone();
        let th = std::thread::spawn(move || {
            run(
                "loop { let x = 1; }",
                Arc::new(Fake::default()),
                Arc::new(|_| {}),
                s,
                None,
            )
        });
        std::thread::sleep(Duration::from_millis(200));
        stop.stop();
        assert!(matches!(th.join().unwrap(), Outcome::Stopped { .. }));

        let host = Arc::new(Fake::default());
        let (out, _) = go("let n = prompt(\"How many?\");\nnotify(n);", host.clone());
        assert!(matches!(out, Outcome::Stopped { .. }), "{out:?}");
        let host = Arc::new(Fake::default());
        *host.answer.lock().unwrap() = Some("5".into());
        let (out, _) = go(
            "let n = prompt(\"How many?\", \"3\");\nnotify(n);",
            host.clone(),
        );
        assert!(matches!(out, Outcome::Finished { .. }));
        assert!(host.calls.lock().unwrap().contains(&"notify 5".to_string()));
    }
}
