//! `cargo xtask docs-api`: regenerate the function tables in `docs/api.md`
//! from the contract sources (`--check` fails if they have drifted).
//!
//! Each row gives the signature, the arguments that must authorize the call
//! (directly or through a `Self::` helper it calls), whether the call is
//! blocked while paused, the events it publishes, and the first paragraph of
//! its rustdoc. The README links to these tables instead of repeating them, so
//! the command also fails while the README still has placeholder rows.

use anyhow::{bail, Context, Result};
use std::collections::HashSet;
use std::fmt::Write as _;

const CONTRACTS: [&str; 5] = [
    "attester-registry",
    "attestation-registry",
    "facility-registry",
    "incentive-pool",
    "multisig-account",
];
const API_DOC: &str = "docs/api.md";
const README: &str = "README.md";
const BEGIN: &str = "<!-- BEGIN GENERATED: cargo xtask docs-api -->";
const END: &str = "<!-- END GENERATED: cargo xtask docs-api -->";
const PLACEHOLDER: &str = "See the contract rustdoc for details.";

pub fn run(check: bool) -> Result<()> {
    let mut section = String::from(
        "## Function tables\n\n\
         Generated from the contract sources; do not edit by hand. *Auth* lists the \
         arguments that must authorize the call. *Paused* is `Blocked` when the call \
         is rejected while the contract is paused. *Events* lists the events the call \
         publishes.\n\n",
    );
    for c in CONTRACTS {
        let path = format!("contracts/{c}/src/lib.rs");
        let src = std::fs::read_to_string(&path).with_context(|| format!("reading {path}"))?;
        let fns = interface(&src).with_context(|| format!("parsing {path}"))?;
        if fns.is_empty() {
            bail!("no #[contractimpl] functions found in {path}");
        }
        writeln!(section, "### `{c}`\n")?;
        section.push_str(
            "| Function | Auth | Paused | Events | Description |\n| --- | --- | --- | --- | --- |\n",
        );
        for f in &fns {
            let auth = if f.auth.is_empty() {
                "Open".to_string()
            } else {
                f.auth
                    .iter()
                    .map(|a| format!("`{a}`"))
                    .collect::<Vec<_>>()
                    .join(", ")
            };
            let paused = if f.paused { "Blocked" } else { "—" };
            let events = if f.events.is_empty() {
                "—".to_string()
            } else {
                f.events
                    .iter()
                    .map(|e| format!("`{e}`"))
                    .collect::<Vec<_>>()
                    .join(", ")
            };
            let doc = if f.doc.is_empty() { "—" } else { f.doc.as_str() };
            writeln!(
                section,
                "| `{}` | {auth} | {paused} | {events} | {} |",
                cell(&f.signature),
                cell(doc)
            )?;
        }
        section.push('\n');
    }

    let api = std::fs::read_to_string(API_DOC).with_context(|| format!("reading {API_DOC}"))?;
    let generated = format!("{BEGIN}\n\n{section}{END}");
    let updated = match (api.find(BEGIN), api.find(END)) {
        (Some(b), Some(e)) if b < e => {
            format!("{}{generated}{}", &api[..b], &api[e + END.len()..])
        }
        (None, None) => format!("{}\n\n{generated}\n", api.trim_end()),
        _ => bail!("{API_DOC} must contain both generated markers or neither"),
    };

    let readme = std::fs::read_to_string(README).with_context(|| format!("reading {README}"))?;
    let stale = readme.matches(PLACEHOLDER).count();
    if stale > 0 {
        bail!(
            "{README} still has {stale} placeholder row(s) \"{PLACEHOLDER}\"; \
             link them to the generated tables in {API_DOC} instead"
        );
    }

    if updated == api {
        println!("{API_DOC} is up to date");
        return Ok(());
    }
    if check {
        bail!("generated API tables are out of date: {API_DOC}\nrun `cargo xtask docs-api` and commit the result");
    }
    std::fs::write(API_DOC, updated).with_context(|| format!("writing {API_DOC}"))?;
    println!("wrote {API_DOC}");
    Ok(())
}

fn cell(s: &str) -> String {
    s.replace('\n', " ").replace('|', "\\|")
}

struct Function {
    signature: String,
    auth: Vec<String>,
    paused: bool,
    events: Vec<String>,
    doc: String,
}

