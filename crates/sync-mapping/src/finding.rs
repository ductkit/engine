//! Findings, their text form, and "did you mean".

use std::fmt;

use serde::Serialize;

/// The maximum width of the text form.
pub(crate) const WIDTH: usize = 100;

/// The stable code of a finding (design section 6.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize)]
pub enum Code {
    M001,
    M002,
    M003,
    M004,
    M005,
    M006,
    M007,
    M008,
    M009,
    M010,
    M011,
    M101,
    M102,
    M103,
    M104,
    M105,
    M106,
    M201,
    M202,
    M301,
    M302,
    M303,
    M401,
    D001,
    D002,
    D101,
    D102,
    D103,
    D104,
    D105,
    D106,
    D107,
    D201,
    D301,
    D302,
    D401,
    D402,
}

impl fmt::Display for Code {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(self, f)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Level {
    Error,
    Warning,
}

impl fmt::Display for Level {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Level::Error => "error",
            Level::Warning => "warning",
        })
    }
}

/// The code of a fix: an SQL statement or a line of the mapping.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", content = "text", rename_all = "lowercase")]
pub enum FixCode {
    Sql(String),
    Mapping(String),
}

impl FixCode {
    pub fn text(&self) -> &str {
        match self {
            FixCode::Sql(s) | FixCode::Mapping(s) => s,
        }
    }
}

/// One way to fix a finding.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Fix {
    /// What to do, as a sentence: "Change the type of the column ... in the mapping:".
    pub text: String,
    /// The SQL statement or the mapping line to use.
    pub code: Option<FixCode>,
}

impl Fix {
    pub(crate) fn text(text: impl Into<String>) -> Fix {
        Fix {
            text: text.into(),
            code: None,
        }
    }

    pub(crate) fn sql(text: impl Into<String>, sql: impl Into<String>) -> Fix {
        Fix {
            text: text.into(),
            code: Some(FixCode::Sql(sql.into())),
        }
    }

    pub(crate) fn mapping(text: impl Into<String>, line: impl Into<String>) -> Fix {
        Fix {
            text: text.into(),
            code: Some(FixCode::Mapping(line.into())),
        }
    }
}

/// One problem that a check found.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Finding {
    pub code: Code,
    pub level: Level,
    /// The table, as "schema.table".
    pub table: Option<String>,
    pub column: Option<String>,
    /// What is wrong, in one sentence.
    pub title: String,
    /// The facts, as (label, value). A value can have more than one line.
    pub facts: Vec<(String, String)>,
    /// Why it is a problem. Paragraphs are separated by an empty line.
    pub explanation: String,
    /// The fixes, recommended first.
    pub fixes: Vec<Fix>,
    /// The sort key: the position of the table in the mapping and of the column in the table.
    #[serde(skip)]
    pub(crate) order: (usize, usize),
}

impl Finding {
    pub(crate) fn new(code: Code, level: Level, title: impl Into<String>) -> Finding {
        Finding {
            code,
            level,
            table: None,
            column: None,
            title: title.into(),
            facts: Vec::new(),
            explanation: String::new(),
            fixes: Vec::new(),
            order: (0, 0),
        }
    }

    pub(crate) fn error(code: Code, title: impl Into<String>) -> Finding {
        Finding::new(code, Level::Error, title)
    }

    pub(crate) fn warning(code: Code, title: impl Into<String>) -> Finding {
        Finding::new(code, Level::Warning, title)
    }

    pub(crate) fn fact(mut self, label: &str, value: impl Into<String>) -> Finding {
        self.facts.push((label.to_string(), value.into()));
        self
    }

    pub(crate) fn explain(mut self, text: impl Into<String>) -> Finding {
        let text = text.into();
        if self.explanation.is_empty() {
            self.explanation = text;
        } else {
            self.explanation.push_str("\n\n");
            self.explanation.push_str(&text);
        }
        self
    }

    pub(crate) fn fix(mut self, fix: Fix) -> Finding {
        self.fixes.push(fix);
        self
    }
}

