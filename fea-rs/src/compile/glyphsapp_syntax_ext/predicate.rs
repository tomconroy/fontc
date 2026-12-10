//! Evaluation of Glyphs.app glyph predicate tokens (`$[...]`).
//!
//! Glyphs.app sources can use a predicate token inside a FEA glyph class to
//! select glyphs by an `NSPredicate`-style expression, e.g.
//! `@ss01 = [ $[name endswith 'ss01'] ];`. At compile time we expand the token
//! into the matching glyphs.
//!
//! What is supported (<https://github.com/googlefonts/fontc/issues/92>, and
//! its phase 2 <https://github.com/googlefonts/fontc/issues/2052>): clauses
//! that compare one of the attributes `name`, `category`, `subCategory`,
//! `case` and `unicode` with one of the operators `beginswith`, `endswith`,
//! `contains`, `like`, `==`/`=`, `!=`/`<>`, and (for `name` only) `<`, `<=`,
//! `>`, `>=`, against a quoted string or a bare word; combined into a boolean
//! expression with `and`/`&&`, `or`/`||`, `not`/`!` and parentheses. Anything
//! else -- other attributes, the `matches`, `in` and `between` operators,
//! aggregates (`{...}`), `like` character classes, unquoted numbers and
//! booleans -- is rejected with a diagnostic naming it. Nothing is quietly
//! ignored: an unsupported predicate never silently selects everything or
//! nothing.
//!
//! The grammar builds a typed [`typed::GlyphsAppPredicate`] AST; validation
//! (`compile::validate`) enforces that subset with diagnostics attached to the
//! offending child, and [`evaluate_predicate`] runs the already-validated tree
//! directly. Like the rest of the compiler, evaluation trusts validation: an
//! out-of-scope predicate that reaches it is a bug, and panics.
//!
//! # Semantics
//!
//! The reference is Glyphs.app's own export (checked against Glyphs 3.5 and
//! 4.1.1), which evaluates the predicate as an `NSPredicate` over the glyphs:
//!
//! - **Precedence**: `not` binds tighter than `and`, and `and` tighter than
//!   `or`, so `not a and b or c` is `((not a) and b) or c`. Parentheses group
//!   as usual, a negation applies to the clause or group that follows it
//!   (`not (a or b)` selects every glyph that matches neither), and negation
//!   can be repeated (`not not a` is `a`).
//! - **Member order** is glyph order, whatever the order or nesting of the
//!   clauses: `name == "b" or name == "a"` is `[a b]`. It is observable in the
//!   compiled tables, since a class-to-class substitution maps pairwise. An
//!   empty result is an empty class.
//! - **Values**: operator keywords are case-insensitive, attribute names and
//!   value comparisons are case-sensitive, and both single and double quotes
//!   are accepted. A bare `nil` or `null` (in any case) is the null, which
//!   only `==` and `!=` compare with: `unicode != nil` selects the glyphs that
//!   have a codepoint. A glyph with no value for an attribute (see
//!   [`crate::compile::VariationInfo::glyph_predicate_attr`]) equals only the
//!   null, and no string operator (`beginswith`, `like`, ...) matches it.
//! - **`case`** is a number in Glyphs.app (`GSCase`), which every glyph has,
//!   compared with `==` or `!=` against the bare constants `noCase`, `upper`,
//!   `lower`, `smallCaps` and `minor`. It is never null, and a quoted value
//!   such as `"noCase"` equals no glyph's case (validation warns).
//!
//! glyphsLib's `TokenExpander` (`Lib/glyphsLib/builder/tokens.py`), which
//! fontmake uses, differs from Glyphs.app in each of these, and we follow
//! Glyphs.app:
//!
//! - it has no parentheses, and no precedence: it reads `a and b or c` from the
//!   right, as `a and (b or c)`. Validation warns about an unparenthesized
//!   predicate whose meaning differs between the two;
//! - it lists an `or`'s matches operand by operand (`[b a]` above), and an
//!   `and`'s in its first operand's order;
//! - it reads `nil` as the string "nil", so `unicode != nil` matches every
//!   glyph, and it compares a missing value as the string "None" in the
//!   string operators;
//! - it compares `case` as the string the source stores, and only that, so a
//!   quoted `"lower"` works and a glyph that stores no case has none;
//! - it types any bare word that *starts with* `yes`, `true`, `no` or `false`
//!   as a boolean, so to it `case == noCase` compares with `False`.
//!
//! A bare (unquoted) value is otherwise a string. NSPredicate's boolean
//! literals (`yes`, `no`, `true`, `false`, whole words in any case) and a bare
//! word starting with a digit, which glyphsLib types as an integer, never equal
//! a glyph attribute; validation rejects those spellings and tells the author
//! to quote them.

