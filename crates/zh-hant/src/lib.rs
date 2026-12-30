//! Conversion of the messages written in Simplified Chinese to Traditional Chinese (Taiwan), from the vocabulary in
//! `zh_hant.txt`. Only for texts of our own: names, paths and the output of other tools must keep their characters.

use std::collections::HashMap;
use std::sync::OnceLock;

/// The words of `zh_hant.txt` and the length of the longest, in characters.
fn vocabulary() -> &'static (HashMap<&'static str, &'static str>, usize) {
    static VOCABULARY: OnceLock<(HashMap<&str, &str>, usize)> = OnceLock::new();
    VOCABULARY.get_or_init(|| {
        let words: HashMap<_, _> = include_str!("zh_hant.txt")
            .lines()
            .filter(|line| !line.starts_with('#'))
            .filter_map(|line| line.split_once(' '))
            .collect();
        let longest = words.keys().map(|word| word.chars().count()).max();
        (words, longest.unwrap_or(1))
    })
}

/// Replaces the longest word that matches at each position; what no word covers stays as it is.
pub fn convert(text: &str) -> String {
    let (words, longest) = vocabulary();
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(first) = rest.chars().next() {
        let ends: Vec<usize> = rest
            .char_indices()
            .take(if first < '\u{4e00}' { 0 } else { *longest })
            .map(|(at, c)| at + c.len_utf8())
            .collect();
        let word = ends
            .into_iter()
            .rev()
            .find_map(|end| Some((end, *words.get(&rest[..end])?)));
        let (end, converted) = word.unwrap_or((first.len_utf8(), &rest[..first.len_utf8()]));
        out.push_str(converted);
        rest = &rest[end..];
    }
    out
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::str::FromStr;

    use proc_macro2::{TokenStream, TokenTree};

    /// Simplified characters that are Traditional ones too, for something our messages do not speak of.
    const BOTH: &str = "后于准里干几云余范征采";

    /// The first character that is not in the common part of Big5, the characters Taiwan uses, or that is in [`BOTH`].
    fn simplified(text: &str) -> Option<char> {
        text.chars().filter(|c| *c >= '\u{4e00}').find(|c| {
            if BOTH.contains(*c) {
                return true;
            }
            let text = c.to_string();
            let (bytes, _, unmappable) = encoding_rs::BIG5.encode(&text);
            unmappable || bytes[0] > 0xC6
        })
    }

    /// The Chinese literals of the messages: the first argument of the macros, and with `all` every literal.
    fn templates(tokens: TokenStream, all: bool, out: &mut Vec<String>) {
        let tokens: Vec<TokenTree> = tokens.into_iter().collect();
        for (at, token) in tokens.iter().enumerate() {
            match token {
                TokenTree::Group(group) => {
                    let attribute = at > 0
                        && tokens[at.saturating_sub(2)..at]
                            .iter()
                            .any(|t| t.to_string() == "#");
                    let message = at > 1
                        && ["tr", "trs", "tr_both", "zh_hant"]
                            .contains(&tokens[at - 2].to_string().as_str());
                    if message {
                        out.extend(
                            group
                                .stream()
                                .into_iter()
                                .next()
                                .map(|first| first.to_string()),
                        );
                    }
                    if !attribute {
                        templates(group.stream(), all, out);
                    }
                }
                TokenTree::Literal(literal) if all => out.push(literal.to_string()),
                _ => {}
            }
        }
    }

    fn read(path: &Path, out: &mut Vec<String>) {
        if path.is_dir() {
            for entry in std::fs::read_dir(path).unwrap() {
                read(&entry.unwrap().path(), out);
            }
        } else if path.extension().is_some_and(|extension| extension == "rs") {
            // These files hold messages outside the macros.
            let all = [
                "parser/src",
                "ide-completion/src/javadoc.rs",
                "ide-diagnostics/src/language_level.rs",
                "java-analyzer/src/main.rs",
            ]
            .iter()
            .any(|part| path.to_string_lossy().replace('\\', "/").contains(part));
            let source = std::fs::read_to_string(path).unwrap();
            templates(TokenStream::from_str(&source).unwrap(), all, out);
        }
    }

    #[test]
    fn every_message_converts() {
        let mut messages = Vec::new();
        let crates = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
        for entry in std::fs::read_dir(crates).unwrap() {
            let sources = entry.unwrap().path().join("src");
            if sources.is_dir() {
                read(&sources, &mut messages);
            }
        }
        assert!(messages.len() > 1000, "{} messages", messages.len());
        let help = messages.iter().any(|message| message.contains("JA_LOG"));
        assert!(help, "the text of --help was not read");
        let missing: Vec<String> = messages
            .iter()
            .filter_map(|message| {
                let converted = super::convert(message);
                Some(format!("{}: {converted}", simplified(&converted)?))
            })
            .collect();
        assert!(
            missing.is_empty(),
            "add these characters to zh_hant.txt:\n{}",
            missing.join("\n")
        );
    }

    #[test]
    fn finds_simplified_characters() {
        assert_eq!(simplified("類別 `Foo` 的龟"), Some('龟'));
        assert_eq!(simplified("開啟后的診斷"), Some('后'));
        assert_eq!(simplified("找不到類別 `Foo`"), None);
    }

    #[test]
    fn longest_word_wins() {
        assert_eq!(super::convert("类型"), "型別");
        assert_eq!(super::convert("类型参数 `{}`"), "型別參數 `{}`");
    }
}
