//! 字面量里 javac 在词法阶段就拒绝的写法（JLS 3.10）：没有数字的二进制字面量、不在两个数字
//! 之间的下划线、非法的转义字符、一个 `char` 装不下的字符字面量。

use syntax::{SyntaxKind, SyntaxToken, TextRange, TextSize};

use crate::{view::View, Diagnostic, DiagnosticCode, Severity};

pub(crate) fn literal_diagnostics(view: &View<'_>, out: &mut Vec<Diagnostic>) {
    // 分词器可能和 javac 翻译得不一样的文件里，字面量的边界和内容都可能不同
    if crate::view::may_be_misdecoded(view.db, view.file)
        || crate::view::has_unusual_escape(view.db, view.file)
    {
        return;
    }
    for node in view.nodes() {
        if node.kind() != SyntaxKind::LITERAL {
            continue;
        }
        for token in node.children_with_tokens().filter_map(|e| e.into_token()) {
            if let Some((range, message)) = literal_error(&token) {
                out.push(Diagnostic {
                    range,
                    message,
                    severity: Severity::Error,
                    code: DiagnosticCode::IllegalLiteral,
                    unused: false,
                });
            }
        }
    }
}

fn literal_error(token: &SyntaxToken) -> Option<(TextRange, String)> {
    let raw = token.text();
    let text = syntax::translate_span(raw);
    let whole = |message| Some((token.text_range(), message));
    match token.kind() {
        SyntaxKind::INT_LITERAL
        | SyntaxKind::LONG_LITERAL
        | SyntaxKind::FLOAT_LITERAL
        | SyntaxKind::DOUBLE_LITERAL => whole(number_error(&text)?),
        SyntaxKind::STRING_LITERAL | SyntaxKind::TEXT_BLOCK | SyntaxKind::CHAR_LITERAL => {
            let text_block = token.kind() == SyntaxKind::TEXT_BLOCK;
            let quote = match token.kind() {
                SyntaxKind::STRING_LITERAL => "\"",
                SyntaxKind::TEXT_BLOCK => "\"\"\"",
                _ => "'",
            };
            let inner = text.strip_prefix(quote)?.strip_suffix(quote)?;
            if let Some((at, len)) = illegal_escape(inner, text_block) {
                let message = base_db::tr!("非法的转义字符", "illegal escape character");
                // 没有 Unicode 转义时偏移和原文一致，标在那个转义上（文本块可能跨好几行）
                if raw == text {
                    let start = token.text_range().start()
                        + TextSize::of(quote)
                        + TextSize::from(at as u32);
                    return Some((TextRange::at(start, TextSize::from(len as u32)), message));
                }
                return whole(message);
            }
            let mut chars = inner.chars();
            match (token.kind(), chars.next(), chars.next()) {
                (SyntaxKind::CHAR_LITERAL, Some(c), None) if c.len_utf16() == 2 => {
                    whole(base_db::tr!(
                        "字符字面量包含多个 UTF-16 代码单元",
                        "character literal contains more than one UTF-16 code unit"
                    ))
                }
                _ => None,
            }
        }
        _ => None,
    }
}

/// `inner` 里第一个非法转义的字节偏移和长度。`\s` 是 Java 15 加的，这里不分语言级别，一律不报。
fn illegal_escape(inner: &str, text_block: bool) -> Option<(usize, usize)> {
    let mut chars = inner.char_indices();
    while let Some((at, c)) = chars.next() {
        if c != '\\' {
            continue;
        }
        let next = chars.next().map(|(_, c)| c);
        let legal = match next {
            Some('b' | 't' | 'n' | 'f' | 'r' | 's' | '"' | '\'' | '\\' | '0'..='7') => true,
            Some('\n' | '\r') => text_block,
            // 字面量没闭合是语法错误，不在这里报
            None => true,
            Some(_) => false,
        };
        if !legal {
            return Some((at, 1 + next.map_or(0, char::len_utf8)));
        }
    }
    None
}

/// 数字字面量（已经翻译过 Unicode 转义）的词法错误。
fn number_error(text: &str) -> Option<String> {
    let lower = text.to_ascii_lowercase();
    let mut runs: Vec<&str> = Vec::new();
    if let Some(rest) = lower.strip_prefix("0x") {
        let rest = rest.strip_suffix('l').unwrap_or(rest);
        let (mantissa, exponent) = match rest.split_once('p') {
            Some((m, e)) => (m, Some(e)),
            None => (rest, None),
        };
        runs.extend(mantissa.split('.'));
        if let Some(exponent) = exponent {
            let exponent = exponent.trim_start_matches(['+', '-']);
            runs.push(exponent.strip_suffix(['f', 'd']).unwrap_or(exponent));
        }
    } else if let Some(rest) = lower.strip_prefix("0b") {
        let rest = rest.strip_suffix('l').unwrap_or(rest);
        if !rest.contains(['0', '1']) {
            return Some(base_db::tr!(
                "二进制字面量至少要有一位二进制数字",
                "binary numbers must contain at least one binary digit"
            ));
        }
        runs.push(rest);
    } else {
        let rest = lower.strip_suffix(['l', 'f', 'd']).unwrap_or(&lower);
        let (mantissa, exponent) = match rest.split_once('e') {
            Some((m, e)) => (m, Some(e)),
            None => (rest, None),
        };
        runs.extend(mantissa.split('.'));
        if let Some(exponent) = exponent {
            runs.push(exponent.trim_start_matches(['+', '-']));
        }
    }
    // 下划线只能出现在两个数字之间（JLS 3.10.1）：每段数字都不能以下划线开头或结尾
    runs.iter()
        .any(|run| run.starts_with('_') || run.ends_with('_'))
        .then(|| base_db::tr!("非法的下划线", "illegal underscore"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers() {
        for ok in [
            "0",
            "1_000",
            "1__2",
            "0_7",
            "0x1_F",
            "0x1_dL",
            "0b1_0",
            "1.5_0e1_0",
            "1e-1_0",
            ".5",
            "1.",
            "0x1.8p1_0f",
            "1_0d",
            "1_0L",
        ] {
            assert_eq!(number_error(ok), None, "{ok}");
        }
        for bad in [
            // 分词器把 `1._5` 切成 `1`、`.`、`_5`，这里只测这个函数
            "1_", "1_L", "0x_1", "0b_1", "1_.5", "1._5", "1_e5", "1e_5", "1e+_5", "0x1_p1", "1_f",
        ] {
            assert!(number_error(bad).is_some(), "{bad}");
        }
        assert!(number_error("0b").is_some());
        assert!(number_error("0BL").is_some());
    }

    #[test]
    fn escapes() {
        assert_eq!(illegal_escape("a\\tb\\0\\377\\s\\\\\\'\\\"", false), None);
        assert_eq!(illegal_escape("a\\\n", true), None);
        assert_eq!(illegal_escape("a\\\n", false), Some((1, 2)));
        assert_eq!(illegal_escape("x\\!", false), Some((1, 2)));
        assert_eq!(illegal_escape("x\\é", false), Some((1, 3)));
        assert_eq!(illegal_escape("\\\\!", false), None);
    }
}