use smol_str::SmolStr;

use crate::compile::GlyphPredicateAttr;
use crate::typed;

/// A predicate expression whose clauses are resolved for evaluation.
enum Expr {
    /// `None` for the attribute is `name`, which we answer ourselves
    Clause(
        Option<GlyphPredicateAttr>,
        typed::GlyphsAppPredicateOp,
        Value,
    ),
    Not(Box<Expr>),
    And(Vec<Expr>),
    Or(Vec<Expr>),
}

/// The right-hand side of a clause.
enum Value {
    Text(SmolStr),
    /// NSPredicate's null, spelled as a bare `nil` or `null` in any case
    Null,
    /// A quoted string compared with `case`, which Glyphs.app compares as a
    /// number (`GSCase`), so that it equals no glyph's case
    NeverEqual,
}

impl Expr {
    /// Hoist each clause's attribute, operator and value out of the per-glyph
    /// loop; `value.text()` allocates, so compute it exactly once per clause.
    fn new(expr: &typed::GlyphsAppPredicateExpr) -> Self {
        use typed::GlyphsAppPredicateExpr as E;
        match expr {
            E::Clause(clause) => {
                let attr = clause.attr();
                // attribute names are case-sensitive: `name` is valid, `NAME`
                // is not.
                let attr = (attr.text() != "name").then(|| {
                    GlyphPredicateAttr::from_token(attr.text())
                        .expect("unsupported attributes are rejected by validation")
                });
                let value = clause.value();
                let quoted = matches!(
                    value,
                    typed::GlyphsAppPredicateValue::DoubleQuoted(_)
                        | typed::GlyphsAppPredicateValue::SingleQuoted(_)
                );
                let value = if is_null(&value) {
                    Value::Null
                } else if quoted && attr == Some(GlyphPredicateAttr::Case) {
                    Value::NeverEqual
                } else {
                    Value::Text(value.text().into())
                };
                Expr::Clause(attr, clause.op(), value)
            }
            E::Not(inner) => Expr::Not(Box::new(Self::new(inner))),
            E::And(operands) => Expr::And(operands.iter().map(Self::new).collect()),
            E::Or(operands) => Expr::Or(operands.iter().map(Self::new).collect()),
        }
    }

    /// Whether the glyph `name` satisfies this expression.
    fn matches(
        &self,
        name: &str,
        attr_value: &mut impl FnMut(&str, GlyphPredicateAttr) -> Option<SmolStr>,
    ) -> bool {
        match self {
            Expr::Clause(attr, op, value) => {
                let got = match attr {
                    None => Some(SmolStr::new(name)),
                    Some(attr) => attr_value(name, *attr),
                };
                op_matches(op, got.as_deref(), value)
            }
            Expr::Not(inner) => !inner.matches(name, attr_value),
            Expr::And(operands) => operands.iter().all(|e| e.matches(name, attr_value)),
            Expr::Or(operands) => operands.iter().any(|e| e.matches(name, attr_value)),
        }
    }
}