/// A fact value with a note in a second column, as in "billing.customers   (Stripe object: customer)".
pub(crate) fn with_note(value: &str, note: &str) -> String {
    if note.is_empty() {
        value.to_string()
    } else if value.chars().count() >= 24 {
        format!("{value}\n{:24} {note}", "")
    } else {
        format!("{value:<24} {note}")
    }
}

impl fmt::Display for Finding {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut out = String::new();
        let head = format!("{}[{}]: ", self.level, self.code);
        out.push_str(&wrap(&self.title, &head, &" ".repeat(head.len())));
        if !self.facts.is_empty() {
            out.push('\n');
            for (label, value) in &self.facts {
                for (i, line) in value.split('\n').enumerate() {
                    let label = if i == 0 { label.as_str() } else { "" };
                    let first = format!("  {label:<9}");
                    let line = format!("{first}{line}");
                    if line.chars().count() <= WIDTH {
                        out.push_str(line.trim_end());
                        out.push('\n');
                    } else {
                        // Keep the leading spaces of the value (they align a marker), and wrap
                        // the rest under the start of the value.
                        let value = &line[first.len()..];
                        let indent = value.len() - value.trim_start().len();
                        let lead = format!("{first}{}", &value[..indent]);
                        out.push_str(&wrap(
                            value.trim_start(),
                            &lead,
                            &" ".repeat(lead.chars().count()),
                        ));
                    }
                }
            }
        }
        if !self.explanation.is_empty() {
            for paragraph in self.explanation.split("\n\n") {
                out.push('\n');
                out.push_str(&wrap(paragraph, "  ", "  "));
            }
        }
        match self.fixes.as_slice() {
            [] => {}
            [fix] => {
                out.push('\n');
                out.push_str(&wrap(
                    &format!("To fix this, {}", lower_first(&fix.text)),
                    "  ",
                    "  ",
                ));
                if let Some(code) = &fix.code {
                    push_code(&mut out, code.text(), 4);
                }
            }
            fixes => {
                out.push_str("\n  To fix this, do one of these:\n");
                for (i, fix) in fixes.iter().enumerate() {
                    out.push_str(&wrap(&fix.text, &format!("    {}. ", i + 1), "       "));
                    if let Some(code) = &fix.code {
                        push_code(&mut out, code.text(), 9);
                    }
                }
            }
        }
        f.write_str(out.trim_end_matches('\n'))
    }
}

fn push_code(out: &mut String, code: &str, indent: usize) {
    for line in code.lines() {
        if line.is_empty() {
            out.push('\n');
        } else {
            out.push_str(&format!("{:indent$}{line}\n", ""));
        }
    }
}

/// Lowercases the first letter of a sentence, unless the first word is an acronym.
fn lower_first(text: &str) -> String {
    let mut chars = text.chars();
    match (chars.next(), chars.next()) {
        (Some(a), Some(b)) if a.is_uppercase() && b.is_lowercase() => a
            .to_lowercase()
            .chain(text[a.len_utf8()..].chars())
            .collect(),
        _ => text.to_string(),
    }
}

/// Wraps a paragraph at `WIDTH`. The first line starts with `first`, the other lines with
/// `rest`. A line break in the paragraph is kept. Each line ends with a line break.
pub(crate) fn wrap(paragraph: &str, first: &str, rest: &str) -> String {
    let mut out = String::new();
    let mut prefix = first;
    for hard in paragraph.split('\n') {
        let mut line = String::from(prefix);
        let mut empty = true;
        for word in hard.split(' ').filter(|w| !w.is_empty()) {
            if !empty && line.chars().count() + 1 + word.chars().count() > WIDTH {
                out.push_str(&line);
                out.push('\n');
                line = String::from(rest);
                empty = true;
            }
            if !empty {
                line.push(' ');
            }
            line.push_str(word);
            empty = false;
        }
        out.push_str(line.trim_end());
        out.push('\n');
        prefix = rest;
    }
    out
}

/// The result of a check: all its findings, sorted.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Report {
    /// The tables that the check looked at, as "schema.table", in mapping order.
    pub tables: Vec<String>,
    /// Sorted: by table, then by column order, then errors first.
    pub findings: Vec<Finding>,
}

