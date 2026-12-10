//! A small estimator of Linear's GraphQL query complexity, run over our own
//! query text so a query that grows past the budget fails in tests rather
//! than against real Linear (which rejects anything over 10,000 points).
//!
//! Cost model (Linear's published rules):
//! - a scalar field costs 0.1, an object field 1 plus its children;
//! - a connection (a field whose selection contains `nodes`) costs
//!   `1 + first × (1 + nodes' children)` plus its other children (e.g.
//!   `pageInfo`); a missing `first` counts as 50;
//! - fragment spreads expand in place.
//!
//! It parses only what our queries use (operations, fragments, aliases,
//! arguments, variables, inline fragments); it is not a GraphQL validator.

use std::collections::HashMap;

use serde_json::Value;

/// Our per-query budget (Linear's hard limit is 10,000).
pub const BUDGET: f64 = 8_000.0;
/// What Linear assumes for a connection without `first`.
const DEFAULT_FIRST: f64 = 50.0;

#[derive(Clone, Debug, PartialEq)]
enum Tok {
    Name(String),
    Var(String),
    Num(String),
    Str,
    Spread,
    P(char),
}

fn tokenize(src: &str) -> Result<Vec<Tok>, String> {
    let cs: Vec<char> = src.chars().collect();
    let mut i = 0;
    let mut out = Vec::new();
    while i < cs.len() {
        let c = cs[i];
        if c.is_whitespace() || c == ',' {
            i += 1;
        } else if c == '#' {
            while i < cs.len() && cs[i] != '\n' {
                i += 1;
            }
        } else if c == '"' {
            i += 1;
            while i < cs.len() && cs[i] != '"' {
                if cs[i] == '\\' {
                    i += 1;
                }
                i += 1;
            }
            if i >= cs.len() {
                return Err("unterminated string".into());
            }
            i += 1;
            out.push(Tok::Str);
        } else if c == '.' {
            if cs.get(i..i + 3) == Some(&['.', '.', '.']) {
                out.push(Tok::Spread);
                i += 3;
            } else {
                return Err("stray `.`".into());
            }
        } else if c == '$' {
            let start = i + 1;
            i += 1;
            while i < cs.len() && (cs[i].is_alphanumeric() || cs[i] == '_') {
                i += 1;
            }
            out.push(Tok::Var(cs[start..i].iter().collect()));
        } else if c.is_ascii_digit() || c == '-' {
            let start = i;
            i += 1;
            while i < cs.len() && (cs[i].is_ascii_digit() || cs[i] == '.') {
                i += 1;
            }
            out.push(Tok::Num(cs[start..i].iter().collect()));
        } else if c.is_alphabetic() || c == '_' {
            let start = i;
            while i < cs.len() && (cs[i].is_alphanumeric() || cs[i] == '_') {
                i += 1;
            }
            out.push(Tok::Name(cs[start..i].iter().collect()));
        } else if "{}()[]:!=@".contains(c) {
            out.push(Tok::P(c));
            i += 1;
        } else {
            return Err(format!("unexpected character `{c}`"));
        }
    }
    Ok(out)
}

#[derive(Clone, Debug)]
enum First {
    Lit(f64),
    Var(String),
}

#[derive(Clone, Debug)]
enum Sel {
    Field {
        name: String,
        first: Option<First>,
        children: Option<Vec<Sel>>,
    },
    Spread(String),
    Inline(Vec<Sel>),
}

struct Parser {
    toks: Vec<Tok>,
    i: usize,
}

impl Parser {
    fn peek(&self) -> Option<&Tok> {
        self.toks.get(self.i)
    }

    fn next(&mut self) -> Result<Tok, String> {
        let t = self.toks.get(self.i).cloned().ok_or("unexpected end")?;
        self.i += 1;
        Ok(t)
    }

    fn expect(&mut self, c: char) -> Result<(), String> {
        match self.next()? {
            Tok::P(p) if p == c => Ok(()),
            t => Err(format!("expected `{c}`, got {t:?}")),
        }
    }

    fn name(&mut self) -> Result<String, String> {
        match self.next()? {
            Tok::Name(n) => Ok(n),
            t => Err(format!("expected a name, got {t:?}")),
        }
    }

    /// Skips one balanced `(…)` / `[…]` / `{…}` group starting at `open`.
    fn skip_group(&mut self, open: char, close: char) -> Result<(), String> {
        self.expect(open)?;
        let mut depth = 1;
        while depth > 0 {
            match self.next()? {
                Tok::P(c) if c == open => depth += 1,
                Tok::P(c) if c == close => depth -= 1,
                _ => {}
            }
        }
        Ok(())
    }