/// Whether a clause's value is NSPredicate's null: a bare `nil` or `null`, in
/// any case. Quoted, either is a plain string.
pub(crate) fn is_null(value: &typed::GlyphsAppPredicateValue) -> bool {
    matches!(value, typed::GlyphsAppPredicateValue::Bare(token)
        if token.text().eq_ignore_ascii_case("nil") || token.text().eq_ignore_ascii_case("null"))
}

/// Evaluate a validated predicate against a glyph set.
///
/// `glyphs` yields `(id, name)` pairs and MUST be in glyph (GID) order: the
/// matches are returned in that order, which is the order Glyphs.app gives the
/// expanded class.
///
/// `attr_value` answers one glyph's value for an attribute other than `name`,
/// stored in the source or derived from glyph data as Glyphs.app derives it,
/// and `None` when the glyph has none. Validation has already rejected every
/// non-`name` attribute when the source cannot answer at all, so a `None` here
/// always means "this glyph has no value", never "nobody asked the source".
///
/// Validation (`compile::validate`) has already rejected anything outside the
/// supported subset, so evaluation trusts its input like the rest of the
/// compiler; a predicate that violates that invariant is a bug and panics.
pub(crate) fn evaluate_predicate<'a, T>(
    node: &typed::GlyphsAppPredicate,
    glyphs: impl IntoIterator<Item = (T, &'a str)>,
    mut attr_value: impl FnMut(&str, GlyphPredicateAttr) -> Option<SmolStr>,
) -> Vec<T> {
    let expr = Expr::new(&node.expr());
    glyphs
        .into_iter()
        .filter(|(_, name)| expr.matches(name, &mut attr_value))
        .map(|(id, _)| id)
        .collect()
}

/// Whether one glyph satisfies `<attribute> <op> <value>`.
///
/// `got` is the glyph's value for the clause's attribute, `None` when it has
/// none. As in NSPredicate, a missing value equals only null, so it is unequal
/// to every string, and no string operator (`beginswith`, `like`, ...) matches
/// it.
fn op_matches(op: &typed::GlyphsAppPredicateOp, got: Option<&str>, value: &Value) -> bool {
    use typed::GlyphsAppPredicateOp as Op;
    let value = match value {
        // validation allows null only with `==` and `!=`
        Value::Null => {
            return match op {
                Op::Eq(_) => got.is_none(),
                Op::Ne(_) => got.is_some(),
                _ => unreachable!("null with '{}' is rejected by validation", op.text()),
            };
        }
        // validation allows `case` only with `==` and `!=`
        Value::NeverEqual => {
            return match op {
                Op::Eq(_) => false,
                Op::Ne(_) => true,
                _ => unreachable!("'case' with '{}' is rejected by validation", op.text()),
            };
        }
        Value::Text(value) => value.as_str(),
    };
    match op {
        Op::Eq(_) => return got == Some(value),
        Op::Ne(_) => return got != Some(value),
        _ => (),
    }
    let Some(got) = got else {
        return false;
    };
    match op {
        Op::BeginsWith(_) => got.starts_with(value),
        Op::EndsWith(_) => got.ends_with(value),
        Op::Contains(_) => got.contains(value),
        // a case-sensitive shell-style pattern anchored at both ends
        Op::Like(_) => fnmatch(got, value),
        // lexicographic string ordering. Rust's `str` ordering is UTF-8 byte
        // order, which equals Unicode code point order. Validation allows these
        // only on `name`, which every glyph has.
        Op::Lt(_) => got < value,
        Op::Le(_) => got <= value,
        Op::Gt(_) => got > value,
        Op::Ge(_) => got >= value,
        Op::Eq(_) | Op::Ne(_) => unreachable!("handled above"),
        Op::Matches(_) => unreachable!("'matches' is rejected by validation"),
    }
}

