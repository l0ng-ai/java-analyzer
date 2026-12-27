//! Maven 的输出里给用户看的部分：第一个错误，只留认得出不是密码的文字。

/// 提示里最多放几行原因、一共多少个字符；一行最多看多少字节。
const REASON_LINES: usize = 3;
const REASON_CHARS: usize = 600;
pub(crate) const LINE_LIMIT: usize = 4 << 10;

/// Maven 报告的第一个错误，写成给用户看的样子；没有时是 `None`。
pub(crate) fn reported_error<S: AsRef<str>>(lines: impl Iterator<Item = S>) -> Option<String> {
    let error = first_error(lines)?;
    let reason = base_db::tr!(
        "Maven 报告的第一个错误：{error}",
        "The first error Maven reported: {error}"
    );
    tracing::info!("{reason}");
    Some(reason)
}

/// 只引用到第一处可能带出密码的地方为止（见 [`safe_part`]）。
fn first_error<S: AsRef<str>>(lines: impl Iterator<Item = S>) -> Option<String> {
    let mut reason: Vec<String> = Vec::new();
    for line in lines {
        let Some(text) = error_text(cut(line.as_ref(), LINE_LIMIT)) else {
            continue;
        };
        let (text, last) = match text.split_once("-> [Help") {
            Some((text, _)) => (text.trim(), true),
            None => (text, false),
        };
        // 地址从标题行或者截掉的部分开始时，下一行也可能是密码
        let mut more = !text.contains("://") && line.as_ref().len() < LINE_LIMIT;
        if !is_heading(text) {
            let (safe, complete) = safe_part(text);
            // Maven 4 把读不了 POM 的错误写两遍
            if reason.last() != Some(&safe) {
                reason.push(safe);
            }
            more &= complete;
        }
        // 空行和 [Help 1] 结束一个错误；POM 读不了时它们前面可能还没有原因
        if !more
            || reason.len() == REASON_LINES
            || (!reason.is_empty() && (last || text.is_empty()))
        {
            break;
        }
    }
    let reason = reason.join("\n");
    if reason.chars().count() <= REASON_CHARS {
        return (!reason.is_empty()).then_some(reason);
    }
    let short: String = reason.chars().take(REASON_CHARS).collect();
    Some(format!("{short}…"))
}

/// 启动脚本和 JVM 自己的错误（没有 [ERROR]）：只认这几句固定的话，返回的是这里的常量，不是输出的原文。
pub(crate) fn launcher_error<S: AsRef<str>>(
    lines: impl Iterator<Item = S>,
) -> Option<&'static str> {
    const KNOWN: [&str; 10] = [
        // mvn / mvn.cmd 3.9、3.10、4.0，mvnw 3.3
        "JAVA_HOME environment variable is not defined correctly",
        // mvnw 3.2 及更早
        "JAVA_HOME is not defined correctly",
        // mvnw.cmd
        "JAVA_HOME not found in your environment",
        "JAVA_HOME is set to an invalid directory",
        // mvn 4.0（java(1) / java.exe）、mvnw 3.3（java/javac）
        "command does not exist in PATH nor is JAVA_HOME set",
        "Apache Maven 4.x requires Java 17 or newer",
        // JVM
        "UnsupportedClassVersionError",
        "Could not create the Java Virtual Machine",
        "Could not find or load main class",
        // mvnw 下载 Maven
        "Failed to fetch",
    ];
    lines.take(64).find_map(|line| {
        KNOWN
            .into_iter()
            .find(|known| line.as_ref().contains(known))
    })
}