impl Report {
    pub fn has_errors(&self) -> bool {
        self.findings.iter().any(|f| f.level == Level::Error)
    }

    pub fn errors_for<'a>(&'a self, table: &'a str) -> impl Iterator<Item = &'a Finding> + 'a {
        self.findings
            .iter()
            .filter(move |f| f.level == Level::Error && f.table.as_deref() == Some(table))
    }

    /// Sorts the findings: by table, then by column order, then errors first, then by code.
    pub(crate) fn sort(&mut self) {
        self.findings.sort_by_key(|f| (f.order, f.level, f.code));
    }
}

/// "1 error", "2 errors".
pub(crate) fn plural(n: usize, word: &str) -> String {
    if n == 1 {
        format!("1 {word}")
    } else {
        format!("{n} {word}s")
    }
}

/// "2 errors, 1 warning", "1 warning", or `None` when both are zero.
fn counts(errors: usize, warnings: usize, and: &str) -> Option<String> {
    match (errors, warnings) {
        (0, 0) => None,
        (e, 0) => Some(plural(e, "error")),
        (0, w) => Some(plural(w, "warning")),
        (e, w) => Some(format!(
            "{}{and}{}",
            plural(e, "error"),
            plural(w, "warning")
        )),
    }
}

impl fmt::Display for Report {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for finding in &self.findings {
            writeln!(f, "{finding}\n")?;
        }
        let count = |table: Option<&str>, level: Level| {
            self.findings
                .iter()
                .filter(|x| x.level == level && (table.is_none() || x.table.as_deref() == table))
                .count()
        };
        let width = self
            .tables
            .iter()
            .map(|t| t.chars().count())
            .max()
            .unwrap_or(0)
            + 3;
        let mut with_findings = 0;
        for table in &self.tables {
            let line = counts(
                count(Some(table), Level::Error),
                count(Some(table), Level::Warning),
                ", ",
            );
            if line.is_some() {
                with_findings += 1;
            }
            writeln!(f, "{table:<width$}{}", line.as_deref().unwrap_or("OK"))?;
        }
        if !self.tables.is_empty() {
            writeln!(f)?;
        }
        let n = self.tables.len();
        let tables = if n == 1 { "table" } else { "tables" };
        match counts(
            count(None, Level::Error),
            count(None, Level::Warning),
            " and ",
        ) {
            None if n == 0 => write!(f, "Found no problems."),
            None => write!(f, "Found no problems in {}.", plural(n, "table")),
            Some(c) if with_findings == 0 => write!(f, "Found {c}."),
            Some(c) => write!(f, "Found {c} in {with_findings} of {n} {tables}."),
        }
    }
}

/// The edit distance (Levenshtein) between two strings.
pub(crate) fn edit_distance(a: &str, b: &str) -> usize {
    let b: Vec<char> = b.chars().collect();
    let mut row: Vec<usize> = (0..=b.len()).collect();
    for (i, ca) in a.chars().enumerate() {
        let mut prev = row[0];
        row[0] = i + 1;
        for (j, cb) in b.iter().enumerate() {
            let cur = row[j + 1];
            row[j + 1] = if ca == *cb {
                prev
            } else {
                1 + prev.min(cur).min(row[j])
            };
            prev = cur;
        }
    }
    row[b.len()]
}

/// The names in `known` that are close to `name`, closest first (at most three).
pub(crate) fn similar<'a>(name: &str, known: &'a [String]) -> Vec<&'a str> {
    let limit = (name.chars().count() / 3).max(2);
    let mut close: Vec<(usize, &str)> = known
        .iter()
        .map(|k| (edit_distance(name, k), k.as_str()))
        .filter(|(d, _)| *d <= limit)
        .collect();
    close.sort();
    close.into_iter().take(3).map(|(_, k)| k).collect()
}

