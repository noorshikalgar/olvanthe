//! Dry run (MA-5): every step a macro contains, in order, without running
//! anything. It reads the script, so steps inside an `if` or a loop are
//! listed once each, whether or not they would run.

use rhai::{ASTNode, Expr, Stmt};

/// What a step does, for the dry-run list.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StepKind {
    Connect,
    /// A statement that only reads.
    Read,
    /// A statement that changes data or schema.
    Write,
    /// SQL built while running: it could write.
    MayWrite,
    /// A command on a terminal.
    Shell,
    /// Writes a file.
    File,
    /// Waits, asks or checks.
    Check,
    /// Shows something: a terminal, a tab, a notice.
    Show,
}

impl StepKind {
    pub fn word(self) -> &'static str {
        match self {
            StepKind::Connect => "connect",
            StepKind::Read => "reads",
            StepKind::Write => "writes",
            StepKind::MayWrite => "may write",
            StepKind::Shell => "shell",
            StepKind::File => "file",
            StepKind::Check => "check",
            StepKind::Show => "show",
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct DryStep {
    pub line: usize,
    pub name: String,
    /// The arguments as written: text when it is a literal, `…` otherwise.
    pub detail: String,
    pub kind: StepKind,
}

/// The step functions, and which argument holds the SQL or command when
/// called as `f(handle, …)` (one less as `handle.f(…)`).
const STEPS: &[(&str, StepKind)] = &[
    ("connect", StepKind::Connect),
    ("run_sql", StepKind::Read),
    ("save", StepKind::File),
    ("save_query", StepKind::File),
    ("open_terminal", StepKind::Connect),
    ("run_shell", StepKind::Shell),
    ("wait_for", StepKind::Check),
    ("prompt", StepKind::Check),
    ("assert", StepKind::Check),
    ("set_var", StepKind::Check),
    ("notify", StepKind::Show),
    ("open_tab", StepKind::Show),
];

fn literal(e: &Expr) -> Option<String> {
    match e {
        Expr::StringConstant(s, ..) => Some(s.to_string()),
        Expr::IntegerConstant(i, ..) => Some(i.to_string()),
        Expr::FloatConstant(f, ..) => Some(f.to_string()),
        Expr::BoolConstant(b, ..) => Some(b.to_string()),
        _ => None,
    }
}

fn shown(e: &Expr) -> String {
    match e {
        Expr::StringConstant(s, ..) => format!("\"{s}\""),
        Expr::Variable(v, ..) => v.1.to_string(),
        other => literal(other).unwrap_or_else(|| "…".into()),
    }
}

/// Lists the steps of `script`, or the parse error with its line.
pub fn dry_run(script: &str) -> Result<Vec<DryStep>, String> {
    let engine = rhai::Engine::new_raw();
    let ast = engine.compile(script).map_err(|e| match e.1.line() {
        Some(l) => format!("line {l}: {}", e.0),
        None => e.0.to_string(),
    })?;
    let mut steps = Vec::new();
    ast.walk(&mut |path: &[ASTNode]| {
        let (call, pos, method) = match path.last() {
            Some(ASTNode::Expr(Expr::FnCall(c, pos))) => (c, *pos, false),
            Some(ASTNode::Expr(Expr::MethodCall(c, pos))) => (c, *pos, true),
            Some(ASTNode::Stmt(Stmt::FnCall(c, pos))) => (c, *pos, false),
            _ => return true,
        };
        let Some((name, kind)) = STEPS.iter().find(|(n, _)| *n == call.name.as_str()) else {
            return true;
        };
        let args: Vec<&Expr> = call.args.iter().collect();
        // The handle comes first unless it is the method's object.
        let skip = usize::from(
            !method
                && matches!(
                    *name,
                    "run_sql" | "save_query" | "run_shell" | "wait_for" | "save" | "open_tab"
                ),
        );
        let main = args.get(skip).copied();
        let kind = match *name {
            "run_sql" | "save_query" => match main.and_then(literal) {
                Some(sql) if olv_sql::is_read_only(&sql) => StepKind::Read,
                Some(_) if *name == "save_query" => StepKind::File,
                Some(_) => StepKind::Write,
                None => StepKind::MayWrite,
            },
            _ => *kind,
        };
        let detail = args.iter().map(|a| shown(a)).collect::<Vec<_>>().join(", ");
        steps.push(DryStep {
            line: pos.line().unwrap_or(0),
            name: (*name).to_owned(),
            detail,
            kind,
        });
        true
    });
    steps.sort_by_key(|s| s.line);
    Ok(steps)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lists_every_step_with_what_it_does() {
        let steps = dry_run(
            r#"//! demo
let pg = connect("prod-orders");
let r = run_sql(pg, "select count(*) as stuck from orders where status = 'stuck'");
if r.rows[0].stuck > 0 {
    notify(`${r.rows[0].stuck} stuck orders`);
    open_tab(r);
}
pg.run_sql("update orders set status = 'retry' where status = 'stuck'");
let q = "delete from t";
run_sql(pg, q);
let t = open_terminal("bastion-1");
run_shell(t, "tail -n 200 /var/log/worker.log");
wait_for(t, "ERROR", 10);
save(r, "csv", "~/reports/{date}.csv");
"#,
        )
        .unwrap();
        let got: Vec<(usize, &str, StepKind)> = steps
            .iter()
            .map(|s| (s.line, s.name.as_str(), s.kind))
            .collect();
        assert_eq!(
            got,
            [
                (2, "connect", StepKind::Connect),
                (3, "run_sql", StepKind::Read),
                (5, "notify", StepKind::Show),
                (6, "open_tab", StepKind::Show),
                (8, "run_sql", StepKind::Write),
                (10, "run_sql", StepKind::MayWrite),
                (11, "open_terminal", StepKind::Connect),
                (12, "run_shell", StepKind::Shell),
                (13, "wait_for", StepKind::Check),
                (14, "save", StepKind::File),
            ]
        );
        assert_eq!(steps[0].detail, "\"prod-orders\"");
        assert_eq!(steps[5].detail, "pg, q");
        assert_eq!(steps[2].detail, "…");
    }

    #[test]
    fn steps_inside_functions_count_and_errors_name_the_line() {
        let steps =
            dry_run("fn check(db) {\n  run_sql(db, \"select 1\")\n}\ncheck(connect(\"x\"));")
                .unwrap();
        let names: Vec<&str> = steps.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, ["run_sql", "connect"]);
        assert!(dry_run("let x = ;").unwrap_err().starts_with("line 1:"));
    }
}