/// Public functions of every `#[contractimpl]` block in `src`, in source order.
fn interface(src: &str) -> Result<Vec<Function>> {
    let b = src.as_bytes();
    let spans = fn_spans(src);
    let mut out = Vec::new();
    for (attr, _) in src.match_indices("#[contractimpl]") {
        let open = attr + src[attr..].find('{').context("#[contractimpl] without an impl block")?;
        let close = match_fwd(b, open, b'{', b'}').context("unbalanced impl block")?;
        let mut last_close = 0;
        for s in spans.iter().filter(|s| s.kw > open && s.close < close) {
            // Skip functions nested inside an earlier top-level function.
            if s.kw < last_close {
                continue;
            }
            last_close = s.close;
            if !src[..s.kw].trim_end().ends_with("pub") {
                continue;
            }
            out.push(describe(src, &spans, s)?);
        }
    }
    Ok(out)
}

struct FnSpan {
    name: String,
    /// Byte index of the `fn` keyword.
    kw: usize,
    /// Byte index of the body's opening brace.
    open: usize,
    close: usize,
}

fn fn_spans(src: &str) -> Vec<FnSpan> {
    let b = src.as_bytes();
    let mut out = Vec::new();
    for (kw, _) in src.match_indices("fn ") {
        if kw > 0 && is_ident(b[kw - 1]) {
            continue;
        }
        let line_start = src[..kw].rfind('\n').map_or(0, |p| p + 1);
        if src[line_start..kw].trim_start().starts_with("//") {
            continue;
        }
        let name: String = src[kw + 3..]
            .chars()
            .take_while(|c| c.is_alphanumeric() || *c == '_')
            .collect();
        if name.is_empty() {
            continue;
        }
        let after = kw + 3 + name.len();
        // Trait method declarations end in `;` and have no body.
        let Some(open) = src[after..].find(['{', ';']).map(|p| after + p) else {
            continue;
        };
        if b[open] != b'{' {
            continue;
        }
        let Some(close) = match_fwd(b, open, b'{', b'}') else {
            continue;
        };
        out.push(FnSpan {
            name,
            kw,
            open,
            close,
        });
    }
    out
}

fn describe(src: &str, spans: &[FnSpan], s: &FnSpan) -> Result<Function> {
    let signature = signature(src, s)?;
    let mut eff = Effects::default();
    walk(src, spans, s, &mut HashSet::new(), &mut eff);
    let pub_at = src[..s.kw].trim_end().len() - "pub".len();
    Ok(Function {
        signature,
        auth: eff.auth,
        paused: eff.paused,
        events: eff.events,
        doc: first_paragraph(&doc_lines(&src[..pub_at])),
    })
}

#[derive(Default)]
struct Effects {
    auth: Vec<String>,
    paused: bool,
    events: Vec<String>,
}

/// Collect auth, pause and event effects of `s` and of the `Self::` helpers it
/// calls, transitively.
fn walk(src: &str, spans: &[FnSpan], s: &FnSpan, seen: &mut HashSet<String>, eff: &mut Effects) {
    if !seen.insert(s.name.clone()) {
        return;
    }
    let body = &src[s.open..=s.close];
    for (dot, _) in body.match_indices(".require_auth") {
        let who = receiver(body, dot);
        if !who.is_empty() && !eff.auth.contains(&who) {
            eff.auth.push(who);
        }
    }
    if body.contains("require_not_paused(") {
        eff.paused = true;
    }
    for (dot, _) in body.match_indices(".publish(") {
        if let Some(name) = event_name(body, dot) {
            if !eff.events.contains(&name) {
                eff.events.push(name);
            }
        }
    }
    for (at, _) in body.match_indices("Self::") {
        let callee: String = body[at + "Self::".len()..]
            .chars()
            .take_while(|c| c.is_alphanumeric() || *c == '_')
            .collect();
        if let Some(next) = spans.iter().find(|c| c.name == callee) {
            walk(src, spans, next, seen, eff);
        }
    }
}

/// The argument (or `Self::` helper) a `.require_auth` call at `dot` is made on:
/// `admin` for `Self::admin(&env)?.require_auth()`, `registrar` for
/// `registrar.require_auth()`.
fn receiver(body: &str, dot: usize) -> String {
    let head = body[..dot].trim_end_matches('?');
    if let Some(open) = head
        .ends_with(')')
        .then(|| match_back(head.as_bytes(), head.len() - 1, b')', b'('))
        .flatten()
    {
        return ident_back(&head[..open]);
    }
    ident_back(head)
}

/// The struct literal `Name { .. }` immediately before `.publish(` at `dot`.
fn event_name(body: &str, dot: usize) -> Option<String> {
    let head = body[..dot].trim_end();
    if !head.ends_with('}') {
        return None;
    }
    let open = match_back(head.as_bytes(), head.len() - 1, b'}', b'{')?;
    let name = ident_back(&head[..open]);
    (!name.is_empty()).then_some(name)
}