/// "Did you mean ...?" for an unknown name, or the list of all the known names when no name is
/// close. `what` names the known names, for example "the fields of \"customer\"".
pub(crate) fn did_you_mean(name: &str, known: &[String], what: &str) -> String {
    let close = similar(name, known);
    let quoted = |names: &[&str]| -> String {
        let q: Vec<String> = names.iter().map(|n| format!("\"{n}\"")).collect();
        match q.as_slice() {
            [] => String::new(),
            [one] => one.clone(),
            [rest @ .., last] => format!("{} or {last}", rest.join(", ")),
        }
    };
    if !close.is_empty() {
        format!("Did you mean {}?", quoted(&close))
    } else if known.is_empty() {
        format!("There are no {what}.")
    } else {
        let all: Vec<&str> = known.iter().map(String::as_str).collect();
        format!("These are {what}: {}.", all.join(", "))
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::disallowed_methods, reason = "tests start their own tasks")]

    use super::*;

    #[test]
    fn edit_distance_counts_edits() {
        assert_eq!(edit_distance("emial", "email"), 2);
        assert_eq!(edit_distance("", "abc"), 3);
        assert_eq!(edit_distance("same", "same"), 0);
        assert_eq!(edit_distance("kitten", "sitting"), 3);
    }

    #[test]
    fn similar_gives_close_names_closest_first() {
        let known: Vec<String> = ["email", "emails", "name", "metadata"]
            .map(String::from)
            .into();
        assert_eq!(similar("emai", &known), vec!["email", "emails"]);
        assert_eq!(similar("emial", &known), vec!["email"]);
        assert!(similar("zzzzzzzzz", &known).is_empty());
    }

    #[test]
    fn did_you_mean_lists_all_names_when_none_is_close() {
        let known: Vec<String> = ["id", "seq"].map(String::from).into();
        assert_eq!(did_you_mean("sek", &known, "x"), "Did you mean \"seq\"?");
        assert_eq!(
            did_you_mean("zzzzzzzzzz", &known, "the system columns"),
            "These are the system columns: id, seq."
        );
    }

    #[test]
    fn wrap_breaks_at_the_width_and_keeps_line_breaks() {
        let words = vec!["word"; 30].join(" ");
        let out = wrap(&words, "  ", "  ");
        assert!(out.lines().all(|l| l.chars().count() <= WIDTH));
        assert_eq!(out.lines().count(), 2);
        assert_eq!(wrap("a\nb", "1 ", "  "), "1 a\n  b\n");
    }

    #[test]
    fn the_text_form_has_title_facts_explanation_and_fixes() {
        let f = Finding::error(Code::M301, "the title")
            .fact(
                "table",
                with_note("billing.customers", "(Stripe object: customer)"),
            )
            .fact("column", "c")
            .explain("Why.")
            .fix(Fix::text("Do this."))
            .fix(Fix::sql("Run this SQL:", "SELECT 1;"));
        let expected = "error[M301]: the title

  table    billing.customers        (Stripe object: customer)
  column   c

  Why.

  To fix this, do one of these:
    1. Do this.
    2. Run this SQL:
         SELECT 1;";
        assert_eq!(f.to_string(), expected);
        let one = Finding::warning(Code::M202, "t").fix(Fix::sql("Run this SQL:", "SELECT 1;"));
        assert_eq!(
            one.to_string(),
            "warning[M202]: t\n\n  To fix this, run this SQL:\n    SELECT 1;"
        );
    }

    #[test]
    fn the_report_ends_with_a_summary() {
        let mut r = Report {
            tables: vec!["billing.customers".into(), "billing.invoices".into()],
            findings: vec![],
        };
        assert_eq!(
            r.to_string(),
            "billing.customers   OK\nbilling.invoices    OK\n\nFound no problems in 2 tables."
        );
        let mut e = Finding::error(Code::M301, "e");
        e.table = Some("billing.customers".into());
        let mut w = e.clone();
        w.level = Level::Warning;
        r.findings = vec![w, e.clone(), e];
        r.sort();
        assert_eq!(r.findings[0].level, Level::Error);
        assert!(r.to_string().ends_with(
            "billing.customers   2 errors, 1 warning\nbilling.invoices    OK\n\nFound 2 errors and 1 warning in 1 of 2 tables."
        ));
        assert!(r.has_errors());
        assert_eq!(r.errors_for("billing.customers").count(), 2);
    }
}
