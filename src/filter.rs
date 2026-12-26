//! The search language, close to the one WizTree users know.
//!
//! ```text
//! *.mp3|*.wav holiday      either extension, and "holiday" in the name
//! !*.log                   everything but logs
//! >=500m <2g               logical size          a>1g   allocated size
//! <2020/01/01 >=today-7    modified date         >now-2h
//! =folder >1g              folders over 1 GB     =file  =link  =hardlink
//! "two words"              a term with spaces
//! node_modules/            a separator matches against the full path
//! re:\d{4}-\d{2}\.csv$     regular expression
//! namelen>100 pathlen>260  length in characters
//! ```

use anyhow::{bail, Context, Result};
use chrono::{Local, NaiveDate, TimeZone};
use rayon::prelude::*;
use regex::bytes;

use crate::tree::{Id, Tree, DELETED, DIR, HARDLINK, LINK};

#[derive(Clone, Copy, Debug, PartialEq)]
enum Op {
    Lt,
    Le,
    Gt,
    Ge,
    Eq,
}

impl Op {
    /// Compares with a value that may span a range, as a day does: `[from, to]`.
    fn test<T: PartialOrd>(self, v: T, from: T, to: T) -> bool {
        match self {
            Op::Lt => v < from,
            Op::Le => v <= to,
            Op::Gt => v > to,
            Op::Ge => v >= from,
            Op::Eq => v >= from && v <= to,
        }
    }
}

#[derive(Debug)]
enum Test {
    Name(bytes::Regex),
    Path(bytes::Regex),
    Size(Op, u64),
    Alloc(Op, u64),
    Date(Op, i64, i64),
    NameLen(Op, u64),
    PathLen(Op, u64),
    /// Any of these flags; the second says whether they must be there or not.
    Kind(u16, bool),
}

/// All the terms must match; a term matches when any of its alternatives does.
#[derive(Debug, Default)]
pub struct Filter {
    terms: Vec<(bool, Vec<Test>)>,
}

/// A pattern with `*` and `?` as a regular expression, ignoring case. `whole` anchors it.
pub fn glob(p: &str, whole: bool) -> regex::Regex {
    regex::Regex::new(&glob_text(p, whole)).expect("escaped pattern")
}

fn glob_text(p: &str, whole: bool) -> String {
    let mut s = String::from("(?is)");
    if whole {
        s.push('^');
    }
    for c in p.chars() {
        match c {
            '*' => s.push_str(".*"),
            '?' => s.push('.'),
            // Either separator, whatever the system of the scan.
            '/' | '\\' => s.push_str(r"[/\\]"),
            c => s.push_str(&regex::escape(c.encode_utf8(&mut [0; 4]))),
        }
    }
    if whole {
        s.push('$');
    }
    s
}

/// Splits on `sep` outside double quotes, keeping the quotes.
fn split(s: &str, sep: char) -> Vec<String> {
    let mut out = vec![String::new()];
    let mut quoted = false;
    for c in s.chars() {
        if c == '"' {
            quoted = !quoted;
        }
        if c == sep && !quoted {
            out.push(String::new());
        } else {
            out.last_mut().unwrap().push(c);
        }
    }
    out.retain(|t| !t.is_empty());
    out
}

impl Filter {
    pub fn new(text: &str) -> Result<Filter> {
        let mut terms = Vec::new();
        // A regular expression may contain spaces and bars: it takes the rest of the line.
        let (text, re) = match text.find("re:") {
            Some(i) if i == 0 || matches!(text.as_bytes()[i - 1], b' ' | b'!') => {
                let no = text[..i].ends_with('!');
                (&text[..i - usize::from(no)], Some((no, &text[i + 3..])))
            }
            _ => (text, None),
        };
        for t in split(text, ' ') {
            let (no, t) = match t.strip_prefix('!') {
                Some(rest) => (true, rest.to_string()),
                None => (false, t),
            };
            let tests: Vec<Test> = split(&t, '|')
                .iter()
                .map(|a| test(a).with_context(|| format!("in `{a}`")))
                .collect::<Result<_>>()?;
            if !tests.is_empty() {
                terms.push((no, tests));
            }
        }
        if let Some((no, re)) = re {
            let re = bytes::RegexBuilder::new(re.trim_end())
                .case_insensitive(true)
                .build()?;
            terms.push((no, vec![Test::Name(re)]));
        }
        Ok(Filter { terms })
    }

