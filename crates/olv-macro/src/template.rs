//! Export paths: `~/reports/revenue-{date}.csv`.

use std::collections::HashMap;
use std::path::PathBuf;

/// Expands `~` and `{date}` (2026-12-16), `{time}` (14-05-09),
/// `{datetime}` (2026-12-16_14-05-09) and `{name}` for any variable the
/// macro set with `set_var`. A relative path is under the home folder.
pub fn expand_path(
    raw: &str,
    vars: &HashMap<String, String>,
    home: Option<&std::path::Path>,
    now: chrono::NaiveDateTime,
) -> Result<PathBuf, String> {
    let mut out = String::new();
    let mut rest = raw;
    while let Some(open) = rest.find('{') {
        out.push_str(&rest[..open]);
        let after = &rest[open + 1..];
        let close = after
            .find('}')
            .ok_or_else(|| format!("unclosed {{ in path \"{raw}\""))?;
        let key = &after[..close];
        let value = match key {
            "date" => now.format("%Y-%m-%d").to_string(),
            "time" => now.format("%H-%M-%S").to_string(),
            "datetime" => now.format("%Y-%m-%d_%H-%M-%S").to_string(),
            k => vars.get(k).cloned().ok_or_else(|| {
                format!("\"{{{k}}}\" in the path is not set: set_var(\"{k}\", …) first")
            })?,
        };
        if value.contains(['/', '\\']) || value == ".." {
            return Err(format!("{{{key}}} would change folders: \"{value}\""));
        }
        out.push_str(&value);
        rest = &after[close + 1..];
    }
    out.push_str(rest);
    if out.trim().is_empty() {
        return Err("the export path is empty".into());
    }
    let home = home.map(|h| h.to_path_buf());
    let path = if let Some(tail) = out.strip_prefix("~/").or_else(|| out.strip_prefix("~\\")) {
        home.ok_or("no home folder for ~")?.join(tail)
    } else {
        let p = PathBuf::from(&out);
        if p.is_absolute() {
            p
        } else {
            home.ok_or("no home folder for a relative path")?.join(p)
        }
    };
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn now() -> chrono::NaiveDateTime {
        chrono::NaiveDate::from_ymd_opt(2026, 12, 16)
            .unwrap()
            .and_hms_opt(14, 5, 9)
            .unwrap()
    }

    #[test]
    fn dates_vars_and_home() {
        let home = std::path::Path::new("/home/u");
        let mut vars = HashMap::new();
        vars.insert("region".to_owned(), "eu".to_owned());
        let p = expand_path(
            "~/reports/rev-{region}-{date}.csv",
            &vars,
            Some(home),
            now(),
        )
        .unwrap();
        assert_eq!(p, home.join("reports/rev-eu-2026-12-16.csv"));
        let p = expand_path("out/{datetime}.md", &vars, Some(home), now()).unwrap();
        assert_eq!(p, home.join("out/2026-12-16_14-05-09.md"));
        assert!(expand_path("{nope}.csv", &vars, Some(home), now())
            .unwrap_err()
            .contains("set_var(\"nope\""));
        assert!(expand_path("{date.csv", &vars, Some(home), now()).is_err());
        vars.insert("bad".to_owned(), "../x".to_owned());
        assert!(expand_path("{bad}.csv", &vars, Some(home), now()).is_err());
    }
}
