//! 日志占位符检查：SLF4J `Logger`（和它的子类型）的 `trace` / `debug` / `info` / `warn` / `error`，
//! 消息是常量时，`{}` 的个数要和实参个数一致：少了，多出来的值不会输出；多了，日志里留下 `{}` 原文。
//!
//! 最后一个 `Throwable`（SLF4J 输出它的堆栈）和 logstash-logback-encoder 的 `StructuredArgument`（写进 JSON）
//! 可以有占位符，也可以没有。决定结果的实参类型不明时不报。

use base_db::Db;
use hir::{class_header, lookup_class, ClassId, InferenceResult, Resolution, Ty};
use syntax::ast::{self, AstNode};

use crate::{hierarchy_is_resolved, view::View, Diagnostic, DiagnosticCode, Severity};

/// 消息里的占位符个数，规则同 SLF4J 的 `MessageFormatter`：`\{}` 是转义，`\\{}` 又是占位符。
fn placeholders(message: &str) -> usize {
    message
        .match_indices("{}")
        .filter(|(at, _)| {
            let before = &message[..*at];
            !before.ends_with('\\') || before.ends_with("\\\\")
        })
        .count()
}

fn is_class(db: &dyn Db, ty: &Ty, binary: &str) -> bool {
    ty.as_class()
        .and_then(|c| class_header(db, c))
        .is_some_and(|d| &*d.binary_name == binary)
}

/// 调用的是不是 `Logger` 的日志方法；是的话返回消息实参的位置（第一个形参可以是 `Marker`）。
/// 子类型自己加的同名方法形参不同，规则不明，不算。
fn message_index(
    db: &dyn Db,
    logger: ClassId,
    result: &InferenceResult,
    name: &ast::NameRef,
) -> Option<usize> {
    let Resolution::Method(method) = result.resolution(name.syntax().text_range())? else {
        return None;
    };
    if !hir::is_subclass_of(db, method.class, logger) {
        return None;
    }
    let sig = hir::method_sig(db, *method);
    let marker = sig
        .params
        .first()
        .is_some_and(|p| is_class(db, p, "org/slf4j/Marker"));
    let index = usize::from(marker);
    let (message, rest) = sig.params.get(index..)?.split_first()?;
    let known = is_class(db, message, "java/lang/String")
        && rest.iter().all(|p| match p {
            Ty::Array(element) => is_class(db, element, "java/lang/Object"),
            other => {
                is_class(db, other, "java/lang/Object")
                    || is_class(db, other, "java/lang/Throwable")
            }
        });
    known.then_some(index)
}

/// `ty` 是不是 `class` 的子类型；说不准时也返回 `true`。
fn may_be(db: &dyn Db, ty: Option<&Ty>, class: Option<ClassId>) -> bool {
    match ty {
        Some(Ty::Primitive(_) | Ty::Array(_)) => false,
        Some(Ty::Class(id, _)) => {
            !hierarchy_is_resolved(db, *id)
                || class.is_some_and(|class| hir::is_subclass_of(db, *id, class))
        }
        _ => true,
    }
}

