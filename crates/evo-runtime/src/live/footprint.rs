//! State footprints and contract hashes, computed from the CST (RFC 0006, RFC 0003).
//!
//! The runtime recomputes both from the variant source in a promotion record instead
//! of trusting the record's own claims. Where the analysis is unsure it errs toward a
//! **larger** footprint, so a doubtful variant is refused rather than let through
//! (fail closed):
//!
//! - a name counts as local only when it is a parameter or is bound at function level
//!   (assignment, `for`, `with … as`, `learn … as`, a nested `def`);
//! - names bound by comprehensions, lambdas, and `case` captures do not hide a
//!   module-level name of the same spelling;
//! - names a pattern compares against (`Color.red`, `^limit`, `Order(…)`) count as
//!   references.

use std::collections::BTreeSet;

use evo_syntax::{SyntaxKind, SyntaxKind::*, SyntaxNode, parse};

use crate::live::record::sha256_hex;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FootprintError {
    /// The source has syntax errors.
    Syntax(String),
    /// No `gene def` with this name in the source.
    NoSuchGene(String),
    /// Clause-group contracts (RFC 0007) are not computed yet.
    ClauseGroup(String),
}

impl std::fmt::Display for FootprintError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            FootprintError::Syntax(errors) => write!(f, "the source does not parse: {errors}"),
            FootprintError::NoSuchGene(gene) => write!(f, "no `gene def {gene}` in the source"),
            FootprintError::ClauseGroup(gene) => write!(
                f,
                "`{gene}` is a clause group; clause-group contracts (RFC 0007) are not implemented"
            ),
        }
    }
}

fn parse_clean(src: &str) -> Result<SyntaxNode, FootprintError> {
    let parse = parse(src);
    if parse.errors().is_empty() {
        Ok(parse.syntax())
    } else {
        Err(FootprintError::Syntax(parse.render_errors(src)))
    }
}

/// The short name of a fully qualified gene: `billing.parse_price` → `parse_price`.
pub fn short_name(gene: &str) -> &str {
    gene.rsplit('.').next().unwrap_or(gene)
}

/// Names bound at the top level of a module: assignments, `def`s, `gene def`s,
/// `module`, `schema`, and imports, including those inside top-level `if`, `for`,
/// `while`, `with`, `attempt`, and `match` blocks.
pub fn module_names(module_src: &str) -> Result<BTreeSet<String>, FootprintError> {
    let root = parse_clean(module_src)?;
    let mut names = BTreeSet::new();
    bind_statements(&root, &mut names, true);
    Ok(names)
}

/// The state footprint of `gene` in a full module source.
pub fn footprint(module_src: &str, gene: &str) -> Result<BTreeSet<String>, FootprintError> {
    let names = module_names(module_src)?;
    footprint_with(module_src, gene, &names)
}

/// The state footprint of `gene` in `src` (a module, or just the gene's clauses), given
/// the module-level names of the module it lives in.
pub fn footprint_with(
    src: &str,
    gene: &str,
    module_names: &BTreeSet<String>,
) -> Result<BTreeSet<String>, FootprintError> {
    let root = parse_clean(src)?;
    let name = short_name(gene);
    let defs = gene_defs(&root, name);
    if defs.is_empty() {
        return Err(FootprintError::NoSuchGene(name.to_string()));
    }
    let mut footprint = BTreeSet::new();
    for def in defs {
        let mut locals = BTreeSet::new();
        for param in def.descendants().filter(|n| n.kind() == PARAM) {
            bind_param(&param, &mut locals);
        }
        if let Some(block) = def.children().find(|n| n.kind() == BLOCK) {
            bind_statements(&block, &mut locals, false);
        }
        for node in def.descendants() {
            if inside_decorator(&node, &def) {
                continue;
            }
            let referenced = match node.kind() {
                NAME_REF => first_ident(&node),
                VALUE_PAT | CLASS_PAT | PIN_PAT => first_ident(&node),
                _ => None,
            };
            if let Some(n) = referenced {
                if n != name && module_names.contains(&n) && !locals.contains(&n) {
                    footprint.insert(n);
                }
            }
        }
    }
    Ok(footprint)
}

/// A hash of the gene's contract: its name, parameters (names, types, defaults), and
/// return type, with trivia removed (RFC 0003 "Genes and variants").
pub fn contract_hash(src: &str, gene: &str) -> Result<String, FootprintError> {
    let root = parse_clean(src)?;
    let name = short_name(gene);
    let defs = gene_defs(&root, name);
    match defs.as_slice() {
        [] => Err(FootprintError::NoSuchGene(name.to_string())),
        [def] => {
            let part = |kind: SyntaxKind| {
                def.children()
                    .find(|n| n.kind() == kind)
                    .map(|n| significant_text(&n))
                    .unwrap_or_default()
            };
            let signature = format!("{name}{}->{}", part(PARAM_LIST), part(RET_TYPE));
            Ok(sha256_hex(signature.as_bytes()))
        }
        _ => Err(FootprintError::ClauseGroup(name.to_string())),
    }
}