/// Whether `text` matches the shell-style pattern `pat`, as Python's
/// `fnmatch.fnmatchcase` does.
///
/// `*` matches any run of characters, `?` exactly one, everything else itself,
/// and the whole of `text` must match. Character classes (`[abc]`) are rejected
/// by validation, so a `[` here is a literal one -- which is also what Python
/// does with a `[` that opens no class.
///
/// Matching is by `char`, not byte: Python's `?` matches one code point.
fn fnmatch(text: &str, pat: &str) -> bool {
    let text: Vec<char> = text.chars().collect();
    let pat: Vec<char> = pat.chars().collect();
    // the classic linear backtracking match: on a mismatch, resume from one
    // character further along the most recent `*`
    let (mut t, mut p) = (0, 0);
    let (mut star, mut star_t) = (None, 0);
    while t < text.len() {
        if p < pat.len() && (pat[p] == '?' || pat[p] == text[t]) {
            t += 1;
            p += 1;
        } else if p < pat.len() && pat[p] == '*' {
            star = Some(p);
            star_t = t;
            p += 1;
        } else if let Some(star) = star {
            p = star + 1;
            star_t += 1;
            t = star_t;
        } else {
            return false;
        }
    }
    pat[p..].iter().all(|c| *c == '*')
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::token_tree::typed::AstNode;

    /// Parse `$[inner]` through the real lexer + grammar, so these tests
    /// exercise the same path the compiler uses.
    fn parse_predicate(inner: &str) -> typed::GlyphsAppPredicate {
        let src = format!("$[{inner}]");
        let (node, diags, err_str) = crate::parse::grammar::debug_parse_output(&src, |parser| {
            crate::parse::grammar::eat_glyphs_predicate(parser, crate::TokenSet::EMPTY);
        });
        assert!(
            !diags.iter().any(|diag| diag.is_error()),
            "`{inner}` produced parse errors that would stop real compilation, so \
             this evaluator test would be exercising a recovered parse:\n{err_str}"
        );
        typed::GlyphsAppPredicate::cast(&node)
            .unwrap_or_else(|| panic!("`{inner}` did not parse as a predicate"))
    }

    // evaluate against a list of (id, name) pairs given in glyph order.
    fn eval(inner: &str, glyphs: &[(u16, &str)]) -> Vec<u16> {
        eval_with_attrs(inner, glyphs, &[])
    }

    /// evaluate with a source that answers attributes from `attrs`, given as
    /// (glyph name, attribute, value) triples; anything absent is unset.
    fn eval_with_attrs(
        inner: &str,
        glyphs: &[(u16, &str)],
        attrs: &[(&str, GlyphPredicateAttr, &str)],
    ) -> Vec<u16> {
        evaluate_predicate(
            &parse_predicate(inner),
            glyphs.iter().map(|(id, name)| (*id, *name)),
            |glyph, attr| {
                attrs
                    .iter()
                    .find(|(g, a, _)| *g == glyph && *a == attr)
                    .map(|(_, _, value)| SmolStr::new(value))
            },
        )
    }

    fn names<'a>(inner: &str, glyphs: &[(u16, &'a str)]) -> Vec<&'a str> {
        let ids = eval(inner, glyphs);
        ids.iter()
            .map(|id| glyphs.iter().find(|(g, _)| g == id).unwrap().1)
            .collect()
    }

    fn sample() -> Vec<(u16, &'static str)> {
        // a small glyph order with arabic-ish suffixes plus some plain glyphs
        [
            "A",
            "A.sc",
            "B",
            "behDotless-ar.init",
            "behDotless-ar.init.fbeh2",
            "behDotless-ar.medi",
            "meem-ar.init",
            "meem-ar.medi",
            "ss01.a",
            "x.ss01",
        ]
        .iter()
        .enumerate()
        .map(|(i, n)| (i as u16, *n))
        .collect()
    }

    #[test]
    fn endswith_single_quote() {
        // DynaPuff form
        let glyphs = sample();
        assert_eq!(names("name endswith 'ss01'", &glyphs), vec!["x.ss01"]);
    }

    #[test]
    fn contains_double_quote() {
        let glyphs = sample();
        assert_eq!(
            names("name contains \"meem-ar\"", &glyphs),
            vec!["meem-ar.init", "meem-ar.medi"]
        );
    }

    #[test]
    fn beginswith() {
        let glyphs = sample();
        assert_eq!(
            names("name beginswith \"behDotless\"", &glyphs),
            vec![
                "behDotless-ar.init",
                "behDotless-ar.init.fbeh2",
                "behDotless-ar.medi"
            ]
        );
    }

    #[test]
    fn flat_and_with_not_equal() {
        // Noto Nastaliq Urdu form: contains X and name != Y and name != Z
        let glyphs = sample();
        assert_eq!(
            names(
                "name contains \"behDotless-ar.init\" and name != \"behDotless-ar.init.fbeh2\"",
                &glyphs
            ),
            vec!["behDotless-ar.init"]
        );
    }

    #[test]
    fn flat_or() {
        let glyphs = sample();
        assert_eq!(
            names(
                "name contains \"meem-ar.init\" or name contains \"meem-ar.medi\"",
                &glyphs
            ),
            vec!["meem-ar.init", "meem-ar.medi"]
        );
    }

    #[test]
    fn or_selects_in_glyph_order() {
        // Glyphs.app expands a predicate in glyph order whatever the clause
        // order (glyphsLib appends clause 1's matches, then clause 2's).
        // Glyph order here is [medi(0), init(1)].
        let glyphs = [(0u16, "x.medi"), (1u16, "x.init")];
        assert_eq!(
            eval(
                "name endswith \".init\" or name endswith \".medi\"",
                &glyphs
            ),
            vec![0, 1]
        );
    }

    #[test]
    fn or_dedups() {
        // a glyph matching both clauses appears once, at its first-clause position
        let glyphs = [(0u16, "ab"), (1u16, "ba")];
        assert_eq!(
            eval("name contains \"a\" or name contains \"b\"", &glyphs),
            vec![0, 1]
        );
    }

    #[test]
    fn empty_result_is_empty() {
        let glyphs = sample();
        assert!(eval("name endswith \"zzzz\"", &glyphs).is_empty());
    }

    #[test]
    fn operator_keywords_case_insensitive() {
        let glyphs = sample();
        assert_eq!(names("name ENDSWITH 'ss01'", &glyphs), vec!["x.ss01"]);
        assert_eq!(
            names(
                "name contains \"meem-ar.init\" OR name contains \"meem-ar.medi\"",
                &glyphs
            ),
            vec!["meem-ar.init", "meem-ar.medi"]
        );
    }

    #[test]
    fn value_case_sensitive() {
        let glyphs = [(0u16, "A.sc"), (1u16, "a.sc")];
        assert_eq!(eval("name beginswith \"A\"", &glyphs), vec![0]);
    }

    #[test]
    fn symbolic_aliases() {
        let glyphs = [(0u16, "a"), (1u16, "b")];
        assert_eq!(eval("name = \"a\"", &glyphs), vec![0]);
        assert_eq!(eval("name == \"a\"", &glyphs), vec![0]);
        assert_eq!(eval("name != \"a\"", &glyphs), vec![1]);
        assert_eq!(eval("name <> \"a\"", &glyphs), vec![1]);
    }

    #[test]
    fn relational_operators_are_lexicographic() {
        // glyphsLib compares the name string with Python's relational
        // operators, i.e. lexicographic ordering.
        let glyphs = [(0u16, "a"), (1u16, "m"), (2u16, "z")];
        assert_eq!(eval("name < \"m\"", &glyphs), vec![0]);
        assert_eq!(eval("name <= \"m\"", &glyphs), vec![0, 1]);
        assert_eq!(eval("name > \"m\"", &glyphs), vec![2]);
        assert_eq!(eval("name >= \"m\"", &glyphs), vec![1, 2]);
    }

    // -- attributes other than `name` --

    /// (glyph, category, case) triples flattened into the attribute table
    fn letters() -> Vec<(&'static str, GlyphPredicateAttr, &'static str)> {
        use GlyphPredicateAttr::*;
        vec![
            ("a", Category, "Letter"),
            ("a", Case, "lower"),
            ("A", Category, "Letter"),
            ("A", Case, "upper"),
            ("one", Category, "Number"),
            // `space` sets nothing at all
        ]
    }

    fn attr_sample() -> Vec<(u16, &'static str)> {
        vec![(0, "a"), (1, "A"), (2, "one"), (3, "space")]
    }

    #[test]
    fn borel_predicate() {
        // Borel's: every lowercase letter with a codepoint
        let mut attrs = letters();
        attrs.push(("a", GlyphPredicateAttr::Unicode, "0061"));
        attrs.push(("A", GlyphPredicateAttr::Unicode, "0041"));
        assert_eq!(
            eval_with_attrs(
                "category like \"Letter\" && case==lower && unicode != nil",
                &attr_sample(),
                &attrs,
            ),
            vec![0]
        );
    }

    #[test]
    fn unset_attribute_matches_nothing_but_is_not_an_error() {
        // `space` sets no category: glyphsLib compares Python None, which is
        // equal to no string
        assert_eq!(
            eval_with_attrs("category == \"Letter\"", &attr_sample(), &letters()),
            vec![0, 1]
        );
        // ... and unequal to every string, so `space` IS selected here
        assert_eq!(
            eval_with_attrs("category != \"Letter\"", &attr_sample(), &letters()),
            vec![2, 3]
        );
    }

    #[test]
    fn unset_attribute_matches_no_string_operator() {
        // NSPredicate: a nil value begins with, ends with, contains and is
        // like nothing. (glyphsLib stringifies it to "None" first, so `space`
        // would match both of these there.)
        assert!(
            eval_with_attrs("category beginswith \"No\"", &attr_sample(), &letters()).is_empty()
        );
        assert_eq!(
            eval_with_attrs("category like \"*\"", &attr_sample(), &letters()),
            vec![0, 1, 2]
        );
    }

    #[test]
    fn quoted_case_equals_nothing() {
        // Glyphs.app compares `case` as a number (`GSCase`), so a quoted
        // string equals no glyph's case, while the bare constant does
        let attrs = vec![
            ("a", GlyphPredicateAttr::Case, "lower"),
            ("A", GlyphPredicateAttr::Case, "noCase"),
        ];
        assert_eq!(
            eval_with_attrs("case == noCase", &attr_sample(), &attrs),
            vec![1]
        );
        assert!(eval_with_attrs("case == \"noCase\"", &attr_sample(), &attrs).is_empty());
        assert!(eval_with_attrs("case == 'lower'", &attr_sample(), &attrs).is_empty());
        assert_eq!(
            eval_with_attrs("case != \"lower\"", &attr_sample(), &attrs),
            vec![0, 1, 2, 3]
        );
    }

    #[test]
    fn nil_is_null() {
        // a bare `nil` (or `null`, in any case) is NSPredicate's null, as in
        // Glyphs.app; glyphsLib reads it as the string "nil"
        let attrs = vec![("a", GlyphPredicateAttr::Unicode, "0061")];
        assert_eq!(
            eval_with_attrs("unicode != nil", &attr_sample(), &attrs),
            vec![0]
        );
        assert_eq!(
            eval_with_attrs("unicode == nil", &attr_sample(), &attrs),
            vec![1, 2, 3]
        );
        assert_eq!(
            eval_with_attrs("unicode == NULL", &attr_sample(), &attrs),
            vec![1, 2, 3]
        );
        // quoted, it is a string
        assert!(eval_with_attrs("unicode == \"nil\"", &attr_sample(), &attrs).is_empty());
        // and every glyph has a name
        assert!(eval("name == nil", &sample()).is_empty());
    }

    #[test]
    fn bare_value_is_a_string() {
        assert_eq!(
            eval_with_attrs("case == lower", &attr_sample(), &letters()),
            vec![0]
        );
        assert_eq!(
            eval_with_attrs("category == Letter", &attr_sample(), &letters()),
            eval_with_attrs("category == \"Letter\"", &attr_sample(), &letters()),
        );
    }

    // -- the `like` operator --

    #[test]
    fn like_without_wildcards_is_equality() {
        let glyphs = [(0u16, "a.init"), (1u16, "a")];
        assert_eq!(eval("name like \"a\"", &glyphs), vec![1]);
    }

    #[test]
    fn like_wildcards() {
        let glyphs = [
            (0u16, "a.init"),
            (1u16, "a.medi"),
            (2u16, "ab.init"),
            (3u16, "a"),
        ];
        assert_eq!(eval("name like \"*.init\"", &glyphs), vec![0, 2]);
        assert_eq!(eval("name like \"a.*\"", &glyphs), vec![0, 1]);
        assert_eq!(eval("name like \"a?init\"", &glyphs), vec![0]);
        assert_eq!(eval("name like \"*\"", &glyphs), vec![0, 1, 2, 3]);
        assert_eq!(eval("name like \"*.*i*\"", &glyphs), vec![0, 1, 2]);
    }

    #[test]
    fn fnmatch_matches_python() {
        // spot checks against `fnmatch.fnmatchcase`
        for (text, pat, expected) in [
            ("", "", true),
            ("", "*", true),
            ("", "?", false),
            ("abc", "abc", true),
            ("abc", "ABC", false),
            ("abc", "a*", true),
            ("abc", "*c", true),
            ("abc", "*b*", true),
            ("abc", "a?c", true),
            ("abc", "a?", false),
            ("abc", "*d*", false),
            ("abc", "**a**b**c**", true),
            ("a.b.c", "a.*.c", true),
            // a multi-byte char is one `?`
            ("é", "?", true),
            // an unclosed class is a literal, as in Python
            ("[a", "[a", true),
        ] {
            assert_eq!(fnmatch(text, pat), expected, "fnmatch({text:?}, {pat:?})");
        }
    }

    #[test]
    fn word_starting_like_a_boolean_is_a_plain_string() {
        // glyphsLib types a bare `noon` as False (a prefix match); to
        // Glyphs.app, and so here, only the whole words are booleans
        let glyphs = [(0u16, "noon"), (1u16, "a")];
        assert_eq!(eval("name == \"noon\"", &glyphs), vec![0]);
        assert_eq!(eval("name == noon", &glyphs), vec![0]);
    }

    // -- boolean structure: parentheses, negation, mixed connectives --

    fn letters_abc() -> Vec<(u16, &'static str)> {
        ["a", "b", "c", "d"]
            .iter()
            .enumerate()
            .map(|(i, n)| (i as u16, *n))
            .collect()
    }

    #[test]
    fn and_binds_tighter_than_or() {
        let glyphs = letters_abc();
        // (a and b) or c; glyphsLib's right grouping would give a and (b or c),
        // which is empty
        assert_eq!(
            names("name == \"a\" and name == \"b\" or name == \"c\"", &glyphs),
            vec!["c"]
        );
        // a or (b and c); left-to-right would give (a or b) and c, empty
        assert_eq!(
            names("name == \"a\" or name == \"b\" and name == \"c\"", &glyphs),
            vec!["a"]
        );
    }

    #[test]
    fn parentheses_override_precedence() {
        let glyphs = letters_abc();
        assert_eq!(
            names(
                "name == \"a\" and (name == \"a\" or name == \"c\")",
                &glyphs
            ),
            vec!["a"]
        );
        assert_eq!(
            names(
                "(name == \"a\" or name == \"b\") and name != \"a\"",
                &glyphs
            ),
            vec!["b"]
        );
        assert_eq!(names("((name == \"d\"))", &glyphs), vec!["d"]);
    }

    #[test]
    fn not_binds_tighter_than_and() {
        let glyphs = letters_abc();
        // (not a) and (a or b)
        assert_eq!(
            names(
                "not name == \"a\" and (name == \"a\" or name == \"b\")",
                &glyphs
            ),
            vec!["b"]
        );
    }

    #[test]
    fn negation_spellings() {
        let glyphs = letters_abc();
        for inner in [
            "not name == \"a\"",
            "NOT name == \"a\"",
            "Not name == \"a\"",
            "! name == \"a\"",
            "!name == \"a\"",
        ] {
            assert_eq!(names(inner, &glyphs), vec!["b", "c", "d"], "{inner}");
        }
        assert_eq!(names("not not name == \"a\"", &glyphs), vec!["a"]);
        assert_eq!(names("!!name == \"a\"", &glyphs), vec!["a"]);
    }

    #[test]
    fn not_over_a_group() {
        let glyphs = letters_abc();
        assert_eq!(
            names("NOT (name == \"a\" OR name == \"c\")", &glyphs),
            vec!["b", "d"]
        );
        assert_eq!(
            names("!(name == \"a\" && name == \"c\")", &glyphs),
            vec!["a", "b", "c", "d"]
        );
    }

    #[test]
    fn negation_matches_every_glyph_with_no_value() {
        // `NOT category == "Letter"` is true of a glyph that sets no category,
        // just as `category != "Letter"` is
        assert_eq!(
            eval_with_attrs("NOT category == \"Letter\"", &attr_sample(), &letters()),
            vec![2, 3]
        );
    }

    #[test]
    fn empty_results_compose() {
        let glyphs = letters_abc();
        assert!(eval("name == \"z\" and not name == \"z\"", &glyphs).is_empty());
        assert_eq!(
            names("name == \"z\" or not name == \"z\"", &glyphs),
            vec!["a", "b", "c", "d"]
        );
    }

    #[test]
    fn nested_expressions_select_in_glyph_order() {
        // glyph order is [a, b, c, d]; Glyphs.app's exports keep it however
        // the operands are ordered or nested
        let glyphs = letters_abc();
        for inner in [
            "name == \"d\" or (name == \"c\" or name == \"a\") and name != \"b\"",
            "(name == \"c\" or name == \"a\") or name == \"d\"",
            "(name == \"d\" or name == \"c\" or name == \"a\") and name != \"b\"",
            "name != \"b\" and (name == \"d\" or name == \"c\" or name == \"a\")",
        ] {
            assert_eq!(names(inner, &glyphs), vec!["a", "c", "d"], "{inner}");
        }
    }

    #[test]
    fn borel_short() {
        // Borel's @short (OFL, github.com/RosaWagner/Borel)
        use GlyphPredicateAttr::*;
        let glyphs = [
            (0u16, "a.init"),
            (1u16, "e.init"),
            (2u16, "a.isol"),
            (3u16, "A.init"),
            (4u16, "a.fina"),
        ];
        let mut attrs = Vec::new();
        for (_, name) in glyphs {
            attrs.push((name, Category, "Letter"));
            let case = if name.starts_with('A') {
                "upper"
            } else {
                "lower"
            };
            attrs.push((name, Case, case));
        }
        assert_eq!(
            eval_with_attrs(
                "(category like \"Letter\" && case==lower && (name endswith \".init\" OR \
                 name endswith \".isol\")) && NOT name beginswith \"e\"",
                &glyphs,
                &attrs,
            ),
            vec![0, 2]
        );
    }
}