pub(crate) fn log_placeholder_diagnostics(view: &View<'_>, out: &mut Vec<Diagnostic>) {
    let db = view.db;
    let Some(logger) = lookup_class(db, view.platform, "org/slf4j/Logger") else {
        return;
    };
    let throwable = lookup_class(db, view.platform, "java/lang/Throwable");
    let structured = lookup_class(
        db,
        view.platform,
        "net/logstash/logback/argument/StructuredArgument",
    );
    for body in &view.bodies {
        let result = body.result(view);
        for call in body.node.descendants().filter_map(ast::MethodCall::cast) {
            let Some(name) = call.name_ref() else {
                continue;
            };
            if !matches!(
                name.text().as_str(),
                "trace" | "debug" | "info" | "warn" | "error"
            ) {
                continue;
            }
            let Some(index) = message_index(db, logger, &result, &name) else {
                continue;
            };
            let args: Vec<ast::Expr> = call
                .arg_list()
                .map(|l| l.args().collect())
                .unwrap_or_default();
            let Some((message, rest)) = args.get(index..).and_then(<[_]>::split_first) else {
                continue;
            };
            let Some(hir::Constant::Str(text)) = hir::expr_constant(db, &result, message.syntax())
            else {
                continue;
            };
            let found = placeholders(&text);
            if found == rest.len() {
                continue;
            }
            let types: Vec<Option<&Ty>> = rest
                .iter()
                .map(|arg| result.type_of(arg.syntax().text_range()))
                .collect();
            // 唯一的实参是数组时，它的元素依次填进占位符，数不清个数
            if matches!(
                types[..],
                [None | Some(Ty::Array(_) | Ty::Null | Ty::Unknown)]
            ) {
                continue;
            }
            let last = types.len().wrapping_sub(1);
            let optional = types
                .iter()
                .enumerate()
                .filter(|(i, ty)| {
                    may_be(db, **ty, structured)
                        || *i == last
                            && (may_be(db, **ty, throwable)
                                // 声明成 `Object` 的值也可能是异常
                                || ty.and_then(Ty::as_class).is_some_and(|c| {
                                    throwable.is_some_and(|t| hir::is_subclass_of(db, t, c))
                                }))
                })
                .count();
            let required = rest.len() - optional;
            let given = if found > rest.len() {
                rest.len()
            } else if found < required {
                required
            } else {
                continue;
            };
            out.push(Diagnostic {
                range: message.syntax().text_range(),
                message: base_db::tr!(
                    "日志消息的占位符 `{{}}` 有 {found} 个，实参有 {given} 个",
                    "Log message has {found} `{{}}` placeholder(s) but {given} argument(s)"
                ),
                severity: Severity::Warning,
                code: DiagnosticCode::LogPlaceholderMismatch,
                unused: false,
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SLF4J: &str = r#"
//- /org/slf4j/Marker.java
package org.slf4j;
public interface Marker {}
//- /org/slf4j/Logger.java
package org.slf4j;
public interface Logger {
    void info(String msg);
    void info(String format, Object arg);
    void info(String format, Object arg1, Object arg2);
    void info(String format, Object... arguments);
    void info(String msg, Throwable t);
    void info(Marker marker, String format, Object arg);
}
//- /net/logstash/logback/argument/StructuredArgument.java
package net.logstash.logback.argument;
public interface StructuredArgument {}
"#;

    /// `statements` 里被报的消息。
    fn reported(statements: &str) -> Vec<String> {
        reported_in(&format!(
            r#"
//- /Main.java
import net.logstash.logback.argument.StructuredArgument;
import org.slf4j.Logger;
import org.slf4j.Marker;
class Main {{
    static final String CONSTANT = "constant";
    void run(Logger log, Marker marker, String s, int n, Object any, Object[] array, String[] strings,
             Exception e, StructuredArgument kv, Missing missing, Broken broken) {{
        {statements}
    }}
}}
class Broken extends Missing {{}}
"#
        ))
    }

    fn reported_in(main: &str) -> Vec<String> {
        let fx = test_fixture::fixture(&format!("{main}{SLF4J}"));
        let file = fx.file_by_path("/Main.java").source;
        let source = file.text(&fx.db);
        crate::diagnostics(&fx.db, file, &crate::DiagnosticsConfig::default())
            .iter()
            .filter(|diag| diag.code == DiagnosticCode::LogPlaceholderMismatch)
            .map(|diag| {
                assert_eq!(diag.severity, Severity::Warning);
                source[usize::from(diag.range.start())..usize::from(diag.range.end())].to_owned()
            })
            .collect()
    }

    #[test]
    fn counts_placeholders_like_slf4j() {
        assert_eq!(placeholders("{} and {}{}"), 3);
        assert_eq!(placeholders("{ } {0} {]"), 0);
        assert_eq!(placeholders(r"\{} {}"), 1);
        assert_eq!(placeholders(r"C:\\{}"), 1);
    }

    #[test]
    fn reports_missing_and_extra_placeholders() {
        assert_eq!(
            reported(
                r#"
        log.info("none");
        log.info("one {}", s);
        log.info("two {} {}", s, n);
        log.info("three {} {} {}", s, n, any);
        log.info(marker, "marker {}", s);
        log.info("extra value", s);
        log.info("extra int {}", s, n);
        log.info("extra of three {}", s, n, s);
        log.info("no value {}");
        log.info("one value {} {}", s);
        log.info(marker, "marker extra", s);
"#
            ),
            [
                "\"extra value\"",
                "\"extra int {}\"",
                "\"extra of three {}\"",
                "\"no value {}\"",
                "\"one value {} {}\"",
                "\"marker extra\"",
            ]
        );
    }

    #[test]
    fn last_throwable_needs_no_placeholder() {
        assert_eq!(
            reported(
                r#"
        log.info("failed", e);
        log.info("failed {}", e);
        log.info("failed {}", s, e);
        log.info("failed {} {}", s, e);
        log.info("maybe an exception", any);
        log.info("not last", e, s);
        log.info("value lost", s, e);
        log.info("too many {} {}", e);
"#
            ),
            ["\"not last\"", "\"value lost\"", "\"too many {} {}\""]
        );
    }

    #[test]
    fn structured_argument_needs_no_placeholder() {
        assert_eq!(
            reported(
                r#"
        log.info("saved", kv);
        log.info("saved {}", kv);
        log.info("saved {}", s, kv);
        log.info("saved", kv, e);
        log.info("lost", kv, s);
"#
            ),
            ["\"lost\""]
        );
    }

    #[test]
    fn single_array_fills_the_placeholders() {
        assert_eq!(
            reported(
                r#"
        log.info("array {} {}", array);
        log.info("array", array);
        log.info("strings {} {}", strings);
        log.info("created {} {}", new Object[] {s, n});
        log.info("two arrays", array, strings);
"#
            ),
            ["\"two arrays\""]
        );
    }

    #[test]
    fn only_constant_messages_are_checked() {
        assert_eq!(
            reported(
                r#"
        log.info(s, n);
        log.info("value " + s, n);
        log.info(String.valueOf(n), n);
        log.info(CONSTANT, n);
        log.info("joined " + "text", n);
"#
            ),
            ["CONSTANT", "\"joined \" + \"text\""]
        );
    }

    #[test]
    fn escaped_placeholder_is_not_counted() {
        assert_eq!(
            reported(
                r#"
        log.info("escaped \\{}");
        log.info("escaped \\{} {}", s);
        log.info("escaped backslash \\\\{}", s);
        log.info("escaped only \\{}", s);
"#
            ),
            ["\"escaped only \\\\{}\""]
        );
    }

    #[test]
    fn unknown_types_that_decide_the_result_are_not_reported() {
        assert_eq!(
            reported(
                r#"
        log.info("last", missing);
        log.info("last {}", s, missing);
        log.info("broken", broken);
        log.info("may be an array {} {}", missing);
        log.info("first {}", missing, s);
        log.info("null", null, null);
        log.info("lost either way", missing, s, s);
        log.info("too many {} {} {}", missing, s);
"#
            ),
            ["\"lost either way\"", "\"too many {} {} {}\"",]
        );
    }

    #[test]
    fn checks_subtypes_but_not_other_loggers() {
        assert_eq!(
            reported_in(
                r#"
//- /Main.java
class Main {
    void run(app.MyLogger mine, shaded.org.slf4j.Logger shaded) {
        mine.info("inherited", "a");
        mine.info("own", 1, "a");
        shaded.info("relocated", "a");
    }
    @SuppressWarnings("LoggingPlaceholderCountMatchesArgumentCount")
    void suppressed(org.slf4j.Logger log) {
        log.info("suppressed", "a");
    }
    void comment(org.slf4j.Logger log) {
        //noinspection PlaceholderCountMatchesArgumentCount
        log.info("suppressed", "a");
    }
}
//- /app/MyLogger.java
package app;
public interface MyLogger extends org.slf4j.Logger {
    void info(String format, int code, String name);
}
//- /shaded/org/slf4j/Logger.java
package shaded.org.slf4j;
public interface Logger {
    void info(String format, Object arg);
}
"#
            ),
            ["\"inherited\""]
        );
    }
}
