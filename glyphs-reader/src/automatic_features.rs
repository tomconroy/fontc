//! Automatic feature code, brought in line with the glyphs an instance exports.
//!
//! Glyphs writes some classes and features itself (`automatic = 1`) and
//! writes them again on export, from the glyphs that export. An instance that
//! removes glyphs (`Remove Glyphs`, `Keep Glyphs`) or renames them therefore
//! gets automatic code without the glyphs it lost, while the code a designer
//! wrote by hand is left exactly as it is: a hand-written rule naming a
//! removed glyph fails Glyphs' export too.
//!
//! The source stores the code Glyphs last generated, for the font's own
//! glyphs. Taking out what names a glyph the instance doesn't export gives the
//! code Glyphs generates for the instance:
//!
//! * a class keeps the members that export;
//! * a rule naming a glyph that doesn't export goes, and an alternate
//!   (`from [...]`) list keeps the alternates that do;
//! * a lookup left with no rule goes, and so does a feature;
//! * `aalt` names only the features that are left.

use std::collections::HashSet;

use smol_str::SmolStr;

/// Words of a rule that are not glyph names.
const KEYWORDS: &[&str] = &[
    "sub",
    "substitute",
    "rsub",
    "reversesub",
    "pos",
    "position",
    "enum",
    "enumerate",
    "ignore",
    "by",
    "from",
    "lookup",
    "NULL",
];

/// The glyph name a token stands for, if it is one: not a keyword, class,
/// number or value record. A leading backslash escapes a name.
fn glyph_name(token: &str) -> Option<&str> {
    let token = token.trim_end_matches('\'');
    if token.is_empty()
        || matches!(token, "[" | "]" | ";" | "," | "{" | "}")
        || KEYWORDS.contains(&token)
        || token.starts_with([
            '@', '<', '$', '-', '0', '1', '2', '3', '4', '5', '6', '7', '8', '9',
        ])
    {
        return None;
    }
    Some(token.strip_prefix('\\').unwrap_or(token))
}

/// Space out the punctuation of a statement so it splits into tokens.
fn tokens(statement: &str) -> Vec<String> {
    let mut spaced = String::with_capacity(statement.len() + 16);
    for c in statement.chars() {
        match c {
            '[' | ']' | ';' | ',' | '{' | '}' => {
                spaced.push(' ');
                spaced.push(c);
                spaced.push(' ');
            }
            _ => spaced.push(c),
        }
    }
    spaced.split_whitespace().map(str::to_string).collect()
}

/// Whether a line is a substitution or positioning rule.
fn is_rule(line: &str) -> bool {
    let first = line.split_whitespace().next().unwrap_or_default();
    matches!(
        first,
        "sub"
            | "substitute"
            | "rsub"
            | "reversesub"
            | "pos"
            | "position"
            | "enum"
            | "enumerate"
            | "ignore"
    )
}

/// The members of an automatic class that export.
///
/// The class is `@Name = [ a b c\n];`, as the reader writes a class.
pub(crate) fn filter_class(content: &str, exports: &HashSet<SmolStr>) -> String {
    let (Some(open), Some(close)) = (content.find('['), content.rfind(']')) else {
        return content.to_string();
    };
    if close < open {
        return content.to_string();
    }
    let members: Vec<&str> = content[open + 1..close]
        .split_whitespace()
        .filter(|token| glyph_name(token).is_none_or(|name| exports.contains(name)))
        .collect();
    format!(
        "{}[ {}\n{}",
        &content[..open],
        members.join(" "),
        &content[close..]
    )
}