fn gene_defs(root: &SyntaxNode, name: &str) -> Vec<SyntaxNode> {
    root.children()
        .filter(|n| n.kind() == GENE_DEF && def_name(n).as_deref() == Some(name))
        .collect()
}

fn def_name(def: &SyntaxNode) -> Option<String> {
    def.children_with_tokens()
        .filter_map(|el| el.into_token())
        .find(|t| t.kind() == IDENT)
        .map(|t| t.text().to_string())
}

fn first_ident(node: &SyntaxNode) -> Option<String> {
    node.children_with_tokens()
        .filter_map(|el| el.into_token())
        .find(|t| t.kind() == IDENT)
        .map(|t| t.text().to_string())
}

fn direct_idents(node: &SyntaxNode) -> Vec<String> {
    node.children_with_tokens()
        .filter_map(|el| el.into_token())
        .filter(|t| t.kind() == IDENT)
        .map(|t| t.text().to_string())
        .collect()
}

fn significant_text(node: &SyntaxNode) -> String {
    node.descendants_with_tokens()
        .filter_map(|el| el.into_token())
        .filter(|t| !t.kind().is_trivia())
        .map(|t| t.text().to_string())
        .collect::<Vec<_>>()
        .join(" ")
}

fn inside_decorator(node: &SyntaxNode, def: &SyntaxNode) -> bool {
    node.ancestors()
        .take_while(|a| a != def)
        .any(|a| a.kind() == DECORATOR)
}

/// A parameter binds its plain name, `*args`, `**kwargs`, or the captures of its pattern.
fn bind_param(param: &SyntaxNode, names: &mut BTreeSet<String>) {
    if let Some(first) = direct_idents(param).into_iter().next() {
        names.insert(first);
    }
    for node in param.descendants() {
        match node.kind() {
            CAPTURE_PAT | STAR_PAT | REST_PAT => names.extend(first_ident(&node)),
            AS_PAT => names.extend(direct_idents(&node).into_iter().last()),
            _ => {}
        }
    }
}

/// Names bound by statements in a block, without entering nested function bodies.
/// `top_level` also binds module, schema, and import names.
fn bind_statements(block: &SyntaxNode, names: &mut BTreeSet<String>, top_level: bool) {
    for stmt in block.children() {
        match stmt.kind() {
            ASSIGN_STMT => bind_assignment(&stmt, names),
            AUG_ASSIGN_STMT => {
                if let Some(target) = stmt.first_child() {
                    bind_target(&target, names);
                }
            }
            FN_DEF | GENE_DEF => names.extend(def_name(&stmt)),
            MODULE_DEF | SCHEMA_DEF if top_level => names.extend(def_name(&stmt)),
            IMPORT_STMT if top_level => bind_import(&stmt, names),
            FOR_STMT => {
                if let Some(targets) = stmt.children().find(|n| n.kind() == TARGET_LIST) {
                    bind_target(&targets, names);
                }
                bind_blocks(&stmt, names, top_level);
            }
            WITH_STMT => {
                for item in stmt.children().filter(|n| n.kind() == WITH_ITEM) {
                    // `expr as target`: the target is the node after `as`.
                    let mut after_as = false;
                    for el in item.children_with_tokens() {
                        match el {
                            rowan::NodeOrToken::Token(t) if t.kind() == AS_KW => after_as = true,
                            rowan::NodeOrToken::Node(n) if after_as => bind_target(&n, names),
                            _ => {}
                        }
                    }
                }
                bind_blocks(&stmt, names, top_level);
            }
            IF_STMT | WHILE_STMT | ATTEMPT_STMT | MATCH_STMT => {
                for clause in stmt.descendants().filter(|n| n.kind() == LEARN_CLAUSE) {
                    if !nested_in_def(&clause, &stmt) {
                        names.extend(direct_idents(&clause).into_iter().last());
                    }
                }
                bind_blocks(&stmt, names, top_level);
            }
            _ => {}
        }
    }
}

fn nested_in_def(node: &SyntaxNode, stop: &SyntaxNode) -> bool {
    node.ancestors()
        .take_while(|a| a != stop)
        .any(|a| matches!(a.kind(), FN_DEF | GENE_DEF))
}

