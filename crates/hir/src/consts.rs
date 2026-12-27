//! 常量表达式求值（JLS 15.29）：字面量、一元 / 二元运算、条件表达式、到基本类型和 `String`
//! 的强制转换，以及对其它常量变量（带常量初值的 `final` 字段和局部变量）的引用。
//!
//! 依赖库字段的常量值来自 class 文件的 `ConstantValue` 属性。

use std::cell::{Cell, RefCell};

use base_db::Db;
use hir_def::{FieldConstant, FieldId, PrimitiveType, TypeRef};
use hir_ty::{
    body_syntax, field_data, infer, BodyId, InferenceResult, LocalId, LocalKind, Resolution, Ty,
};

use crate::LocalDef;
use rustc_hash::FxHashMap;
use syntax::{
    ast::{self, AstNode},
    SyntaxKind, SyntaxNode,
};

#[derive(Clone, Debug, PartialEq)]
pub enum Constant {
    Bool(bool),
    Char(u16),
    Int(i32),
    Long(i64),
    Float(f32),
    Double(f64),
    Str(String),
    /// Only strings with unpaired surrogates need this representation.
    StrUtf16(Vec<u16>),
}

/// 表达式没有常量值的原因。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NoConstant {
    /// 确定不是常量表达式（JLS §15.29）
    Never,
    /// 不知道是不是：引用没有解析、类型有错、引用链太深，或者求值器不认识的写法
    Unknown,
}

type Value = Result<Constant, NoConstant>;

/// 求过的常量变量，每个只展开一次；正在求的先记成不知道，挡住循环定义。
type Seen<K> = RefCell<FxHashMap<K, Value>>;

/// 常量变量互相引用的最大深度（防止循环定义）。
const MAX_DEPTH: u32 = 16;

impl Constant {
    /// Java 源码写法：`42`、`42L`、`1.5f`、`'a'`、`"text"`。
    pub fn render(&self) -> String {
        match self {
            Constant::Bool(b) => b.to_string(),
            Constant::Char(c) => match char::from_u32(u32::from(*c)) {
                Some(ch) => format!("'{}'", escape(&ch.to_string(), '\'')),
                None => format!("'\\u{c:04x}'"),
            },
            Constant::Int(v) => v.to_string(),
            Constant::Long(v) => format!("{v}L"),
            Constant::Float(v) => format!("{}f", java_float(*v)),
            Constant::Double(v) => java_double(*v),
            Constant::Str(s) => {
                let shown: String = s.chars().take(200).collect();
                let more = if s.chars().count() > 200 { "…" } else { "" };
                format!("\"{}\"{more}", escape(&shown, '"'))
            }
            Constant::StrUtf16(units) => render_utf16_string(units),
        }
    }

    fn is_string_value(&self) -> bool {
        matches!(self, Constant::Str(_) | Constant::StrUtf16(_))
    }

    fn string_from_utf16(units: Vec<u16>) -> Self {
        match String::from_utf16(&units) {
            Ok(text) => Constant::Str(text),
            Err(_) => Constant::StrUtf16(units),
        }
    }

    /// Java String.valueOf semantics for values representable in UTF-8.
    fn to_java_string(&self) -> Option<String> {
        Some(match self {
            Constant::Bool(b) => b.to_string(),
            Constant::Char(c) => char::from_u32(u32::from(*c))?.to_string(),
            Constant::Int(v) => v.to_string(),
            Constant::Long(v) => v.to_string(),
            Constant::Float(v) => java_float(*v),
            Constant::Double(v) => java_double(*v),
            Constant::Str(s) => s.clone(),
            Constant::StrUtf16(_) => return None,
        })
    }

    fn to_java_utf16(&self) -> Option<Vec<u16>> {
        match self {
            Constant::Char(c) => Some(vec![*c]),
            Constant::Str(text) => Some(text.encode_utf16().collect()),
            Constant::StrUtf16(units) => Some(units.clone()),
            other => Some(other.to_java_string()?.encode_utf16().collect()),
        }
    }

    fn as_i64(&self) -> Option<i64> {
        match self {
            Constant::Char(c) => Some(i64::from(*c)),
            Constant::Int(v) => Some(i64::from(*v)),
            Constant::Long(v) => Some(*v),
            _ => None,
        }
    }

    fn as_f64(&self) -> Option<f64> {
        match self {
            Constant::Float(v) => Some(f64::from(*v)),
            Constant::Double(v) => Some(*v),
            other => other.as_i64().map(|v| v as f64),
        }
    }

    /// 转换成某个基本类型（强制转换语义）。
    fn cast_to(&self, target: PrimitiveType) -> Option<Constant> {
        if target == PrimitiveType::Boolean {
            return matches!(self, Constant::Bool(_)).then(|| self.clone());
        }
        if matches!(self, Constant::Bool(_)) || self.is_string_value() {
            return None;
        }
        let float_value = matches!(self, Constant::Float(_) | Constant::Double(_));
        let as_long = || -> i64 {
            if float_value {
                // Java 的浮点转整数：NaN 为 0，越界取边界值（Rust 的 `as` 语义相同）
                self.as_f64().unwrap_or(0.0) as i64
            } else {
                self.as_i64().unwrap_or(0)
            }
        };
        let as_int = || -> i32 {
            if float_value {
                self.as_f64().unwrap_or(0.0) as i32
            } else {
                as_long() as i32
            }
        };
        Some(match target {
            PrimitiveType::Byte => Constant::Int(i32::from(as_int() as i8)),
            PrimitiveType::Short => Constant::Int(i32::from(as_int() as i16)),
            PrimitiveType::Char => Constant::Char(as_int() as u16),
            PrimitiveType::Int => Constant::Int(as_int()),
            PrimitiveType::Long => Constant::Long(as_long()),
            PrimitiveType::Float => Constant::Float(match self {
                Constant::Double(v) => *v as f32,
                Constant::Float(v) => *v,
                other => other.as_i64()? as f32,
            }),
            PrimitiveType::Double => Constant::Double(self.as_f64()?),
            PrimitiveType::Boolean => return None,
        })
    }
}