/// An automatic class with the member `from` renamed `to`.
///
/// A glyph that 'Rename Glyphs' moves to a name no glyph had is the same
/// glyph to Glyphs, and its automatic classes list it under the new name
/// (with `*.cv01.ss02=*.ss02`, `a.cv01.ss02` is in `@Lowercase` as `a.ss02`).
pub(crate) fn rename_in_class(content: &str, from: &str, to: &str) -> String {
    let (Some(open), Some(close)) = (content.find('['), content.rfind(']')) else {
        return content.to_string();
    };
    if close < open {
        return content.to_string();
    }
    let members: Vec<&str> = content[open + 1..close]
        .split_whitespace()
        .map(|token| {
            if glyph_name(token) == Some(from) {
                to
            } else {
                token
            }
        })
        .collect();
    format!(
        "{}[ {}\n{}",
        &content[..open],
        members.join(" "),
        &content[close..]
    )
}

/// A rule, without what doesn't export; `None` when the rule goes.
fn filter_rule(line: &str, exports: &HashSet<SmolStr>) -> Option<String> {
    let exported = |token: &String| glyph_name(token).is_none_or(|name| exports.contains(name));
    let tokens = tokens(line);
    if let Some(from) = tokens.iter().position(|t| t == "from") {
        // sub a from [a.alt1 a.alt2];
        let (head, alternates) = tokens.split_at(from + 1);
        if !head.iter().all(exported) {
            return None;
        }
        let kept: Vec<&String> = alternates
            .iter()
            .filter(|t| !matches!(t.as_str(), "[" | "]" | ";"))
            .filter(|t| exported(t))
            .collect();
        if kept.is_empty() {
            return None;
        }
        let indent = &line[..line.len() - line.trim_start().len()];
        let head: Vec<&str> = head.iter().map(String::as_str).collect();
        let kept: Vec<&str> = kept.iter().map(|t| t.as_str()).collect();
        return Some(format!("{indent}{} [{}];", head.join(" "), kept.join(" ")));
    }
    tokens.iter().all(exported).then(|| line.to_string())
}

/// An automatic feature without the rules that name a glyph that doesn't
/// export, and without lookups left empty, with the number of rules left.
pub(crate) fn filter_feature(content: &str, exports: &HashSet<SmolStr>) -> (String, usize) {
    let mut out: Vec<String> = Vec::new();
    // for each open lookup block: where it starts in `out`, rules kept in it
    let mut blocks: Vec<(usize, usize)> = Vec::new();
    let mut rules = 0;
    for line in content.lines() {
        let trimmed = line.trim();
        if is_rule(trimmed) {
            if let Some(kept) = filter_rule(line, exports) {
                out.push(kept);
                rules += 1;
                if let Some(block) = blocks.last_mut() {
                    block.1 += 1;
                }
            }
            continue;
        }
        if trimmed.starts_with("lookup ") && trimmed.ends_with('{') {
            blocks.push((out.len(), 0));
        } else if trimmed.starts_with('}')
            && trimmed.ends_with(';')
            && trimmed != "};"
            && let Some((start, kept)) = blocks.last().copied()
        {
            // `} name;` closes the innermost lookup block
            blocks.pop();
            if kept == 0 {
                out.truncate(start);
                continue;
            }
            if let Some(outer) = blocks.last_mut() {
                outer.1 += kept;
            }
        } else if trimmed.starts_with("lookup ") && trimmed.ends_with(';') {
            // a reference to a lookup defined elsewhere is a rule of sorts
            rules += 1;
            if let Some(block) = blocks.last_mut() {
                block.1 += 1;
            }
        }
        out.push(line.to_string());
    }
    let mut filtered = out.join("\n");
    if content.ends_with('\n') {
        filtered.push('\n');
    }
    (filtered, rules)
}

