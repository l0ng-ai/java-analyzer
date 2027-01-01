//! `[rules]` in `java-analyzer.toml`: the severity of a diagnostic, by its code.

use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
};

use base_db::{ModuleId, ProjectGraph, Rules};

use crate::{Diagnostic, Severity, ERRORS, RULES};

/// What has no effect in the `[rules]` that `modules` follow.
pub fn rule_problems<'a>(
    graph: &ProjectGraph,
    modules: impl Iterator<Item = &'a ModuleId>,
) -> BTreeSet<String> {
    let rules: BTreeMap<&Path, &Rules> = modules
        .map(|module| &*graph.module(*module).rules)
        .map(|rules| (rules.config.as_path(), rules))
        .collect();
    rules.into_values().flat_map(problems).collect()
}

fn problems(rules: &Rules) -> Vec<String> {
    let malformed = rules.malformed.then(|| {
        base_db::trs!(
            "rules 应当是一个表：[rules]",
            "rules has to be a table: [rules]"
        )
        .to_owned()
    });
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
    let problems = rules.levels.iter().filter_map(problem);
    let problems = malformed.into_iter().chain(problems);
    problems
        .map(|problem| format!("{}: {problem}", rules.config.display()))
        .collect()
}

/// Like suppression in the source, which comes first, this does not apply to errors.
pub fn apply_rules(rules: &Rules, diagnostics: &mut Vec<Diagnostic>) {
    if rules.levels.is_empty() {
        return;
    }
    diagnostics.retain_mut(|diagnostic| {
        if diagnostic.severity == Severity::Error {
            return true;
        }
        match rules
            .levels
            .get(diagnostic.code.as_str())
            .map(String::as_str)
        {
            Some("off") => return false,
            Some("warning") => diagnostic.severity = Severity::Warning,
            Some("error") => diagnostic.severity = Severity::Error,
            _ => {}
        }
        true
    });
}
