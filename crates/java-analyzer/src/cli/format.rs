//! `java-analyzer format`：不导入工程，直接格式化磁盘上的文件，给提交钩子和 CI 用。

#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
use std::{
    ffi::OsString,
    fs,
    io::{self, Write},
    path::Path,
};

use anyhow::Context;
use ide::{EditorConfig, FormatOptions, TextEdit};

/// `java-analyzer format [--check] <文件>...`
///
/// 返回退出码：0 成功；1 `--check` 发现要格式化的文件；2 参数不对或有文件处理不了（优先于 1）。
pub fn format(args: &[OsString]) -> i32 {
    let (options, files): (Vec<&OsString>, Vec<&OsString>) = args
        .iter()
        .partition(|arg| arg.as_encoded_bytes().starts_with(b"-"));
    if let Some(option) = options.iter().find(|option| **option != "--check") {
        let option = option.display();
        eprintln!(
            "{}",
            base_db::tr!(
                "错误: format 不认识选项 `{option}`",
                "error: format does not know the option `{option}`"
            )
        );
        return 2;
    }
    if files.is_empty() {
        eprintln!(
            "{}",
            base_db::trs!(
                "错误: format 需要至少一个文件",
                "error: format needs at least one file"
            )
        );
        return 2;
    }
    let check = !options.is_empty();
    let mut code = 0;
    // 输出写不出去（例如接着的 `head` 先退出了）时不能 panic：退出码照样说明结果，其余文件照常处理
    for file in files {
        match format_file(Path::new(file), check) {
            Ok(changed) => {
                if check && changed {
                    let _ = writeln!(io::stdout(), "{}", file.display());
                    code = code.max(1);
                }
            }
            Err(err) => {
                let _ = writeln!(io::stderr(), "{err:#}");
                code = 2;
            }
        }
    }
    code
}

/// 返回格式化会不会改变文件；`check` 时只看不写。
fn format_file(path: &Path, check: bool) -> anyhow::Result<bool> {
    let name = || path.display().to_string();
    let bytes = fs::read(path).with_context(name)?;
    let text = String::from_utf8(bytes)
        .map_err(|_| anyhow::anyhow!(base_db::trs!("不是 UTF-8 编码", "not valid UTF-8")))
        .with_context(name)?;
    if let Some(err) = syntax::ast::CompilationUnit::parse(&text).errors().first() {
        let pos = ide::LineIndex::new(&text).line_col(err.range.start());
        anyhow::bail!(
            "{}:{}:{}: {}",
            path.display(),
            pos.line + 1,
            pos.col + 1,
            base_db::syntax_error_message(&err.message, base_db::lang())
        );
    }
    let options = FormatOptions::default().with_editorconfig(&editorconfig(path)?);
    let formatted = apply(&text, ide::format_text(&text, &options));
    if formatted == text {
        return Ok(false);
    }
    if !check {
        replace(path, &text, &formatted).with_context(name)?;
    }
    Ok(true)
}

/// 对 `file` 生效的 `.editorconfig`。和语言服务器一样，往上找到 `.git` 所在的目录为止。
fn editorconfig(file: &Path) -> anyhow::Result<EditorConfig> {
    let file = project_model::canonicalize(file)?;
    let mut texts = Vec::new();
    for dir in file.ancestors().skip(1) {
        let config = dir.join(".editorconfig");
        if config.is_file() {
            // 读不了就不能格式化：按默认缩进会重排整个文件
            texts.push(
                vfs::read_file_lossy(&config).with_context(|| {
                    base_db::tr!("读不了 {}", "cannot read {}", config.display())
                })?,
            );
        }
        if dir.join(".git").exists() {
            break;
        }
    }
    Ok(EditorConfig::from_texts(
        texts.iter().rev().map(String::as_str),
    ))
}

fn apply(text: &str, mut edits: Vec<TextEdit>) -> String {
    edits.sort_by_key(|edit| std::cmp::Reverse((edit.range.start(), edit.range.end())));
    let mut out = text.to_owned();
    for edit in edits {
        out.replace_range(
            usize::from(edit.range.start())..usize::from(edit.range.end()),
            &edit.new_text,
        );
    }
    out
}

/// 写到同目录的临时文件再改名：中途失败或进程被杀掉时，原文件都是完整的。
fn replace(path: &Path, old: &str, new: &str) -> anyhow::Result<()> {
    // 改名会换掉符号链接本身，要写的是它指向的文件
    let path = &project_model::canonicalize(path)?;
    // 改名不看原文件能不能写，只读的在这里拦下
    let meta = fs::File::options().write(true).open(path)?.metadata()?;
    let tmp = path.with_file_name(format!(".java-analyzer-{}.tmp", std::process::id()));
    let mut file = fs::File::create_new(&tmp).with_context(|| tmp.display().to_string())?;
    let result = (|| {
        // 容器里的 root 不能把文件变成自己的；别的用户改不了所有者，和 git checkout 一样
        #[cfg(unix)]
        let _ = std::os::unix::fs::fchown(&file, Some(meta.uid()), Some(meta.gid()));
        file.set_permissions(meta.permissions())?;
        file.write_all(new.as_bytes())?;
        file.sync_all()?;
        drop(file); // Windows 上打开着的文件不能改名
        anyhow::ensure!(
            fs::read(path)? == old.as_bytes(),
            base_db::trs!(
                "格式化期间文件被改过",
                "the file changed while it was being formatted"
            )
        );
        Ok(fs::rename(&tmp, path)?)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

#[cfg(test)]
mod tests {
    #[test]
    fn newer_content_is_not_overwritten() {
        let dir = std::env::temp_dir().join(format!("ja-format-replace-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("A.java");
        std::fs::write(&path, "saved meanwhile").unwrap();
        assert!(super::replace(&path, "read earlier", "formatted").is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "saved meanwhile");
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