    pub fn is_empty(&self) -> bool {
        self.terms.is_empty()
    }

    pub fn matches(&self, t: &Tree, id: Id) -> bool {
        let mut path = None;
        self.terms.iter().all(|(no, tests)| {
            tests.iter().any(|x| {
                let n = t.node(id);
                match x {
                    Test::Name(r) => r.is_match(t.name_bytes(id)),
                    Test::Path(r) => {
                        let p = path.get_or_insert_with(|| {
                            let mut p = t.path(id);
                            // `x/` finds the folder x itself too.
                            if n.is_dir() && !p.ends_with(t.sep) {
                                p.push(t.sep);
                            }
                            p
                        });
                        r.is_match(p.as_bytes())
                    }
                    Test::Size(op, v) => op.test(n.size, *v, *v),
                    Test::Alloc(op, v) => op.test(n.alloc, *v, *v),
                    Test::Date(op, a, b) => op.test(n.mtime, *a, *b),
                    Test::NameLen(op, v) => op.test(t.name(id).chars().count() as u64, *v, *v),
                    Test::PathLen(op, v) => op.test(t.path(id).chars().count() as u64, *v, *v),
                    Test::Kind(f, on) => n.has(*f) == *on,
                }
            }) != *no
        })
    }

    /// The matching items, in tree order.
    pub fn select(&self, t: &Tree) -> Vec<Id> {
        t.ids()
            .into_par_iter()
            .skip(1)
            .filter(|&i| !t.node(i).has(DELETED) && self.matches(t, i))
            .collect()
    }
}

fn test(a: &str) -> Result<Test> {
    if let Some(q) = a.strip_prefix('"') {
        return pattern(q.trim_end_matches('"'));
    }
    match a.to_lowercase().as_str() {
        "=folder" => return Ok(Test::Kind(DIR, true)),
        "=file" => return Ok(Test::Kind(DIR, false)),
        "=link" => return Ok(Test::Kind(LINK, true)),
        "=hardlink" => return Ok(Test::Kind(HARDLINK, true)),
        _ => {}
    }
    if let Some((op, v)) = a.strip_prefix("namelen").and_then(operator) {
        return Ok(Test::NameLen(op, v.parse()?));
    }
    if let Some((op, v)) = a.strip_prefix("pathlen").and_then(operator) {
        return Ok(Test::PathLen(op, v.parse()?));
    }
    if let Some((op, v)) = a.strip_prefix('a').and_then(operator) {
        return Ok(Test::Alloc(op, size(v)?));
    }
    if let Some((op, v)) = operator(a) {
        if let Some((from, to)) = date(v)? {
            return Ok(Test::Date(op, from, to));
        }
        return Ok(Test::Size(op, size(v)?));
    }
    pattern(a)
}

fn pattern(p: &str) -> Result<Test> {
    if p.is_empty() {
        bail!("empty term");
    }
    // `*.` is WizTree's "no extension".
    if p == "*." {
        return Ok(Test::Name(bytes::Regex::new(r"(?s-u)^(\.?[^.]*|.*\.)$")?));
    }
    let wild = p.contains(['*', '?']);
    let path = p.contains(['/', '\\']);
    // A plain word matches anywhere; with wildcards it is the whole name, but any part of a path.
    let re = bytes::Regex::new(&glob_text(p, wild && !path))?;
    Ok(if path { Test::Path(re) } else { Test::Name(re) })
}

fn operator(s: &str) -> Option<(Op, &str)> {
    [
        ("<=", Op::Le),
        (">=", Op::Ge),
        ("<", Op::Lt),
        (">", Op::Gt),
        ("=", Op::Eq),
    ]
    .into_iter()
    .find_map(|(t, op)| s.strip_prefix(t).map(|rest| (op, rest)))
}

/// `500`, `1.5g`, `20MB`: units of 1024.
pub fn size(s: &str) -> Result<u64> {
    let l = s.to_lowercase();
    let l = l.strip_suffix("ib").or(l.strip_suffix('b')).unwrap_or(&l);
    let (num, unit) = match l.chars().last() {
        Some(c @ ('k' | 'm' | 'g' | 't')) => (&l[..l.len() - 1], c),
        _ => (l, ' '),
    };
    let n: f64 = num
        .parse()
        .with_context(|| format!("`{s}` is neither a size nor a date"))?;
    let shift = match unit {
        'k' => 10,
        'm' => 20,
        'g' => 30,
        't' => 40,
        _ => 0,
    };
    Ok((n * (1u64 << shift) as f64) as u64)
}