/// `aalt` naming only the features in `present`, with the number of features
/// and rules left in it.
pub(crate) fn filter_aalt(
    content: &str,
    exports: &HashSet<SmolStr>,
    present: &HashSet<SmolStr>,
) -> (String, usize) {
    let mut named = 0;
    let kept: Vec<&str> = content
        .lines()
        .filter(|line| {
            let trimmed = line.trim();
            let Some(tag) = trimmed
                .strip_prefix("feature ")
                .and_then(|rest| rest.strip_suffix(';'))
                .map(str::trim)
            else {
                return true;
            };
            let keep = present.contains(tag);
            named += usize::from(keep);
            keep
        })
        .collect();
    let mut joined = kept.join("\n");
    if content.ends_with('\n') {
        joined.push('\n');
    }
    let (filtered, rules) = filter_feature(&joined, exports);
    (filtered, named + rules)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn exports(names: &[&str]) -> HashSet<SmolStr> {
        names.iter().map(SmolStr::new).collect()
    }

    #[test]
    fn a_class_keeps_the_members_that_export() {
        let class = "# automatic\n@Uppercase = [ A A.cv01 B \\C D.ss01\n];";
        assert_eq!(
            filter_class(class, &exports(&["A", "B", "C"])),
            "# automatic\n@Uppercase = [ A B \\C\n];"
        );
    }

    #[test]
    fn a_moved_glyph_keeps_its_place_in_a_class() {
        let class = "# automatic\n@Lowercase = [ a a.cv01.ss02 b\n];";
        assert_eq!(
            rename_in_class(class, "a.cv01.ss02", "a.ss02"),
            "# automatic\n@Lowercase = [ a a.ss02 b\n];"
        );
    }

    #[test]
    fn a_rule_naming_a_removed_glyph_goes() {
        let feature = "feature cv01 {\n# automatic\nsub A by A.cv01;\nsub B by B.cv01;\n} cv01;";
        let (code, rules) = filter_feature(feature, &exports(&["A", "A.cv01", "B"]));
        assert_eq!(
            code,
            "feature cv01 {\n# automatic\nsub A by A.cv01;\n} cv01;"
        );
        assert_eq!(rules, 1);
    }

    #[test]
    fn a_feature_with_no_rule_left_has_none() {
        let feature = "feature cv01 {\n# automatic\nsub B by B.cv01;\n} cv01;";
        assert_eq!(filter_feature(feature, &exports(&["B"])).1, 0);
    }

    #[test]
    fn alternates_keep_what_exports() {
        let feature = "sub A from [A.ss01 A.cv01 A.ss02];\nsub B from [B.cv01];";
        let (code, rules) = filter_feature(feature, &exports(&["A", "A.ss01", "A.ss02", "B"]));
        assert_eq!(code, "sub A from [A.ss01 A.ss02];");
        assert_eq!(rules, 1);
    }

    #[test]
    fn an_empty_lookup_goes_and_a_full_one_stays() {
        let feature = "script latn;\nlanguage FRA;\nlookup locl_latn_0 {\n\tsub a by a.loclFRA;\n} locl_latn_0;\nlanguage NLD;\nlookup locl_latn_1 {\n\tsub ij by ij.loclNLD;\n} locl_latn_1;\n";
        let (code, rules) = filter_feature(feature, &exports(&["a", "a.loclFRA", "ij"]));
        assert_eq!(
            code,
            "script latn;\nlanguage FRA;\nlookup locl_latn_0 {\n\tsub a by a.loclFRA;\n} locl_latn_0;\nlanguage NLD;\n"
        );
        assert_eq!(rules, 1);
    }

    #[test]
    fn ligatures_and_value_records_are_read_as_glyphs_and_numbers() {
        let feature = "sub N o period by numero;\npos A <0 480 0 0>;\nsub f i by f_i;";
        let (code, rules) = filter_feature(
            feature,
            &exports(&["N", "o", "period", "numero", "A", "f", "i"]),
        );
        assert_eq!(code, "sub N o period by numero;\npos A <0 480 0 0>;");
        assert_eq!(rules, 2);
    }

    #[test]
    fn aalt_names_only_the_features_left() {
        let aalt =
            "feature aalt {\n# automatic\nfeature locl;\nfeature cv01;\nfeature ss01;\n} aalt;";
        let present = ["locl", "ss01"].into_iter().map(SmolStr::new).collect();
        let (code, count) = filter_aalt(aalt, &exports(&[]), &present);
        assert_eq!(
            code,
            "feature aalt {\n# automatic\nfeature locl;\nfeature ss01;\n} aalt;"
        );
        assert_eq!(count, 2);
    }
}