fn ident_back(s: &str) -> String {
    let rev: String = s
        .trim_end()
        .chars()
        .rev()
        .take_while(|c| c.is_alphanumeric() || *c == '_')
        .collect();
    rev.chars().rev().collect()
}

/// Normalized signature `name(params) -> ret`, without the `Env` parameter.
fn signature(src: &str, s: &FnSpan) -> Result<String> {
    let b = src.as_bytes();
    let after = s.kw + 3 + s.name.len();
    let open = after + src[after..].find('(').context("function without a parameter list")?;
    let close = match_fwd(b, open, b'(', b')').context("unbalanced parameter list")?;
    let params: Vec<String> = split_top(&src[open + 1..close])
        .into_iter()
        .map(norm)
        .filter(|p| !p.is_empty() && !p.starts_with("env:"))
        .collect();
    let ret = norm(src[close + 1..s.open].trim().trim_start_matches("->"));
    let ret = if ret.is_empty() {
        String::new()
    } else {
        format!(" -> {ret}")
    };
    Ok(format!("{}({}){ret}", s.name, params.join(", ")))
}

fn split_top(s: &str) -> Vec<&str> {
    let (mut depth, mut start, mut out) = (0i32, 0, Vec::new());
    for (i, c) in s.char_indices() {
        match c {
            '<' | '(' | '[' => depth += 1,
            '>' | ')' | ']' => depth -= 1,
            ',' if depth == 0 => {
                out.push(&s[start..i]);
                start = i + 1;
            }
            _ => {}
        }
    }
    out.push(&s[start..]);
    out
}

fn norm(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Rustdoc lines (`///`) directly above the item that starts at the end of `before`.
fn doc_lines(before: &str) -> Vec<String> {
    // The text after the last newline is only the indentation before `pub`.
    let upto = before.rfind('\n').map_or("", |i| &before[..i]);
    let lines: Vec<&str> = upto.lines().collect();
    let mut doc = Vec::new();
    for line in lines.iter().rev() {
        let t = line.trim();
        if t.starts_with("#[") {
            continue;
        }
        let Some(text) = t.strip_prefix("///") else {
            break;
        };
        doc.push(text.trim().to_string());
    }
    doc.reverse();
    doc
}

fn first_paragraph(lines: &[String]) -> String {
    lines
        .iter()
        .take_while(|l| !l.is_empty())
        .cloned()
        .collect::<Vec<_>>()
        .join(" ")
}

fn is_ident(c: u8) -> bool {
    c.is_ascii_alphanumeric() || c == b'_'
}

/// Index just past a string, char literal or comment starting at `i`.
fn skip_literal(b: &[u8], i: usize) -> Option<usize> {
    match b[i] {
        b'"' => {
            let mut j = i + 1;
            while j < b.len() {
                match b[j] {
                    b'\\' => j += 2,
                    b'"' => return Some(j + 1),
                    _ => j += 1,
                }
            }
            Some(b.len())
        }
        b'/' if b.get(i + 1) == Some(&b'/') => Some(
            b[i..]
                .iter()
                .position(|&c| c == b'\n')
                .map_or(b.len(), |p| i + p),
        ),
        b'\'' if b.get(i + 1) == Some(&b'\\') => {
            b[i + 2..].iter().position(|&c| c == b'\'').map(|p| i + 3 + p)
        }
        b'\'' if b.get(i + 2) == Some(&b'\'') => Some(i + 3),
        _ => None,
    }
}

/// Index of the delimiter closing the `open` at `open_at`.
fn match_fwd(b: &[u8], open_at: usize, open: u8, close: u8) -> Option<usize> {
    let mut depth = 0usize;
    let mut i = open_at;
    while i < b.len() {
        if let Some(next) = skip_literal(b, i) {
            i = next;
            continue;
        }
        if b[i] == open {
            depth += 1;
        } else if b[i] == close {
            depth -= 1;
            if depth == 0 {
                return Some(i);
            }
        }
        i += 1;
    }
    None
}

/// Index of the delimiter opening the `close` at `close_at` (scanning backwards).
fn match_back(b: &[u8], close_at: usize, close: u8, open: u8) -> Option<usize> {
    if b.is_empty() {
        return None;
    }
    let mut depth = 0usize;
    for i in (0..=close_at.min(b.len() - 1)).rev() {
        if b[i] == close {
            depth += 1;
        } else if b[i] == open {
            if depth == 0 {
                return Some(i);
            }
            depth -= 1;
        }
    }
    None
}
