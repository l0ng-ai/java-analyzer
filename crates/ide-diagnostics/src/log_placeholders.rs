//! 日志占位符检查：SLF4J `Logger`（和它的子类型）的 `trace` / `debug` / `info` / `warn` / `error`，
//! 消息是常量时，`{}` 的个数要和实参个数一致：少了，多出来的值不会输出；多了，日志里留下 `{}` 原文。
//!
//! 最后一个 `Throwable`（SLF4J 输出它的堆栈）和 logstash-logback-encoder 的 `StructuredArgument`（写进 JSON）
//! 可以有占位符，也可以没有。决定结果的实参类型不明时不报。

use base_db::{Db, Workspace};
use hir::{
    class_header, lookup_any_class, ClassId, ClassKind, InferenceResult, Platform, Resolution, Ty,
};
use syntax::ast::{self, AstNode};

use crate::{hierarchy_is_resolved, view::View, Diagnostic, DiagnosticCode, Severity};

const METHODS: [&str; 5] = ["trace", "debug", "info", "warn", "error"];

/// 平台上有没有 SLF4J。单独缓存：不然每个体都依赖平台上有哪些类。
#[salsa::tracked(returns(clone))]
fn has_slf4j(db: &dyn Db, _ws: Workspace, platform: Platform) -> bool {
    lookup_any_class(db, platform, "org/slf4j/Logger").is_some()
}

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

/// 按名字比较而不是按类：几个模块可以用同一个库的不同版本，每个版本是不同的类。
fn is_subclass_of(db: &dyn Db, class: ClassId, names: &[&str]) -> bool {
    std::iter::once(class)
        .chain(hir::all_supers(db, class).iter().copied())
        .any(|c| names.contains(&c.binary_name(db).as_str()))
}

fn is_class(db: &dyn Db, ty: &Ty, binary: &str) -> bool {
    ty.as_class().is_some_and(|c| c.binary_name(db) == binary)
}

/// 调用的是不是 `Logger` 的日志方法；是的话返回消息实参的位置（第一个形参可以是 `Marker`），以及方法是不是变长的。
/// 子类型自己加的同名方法形参不同，规则不明，不算。
fn log_call(db: &dyn Db, result: &InferenceResult, name: &ast::NameRef) -> Option<(usize, bool)> {
    let Resolution::Method(method) = result.resolution(name.syntax().text_range())? else {
        return None;
    };
    if !is_subclass_of(db, method.class, &["org/slf4j/Logger"]) {
        return None;
    }
    let sig = hir::method_sig(db, *method);
    let index = usize::from(is_class(db, sig.params.first()?, "org/slf4j/Marker"));
    let (message, rest) = sig.params.get(index..)?.split_first()?;
    let known = is_class(db, message, "java/lang/String")
        && rest.iter().all(|p| match p {
            Ty::Array(element) => is_class(db, element, "java/lang/Object"),
            other => {
                is_class(db, other, "java/lang/Object")
                    || is_class(db, other, "java/lang/Throwable")
            }
        });
    known.then_some((index, sig.varargs))
}

/// `verify(logger).info("saved", id)`：Mockito 在核对或设定调用，不写日志。
fn on_mockito(db: &dyn Db, result: &InferenceResult, call: &ast::MethodCall) -> bool {
    let Some(ast::Expr::MethodCall(receiver)) = call.receiver() else {
        return false;
    };
    receiver
        .name_ref()
        .and_then(|name| result.resolution(name.syntax().text_range()))
        .is_some_and(|r| match r {
            Resolution::Method(m) => m.class.binary_name(db).starts_with("org/mockito/"),
            _ => false,
        })
}

/// 实参的类型。条件表达式有一个分支的类型不明时，推断只用另一个分支的类型，这里算不明。
fn arg_type(db: &dyn Db, platform: Platform, result: &InferenceResult, arg: &ast::Expr) -> Ty {
    let known = match arg {
        ast::Expr::ParenExpr(paren) => {
            return paren
                .expr()
                .map_or(Ty::Unknown, |e| arg_type(db, platform, result, &e))
        }
        ast::Expr::ConditionalExpr(cond) => [cond.then_expr(), cond.else_expr()]
            .into_iter()
            .all(|e| e.is_some_and(|e| arg_type(db, platform, result, &e) != Ty::Unknown)),
        ast::Expr::SwitchExpr(_) => false,
        _ => true,
    };
    match result.type_of(arg.syntax().text_range()) {
        Some(ty) if known => ty.upper_bound(db, platform),
        _ => Ty::Unknown,
    }
}

/// 值写进 JSON，不需要占位符。`Markers.append` 声明成 `LogstashMarker`，返回的对象也是 `StructuredArgument`。
/// 说不准时也返回 `true`。
fn may_be_structured(db: &dyn Db, ty: &Ty) -> bool {
    match ty {
        Ty::Primitive(_) | Ty::Array(_) => false,
        Ty::Class(id, _) => {
            !hierarchy_is_resolved(db, *id)
                || is_subclass_of(
                    db,
                    *id,
                    &[
                        "net/logstash/logback/argument/StructuredArgument",
                        "net/logstash/logback/marker/LogstashMarker",
                    ],
                )
        }
        _ => true,
    }
}

/// 值可能是异常：`Throwable` 的子类型、`Object`，以及异常类可以实现的接口（Spring 的 `ErrorResponse`）。
/// JDK 的接口（`List`、`CharSequence`）不算。
fn may_be_throwable(db: &dyn Db, ty: &Ty) -> bool {
    match ty {
        Ty::Primitive(_) | Ty::Array(_) => false,
        Ty::Class(id, _) => {
            let name = id.binary_name(db);
            !hierarchy_is_resolved(db, *id)
                || matches!(name.as_str(), "java/lang/Object" | "java/io/Serializable")
                || is_subclass_of(db, *id, &["java/lang/Throwable"])
                || !name.starts_with("java/")
                    && class_header(db, *id).is_some_and(|d| d.kind == ClassKind::Interface)
        }
        _ => true,
    }
}

