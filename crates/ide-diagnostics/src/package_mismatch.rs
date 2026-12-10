//! 包声明和文件所在目录不对应。
//!
//! javac 不检查这一点（只要编译时把文件都传进去就能过），但 IDE 会：
//! `src/main/java/com/example/Wrong.java` 里写 `package com.bbb.demo;` 时，
//! IntelliJ IDEA 在包声明上报 "Package name ... does not correspond to the file path ..."。
//! 这里只在目录可以核对时检查：工作区里属于已知源码根的文件，跳过生成代码、
//! 没有包声明的文件（默认包）和紧凑源文件。

use base_db::{Db, SourceFile, SourceRootKind};
use syntax::{ast::AstNode, SyntaxKind};

use crate::{Diagnostic, DiagnosticCode, Severity};

pub(crate) fn package_mismatch_diagnostics(
    db: &dyn Db,
    file: SourceFile,
    out: &mut Vec<Diagnostic>,
) {
    // 散落文件、库源码、没有工程信息时返回 None：目录无从核对，相信声明
    let Some((root, relative)) = base_db::source_root_package_dir(db, file) else {
        return;
    };
    // 注解处理器等生成的代码写到哪里都有可能
    if root == SourceRootKind::Generated {
        return;
    }
    let cu = base_db::parse(db, file).tree();
    // 紧凑源文件不能声明包，由 CompactSourceFile 检查报告
    if hir::is_compact_source(&cu) {
        return;
    }
    // 分词器和 javac 可能翻译得不一样的文件（编码、少见转义）里包名文本不可靠
    if crate::view::may_be_misdecoded(db, file) || crate::view::has_unusual_escape(db, file) {
        return;
    }
    let Some(package) = cu.package() else {
        return;
    };
    // 写了一半的包声明（`package com.;`）不查，名字可能只是前缀
    if package
        .syntax()
        .descendants()
        .any(|node| node.kind() == SyntaxKind::ERROR)
    {
        return;
    }
    let Some(name) = package.name() else {
        return;
    };
    let declared = name.segments().join("/");
    if declared.is_empty() || declared == relative {
        return;
    }
    out.push(Diagnostic {
        range: package.syntax().text_range(),
        message: base_db::tr!(
            "包名 `{}` 与文件路径 `{}` 不对应",
            "Package name '{}' does not correspond to the file path '{}'",
            declared.replace('/', "."),
            relative.replace('/', ".")
        ),
        severity: Severity::Error,
        code: DiagnosticCode::PackageMismatch,
        unused: false,
    });
}