    fn value(&mut self) -> Result<Option<First>, String> {
        match self.peek() {
            Some(Tok::P('[')) => self.skip_group('[', ']').map(|()| None),
            Some(Tok::P('{')) => self.skip_group('{', '}').map(|()| None),
            _ => Ok(match self.next()? {
                Tok::Num(n) => n.parse().ok().map(First::Lit),
                Tok::Var(v) => Some(First::Var(v)),
                _ => None,
            }),
        }
    }

    fn args(&mut self) -> Result<Option<First>, String> {
        self.expect('(')?;
        let mut first = None;
        while self.peek() != Some(&Tok::P(')')) {
            let n = self.name()?;
            self.expect(':')?;
            let v = self.value()?;
            if n == "first" {
                first = v;
            }
        }
        self.expect(')')?;
        Ok(first)
    }

    fn directives(&mut self) -> Result<(), String> {
        while self.peek() == Some(&Tok::P('@')) {
            self.next()?;
            self.name()?;
            if self.peek() == Some(&Tok::P('(')) {
                self.skip_group('(', ')')?;
            }
        }
        Ok(())
    }

    fn selection_set(&mut self) -> Result<Vec<Sel>, String> {
        self.expect('{')?;
        let mut out = Vec::new();
        while self.peek() != Some(&Tok::P('}')) {
            if self.peek() == Some(&Tok::Spread) {
                self.next()?;
                match self.peek() {
                    Some(Tok::Name(n)) if n == "on" => {
                        self.next()?;
                        self.name()?;
                        self.directives()?;
                        out.push(Sel::Inline(self.selection_set()?));
                    }
                    Some(Tok::P('{')) => out.push(Sel::Inline(self.selection_set()?)),
                    _ => {
                        let n = self.name()?;
                        self.directives()?;
                        out.push(Sel::Spread(n));
                    }
                }
                continue;
            }
            let mut name = self.name()?;
            if self.peek() == Some(&Tok::P(':')) {
                self.next()?;
                name = self.name()?;
            }
            let first = if self.peek() == Some(&Tok::P('(')) {
                self.args()?
            } else {
                None
            };
            self.directives()?;
            let children = if self.peek() == Some(&Tok::P('{')) {
                Some(self.selection_set()?)
            } else {
                None
            };
            out.push(Sel::Field {
                name,
                first,
                children,
            });
        }
        self.expect('}')?;
        Ok(out)
    }
}

struct Doc {
    ops: Vec<(Option<String>, Vec<Sel>)>,
    frags: HashMap<String, Vec<Sel>>,
}

fn parse(src: &str) -> Result<Doc, String> {
    let mut p = Parser {
        toks: tokenize(src)?,
        i: 0,
    };
    let mut doc = Doc {
        ops: Vec::new(),
        frags: HashMap::new(),
    };
    while p.peek().is_some() {
        match p.peek() {
            Some(Tok::P('{')) => {
                let s = p.selection_set()?;
                doc.ops.push((None, s));
            }
            Some(Tok::Name(kw)) if kw == "query" || kw == "mutation" => {
                p.next()?;
                let name = match p.peek() {
                    Some(Tok::Name(_)) => Some(p.name()?),
                    _ => None,
                };
                if p.peek() == Some(&Tok::P('(')) {
                    p.skip_group('(', ')')?;
                }
                p.directives()?;
                let s = p.selection_set()?;
                doc.ops.push((name, s));
            }
            Some(Tok::Name(kw)) if kw == "fragment" => {
                p.next()?;
                let name = p.name()?;
                if p.name()? != "on" {
                    return Err("expected `on`".into());
                }
                p.name()?;
                p.directives()?;
                let s = p.selection_set()?;
                doc.frags.insert(name, s);
            }
            t => return Err(format!("unexpected token {t:?}")),
        }
    }
    Ok(doc)
}

struct Coster<'a> {
    frags: &'a HashMap<String, Vec<Sel>>,
    vars: &'a Value,
    depth: usize,
}

