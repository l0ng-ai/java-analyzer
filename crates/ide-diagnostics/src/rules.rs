//! `[rules]` in `java-analyzer.toml`: the severity of a diagnostic, by its code.

use std::path::Path;

use base_db::Rules;

use crate::{Diagnostic, Severity, ERRORS, RULES};

/// The entries of `rules` that have no effect. `config` is the file with them.
pub fn rule_problems(config: &Path, rules: &Rules) -> Vec<String> {
    let problem = |(code, level): (&String, &String)| {
        if ERRORS.contains(&code.as_str()) {
            Some(base_db::tr!(
                "[rules] 里的 `{code}` 一定是错误，不能修改",
                "`{code}` in [rules] is always an error and cannot be changed"
            ))
        } else if !RULES.contains(&code.as_str()) {
            Some(base_db::tr!(
                "[rules] 里的代码 `{code}` 不认识",
                "unknown code `{code}` in [rules]"
            ))
        } else if !matches!(level.as_str(), "error" | "warning" | "off") {
            Some(base_db::tr!(
                "[rules] 里 `{code}` 的值 `{level}` 不认识，可以写 error、warning 或 off",
                "unknown value `{level}` for `{code}` in [rules], expected error, warning or off"
            ))
        } else {
            None
        }
    };
    let problems = rules.iter().filter_map(problem);
    problems
        .map(|problem| format!("{}: {problem}", config.display()))
        .collect()
}

/// Like suppression in the source, which comes first, this does not apply to errors.
pub fn apply_rules(rules: &Rules, diagnostics: &mut Vec<Diagnostic>) {
    if rules.is_empty() {
        return;
    }
    diagnostics.retain_mut(|diagnostic| {
        if diagnostic.severity == Severity::Error {
            return true;
        }
        match rules.get(diagnostic.code.as_str()).map(String::as_str) {
            Some("off") => return false,
            Some("warning") => diagnostic.severity = Severity::Warning,
            Some("error") => diagnostic.severity = Severity::Error,
            _ => {}
        }
        true
    });
}
