//! `[rules]` in `java-analyzer.toml`: the severity of a diagnostic, by its code.

use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
    sync::Arc,
};

use base_db::{ModuleId, ProjectGraph, Rules};

use crate::{Diagnostic, Severity, ERRORS, RULES};

/// What is invalid in the `[rules]` that `modules` follow.
pub fn rule_problems<'a>(
    graph: &ProjectGraph,
    modules: impl Iterator<Item = &'a ModuleId>,
) -> BTreeSet<String> {
    let dirs = modules.flat_map(|module| {
        let module = graph.module(*module);
        let sources = module.source_roots.iter().map(|root| &root.path);
        std::iter::once(&module.root).chain(sources)
    });
    let rules: BTreeMap<&Path, &Rules> = dirs
        .flat_map(|dir| graph.rules_of(dir))
        .map(|rules| (rules.config.as_path(), &**rules))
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

/// Like suppression in the source, which comes first, this does not apply to errors. When several projects
/// compile the file, each diagnostic has the highest severity that one of them gives it, so that checking
/// them together does not miss what checking one of them reports.
pub fn apply_rules(rules: &[Arc<Rules>], diagnostics: &mut Vec<Diagnostic>) {
    if rules.iter().all(|rules| rules.levels.is_empty()) {
        return;
    }
    diagnostics.retain_mut(|diagnostic| {
        if diagnostic.severity == Severity::Error {
            return true;
        }
        let level = |rules: &Arc<Rules>| {
            let level = rules.levels.get(diagnostic.code.as_str());
            match level.map(String::as_str) {
                Some("off") => None,
                Some("warning") => Some(Severity::Warning),
                Some("error") => Some(Severity::Error),
                _ => Some(diagnostic.severity),
            }
        };
        let highest = rules.iter().filter_map(level).min();
        diagnostic.severity = highest.unwrap_or(diagnostic.severity);
        highest.is_some()
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_code_is_explained() {
        let docs = include_str!("../../../docs/rules.md");
        let rules = RULES.iter().map(|code| format!("### `{code}`"));
        let errors = ERRORS.iter().map(|code| format!("| `{code}` |"));
        let missing: Vec<_> = rules.chain(errors).filter(|e| !docs.contains(e)).collect();
        assert!(missing.is_empty(), "add to docs/rules.md: {missing:?}");
    }
}