impl Coster<'_> {
    /// `sels` expanded through fragment spreads and inline fragments.
    fn flatten<'s>(&self, sels: &'s [Sel], out: &mut Vec<&'s Sel>) -> Result<(), String>
    where
        Self: 's,
    {
        for s in sels {
            match s {
                Sel::Field { .. } => out.push(s),
                Sel::Inline(inner) => self.flatten(inner, out)?,
                Sel::Spread(_) => out.push(s),
            }
        }
        Ok(())
    }

    fn first(&self, f: &Option<First>) -> f64 {
        match f {
            Some(First::Lit(n)) => *n,
            Some(First::Var(v)) => self
                .vars
                .get(v)
                .and_then(Value::as_f64)
                .unwrap_or(DEFAULT_FIRST),
            None => DEFAULT_FIRST,
        }
    }

    fn set(&mut self, sels: &[Sel]) -> Result<f64, String> {
        self.depth += 1;
        if self.depth > 64 {
            return Err("selection nesting too deep (fragment cycle?)".into());
        }
        let mut flat = Vec::new();
        self.flatten(sels, &mut flat)?;
        let mut total = 0.0;
        for s in flat {
            total += match s {
                Sel::Spread(name) => {
                    let frags = self.frags;
                    let body = frags
                        .get(name)
                        .ok_or_else(|| format!("unknown fragment `{name}`"))?;
                    self.set(body)?
                }
                Sel::Field { children: None, .. } => 0.1,
                Sel::Field {
                    first,
                    children: Some(children),
                    ..
                } => {
                    let is_conn = children
                        .iter()
                        .any(|c| matches!(c, Sel::Field { name, .. } if name == "nodes"));
                    if is_conn {
                        let n = self.first(first);
                        let mut cost = 1.0;
                        for c in children {
                            cost += match c {
                                Sel::Field {
                                    name,
                                    children: Some(gc),
                                    ..
                                } if name == "nodes" => n * (1.0 + self.set(gc)?),
                                other => self.set(std::slice::from_ref(other))?,
                            };
                        }
                        cost
                    } else {
                        1.0 + self.set(children)?
                    }
                }
                Sel::Inline(_) => unreachable!("flattened"),
            };
        }
        self.depth -= 1;
        Ok(total)
    }
}

/// The estimated complexity of the operation `op` (or the document's only
/// operation) in `query`, with `variables` resolving `first: $var`.
pub fn estimate(query: &str, op: Option<&str>, variables: &Value) -> Result<f64, String> {
    let doc = parse(query)?;
    let sels = match op {
        Some(name) => {
            doc.ops
                .iter()
                .find(|(n, _)| n.as_deref() == Some(name))
                .or(if doc.ops.len() == 1 {
                    doc.ops.first()
                } else {
                    None
                })
        }
        None => doc.ops.first(),
    }
    .map(|(_, s)| s)
    .ok_or_else(|| "no operation".to_string())?;
    let mut c = Coster {
        frags: &doc.frags,
        vars: variables,
        depth: 0,
    };
    let total = c.set(sels)?;
    // Round to one decimal: the 0.1 steps accumulate float noise.
    Ok((total * 10.0).round() / 10.0)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::queries;

    fn est(q: &str) -> f64 {
        estimate(q, None, &json!({})).unwrap()
    }

    #[test]
    fn reference_figures() {
        assert_eq!(
            est(
                "{ issue(id: \"x\") { labels(first: 100) { nodes { id name } pageInfo { hasNextPage endCursor } } } }"
            ),
            1.0 + 122.2
        );
        assert_eq!(
            est(
                "{ issue(id: \"x\") { inverseRelations(first: 100) { nodes { id type issue { identifier team { key } state { type } } } pageInfo { hasNextPage endCursor } } } }"
            ),
            1.0 + 452.2
        );
        // A missing `first` counts as 50; variables resolve.
        assert_eq!(est("{ issues { nodes { id } } }"), 56.0);
        assert_eq!(
            estimate(
                "query Q($n: Int) { issues(first: $n) { nodes { id } } }",
                Some("Q"),
                &json!({"n": 10})
            )
            .unwrap(),
            12.0
        );
    }

    #[test]
    fn every_query_within_budget() {
        for (name, q) in queries::ALL {
            let cost =
                estimate(q, Some(name), &json!({})).unwrap_or_else(|e| panic!("{name}: {e}"));
            assert!(cost <= BUDGET, "{name} costs {cost} > {BUDGET}");
            assert!(cost > 0.0, "{name}");
        }
        // The worst shapes stay near the plan's estimate (~3,300).
        let list = estimate(queries::ISSUE_LIST, Some("AbIssueList"), &json!({})).unwrap();
        assert!((3000.0..4000.0).contains(&list), "{list}");
        let one = estimate(queries::ISSUE, Some("AbIssue"), &json!({})).unwrap();
        assert!((100.0..200.0).contains(&one), "{one}");
    }

    #[test]
    fn over_budget_queries_are_caught() {
        let q = "query Big { issues(first: 100) { nodes { labels(first: 100) { nodes { id name } } } } }";
        let cost = estimate(q, Some("Big"), &json!({})).unwrap();
        assert!(cost > BUDGET, "{cost}");
    }

    #[test]
    fn malformed_queries_error() {
        assert!(estimate("{ issue(", None, &json!({})).is_err());
        assert!(estimate("{ ...Missing }", None, &json!({})).is_err());
    }
}