pub(crate) fn log_placeholder_diagnostics(view: &View<'_>, out: &mut Vec<Diagnostic>) {
    let db = view.db;
    for body in &view.bodies {
        let text = body.text(view);
        if !METHODS.iter().any(|name| text.contains(name))
            || !has_slf4j(db, base_db::workspace(db), view.platform)
        {
            continue;
        }
        let result = body.result(view);
        for call in body.node.descendants().filter_map(ast::MethodCall::cast) {
            let Some(name) = call.name_ref() else {
                continue;
            };
            if !METHODS.contains(&name.text().as_str()) {
                continue;
            }
            let Some((index, varargs)) = log_call(db, &result, &name) else {
                continue;
            };
            let args: Vec<ast::Expr> = call
                .arg_list()
                .map(|l| l.args().collect())
                .unwrap_or_default();
            let Some((message, rest)) = args.get(index..).and_then(<[_]>::split_first) else {
                continue;
            };
            let Ok(hir::Constant::Str(text)) =
                hir::strict_expr_constant(db, &result, message.syntax())
            else {
                continue;
            };
            let found = placeholders(&text);
            let given = rest.len();
            if found == given || on_mockito(db, &result, &call) {
                continue;
            }
            let types: Vec<Ty> = rest
                .iter()
                .map(|arg| arg_type(db, view.platform, &result, arg))
                .collect();
            // 唯一的实参是对象数组时，它的元素依次填进占位符，数不清个数；别的数组也不看
            if let [single] = &types[..] {
                if varargs || matches!(single, Ty::Array(_) | Ty::Null | Ty::Unknown) {
                    continue;
                }
            }
            let optional = types
                .iter()
                .enumerate()
                .filter(|(i, ty)| {
                    may_be_structured(db, ty) || i + 1 == given && may_be_throwable(db, ty)
                })
                .count();
            let required = given - optional;
            let text = if found > given {
                base_db::tr!(
                    "消息有 {found} 个占位符 `{{}}`，只给了 {given} 个实参",
                    "Log message has {found} `{{}}` placeholder(s) but {given} argument(s) given"
                )
            } else if found < required {
                base_db::tr!(
                    "消息只有 {found} 个占位符 `{{}}`，至少要有 {required} 个才能输出所有的值",
                    "Log message has {found} `{{}}` placeholder(s) but needs at least {required} to log every value"
                )
            } else {
                continue;
            };
            out.push(Diagnostic {
                range: message.syntax().text_range(),
                message: text,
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
//- /net/logstash/logback/marker/LogstashMarker.java
package net.logstash.logback.marker;
public class LogstashMarker implements org.slf4j.Marker {}
//- /app/ErrorResponse.java
package app;
public interface ErrorResponse {}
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
             Exception e, StructuredArgument kv, Missing missing, Broken broken, app.ErrorResponse response,
             java.util.List<String> list, net.logstash.logback.marker.LogstashMarker field) {{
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
        log.info("not last {}", e, s);
        log.info("value lost", s, e);
        log.info("too many {} {}", e);
        log.info("may be implemented by an exception", response);
        log.info("no exception is a list", list);
"#
            ),
            [
                "\"not last {}\"",
                "\"value lost\"",
                "\"too many {} {}\"",
                "\"no exception is a list\""
            ]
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
        log.info("appended {}", s, field);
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
        log.info("numbers {} {}", new int[] {1, 2});
        log.info("created {} {}", new Object[] {s, n});
        log.info("two arrays", array, strings);
        java.util.function.Supplier<? extends Object[]> supplier = null;
        log.info("captured {} {}", supplier.get());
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
        final String local = "local";
        log.info(local, n);
        String variable = "variable";
        log.info(variable, n);
"#
            ),
            ["CONSTANT", "\"joined \" + \"text\"", "local"]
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
        log.info("one branch", n > 0 ? missing : "none");
        log.info("both branches", n > 0 ? s : "none");
        log.info("lost either way", missing, s, s);
        log.info("too many {} {} {}", missing, s);
"#
            ),
            [
                "\"both branches\"",
                "\"lost either way\"",
                "\"too many {} {} {}\"",
            ]
        );
    }

    #[test]
    fn mockito_verifications_are_not_log_calls() {
        assert_eq!(
            reported_in(
                r#"
//- /Main.java
class Main {
    void run(org.slf4j.Logger log, org.mockito.InOrder inOrder) {
        org.mockito.Mockito.verify(log).info("verified", "a");
        inOrder.verify(log).info("verified in order", "a");
        same(log).info("logged", "a");
    }
    static <T> T same(T value) { return value; }
}
//- /org/mockito/Mockito.java
package org.mockito;
public class Mockito {
    public static <T> T verify(T mock) { return mock; }
}
//- /org/mockito/InOrder.java
package org.mockito;
public interface InOrder {
    <T> T verify(T mock);
}
"#
            ),
            ["\"logged\""]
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
        mine.info("declared again {}", "a", "b");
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
    @Override void info(String format, Object arg1, Object arg2);
}
//- /shaded/org/slf4j/Logger.java
package shaded.org.slf4j;
public interface Logger {
    void info(String format, Object arg);
}
"#
            ),
            ["\"inherited\"", "\"declared again {}\""]
        );
    }
}