/// Recurses into the blocks of a compound statement (its clauses included).
fn bind_blocks(stmt: &SyntaxNode, names: &mut BTreeSet<String>, top_level: bool) {
    for child in stmt.children() {
        match child.kind() {
            BLOCK => bind_statements(&child, names, top_level),
            ELIF_CLAUSE | ELSE_CLAUSE | LEARN_CLAUSE | ALWAYS_CLAUSE | CASE_CLAUSE => {
                bind_blocks(&child, names, top_level)
            }
            _ => {}
        }
    }
}

fn bind_assignment(stmt: &SyntaxNode, names: &mut BTreeSet<String>) {
    let annotated = stmt
        .children_with_tokens()
        .filter_map(|el| el.into_token())
        .any(|t| t.kind() == COLON);
    if annotated {
        if let Some(target) = stmt.first_child() {
            bind_target(&target, names);
        }
        return;
    }
    // `a = b = value`: every expression followed by `=` is a target.
    let mut pending = Vec::new();
    for el in stmt.children_with_tokens() {
        match el {
            rowan::NodeOrToken::Node(n) => pending.push(n),
            rowan::NodeOrToken::Token(t) if t.kind() == EQ => {
                for target in pending.drain(..) {
                    bind_target(&target, names);
                }
            }
            _ => {}
        }
    }
}

/// Bare names in a target bind; `a.b = …` and `a[i] = …` bind nothing.
fn bind_target(target: &SyntaxNode, names: &mut BTreeSet<String>) {
    match target.kind() {
        NAME_REF => names.extend(first_ident(target)),
        TUPLE_EXPR | LIST_EXPR | PAREN_EXPR | STARRED_EXPR | TARGET_LIST => {
            for child in target.children() {
                bind_target(&child, names);
            }
        }
        _ => {}
    }
}

fn bind_import(stmt: &SyntaxNode, names: &mut BTreeSet<String>) {
    let from = stmt
        .children_with_tokens()
        .filter_map(|el| el.into_token())
        .any(|t| t.kind() == FROM_KW);
    for item in stmt.children().filter(|n| n.kind() == IMPORT_ITEM) {
        let has_as = item
            .children_with_tokens()
            .filter_map(|el| el.into_token())
            .any(|t| t.kind() == AS_KW);
        let idents = direct_idents(&item);
        let bound = if has_as || from {
            idents.last().cloned()
        } else {
            idents.first().cloned()
        };
        names.extend(bound);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn set(names: &[&str]) -> BTreeSet<String> {
        names.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn rfc_example() {
        let src = "rates = {\"EUR\": 1.08}\n\ngene def to_usd(m: Money) -> Money:\n    return m * rates[m.currency]\n";
        assert_eq!(footprint(src, "to_usd").unwrap(), set(&["rates"]));
    }

    #[test]
    fn locals_and_params_hide_module_names_but_scoped_names_do_not() {
        let src = "\
import std.math as m
from std.io import open
limit = 3
cache = {}
table = []
x = 0
gene def f(limit: int, [first, *x]) -> int:
    table = []
    cache[first] = limit
    ys = [x for x in table]
    open(\"p\")
    return f(limit, ys) + m.pi
";
        // `limit` and `x` are parameters; `table` is assigned at function level;
        // `cache` is mutated, not rebound; `f` is the gene itself.
        assert_eq!(footprint(src, "f").unwrap(), set(&["cache", "m", "open"]));
    }

    #[test]
    fn pattern_comparisons_count_as_references() {
        let src = "\
LIMIT = 10
schema Order:
    id: int
gene def g(o) -> int:
    match o:
        case Order(id=^LIMIT): return 1
        case _: return 0
";
        assert_eq!(footprint(src, "g").unwrap(), set(&["LIMIT", "Order"]));
    }

    #[test]
    fn variant_source_with_module_names() {
        let names = set(&["rates", "audit"]);
        let variant = "gene def to_usd(m: Money) -> Money:\n    audit.append(m)\n    return m * rates[m.currency]\n";
        assert_eq!(
            footprint_with(variant, "billing.to_usd", &names).unwrap(),
            set(&["audit", "rates"])
        );
    }

    #[test]
    fn contract_hash_ignores_trivia_and_bodies_but_not_types() {
        let a = contract_hash("gene def f(x: int) -> int:\n    return x\n", "f").unwrap();
        let b = contract_hash(
            "gene def f( x :int )->int:  # note\n    return x + 1\n",
            "f",
        )
        .unwrap();
        let c = contract_hash("gene def f(x: float) -> int:\n    return 1\n", "f").unwrap();
        assert_eq!(a, b);
        assert_ne!(a, c);
        assert!(matches!(
            contract_hash(
                "gene def f([]) -> int: return 0\ngene def f([h, *t]) -> int: return h\n",
                "f"
            ),
            Err(FootprintError::ClauseGroup(_))
        ));
    }
}