fn cut(text: &str, limit: usize) -> &str {
    let mut end = text.len().min(limit);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

/// 错误行去掉开头的标记（Maven 3 会重复写两次 [ERROR]，Maven 4 的设置错误写成 * FATAL:）。
fn error_text(line: &str) -> Option<&str> {
    let mut text = line.trim();
    let mut found = false;
    while let Some(rest) = ["[ERROR]", "[FATAL]", "* FATAL:"]
        .iter()
        .find_map(|mark| text.strip_prefix(mark))
    {
        text = rest.trim();
        found = true;
    }
    found.then_some(text)
}

/// 只说有错误、没说是什么的行。
fn is_heading(text: &str) -> bool {
    let pom = text.starts_with("The project ") && text.contains(") has ");
    text.is_empty()
        || pom
        || [
            "Some problems were encountered",
            "The build could not read",
            "Error executing Maven",
            "Error building settings",
        ]
        .iter()
        .any(|heading| text.starts_with(heading))
        || text.contains(" while processing the POMs")
        || text.contains(" encountered while building the effective settings")
}

/// 一行里认得出不是密码的开头部分，以及这一行是不是完整（不完整时后面的行也不能再引用：Maven 会把
/// 带换行的仓库地址拆成几行，后面几行就是密码本身）。
///
/// 密码总是跟在某个东西后面：地址的 ://、账号后面的 @、名字=、读不了的 XML 的原文。所以不去找密码在哪里
/// 结束（里面可以有空格、/、@、换行），而是从这些东西开始整个不要。
fn safe_part(text: &str) -> (String, bool) {
    // 读不了的 POM / settings：说明里有原文和实体名，只留文件和位置
    const UNREADABLE: [&str; 4] = [
        "Non-parseable ",
        "Non-readable ",
        "Malformed POM ",
        "Invalid POM ",
    ];
    // 地址后面被去掉的部分里，这几句固定的话照样说出来
    const HINTS: [&str; 7] = [
        "in offline mode",
        "Connection refused",
        "timed out",
        "Unknown host",
        "Name or service not known",
        "PKIX path building failed",
        "Blocked mirror",
    ];
    let dots = |kept: &str| format!("{} …", kept.trim_end()).trim_start().to_owned();
    // 后面是异常自己的消息，会照抄 settings.xml 里的值（比如填错的 connectTimeout）：只留类名
    if let Some(error) = text.strip_prefix("Internal error: ") {
        let class = error.split(':').next().unwrap_or_default();
        let (kept, _) = safe_words(class);
        return (dots(&format!("Internal error: {kept}")), false);
    }
    if let Some(at) = UNREADABLE.iter().filter_map(|u| text.find(u)).min() {
        let file = text[at..].find(": ").map_or(text.len(), |i| at + i);
        let (kept, complete) = safe_words(&text[..file]);
        if !complete {
            return (dots(kept), false);
        }
        return (format!("{kept}{}", position(&text[file..])), false);
    }
    // 没有 :// 的账号（scp、jdbc:oracle:thin:u/p@h）：密码在 @ 前面，从哪里开始不知道
    let scheme = text.find("://").unwrap_or(text.len());
    let account = |(i, c): (usize, char)| {
        c == '@'
            && text[..i]
                .chars()
                .next_back()
                .is_some_and(|b| !b.is_whitespace())
    };
    if text[..scheme].char_indices().any(account) {
        return ("…".to_owned(), false);
    }
    let (kept, complete) = safe_words(text);
    if complete {
        return (kept.to_owned(), true);
    }
    let rest = &text[kept.len()..];
    let mut out = dots(kept);
    if rest.contains(":/") {
        for hint in HINTS.iter().filter(|hint| rest.contains(**hint)) {
            out.push_str(&format!(" ({hint})"));
        }
        // Maven 3.9 写 status code: 401，之后的版本写 HTTP Status: 401
        let status = ["status code: ", "HTTP Status: "]
            .iter()
            .find_map(|label| rest.split_once(label)?.1.get(..3)?.parse::<u16>().ok());
        if let Some(status) = status {
            out.push_str(&format!(" (HTTP {status})"));
        }
    }
    (out, false)
}

/// 从头开始、每个词都认得的那一段；全部认得时第二项是 true。
fn safe_words(text: &str) -> (&str, bool) {
    const NAMES: [&str; 11] = [
        "password",
        "passwd",
        "passphrase",
        "secret",
        "token",
        "credential",
        "authorization",
        "bearer",
        "apikey",
        "api-key",
        "api_key",
    ];
    // Maven 4：for groupId='junit', artifactId='junit', type='jar'
    const KEYS: [&str; 5] = [
        "groupId=",
        "artifactId=",
        "version=",
        "type=",
        "classifier=",
    ];
    let mut end = 0;
    for word in text.split_inclusive(char::is_whitespace) {
        let plain =
            |c: char| c.is_alphanumeric() || c.is_whitespace() || ".,:;()[]'\"_-/\\=!".contains(c);
        let lower = word.to_ascii_lowercase();
        // 坐标（io.jsonwebtoken:jjwt-api:jar:0.11.5）不是「名字: 值」
        let coordinates = word.matches(':').count() >= 2 && !word.contains('=');
        let named = !coordinates && NAMES.iter().any(|name| lower.contains(name));
        let assigned = word.contains('=')
            && !(word.matches('=').count() == 1 && KEYS.iter().any(|key| word.starts_with(key)));
        // 地址：https://、file:/、scp://
        if !(word.chars().all(plain) || ["@", "->", "(?)"].contains(&word.trim()))
            || word.contains(":/")
            || named
            || assigned
        {
            return (&text[..end], false);
        }
        end += word.len();
    }
    (text, true)
}

/// 末尾的「line 4, column 9」，没有时是空的。只认数字。
fn position(detail: &str) -> String {
    let number = |text: &str| text.parse::<u32>().ok();
    let found = detail
        .trim_end()
        .rsplit_once(", column ")
        .and_then(|(before, column)| {
            let line = before.rsplit_once("line ")?.1;
            Some((number(line)?, number(column)?))
        });
    found.map_or_else(String::new, |(line, column)| {
        format!(" (line {line}, column {column})")
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reason_of(output: &str) -> Option<String> {
        first_error(output.lines())
    }

    #[test]
    fn reason_is_the_first_error_that_says_something() {
        let invalid_pom = "[ERROR] [ERROR] Some problems were encountered while processing the POMs:\n\
            [WARNING] 'version' contains an expression\n\
            [ERROR] 'dependencies.dependency.version' for junit:junit:jar is missing. @ line 9, column 17\n @ \n\
            [ERROR] The build could not read 1 project -> [Help 1]\n[ERROR]   \n\
            [ERROR]   The project demo:app:1.0 (/w/pom.xml) has 1 error\n";
        let missing =
            "'dependencies.dependency.version' for junit:junit:jar is missing. @ line 9, column 17";
        assert_eq!(reason_of(invalid_pom).as_deref(), Some(missing));
        let twice = "'dependencies.dependency.(groupId:artifactId:type:classifier)' must be unique: junit:junit:jar -> duplicate declaration of version (?) @ line 9, column 17";
        assert_eq!(
            reason_of(&format!("[ERROR] {twice}\n")).as_deref(),
            Some(twice)
        );
        let maven4 = "'dependencies.dependency.version' for groupId='junit', artifactId='junit', type='jar' is missing. @ line 1, column 129";
        assert_eq!(
            reason_of(&format!("[ERROR]     {maven4}\n")).as_deref(),
            Some(maven4)
        );
        let offline = "[ERROR] Failed to execute goal on project app: Could not resolve dependencies for project demo:app:jar:1.0\n\
            [ERROR] dependency: demo:a:jar:1.0 (compile)\n\
            [ERROR] \tCannot access central (https://repo.maven.apache.org/maven2) in offline mode\n\
            [ERROR] \tmore\n[ERROR] -> [Help 1]\n";
        assert_eq!(
            reason_of(offline).as_deref(),
            Some(
                "Failed to execute goal on project app: Could not resolve dependencies for project demo:app:jar:1.0\n\
                 dependency: demo:a:jar:1.0 (compile)\n\
                 Cannot access central … (in offline mode)"
            )
        );
        // Maven 4 在这种行里照抄 settings.xml 里的值
        let setting = " * ERROR: 'port' must be a valid integer but found 's3cr3t'";
        assert_eq!(reason_of(setting), None);
        assert_eq!(
            reason_of("\n \nPicked up JAVA_TOOL_OPTIONS: -Dp=s3cr3t\n"),
            None
        );
        let long = reason_of(&format!("[ERROR] {}", "é".repeat(5000))).unwrap();
        assert_eq!(long.chars().count(), REASON_CHARS + 1);
    }

    #[test]
    fn nothing_after_what_may_introduce_a_password_is_quoted() {
        for (output, expected) in [
            ("[ERROR] from/to corp (http://bob:s3cr3t@127.0.0.1:9/repo?token=s3cr3t): status code: 401, x", "from/to corp … (HTTP 401)"),
            ("[ERROR] Cannot access corp (https://bob:12 s3cr3t/a@b#?s3cr3t@repo.example/m2) in offline mode", "Cannot access corp … (in offline mode)"),
            ("[ERROR] Cannot access corp (https://ci:s3cr3t@${env.HOST}/m2) in offline mode", "Cannot access corp … (in offline mode)"),
            // Maven 把带换行的地址拆成几行：后面的行就是密码
            ("[ERROR] Cannot access corp (https://bob:12 a\n[ERROR] s3cr3t\n[ERROR] s3cr3t@h/m2) in offline mode", "Cannot access corp …"),
            ("[ERROR] at (https://dl.example/s3cr3t/maven/x) s3cr3t) y\n[ERROR] s3cr3t", "at …"),
            ("[ERROR] repo (file:///opt/s3cr3t/repo) x", "repo …"),
            ("[ERROR] url jdbc:oracle:thin:scott/s3 cr3t@db:1521:x failed", "…"),
            ("[ERROR] push to bob:s3cr3t@host:/srv/repo failed", "…"),
            ("[FATAL] Non-parseable settings /h/settings.xml: end tag name </pasword> must match start tag name <password> from line 1 (position: TEXT seen ...<password>s3cr3t</pasword>... @1:93)  @ /h/settings.xml, line 1, column 93", "Non-parseable settings /h/settings.xml (line 1, column 93)"),
            (" * FATAL: Non-parseable settings C:\\h\\settings.xml: Undeclared general entity \"s3cr3t\"\n at [row,col]: [1,2]", "Non-parseable settings C:\\h\\settings.xml"),
            ("[ERROR]     Non-parseable POM /w/pom.xml: could not resolve entity named 's3cr3t' (position: START_TAG seen ...<url>https://u:&s3cr3t;... @1:181)  @ line 1, column 181 -> [Help 2]", "Non-parseable POM /w/pom.xml (line 1, column 181)"),
            ("[ERROR]     Malformed POM /w/pom.xml: Unable to read model: Unrecognised tag: 's3cr3t' @ /w/pom.xml: ParseError at [row,col]:[1,115]\n[ERROR]     Message: Unrecognised tag: 's3cr3t'", "Malformed POM /w/pom.xml"),
            ("[ERROR] Invalid POM /w/pom.xml: Unrecognised tag: 's3cr3t' (position: START_TAG seen ...) @ /w/pom.xml, line 1, column 127", "Invalid POM /w/pom.xml (line 1, column 127)"),
            ("[ERROR] Failed: -Drepo.password=s3cr3t -B\n[ERROR] s3cr3t", "Failed: …"),
            ("[ERROR] Failed: -Dsonar.login=s3cr3t x", "Failed: …"),
            ("[ERROR] wrong <password>s3cr3t pw</password>", "wrong …"),
            ("[ERROR] from/to maven-default-http-blocker (http://0.0.0.0/): Blocked mirror for repositories: [corp (http://bob:s3cr3t@h/m2, default, releases)]", "from/to maven-default-http-blocker … (Blocked mirror)"),
            ("[ERROR] Internal error: java.lang.NumberFormatException: For input string: \"s3cr3t\" -> [Help 1]", "Internal error: java.lang.NumberFormatException …"),
            ("[ERROR] header Authorization: Basic s3cr3t", "header …"),
            ("[ERROR] the token s3cr3t was rejected", "the …"),
            ("[ERROR] Could not find artifact io.jsonwebtoken:jjwt-api:jar:0.11.5 in central (https://repo.maven.apache.org/maven2)", "Could not find artifact io.jsonwebtoken:jjwt-api:jar:0.11.5 in central …"),
        ] {
            let reason = reason_of(output).unwrap();
            assert_eq!(reason, expected, "{output}");
            assert!(!reason.contains("cr3t"));
        }
        // 太长的行截在 LINE_LIMIT，截掉的部分里可能有地址；标题行里也可能有
        let padding = " ".repeat(LINE_LIMIT);
        for output in [
            format!("[ERROR] {padding}at (https://bob:a\n[ERROR] s3cr3t@h/)"),
            "[ERROR] Some problems were encountered: https://bob:a\n[ERROR] s3cr3t@h/".to_owned(),
        ] {
            assert_eq!(reason_of(&output), None);
        }
    }

    #[test]
    fn launcher_errors_are_fixed_texts() {
        let of = |text: &str| launcher_error(text.lines());
        assert_eq!(of("Picked up JAVA_TOOL_OPTIONS: -Dp=s3cr3t\nThe JAVA_HOME environment variable is not defined correctly,\n"), Some("JAVA_HOME environment variable is not defined correctly"));
        assert_eq!(of("Error: Apache Maven 4.x requires Java 17 or newer to run.\nopenjdk version \"1.8\""), Some("Apache Maven 4.x requires Java 17 or newer"));
        assert_eq!(
            of("Unrecognized option: -s3cr3t\nError: Could not create the Java Virtual Machine."),
            Some("Could not create the Java Virtual Machine")
        );
        assert_eq!(
            of("Unable to parse command line options: Unrecognized option: --s3cr3t"),
            None
        );
    }

    /// What Maven 3.10.3 and 4.0.0-rc-7 print about a repository address with a line break in its
    /// password, and about files they cannot read.
    #[test]
    fn real_output() {
        for (output, expected) in [
            ("[ERROR] \tCaused by: Could not transfer artifact g:a:pom:1 from/to corp (http://bob:s3cr3t@127.0.0.1:18401/s3cr3t/m2): HTTP Status: 401 (additional failures: g:a:pom:1 from central: x)",
             "Caused by: Could not transfer artifact g:a:pom:1 from/to corp … (HTTP 401)"),
            ("[ERROR] \tCaused by: Could not transfer artifact g:a:pom:1 from/to corp (http://bob:s3cr3t@127.0.0.1:9/m2): Connect to 127.0.0.1:9 [/127.0.0.1] failed: Connection refused (connect failed)",
             "Caused by: Could not transfer artifact g:a:pom:1 from/to corp … (Connection refused)"),
            (r##"[ERROR] Failed to execute goal on project app: Could not resolve dependencies for project test:app:jar:1
[ERROR] dependency: test:absent:jar:1 (compile)
[ERROR] 	Cannot access corp (https://alex:s3cr3t-1
[ERROR] s3cr3t-2
[ERROR] s3cr3t-3@repo.invalid/path) in offline mode and the artifact test:absent:jar:1 has not been downloaded from it before.
[ERROR] 	Cannot access central (https://repo.maven.apache.org/maven2) in offline mode and the artifact test:absent:jar:1 has not been downloaded from it before.
[ERROR] -> [Help 1]"##,
             "Failed to execute goal on project app: Could not resolve dependencies for project test:app:jar:1\ndependency: test:absent:jar:1 (compile)\nCannot access corp …"),
            (r##"[ERROR] Failed to execute goal on project app: Could not resolve dependencies for project test:app:jar:1
[ERROR] dependency: test:absent:jar:1 (compile)
[ERROR] 	Cannot access corp (https://alex:s3cr3t-1
[ERROR] s3cr3t-2
[ERROR] s3cr3t-3@repo.invalid/path) in offline mode and the artifact test:absent:jar:1 has not been downloaded from it before.
[ERROR] 	Cannot access central (https://repo.maven.apache.org/maven2) in offline mode and the artifact test:absent:jar:1 has not been downloaded from it before. The following artifacts could not be resolved: test:absent:jar:1 (absent): Cannot access corp (https://alex:s3cr3t-1
[ERROR] s3cr3t-2"##,
             "Failed to execute goal on project app: Could not resolve dependencies for project test:app:jar:1\ndependency: test:absent:jar:1 (compile)\nCannot access corp …"),
            (r##"[ERROR] [ERROR] Some problems were encountered while processing the POMs:
[FATAL] Non-resolvable parent POM for test:app:1: The following artifacts could not be resolved: test:missing-parent:pom:1 (absent): Cannot access central (https://repo.maven.apache.org/maven2) in offline mode and the artifact test:missing-parent:pom:1 has not been downloaded from it before. (additional failures: test:missing-parent:pom:1 from corp: Cannot access corp (https://alex:s3cr3t-1
s3cr3t-2
s3cr3t-3@repo.invalid/path) in offline mode and the artifact test:missing-parent:pom:1 has not been downloaded from it before.) and 'parent.relativePath' points at no local POM @ line 1, column 52
 @ 
[ERROR] The build could not read 1 project -> [Help 1]
[ERROR]   "##,
             "Non-resolvable parent POM for test:app:1: The following artifacts could not be resolved: test:missing-parent:pom:1 (absent): Cannot access central … (in offline mode)"),
            (r##"[ERROR] Encountered 1 problem(s) while processing the POMs
[ERROR] The build could not read 1 project -> [Help 1]
[ERROR]   
[ERROR]   The project test:app:jar:1 (/w/entity/pom.xml) has 1 error
[ERROR]     Malformed POM /w/entity/pom.xml: Unable to read model: Entities are not supported in strict mode @ /w/entity/pom.xml: ParseError at [row,col]:[1,169]
[ERROR]     Message: Entities are not supported in strict mode
[ERROR] "##,
             "Malformed POM /w/entity/pom.xml"),
            (r##"[ERROR] Encountered 2 problem(s) while processing the POMs
[ERROR] The build could not read 1 project -> [Help 1]
[ERROR]   
[ERROR]   The project (/w/badtag/pom.xml) has 2 errors
[ERROR]     Non-parseable POM /w/badtag/pom.xml: Unable to read model: Unexpected close tag </pasword>; expected </password>.
[ERROR]      at [row,col,system-id]: [1,155,"file:///w/badtag/pom.xml"]
[ERROR]     Failed to load project /w/badtag/pom.xml: 1 problem was "##,
             "Non-parseable POM /w/badtag/pom.xml"),
            (r##"[ERROR] [ERROR] Some problems were encountered while processing the POMs:
[ERROR] Invalid POM /w/unknown/pom.xml: Unrecognised tag: 's3cr3t' (position: START_TAG seen ...<version>1</version><s3cr3t>... @1:127)  @ /w/unknown/pom.xml, line 1, column 127
 @ 
[ERROR] The build could not read 1 project -> [Help 1]
[ERROR]   
[ERROR]   The project test:app:1 (/w/unknown/pom.xml) has 1 error
[ERROR]     Invalid POM /w/unknown/pom.xml: Unrecognised tag: 's3cr3t' (position: START_TAG seen ...<version>1</version><s3cr3t>... @1:127)  @ /w/unknown/pom.xml, line 1, column 127 -> [Help 2]"##,
             "Invalid POM /w/unknown/pom.xml (line 1, column 127)"),
            (r##"[ERROR] Error executing Maven.
[ERROR] Error building settings
 * FATAL: Non-parseable settings /w/bad-settings.xml: Unable to read settings: Unexpected close tag </pasword>; expected </password>.
 at [row,col,system-id]: [1,69,"/w/bad-settings.xml"]"##,
             "Non-parseable settings /w/bad-settings.xml"),
            (r##"[ERROR] Encountered 2 problem(s) while processing the POMs
[ERROR] The build could not read 1 project -> [Help 1]
[ERROR]   
[ERROR]   The project test:app:1 (/w/noversion/pom.xml) has 2 errors
[ERROR]     'dependencies.dependency.version' for groupId='junit', artifactId='junit', type='jar' is missing. @ line 1, column 129
[ERROR]     'dependencies.dependency.version' for groupId='junit', artifactId='junit', type='jar' is missing. @ line 1, column 129
[ERROR] "##,
             "'dependencies.dependency.version' for groupId='junit', artifactId='junit', type='jar' is missing. @ line 1, column 129"),
        ] {
            assert_eq!(reason_of(output).as_deref(), Some(expected), "{output}");
        }
    }
}
