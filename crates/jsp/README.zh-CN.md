# jsp

java-analyzer 的 JSP 模板扫描：页面的结构、页面里的路径，别的什么都不做。不做 Java 分析，
也不依赖 LSP 类型 —— 只提供服务器回答"这个路径指向哪个文件"需要的文本规则。

[English](README.md) | 简体中文

## 提供什么

- `scan(text)` → 按出现顺序给出页面的每个区域：scriptlet、声明、表达式、指令、EL、注释。
  容错是设计目标：未闭合的 `<%` 一直到文件末尾，scriptlet 里没配对的引号不会吞掉后面的页面，
  任何输入都不会 panic。
- `include_targets` / `include_target_at` / `static_includes` → `<%@ include file="...">`
  与 `<jsp:include page="...">` 的值和字节区间，只看模板文本（Java 字符串字面量里的
  `<jsp:include>` 不算）。
- `url_literals` / `url_literal_at` → 模板文本里引号中的 URL（`src`、`href`、`action`、
  JS 字符串实参）。
- `resolve_include(page, path)` → 路径背后的文件：以 `/` 开头相对 webapp 根（含 `WEB-INF`
  的那个目录），其余相对当前页面。`..` 按文本化简，所以 `WEB-INF/jsp/../x` 即使中间目录
  列不出来也能解析。
- `webapp_root(page)` → 页面属于哪个 webapp。

## 真实语料逼出来的规则

- **EL 是模板文本。** `${ctx}/js/a.js` 是**一个**属性值。把 `${...}` 当成独立区域会让引号
  扫描找不到闭合引号，结果整条 URL 一个都识别不出来。EL 只用来把 URL 切成字面段，
  第一个以 `/` 开头的段就是工程路径。
- **引号只有在 `=`、`(`、`,`、`+`、`:`、`[` 之后才开启一个值。** 否则散文里的撇号（`don't`）
  会让引号配对整体错位，产出 `/>`、`/x.html">` 这种垃圾路径，还会把后面真正的 URL 一起漏掉。
- **路径在第一个不可能出现的字符处结束。** 嵌在 JS 调用里的 URL
  （`onclick="… Show('${ctx}/a.png')"`）否则会把尾巴上的 `')` 带进路径。
- **Java 区域里的 `%>`** 按 Jasper 的 `skipUntil`：字符串字面量和块注释里的不算结束，
  行注释里的算结束。

## 已知边界

- EL 和标签库不分析（不做类型推断，不做 TLD 补全）。
- `<%@ include %>` 是文本拼接，但这里不合并被包含页面的 import 和声明 —— 那属于 scriptlet
  分析，本 crate 有意不做。
- `<jsp:include page="<%= … %>">` 的路径是动态的，无法解析。

## 探针

`jsp-probe` 在真实页面上跑这些规则，是回归门禁：

```sh
cargo run -p jsp --bin jsp-probe -- path/to/page.jsp       # 单个页面
cargo run -p jsp --bin jsp-probe -- --dir src/main/webapp  # 全部页面，include 指不到文件时非 0 退出
cargo run -p jsp --bin jsp-probe -- --urls --misses src/main/webapp
```

在一个 207 页的真实 webapp 上：744 处 URL 字面量，613 处能落到文件；未命中的 131 处里
126 处是后端端点（`*.html`、`/api/...`、REST 路径），4 处是确实写错的静态资源引用。
