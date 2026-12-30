//! The macros `base-db` uses to write a message template in Chinese. The template is converted to Traditional Chinese, not
//! the text formatted into it.

use std::str::FromStr;

use proc_macro::{Delimiter, Group, Ident, Literal, Span, TokenStream, TokenTree};

/// `zh_hant!("简体")` is the literal `"簡體"`.
#[proc_macro]
pub fn zh_hant(input: TokenStream) -> TokenStream {
    let template = template(&mut input.into_iter());
    literal(&zh_hant::convert(&template.to_string()), template.span()).into()
}

/// `zh_format!((path::function) "找不到 {name}", ...)` calls the function with a `base_db::Filled` and the arguments of
/// `format!("找不到 {name}", ...)`, in which the `Filled` stands before and after every placeholder.
#[proc_macro]
pub fn zh_format(input: TokenStream) -> TokenStream {
    let mut input = input.into_iter();
    let Some(TokenTree::Group(function)) = input.next() else {
        panic!("a function in parentheses");
    };
    let template = template(&mut input);
    // What a placeholder names is looked up where the literal is written.
    let filled = TokenTree::from(Ident::new(FILLED, template.span()));
    let mut format = TokenStream::from(literal(&mark(&template.to_string()), template.span()));
    format.extend(input);
    let group = |delimiter, tokens| TokenTree::from(Group::new(delimiter, tokens));
    let mut arguments = TokenStream::from_str("::std::format_args!").expect("a path");
    arguments.extend([group(Delimiter::Parenthesis, format)]);
    let mut call = function.stream();
    let mut parameters = TokenStream::from_str("&").expect("a token");
    parameters.extend([filled.clone()]);
    parameters.extend(TokenStream::from_str(",").expect("a token"));
    parameters.extend(arguments);
    call.extend([group(Delimiter::Parenthesis, parameters)]);
    let mut body = TokenStream::from_str("let").expect("a token");
    body.extend([filled]);
    body.extend(
        TokenStream::from_str("= ::std::default::Default::default(); let text =").expect("tokens"),
    );
    body.extend(call);
    body.extend(TokenStream::from_str("; text").expect("tokens"));
    group(Delimiter::Brace, body).into()
}

const FILLED: &str = "__filled";

/// Puts `{__filled}` around every placeholder of the literal.
fn mark(literal: &str) -> String {
    let raw = literal.starts_with('r');
    let mut out = String::with_capacity(literal.len());
    let mut chars = literal.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\\' if !raw => {
                out.push(c);
                let escaped = chars.next();
                out.extend(escaped);
                if escaped == Some('u') {
                    out.extend(chars.by_ref().take_while(|c| *c != '}'));
                    out.push('}');
                }
            }
            '{' if chars.peek() == Some(&'{') => {
                chars.next();
                out.push_str("{{");
            }
            '{' => {
                let placeholder: String = chars.by_ref().take_while(|c| *c != '}').collect();
                out.push_str(&format!("{{{FILLED}}}{{{placeholder}}}{{{FILLED}}}"));
            }
            _ => out.push(c),
        }
    }
    out
}

fn template(input: &mut impl Iterator<Item = TokenTree>) -> TokenTree {
    let mut token = input.next().expect("a string literal");
    while let TokenTree::Group(group) = &token {
        token = group.stream().into_iter().next().expect("a string literal");
    }
    token
}

/// The new literal keeps the position of the original, which resolves its captures.
fn literal(text: &str, span: Span) -> TokenTree {
    let mut literal = Literal::from_str(text).expect("still a literal");
    literal.set_span(span);
    literal.into()
}