fn render_utf16_string(units: &[u16]) -> String {
    let mut out = String::from("\"");
    let mut chars = char::decode_utf16(units.iter().copied());
    for unit in chars.by_ref().take(200) {
        match unit {
            Ok(ch) => out.push_str(&escape(&ch.to_string(), '"')),
            Err(err) => out.push_str(&format!("\\u{:04x}", err.unpaired_surrogate())),
        }
    }
    out.push('"');
    if chars.next().is_some() {
        out.push('…');
    }
    out
}

fn escape(s: &str, quote: char) -> String {
    let mut out = String::new();
    for c in s.chars() {
        match c {
            '\n' => out.push_str("\\n"),
            '\t' => out.push_str("\\t"),
            '\r' => out.push_str("\\r"),
            '\\' => out.push_str("\\\\"),
            c if c == quote => {
                out.push('\\');
                out.push(c);
            }
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out
}

/// `Double.toString` 的格式：`1.0`、`0.001`、`1.0E7`、`1.0E-4`、`NaN`、`Infinity`。
fn java_double(v: f64) -> String {
    java_floating(v, format!("{v:?}"), scientific(v))
}

fn java_float(v: f32) -> String {
    java_floating(f64::from(v), format!("{v:?}"), scientific(v))
}

/// 能还原出原值的最短写法。Java 至少写两位有效数字，只需一位时取最接近的两位：
/// `Double.MIN_VALUE` 是 `4.9E-324`，不是 `5E-324`。
fn scientific<T: std::fmt::LowerExp + std::str::FromStr + PartialEq>(v: T) -> String {
    let shortest = format!("{v:e}");
    let two_digits = format!("{v:.1e}");
    if !shortest.contains('.') && two_digits.parse().is_ok_and(|parsed: T| parsed == v) {
        return two_digits;
    }
    shortest
}

fn java_floating(v: f64, plain: String, sci: String) -> String {
    if v.is_nan() {
        return "NaN".to_owned();
    }
    if v.is_infinite() {
        return if v > 0.0 { "Infinity" } else { "-Infinity" }.to_owned();
    }
    let abs = v.abs();
    if abs == 0.0 || (1e-3..1e7).contains(&abs) {
        // Rust 的 Debug 格式在这个范围里就是最短的十进制写法，整数也带 `.0`
        if plain.contains('e') {
            return sci_to_java(&sci);
        }
        return plain;
    }
    sci_to_java(&sci)
}

/// `1.5e7` → `1.5E7`，`1e7` → `1.0E7`。
fn sci_to_java(sci: &str) -> String {
    let Some((mantissa, exp)) = sci.split_once('e') else {
        return sci.to_owned();
    };
    let mantissa = if mantissa.contains('.') {
        mantissa.to_owned()
    } else {
        format!("{mantissa}.0")
    };
    format!("{mantissa}E{exp}")
}

/// 解析数值 / 字符 / 字符串字面量。
fn literal(token: &syntax::SyntaxToken) -> Option<Constant> {
    let text = token.text();
    match token.kind() {
        SyntaxKind::TRUE_KW => Some(Constant::Bool(true)),
        SyntaxKind::FALSE_KW => Some(Constant::Bool(false)),
        SyntaxKind::INT_LITERAL => parse_integer(text, false).map(|v| Constant::Int(v as i32)),
        SyntaxKind::LONG_LITERAL => {
            parse_integer(text.trim_end_matches(['l', 'L']), true).map(|v| Constant::Long(v as i64))
        }
        SyntaxKind::FLOAT_LITERAL => parse_floating(text.trim_end_matches(['f', 'F']), true)
            .map(|v| Constant::Float(v as f32)),
        SyntaxKind::DOUBLE_LITERAL => {
            parse_floating(text.trim_end_matches(['d', 'D']), false).map(Constant::Double)
        }
        SyntaxKind::CHAR_LITERAL => {
            match unescape(
                translate_unicode(text)?
                    .strip_prefix(&[QUOTE])?
                    .strip_suffix(&[QUOTE])?,
            )?[..]
            {
                [unit] => Some(Constant::Char(unit)),
                _ => None,
            }
        }
        SyntaxKind::STRING_LITERAL => string(
            translate_unicode(text)?
                .strip_prefix(&[DOUBLE_QUOTE])?
                .strip_suffix(&[DOUBLE_QUOTE])?,
        ),
        SyntaxKind::TEXT_BLOCK => {
            let units = translate_unicode(text)?;
            let stripped = match String::from_utf16(&units) {
                Ok(text) => syntax::strip_text_block(&text)?.encode_utf16().collect(),
                Err(_) => syntax::strip_text_block_utf16(&units)?,
            };
            string(&stripped)
        }
        _ => None,
    }
}

/// 整数字面量（十进制、`0x`、`0b`、八进制）。十六进制 / 八进制 / 二进制可以占满全部位，
/// 按无符号解析后截断。
fn parse_integer(text: &str, long: bool) -> Option<u64> {
    let text = text.replace('_', "");
    let (digits, radix) = if let Some(hex) = text.strip_prefix("0x").or(text.strip_prefix("0X")) {
        (hex.to_owned(), 16)
    } else if let Some(bin) = text.strip_prefix("0b").or(text.strip_prefix("0B")) {
        (bin.to_owned(), 2)
    } else if text.len() > 1 && text.starts_with('0') {
        (text[1..].to_owned(), 8)
    } else {
        (text.clone(), 10)
    };
    let value = u64::from_str_radix(&digits, radix).ok()?;
    let limit: u64 = match (long, radix) {
        (false, 10) => 1 << 31,
        (true, 10) => 1 << 63,
        (false, _) => u64::from(u32::MAX),
        (true, _) => u64::MAX,
    };
    (value <= limit).then_some(value)
}

/// `float` 是 float 字面量，直接按 float 的精度舍入。
fn parse_floating(text: &str, float: bool) -> Option<f64> {
    let text = text.replace('_', "");
    match text.strip_prefix("0x").or(text.strip_prefix("0X")) {
        Some(hex) if float => syntax::parse_hex_floating(hex, 24, -126, 127),
        Some(hex) => syntax::parse_hex_floating(hex, 53, -1022, 1023),
        None if float => text.parse::<f32>().ok().map(f64::from),
        None => text.parse().ok(),
    }
}

const QUOTE: u16 = b'\'' as u16;
const DOUBLE_QUOTE: u16 = b'"' as u16;
const BACKSLASH: u16 = b'\\' as u16;

fn string(units: &[u16]) -> Option<Constant> {
    Some(Constant::string_from_utf16(unescape(units)?))
}

/// Unicode 转义（JLS §3.3）先于别的一切处理：`\u005cn` 就是 `\n`。
fn translate_unicode(text: &str) -> Option<Vec<u16>> {
    let mut out = Vec::new();
    let mut units = text.encode_utf16().peekable();
    while let Some(unit) = units.next() {
        if unit != BACKSLASH {
            out.push(unit);
            continue;
        }
        if units.peek() != Some(&u16::from(b'u')) {
            // 成对的反斜杠后面的 `u` 不是转义
            out.push(unit);
            out.extend(units.next());
            continue;
        }
        while units.next_if_eq(&u16::from(b'u')).is_some() {}
        let mut value = 0;
        for _ in 0..4 {
            value = value * 16 + char::from_u32(units.next()?.into())?.to_digit(16)? as u16;
        }
        out.push(value);
    }
    Some(out)
}

/// 字符 / 字符串字面量里的转义。
fn unescape(units: &[u16]) -> Option<Vec<u16>> {
    let digit = |unit: &u16| char::from_u32(u32::from(*unit)).and_then(|c| c.to_digit(8));
    let mut out = Vec::new();
    let mut units = units.iter().copied().peekable();
    while let Some(unit) = units.next() {
        if unit != BACKSLASH {
            out.push(unit);
            continue;
        }
        let escaped = units.next()?;
        out.push(match u8::try_from(escaped).ok()? {
            b'n' => 10,
            b't' => 9,
            b'r' => 13,
            b'b' => 8,
            b'f' => 12,
            b's' => 32,
            // 文本块里的续行
            b'\n' => continue,
            // 八进制转义：`\0`、`\12`、`\377`（三位时第一位只能是 0-3）
            first @ b'0'..=b'7' => {
                let mut value = u16::from(first - b'0');
                let max_digits = if first <= b'3' { 3 } else { 2 };
                for _ in 1..max_digits {
                    let Some(next) = units.peek().and_then(digit) else {
                        break;
                    };
                    value = value * 8 + next as u16;
                    units.next();
                }
                value
            }
            _ => escaped,
        });
    }
    Some(out)
}

struct Eval<'a> {
    db: &'a dyn Db,
    result: &'a InferenceResult,
    depth: Cell<u32>,
    /// 在常量字段的查询内部时，这次求过的字段；不在时引用到的字段走缓存的查询
    fields: Option<&'a Seen<FieldId>>,
    /// 像 javac 那样只接受简单名和 `TypeName.x`，不接受 `this.F`、`g().F`
    strict: bool,
    /// 表达式所在的语法树：给出时也对 final 局部变量求值
    root: Option<SyntaxNode>,
    locals: Seen<LocalId>,
}

impl<'a> Eval<'a> {
    fn new(db: &'a dyn Db, result: &'a InferenceResult) -> Self {
        Eval {
            db,
            result,
            depth: Cell::new(0),
            fields: None,
            strict: false,
            root: None,
            locals: RefCell::default(),
        }
    }

    /// `this.F`、`g().F`、`v.F`：不是常量表达式。
    fn has_value_receiver(&self, node: &SyntaxNode) -> bool {
        if node.kind() != SyntaxKind::FIELD_ACCESS {
            return false;
        }
        let Some(receiver) = Self::children(node).into_iter().next() else {
            return false;
        };
        match receiver.kind() {
            SyntaxKind::NAME_EXPR | SyntaxKind::FIELD_ACCESS => receiver
                .children()
                .filter(|c| c.kind() == SyntaxKind::NAME_REF)
                .last()
                .is_some_and(|name| {
                    matches!(
                        self.result.resolution(name.text_range()),
                        Some(Resolution::Local(_) | Resolution::Field(_) | Resolution::ArrayLength)
                    )
                }),
            _ => true,
        }
    }

    /// 局部变量（或局部类的字段）的声明，是 final 的才有。
    fn final_local(&self, id: LocalId) -> Option<ast::VariableDeclarator> {
        let data = self.result.local(id);
        // 别的种类没有初值；紧凑构造器的隐含形参还声明在体的语法树外面
        if !matches!(data.kind, LocalKind::Local | LocalKind::LocalClassField) {
            return None;
        }
        let declarator = self
            .root
            .as_ref()?
            .covering_element(self.result.local_decl_range(id))
            .ancestors()
            .find_map(ast::VariableDeclarator::cast)?;
        let decl = declarator.syntax().parent()?;
        let written = decl
            .children()
            .find_map(ast::ModifierList::cast)
            .is_some_and(|m| m.has(SyntaxKind::FINAL_KW));
        // 接口的字段隐含 final；Lombok 的 val 声明的也是 final 变量
        let implied = decl
            .ancestors()
            .find(|a| a.kind() == SyntaxKind::CLASS_BODY)
            .and_then(|body| body.parent())
            .is_some_and(|owner| {
                decl.kind() == SyntaxKind::FIELD_DECL && owner.kind() == SyntaxKind::INTERFACE_DECL
            })
            || decl.children().find_map(ast::Type::cast).is_some_and(|ty| {
                let text = ty.syntax().text().to_string();
                text == "val" || text == "lombok.val"
            });
        (written || implied).then_some(declarator)
    }

    fn local(&self, id: LocalId) -> Value {
        let ty = &self.result.local(id).ty;
        if self.never_constant_type(ty) {
            return Err(NoConstant::Never);
        }
        if self.root.is_none() {
            return Err(NoConstant::Unknown);
        }
        if let Some(value) = self.locals.borrow().get(&id) {
            return value.clone();
        }
        let Some(initializer) = self.final_local(id).and_then(|d| d.initializer()) else {
            return Err(NoConstant::Never);
        };
        let depth = self.depth.get();
        if depth > MAX_DEPTH {
            return Err(NoConstant::Unknown);
        }
        self.locals
            .borrow_mut()
            .insert(id, Err(NoConstant::Unknown));
        self.depth.set(depth + 1);
        let value = self.expr(initializer.syntax()).and_then(|value| {
            match ty {
                Ty::Primitive(p) => value.cast_to(*p),
                ty if is_string(self.db, ty) => value.is_string_value().then_some(value),
                _ => None,
            }
            .ok_or(NoConstant::Unknown)
        });
        self.depth.set(depth);
        self.locals.borrow_mut().insert(id, value.clone());
        value
    }

    /// 类型是已知的、又不是基本类型和 String：这样的变量和转换都不是常量。
    fn never_constant_type(&self, ty: &Ty) -> bool {
        !matches!(ty, Ty::Primitive(_) | Ty::Unknown) && !is_string(self.db, ty)
    }

    /// 各个子表达式的值。有一个确定不是常量，整个表达式就不是。
    fn operands(&self, node: &SyntaxNode) -> Result<Vec<Constant>, NoConstant> {
        let mut values = Vec::new();
        let mut unknown = false;
        for child in Self::children(node) {
            match self.expr(&child) {
                Ok(value) => values.push(value),
                Err(NoConstant::Never) => return Err(NoConstant::Never),
                Err(NoConstant::Unknown) => unknown = true,
            }
        }
        if unknown {
            return Err(NoConstant::Unknown);
        }
        Ok(values)
    }

    fn children(node: &SyntaxNode) -> Vec<SyntaxNode> {
        node.children()
            .filter(|c| ast::Expr::can_cast(c.kind()))
            .collect()
    }

    fn operator(node: &SyntaxNode) -> Option<SyntaxKind> {
        node.children_with_tokens()
            .filter_map(|e| e.into_token())
            .map(|t| t.kind())
            .find(|k| !k.is_trivia())
    }

    fn expr(&self, node: &SyntaxNode) -> Value {
        use NoConstant::{Never, Unknown};
        match node.kind() {
            SyntaxKind::LITERAL => {
                let token = ast::Literal::cast(node.clone()).and_then(|l| l.token());
                match token {
                    Some(token) if token.kind() == SyntaxKind::NULL_KW => Err(Never),
                    token => token.and_then(|t| literal(&t)).ok_or(Unknown),
                }
            }
            SyntaxKind::PAREN_EXPR => self.operands(node)?.pop().ok_or(Unknown),
            SyntaxKind::NAME_EXPR | SyntaxKind::FIELD_ACCESS => {
                if self.strict && self.has_value_receiver(node) {
                    return Err(Never);
                }
                let name = node
                    .children()
                    .filter(|c| c.kind() == SyntaxKind::NAME_REF)
                    .last();
                match name.and_then(|name| self.result.resolution(name.text_range())) {
                    Some(Resolution::Local(id)) => self.local(*id),
                    Some(Resolution::Field(field)) => match self.fields {
                        Some(seen) => {
                            constant_of_field(self.db, *field, self.depth.get() + 1, seen)
                        }
                        None => {
                            field_constant_tracked(self.db, base_db::workspace(self.db), *field)
                        }
                    },
                    Some(Resolution::ArrayLength) => Err(Never),
                    _ => Err(Unknown),
                }
            }
            SyntaxKind::CAST_EXPR => {
                let ty = self.result.type_of(node.text_range());
                if ty.is_some_and(|ty| self.never_constant_type(ty)) {
                    return Err(Never);
                }
                let operand = self.operands(node)?.pop().ok_or(Unknown)?;
                match ty {
                    Some(Ty::Primitive(p)) => operand.cast_to(*p),
                    Some(ty) if is_string(self.db, ty) => {
                        operand.is_string_value().then_some(operand)
                    }
                    _ => None,
                }
                .ok_or(Unknown)
            }
            SyntaxKind::UNARY_EXPR => {
                let op = Self::operator(node);
                if matches!(op, Some(SyntaxKind::PLUS_PLUS | SyntaxKind::MINUS_MINUS)) {
                    return Err(Never);
                }
                let operand = self.operands(node)?.pop();
                op.zip(operand)
                    .and_then(|(op, operand)| unary(op, operand))
                    .ok_or(Unknown)
            }
            SyntaxKind::BINARY_EXPR => {
                // 左结合的长链用循环走：几千项的条件用递归会爆栈
                let mut rest = Vec::new();
                let mut first = Some(node.clone());
                while let Some(binary) = first.clone().and_then(ast::BinaryExpr::cast) {
                    let mut operands = Self::children(binary.syntax()).into_iter();
                    first = operands.next();
                    rest.push((binary.op_kind(), operands.next()));
                }
                let operand =
                    |node: Option<SyntaxNode>| node.map_or(Err(Unknown), |n| self.expr(&n));
                let mut value = operand(first);
                for (op, rhs) in rest.into_iter().rev() {
                    if matches!(value, Err(Never)) {
                        break;
                    }
                    value = match (value, operand(rhs)) {
                        (_, Err(Never)) => Err(Never),
                        // 整数除以 0 不能正常结束，不是常量表达式
                        (Ok(lhs), Ok(rhs))
                            if matches!(op, Some(SyntaxKind::SLASH | SyntaxKind::PERCENT))
                                && lhs.as_i64().is_some()
                                && rhs.as_i64() == Some(0) =>
                        {
                            Err(Never)
                        }
                        (Ok(lhs), Ok(rhs)) => op.and_then(|op| binary(op, lhs, rhs)).ok_or(Unknown),
                        _ => Err(Unknown),
                    };
                }
                value
            }
            SyntaxKind::CONDITIONAL_EXPR => {
                let Ok([cond, then, otherwise]) = <[Constant; 3]>::try_from(self.operands(node)?)
                else {
                    return Err(Unknown);
                };
                let value = match cond {
                    Constant::Bool(true) => then,
                    Constant::Bool(false) => otherwise,
                    _ => return Err(Unknown),
                };
                // `true ? 1 : 1.0` 是 `1.0`
                match self.result.type_of(node.text_range()) {
                    Some(Ty::Primitive(p)) => value.cast_to(*p).ok_or(Unknown),
                    _ => Ok(value),
                }
            }
            kind if ast::Expr::can_cast(kind) => Err(Never),
            _ => Err(Unknown),
        }
    }
}

fn is_string(db: &dyn Db, ty: &Ty) -> bool {
    ty.as_class()
        .is_some_and(|c| c.binary_name(db) == "java/lang/String")
}

fn unary(op: SyntaxKind, operand: Constant) -> Option<Constant> {
    Some(match (op, operand) {
        (SyntaxKind::BANG, Constant::Bool(b)) => Constant::Bool(!b),
        (SyntaxKind::PLUS, c) => match c {
            Constant::Char(v) => Constant::Int(i32::from(v)),
            c @ (Constant::Int(_)
            | Constant::Long(_)
            | Constant::Float(_)
            | Constant::Double(_)) => c,
            _ => return None,
        },
        (SyntaxKind::MINUS, c) => match c {
            Constant::Char(v) => Constant::Int(-i32::from(v)),
            Constant::Int(v) => Constant::Int(v.wrapping_neg()),
            Constant::Long(v) => Constant::Long(v.wrapping_neg()),
            Constant::Float(v) => Constant::Float(-v),
            Constant::Double(v) => Constant::Double(-v),
            _ => return None,
        },
        (SyntaxKind::TILDE, c) => match c {
            Constant::Char(v) => Constant::Int(!i32::from(v)),
            Constant::Int(v) => Constant::Int(!v),
            Constant::Long(v) => Constant::Long(!v),
            _ => return None,
        },
        _ => return None,
    })
}

/// 二元数值提升后的类型。
#[derive(PartialEq, Eq, PartialOrd, Ord, Clone, Copy)]
enum Numeric {
    Int,
    Long,
    Float,
    Double,
}

fn numeric_kind(c: &Constant) -> Option<Numeric> {
    match c {
        Constant::Char(_) | Constant::Int(_) => Some(Numeric::Int),
        Constant::Long(_) => Some(Numeric::Long),
        Constant::Float(_) => Some(Numeric::Float),
        Constant::Double(_) => Some(Numeric::Double),
        _ => None,
    }
}

fn binary(op: SyntaxKind, lhs: Constant, rhs: Constant) -> Option<Constant> {
    use SyntaxKind::*;
    // 字符串连接
    if op == PLUS && (lhs.is_string_value() || rhs.is_string_value()) {
        if let (Some(a), Some(b)) = (lhs.to_java_string(), rhs.to_java_string()) {
            return Some(Constant::Str(a + &b));
        }
        let mut units = lhs.to_java_utf16()?;
        units.extend(rhs.to_java_utf16()?);
        return Some(Constant::string_from_utf16(units));
    }
    if let (Constant::Bool(a), Constant::Bool(b)) = (&lhs, &rhs) {
        let (a, b) = (*a, *b);
        return Some(Constant::Bool(match op {
            AMP_AMP | AMP => a && b,
            PIPE_PIPE | PIPE => a || b,
            CARET | NEQ => a != b,
            EQ_EQ => a == b,
            _ => return None,
        }));
    }
    if lhs.is_string_value() && rhs.is_string_value() {
        // 常量字符串是驻留的：`==` 比较内容
        return match op {
            EQ_EQ => Some(Constant::Bool(lhs == rhs)),
            NEQ => Some(Constant::Bool(lhs != rhs)),
            _ => None,
        };
    }
    // 移位：结果类型只看左操作数
    if matches!(op, SHL | SHR | USHR) {
        let distance = rhs.as_i64()?;
        return match numeric_kind(&lhs)? {
            Numeric::Int => {
                let v = lhs.as_i64()? as i32;
                let d = (distance & 31) as u32;
                Some(Constant::Int(match op {
                    SHL => v.wrapping_shl(d),
                    SHR => v.wrapping_shr(d),
                    _ => ((v as u32) >> d) as i32,
                }))
            }
            Numeric::Long => {
                let v = lhs.as_i64()?;
                let d = (distance & 63) as u32;
                Some(Constant::Long(match op {
                    SHL => v.wrapping_shl(d),
                    SHR => v.wrapping_shr(d),
                    _ => ((v as u64) >> d) as i64,
                }))
            }
            _ => None,
        };
    }
    let kind = numeric_kind(&lhs)?.max(numeric_kind(&rhs)?);
    match kind {
        Numeric::Int | Numeric::Long => {
            let (a, b) = (lhs.as_i64()?, rhs.as_i64()?);
            let wrap = |v: i64| match kind {
                Numeric::Int => Constant::Int(v as i32),
                _ => Constant::Long(v),
            };
            let (a32, b32) = (a as i32, b as i32);
            let int = kind == Numeric::Int;
            Some(match op {
                PLUS => wrap(if int {
                    i64::from(a32.wrapping_add(b32))
                } else {
                    a.wrapping_add(b)
                }),
                MINUS => wrap(if int {
                    i64::from(a32.wrapping_sub(b32))
                } else {
                    a.wrapping_sub(b)
                }),
                STAR => wrap(if int {
                    i64::from(a32.wrapping_mul(b32))
                } else {
                    a.wrapping_mul(b)
                }),
                SLASH if b == 0 => return None,
                SLASH => wrap(if int {
                    i64::from(a32.wrapping_div(b32))
                } else {
                    a.wrapping_div(b)
                }),
                PERCENT if b == 0 => return None,
                PERCENT => wrap(if int {
                    i64::from(a32.wrapping_rem(b32))
                } else {
                    a.wrapping_rem(b)
                }),
                AMP => wrap(a & b),
                PIPE => wrap(a | b),
                CARET => wrap(a ^ b),
                LT => Constant::Bool(a < b),
                GT => Constant::Bool(a > b),
                LT_EQ => Constant::Bool(a <= b),
                GT_EQ => Constant::Bool(a >= b),
                EQ_EQ => Constant::Bool(a == b),
                NEQ => Constant::Bool(a != b),
                _ => return None,
            })
        }
        Numeric::Float | Numeric::Double => {
            // `long` 直接转成 `float`，不经过 `double` 舍入两次
            let promote = |c: &Constant| match kind {
                Numeric::Float => c.cast_to(PrimitiveType::Float)?.as_f64(),
                _ => c.as_f64(),
            };
            let (a, b) = (promote(&lhs)?, promote(&rhs)?);
            let wrap = |v: f64| match kind {
                Numeric::Float => Constant::Float(v as f32),
                _ => Constant::Double(v),
            };
            Some(match op {
                PLUS => wrap(a + b),
                MINUS => wrap(a - b),
                STAR => wrap(a * b),
                SLASH => wrap(a / b),
                PERCENT => wrap(a % b),
                LT => Constant::Bool(a < b),
                GT => Constant::Bool(a > b),
                LT_EQ => Constant::Bool(a <= b),
                GT_EQ => Constant::Bool(a >= b),
                EQ_EQ => Constant::Bool(a == b),
                NEQ => Constant::Bool(a != b),
                _ => return None,
            })
        }
    }
}

/// 赋给声明类型时的转换：`long x = 1` 是 `1L`，`char c = 65` 是 `'A'`。
fn coerce(value: Constant, ty: &TypeRef) -> Option<Constant> {
    match ty {
        TypeRef::Primitive(p) => value.cast_to(*p),
        _ if is_string_ref(ty) => value.is_string_value().then_some(value),
        _ => None,
    }
}

/// 声明的类型是不是 `String`（源码里写 `String` 或 `java.lang.String`）。
fn is_string_ref(ty: &TypeRef) -> bool {
    match ty {
        TypeRef::Class { name, args } => args.is_empty() && name == "java/lang/String",
        TypeRef::Path(segments) => {
            let names: Vec<&str> = segments.iter().map(|s| s.name.as_str()).collect();
            segments.iter().all(|s| s.args.is_empty())
                && matches!(names.as_slice(), ["String"] | ["java", "lang", "String"])
        }
        _ => false,
    }
}

fn from_class_file(value: &FieldConstant, ty: &TypeRef) -> Option<Constant> {
    let raw = match value {
        FieldConstant::Int(v) => Constant::Int(*v),
        FieldConstant::Long(v) => Constant::Long(*v),
        FieldConstant::Float(v) => Constant::Float(f32::from_bits(*v)),
        FieldConstant::Double(v) => Constant::Double(f64::from_bits(*v)),
        FieldConstant::Str(s) => Constant::Str(s.to_string()),
        FieldConstant::StrUtf16(units) => Constant::string_from_utf16(units.clone()),
    };
    // class 文件里 boolean / char / byte / short 都存成 int
    match (ty, &raw) {
        (TypeRef::Primitive(PrimitiveType::Boolean), Constant::Int(v)) => {
            Some(Constant::Bool(*v != 0))
        }
        (TypeRef::Primitive(p), _) => raw.cast_to(*p),
        _ => Some(raw),
    }
}

fn constant_of_field(db: &dyn Db, field: FieldId, depth: u32, seen: &Seen<FieldId>) -> Value {
    if depth > MAX_DEPTH {
        return Err(NoConstant::Unknown);
    }
    if let Some(value) = seen.borrow().get(&field) {
        return value.clone();
    }
    seen.borrow_mut().insert(field, Err(NoConstant::Unknown));
    let value = evaluate_field(db, field, depth, seen);
    seen.borrow_mut().insert(field, value.clone());
    value
}

fn evaluate_field(db: &dyn Db, field: FieldId, depth: u32, seen: &Seen<FieldId>) -> Value {
    let f = field_data(db, field).ok_or(NoConstant::Unknown)?;
    if !f.flags.is_final() || f.is_enum_constant() {
        return Err(NoConstant::Never);
    }
    if let Some(value) = &f.constant {
        return from_class_file(value, &f.ty).ok_or(NoConstant::Unknown);
    }
    if !matches!(f.ty, TypeRef::Primitive(_)) && !is_string_ref(&f.ty) {
        return Err(NoConstant::Never);
    }
    let body = BodyId::Field(field);
    let Some((_, node)) = body_syntax(db, body) else {
        // class 文件里的 final 字段没有 `ConstantValue`
        return Err(match hir_def::class_source_file(db, field.class) {
            None => NoConstant::Never,
            Some(_) => NoConstant::Unknown,
        });
    };
    let initializer = ast::VariableDeclarator::cast(node)
        .and_then(|d| d.initializer())
        .ok_or(NoConstant::Never)?;
    let result = infer(db, body);
    let eval = Eval {
        depth: Cell::new(depth),
        fields: Some(seen),
        strict: true,
        ..Eval::new(db, &result)
    };
    coerce(eval.expr(initializer.syntax())?, &f.ty).ok_or(NoConstant::Unknown)
}

/// 表达式的常量值（不是常量表达式时为 `None`）。
pub fn expr_constant(db: &dyn Db, result: &InferenceResult, expr: &SyntaxNode) -> Option<Constant> {
    Eval::new(db, result).expr(expr).ok()
}

/// A JLS §15.29 constant expression, using the same evaluator as reachability.
/// Evaluate final locals and reject value-qualified fields. Preserve the
/// distinction between proven non-constants and unknown/incomplete expressions.
pub fn strict_expr_constant(
    db: &dyn Db,
    result: &InferenceResult,
    expr: &SyntaxNode,
) -> Result<Constant, NoConstant> {
    Eval {
        strict: true,
        root: expr.ancestors().last(),
        ..Eval::new(db, result)
    }
    .expr(expr)
}

/// 条件的值。和 [`expr_constant`] 不同，final 局部变量也求值，并且像 javac 那样不接受 `this.F`、`g().F`。
pub fn condition_constant(
    db: &dyn Db,
    result: &InferenceResult,
    expr: &SyntaxNode,
) -> Result<bool, NoConstant> {
    match strict_expr_constant(db, result, expr)? {
        Constant::Bool(value) => Ok(value),
        // `?:` 的分支可以是别的类型的常量
        _ => Err(NoConstant::Never),
    }
}

/// 字段确定不是常量变量（JLS §4.12.4）。求值器求不出值（引用没有解析、引用链太深等）不算，枚举常量也不算。
pub fn field_certainly_not_constant(db: &dyn Db, field: FieldId) -> bool {
    field_data(db, field).is_some_and(|f| !f.is_enum_constant())
        && field_constant_tracked(db, base_db::workspace(db), field) == Err(NoConstant::Never)
}

/// 字段的常量值：带常量初值的 `final` 字段，或者 class 文件里带 `ConstantValue` 的字段。
pub fn field_constant(db: &dyn Db, field: FieldId) -> Option<Constant> {
    field_constant_tracked(db, base_db::workspace(db), field).ok()
}

// 别的文件里用到这个常量时只依赖算出来的值：字段所在文件的其它编辑（包括让初值挪动位置的
// 编辑）不会让它们失效。引用链在内部按深度展开（不经过这个查询），循环定义不会成为查询的环。
#[salsa::tracked(returns(clone))]
fn field_constant_tracked(db: &dyn Db, _ws: base_db::Workspace, field: FieldId) -> Value {
    base_db::rely_on_edited_text(db);
    constant_of_field(db, field, 0, &Seen::default())
}

/// `final` 局部变量的常量值。
pub fn local_constant(db: &dyn Db, local: &LocalDef) -> Option<Constant> {
    let result = infer(db, local.body);
    if result.local(local.id).kind != LocalKind::Local {
        return None;
    }
    let (_, node) = body_syntax(db, local.body)?;
    Eval {
        strict: true,
        root: Some(node),
        ..Eval::new(db, &result)
    }
    .local(local.id)
    .ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scientific_float_strings_match_java_subnormal_values() {
        let floats = [
            "1.4E-45", "2.8E-45", "4.2E-45", "5.6E-45", "7.0E-45", "8.4E-45", "9.8E-45", "1.1E-44",
            "1.3E-44", "1.4E-44", "1.5E-44", "1.7E-44", "1.8E-44", "2.0E-44", "2.1E-44", "2.2E-44",
            "2.4E-44", "2.5E-44", "2.7E-44", "2.8E-44",
        ];
        let doubles = [
            "4.9E-324", "9.9E-324", "1.5E-323", "2.0E-323", "2.5E-323", "3.0E-323", "3.5E-323",
            "4.0E-323", "4.4E-323", "4.9E-323", "5.4E-323", "5.9E-323", "6.4E-323", "6.9E-323",
            "7.4E-323", "7.9E-323", "8.4E-323", "8.9E-323", "9.4E-323", "9.9E-323",
        ];
        let mut wrong = Vec::new();
        for (idx, expected) in floats.into_iter().enumerate() {
            let bits = idx as u32 + 1;
            let actual = java_float(f32::from_bits(bits));
            if actual != expected {
                wrong.push(("float", bits as u64, actual, expected));
            }
        }
        for (idx, expected) in doubles.into_iter().enumerate() {
            let bits = idx as u64 + 1;
            let actual = java_double(f64::from_bits(bits));
            if actual != expected {
                wrong.push(("double", bits, actual, expected));
            }
        }
        assert!(wrong.is_empty(), "{} mismatches: {wrong:?}", wrong.len());
        assert_eq!(java_float(1e7), "1.0E7");
        assert_eq!(java_double(-0.0), "-0.0");
        assert_eq!(java_float(-f32::from_bits(1)), "-1.4E-45");
    }

    #[test]
    fn formats_like_java() {
        assert_eq!(java_double(1.0), "1.0");
        assert_eq!(java_double(0.1), "0.1");
        assert_eq!(java_double(1e7), "1.0E7");
        assert_eq!(java_double(1.5e-5), "1.5E-5");
        assert_eq!(java_double(123456.5), "123456.5");
        assert_eq!(java_double(f64::from_bits(1)), "4.9E-324");
        assert_eq!(java_double(1e23), "1.0E23");
        assert_eq!(java_float(f32::from_bits(1)), "1.4E-45");
        assert_eq!(java_float(1.5), "1.5");
        assert_eq!(Constant::Long(3).render(), "3L");
        assert_eq!(Constant::Char(u16::from(b'\n')).render(), "'\\n'");
        assert_eq!(Constant::Str("a\"b".into()).render(), "\"a\\\"b\"");
    }

    #[test]
    fn surrogate_char_concatenation_preserves_java_utf16() {
        let high = binary(
            SyntaxKind::PLUS,
            Constant::Str("".into()),
            Constant::Char(0xd800),
        )
        .unwrap();
        assert_eq!(
            binary(
                SyntaxKind::EQ_EQ,
                high.clone(),
                Constant::Str(r"\ud800".into())
            ),
            Some(Constant::Bool(false))
        );
        assert_eq!(
            binary(SyntaxKind::EQ_EQ, high.clone(), high),
            Some(Constant::Bool(true))
        );
        let prefix = binary(
            SyntaxKind::PLUS,
            Constant::Str("X".into()),
            Constant::Char(0xd83d),
        )
        .unwrap();
        assert_eq!(
            binary(SyntaxKind::PLUS, prefix, Constant::Char(0xde00)),
            Some(Constant::Str("X😀".into()))
        );
        assert_eq!(Constant::Char(0xd800).render(), r"'\ud800'");
    }

    #[test]
    fn evaluates_operators() {
        assert_eq!(
            binary(SyntaxKind::SHL, Constant::Int(1), Constant::Int(33)),
            Some(Constant::Int(2))
        );
        assert_eq!(
            binary(
                SyntaxKind::PLUS,
                Constant::Str("v".into()),
                Constant::Char(65)
            ),
            Some(Constant::Str("vA".into()))
        );
        assert_eq!(
            binary(SyntaxKind::STAR, Constant::Int(i32::MAX), Constant::Int(2)),
            Some(Constant::Int(-2))
        );
        assert_eq!(
            binary(SyntaxKind::SLASH, Constant::Int(1), Constant::Int(0)),
            None
        );
        assert_eq!(parse_integer("0xFFFFFFFF", false), Some(0xFFFF_FFFF));
        assert_eq!(
            literal_int("0xFFFFFFFF"),
            Some(Constant::Int(-1)),
            "十六进制可以占满全部位"
        );
        assert_eq!(parse_integer("2147483648", false), Some(1 << 31));
        assert_eq!(parse_integer("017", false), Some(15));
        assert_eq!(parse_floating("0x1p3", false), Some(8.0));
    }

    #[test]
    fn translates_unicode_escapes_first() {
        let text = |text: &str| {
            let units = translate_unicode(text)?;
            Some(String::from_utf16_lossy(&unescape(&units)?))
        };
        assert_eq!(text(r"\u005cn").as_deref(), Some("\n"));
        assert_eq!(text(r"\\u0041").as_deref(), Some(r"\u0041"));
        assert_eq!(text(r"\uuu0041\101").as_deref(), Some("AA"));
        assert_eq!(text(r"\ud83d\ude00").as_deref(), Some("\u{1f600}"));
        assert_eq!(translate_unicode(r"\ud800"), Some(vec![0xd800]));
        assert_eq!(translate_unicode(r"\u12"), None);
    }

    #[test]
    fn long_float_binary_promotion_rounds_directly() {
        // Real javac/JVM verified all 24 expected binary32 values.
        let cases = [
            (18014399583223809i64, 1518338049u32),
            (18014401730707455i64, 1518338049u32),
            (18014489777537025i64, 1518338091u32),
            (18014491925020671i64, 1518338091u32),
            (72057598332895233i64, 1535115265u32),
            (72057606922829823i64, 1535115265u32),
            (72057959110148097i64, 1535115307u32),
            (72057967700082687i64, 1535115307u32),
            (288230393331580929i64, 1551892481u32),
            (288230427691319295i64, 1551892481u32),
            (288231836440592385i64, 1551892523u32),
            (288231870800330751i64, 1551892523u32),
            (1152921573326323713i64, 1568669697u32),
            (1152921710765277183i64, 1568669697u32),
            (1152927345762369537i64, 1568669739u32),
            (1152927483201323007i64, 1568669739u32),
            (4611686293305294849i64, 1585446913u32),
            (4611686843061108735i64, 1585446913u32),
            (4611709383049478145i64, 1585446955u32),
            (4611709932805292031i64, 1585446955u32),
            (-18014399583223809i64, 3665821697u32),
            (-18014401730707455i64, 3665821697u32),
            (-18014489777537025i64, 3665821739u32),
            (-18014491925020671i64, 3665821739u32),
        ];
        let mut failures = Vec::new();
        for (integer, bits) in cases {
            let left = Constant::Long(integer);
            let right = Constant::Float(f32::from_bits(bits));
            let equal = binary(SyntaxKind::EQ_EQ, left.clone(), right.clone());
            let reverse_equal = binary(SyntaxKind::EQ_EQ, right.clone(), left.clone());
            let delta = binary(SyntaxKind::MINUS, left, right);
            if equal != Some(Constant::Bool(true))
                || reverse_equal != Some(Constant::Bool(true))
                || delta != Some(Constant::Float(0.0))
            {
                failures.push((integer, bits, equal, reverse_equal, delta));
            }
        }
        assert!(
            failures.is_empty(),
            "{} mismatches: {failures:?}",
            failures.len()
        );
        assert_eq!(
            binary(
                SyntaxKind::EQ_EQ,
                Constant::Int(16_777_217),
                Constant::Float(16_777_216.0)
            ),
            Some(Constant::Bool(true))
        );
        assert_eq!(
            binary(
                SyntaxKind::EQ_EQ,
                Constant::Long(16_777_217),
                Constant::Double(16_777_216.0)
            ),
            Some(Constant::Bool(false))
        );
        assert_eq!(
            binary(SyntaxKind::STAR, Constant::Float(1.5), Constant::Float(2.5)),
            Some(Constant::Float(3.75))
        );
        assert_eq!(
            binary(
                SyntaxKind::NEQ,
                Constant::Float(f32::NAN),
                Constant::Float(f32::NAN)
            ),
            Some(Constant::Bool(true))
        );
        assert_eq!(
            binary(
                SyntaxKind::SLASH,
                Constant::Float(1.0),
                Constant::Float(0.0)
            ),
            Some(Constant::Float(f32::INFINITY))
        );
    }

    fn literal_int(text: &str) -> Option<Constant> {
        parse_integer(text, false).map(|v| Constant::Int(v as i32))
    }
}