/// First and last second of a date expression, `None` when it is not one.
fn date(s: &str) -> Result<Option<(i64, i64)>> {
    let l = s.to_lowercase();
    let start = |d: NaiveDate| {
        let t = d.and_hms_opt(0, 0, 0).unwrap_or_default();
        Local
            .from_local_datetime(&t)
            .earliest()
            .map_or(t.and_utc().timestamp(), |t| t.timestamp())
    };
    let day = |d: NaiveDate| Some((start(d), start(d.succ_opt().unwrap_or(d)) - 1));
    if let Some(rest) = l.strip_prefix("today").or(l.strip_prefix("now")) {
        let now = Local::now();
        let from_now = l.starts_with("now");
        if rest.is_empty() {
            return Ok(if from_now {
                Some((now.timestamp(), now.timestamp()))
            } else {
                day(now.date_naive())
            });
        }
        let n = rest
            .strip_prefix('-')
            .context("expected `-` and a number")?;
        let (n, unit) = match n.chars().last() {
            Some(c @ ('s' | 'm' | 'h' | 'd')) => (&n[..n.len() - 1], c),
            // As in WizTree: minutes for `now`, days for `today`.
            _ => (n, if from_now { 'm' } else { 'd' }),
        };
        let n: i64 = n.parse()?;
        if unit == 'd' && !from_now {
            let d = now
                .date_naive()
                .checked_sub_days(chrono::Days::new(n.unsigned_abs()));
            return Ok(d.and_then(day));
        }
        let secs = match unit {
            's' => 1,
            'm' => 60,
            'h' => 3600,
            _ => 86400,
        };
        let t = now.timestamp() - n.saturating_mul(secs);
        return Ok(Some((t, t)));
    }
    let parts: Vec<&str> = l.split(['/', '-']).collect();
    if parts.len() != 3 || parts[0].len() != 4 {
        return Ok(None);
    }
    let d = NaiveDate::from_ymd_opt(parts[0].parse()?, parts[1].parse()?, parts[2].parse()?)
        .with_context(|| format!("`{s}` is not a date"))?;
    Ok(day(d))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tree::tests::sample;

    fn names(q: &str) -> Vec<String> {
        let t = sample();
        let mut v: Vec<_> = Filter::new(q)
            .unwrap_or_else(|e| panic!("{q}: {e:#}"))
            .select(&t)
            .into_iter()
            .map(|i| t.name(i).into_owned())
            .collect();
        v.sort();
        v
    }

    #[test]
    fn terms() {
        assert_eq!(names("*.iso"), ["big.ISO", "link.iso"]);
        assert_eq!(
            names("*.iso|*.txt !small"),
            ["big.ISO", "link.iso", "x.txt"]
        );
        assert_eq!(names("*.iso !=hardlink"), ["big.ISO"]);
        assert_eq!(names("=folder"), ["a", "b", "c"]);
        assert_eq!(names("=file >=30 <=50"), ["top", "x.txt"]);
        assert_eq!(names("=file a=16"), ["small.txt"]);
        assert_eq!(names("\"big.iso\""), ["big.ISO"]);
        assert_eq!(names("b/c/"), ["c", "x.txt"]);
        assert_eq!(names(r"b\c\*.txt"), ["x.txt"]);
        assert_eq!(names("*. =file"), ["top"]);
        assert_eq!(names("re:^(x|top)"), ["top", "x.txt"]);
        assert_eq!(names("=file !re:t$"), ["big.ISO", "link.iso", "top"]);
        assert_eq!(names("namelen=1 =folder"), ["a", "b", "c"]);
        assert_eq!(names("<1980/01/01 =file").len(), 5);
        assert!(names(">=today-7").is_empty());
        assert_eq!(names("").len(), 8);
    }

    #[test]
    fn values() {
        assert_eq!(size("1.5k").unwrap(), 1536);
        assert_eq!(size("2GB").unwrap(), 2 << 30);
        assert_eq!(size("7").unwrap(), 7);
        assert!(Filter::new(">abc").is_err());
        assert!(Filter::new("re:(").is_err());
        let (a, b) = date("2024/02/29").unwrap().unwrap();
        assert!((82_800..=90_000).contains(&(b - a + 1)));
        assert!(date("2023-02-29").is_err());
        assert!(date("500m").unwrap().is_none());
    }
}
