# 编辑器接入

java-analyzer 只说标准 LSP，通过标准输入输出通信。任何支持 LSP 的编辑器都可以接入：
把 `java-analyzer` 放到 `PATH` 里，让编辑器在打开 `.java` 文件时启动它即可。

配置项通过 `initializationOptions` 传入（见 [configuration.md](configuration.md)）。

调试用的是另一个子命令 `java-analyzer dap`（Debug Adapter Protocol），见[调试](#调试debug-adapter-protocol)。

## VS Code

仓库里的 [`editors/code`](../editors/code) 是一个薄的 VS Code 扩展：启动 `java-analyzer`，把设置传给它，
其余都走标准 LSP。打包安装：

```sh
cd editors/code
npm ci
npm run package                                   # 生成 java-analyzer-<版本>.vsix
code --install-extension java-analyzer-*.vsix
```

- 服务器默认从 `PATH` 里找，也可以用 `java-analyzer.server.path` 指定；改了路径会自动重启服务器。
- [配置](configuration.md)里的选项都写成 `java-analyzer.*` 设置（如 `java-analyzer.jdkHome`、
  `java-analyzer.completion.autoImport`），修改后立即生效，不用重启。
- 除 `.java` 文件外，Spring Boot 的 `application*` / `bootstrap*` 配置文件（`.properties` / `.yml` / `.yaml`）
  也交给服务器。
- 点击声明上方的引用数 / 实现数，在 peek 视图里列出它们。
- 调试类型 `java-analyzer`（`launch` / `attach`，参数见[调试](#调试debug-adapter-protocol)），
  `launch.json` 里有现成的片段。
- 命令：**java-analyzer: Restart Server**、**java-analyzer: Show Output**（服务器日志在 *java-analyzer*
  输出面板，用 `java-analyzer.server.extraEnv` 设置 `JA_LOG` 调整日志级别）。

工作区里请停用其他 Java 语言扩展（如 Red Hat 的 Language Support for Java），否则两个服务器会同时响应。

## Neovim（0.11+，内置 LSP）

```lua
-- ~/.config/nvim/lsp/java_analyzer.lua
return {
  cmd = { "java-analyzer" },
  filetypes = { "java" },
  root_markers = {
    "java-analyzer.toml",
    "settings.gradle", "settings.gradle.kts",
    "pom.xml", "build.gradle", "build.gradle.kts",
    ".git",
  },
  init_options = {
    -- jdkHome = "/path/to/jdk",
    completion = { autoImport = true, postfix = true },
  },
}
```

```lua
-- init.lua
vim.lsp.enable("java_analyzer")
```

点击 code lens 列出引用 / 实现：在 `init_options` 里加 `codeLens = { command = "java-analyzer.showLocations" }`，
再注册这个命令，把位置放进 quickfix 列表：

```lua
vim.lsp.commands["java-analyzer.showLocations"] = function(command, ctx)
  local client = vim.lsp.get_client_by_id(ctx.client_id)
  local items = vim.lsp.util.locations_to_items(command.arguments[3], client.offset_encoding)
  vim.fn.setqflist({}, " ", { title = command.title, items = items })
  vim.cmd.copen()
end
```

Neovim 0.10 及更早版本可以用 `vim.lsp.start`：

```lua
vim.api.nvim_create_autocmd("FileType", {
  pattern = "java",
  callback = function(args)
    vim.lsp.start({
      name = "java-analyzer",
      cmd = { "java-analyzer" },
      root_dir = vim.fs.root(args.buf, { "pom.xml", "settings.gradle", "build.gradle", ".git" }),
    })
  end,
})
```

## Helix

```toml
# ~/.config/helix/languages.toml
[language-server.java-analyzer]
command = "java-analyzer"

[language-server.java-analyzer.config]
# jdkHome = "/path/to/jdk"
completion = { autoImport = true, postfix = true }

[[language]]
name = "java"
language-servers = ["java-analyzer"]
roots = ["java-analyzer.toml", "settings.gradle", "settings.gradle.kts", "pom.xml", "build.gradle"]
```

`hx --health java` 可以确认服务器是否被找到。

## Zed

Zed 里语言服务器由扩展注册，不能只靠设置文件接入一个全新的服务器。
本仓库不包含 Zed 扩展；需要在 Zed 里使用时，写一个最小的扩展，在
`language_server_command` 里返回 `java-analyzer` 的路径，然后在 `settings.json` 里启用它：

```json
{
  "languages": {
    "Java": { "language_servers": ["java-analyzer"] }
  },
  "lsp": {
    "java-analyzer": {
      "initialization_options": {
        "completion": { "autoImport": true }
      }
    }
  }
}
```

## Claude Code

仓库根目录是一个 Claude Code 插件市场，插件在 [`editors/claude-code`](../editors/claude-code)。
插件只注册语言服务器，不带可执行文件，要先把 `java-analyzer` 放到 `PATH` 里：

```sh
claude plugin marketplace add l0ng-ai/java-analyzer
claude plugin install java-analyzer@java-analyzer
```

装好后，Claude 每次编辑或写入 `.java` 文件都会收到服务器报告的诊断，并能用 `LSP` 工具跳转到定义、
查找引用。服务器刚启动、工程还在导入时，诊断会晚一步出现，跳转和查找引用会返回空结果，导入完成后就正常。
同时启用了别的 Java 语言服务器插件（比如官方市场的 `jdtls-lsp`）时，先停用它。

要传配置项，复制 `editors/claude-code`，在它的 `.lsp.json` 里加 `initializationOptions`，
再用 `claude --plugin-dir <目录>` 加载。键要写成嵌套对象，比如
`{ "gradle": { "enabled": false } }`；写成 `"gradle.enabled"` 这样的点分键会被忽略，也不报错。

## Spring Boot 配置文件

服务器也能处理 `application*.properties` / `application*.yml` / `application*.yaml`
（以及 `bootstrap*`）：补全键（properties 里是完整的点分键，YAML 里是当前缩进层次下的下一段，
选中后带上 `key: ` 或换行缩进）和值（布尔、枚举、元数据里的提示值），悬停显示类型、默认值和说明，
跳转到绑定它的 `@ConfigurationProperties` 字段（依赖库里的配置项跳到声明它的类），
并对已弃用的键、已知分组下不存在的键给出警告（完全自定义的键不报）。

已知的键来自依赖 jar 和构建输出（`target/classes`、`build/...`）里的
`META-INF/spring-configuration-metadata.json`、手写的 `additional-spring-configuration-metadata.json`，
以及工作区里 `@ConfigurationProperties` 标注的类。

要用上这些功能，编辑器需要把这些文件也交给 java-analyzer。服务器只分析 Spring 配置文件，
其他 YAML / properties 文件即使被交过来也会被忽略，所以按文件类型整体挂上也没有副作用。

Neovim：在 `filetypes` 里加上 `yaml` 和 `jproperties`，并用 `root_dir` 只在
`application*` / `bootstrap*` 文件上启动（其他 YAML 文件不挂这个服务器）：

```lua
-- ~/.config/nvim/lsp/java_analyzer.lua
return {
  cmd = { "java-analyzer" },
  filetypes = { "java", "yaml", "jproperties" },
  root_dir = function(bufnr, on_dir)
    local name = vim.fs.basename(vim.api.nvim_buf_get_name(bufnr))
    if vim.bo[bufnr].filetype ~= "java"
      and not (name:match("^application") or name:match("^bootstrap")) then
      return
    end
    on_dir(vim.fs.root(bufnr, { "java-analyzer.toml", "settings.gradle", "pom.xml", "build.gradle", ".git" }))
  end,
}
```

Helix：给 `yaml` 和 `properties`（Helix 内置的 Java properties 语言名）加上这个服务器。
Helix 不能按文件名挑选语言服务器，YAML 文件会和原有的 YAML 服务器一起挂上 java-analyzer：

```toml
# ~/.config/helix/languages.toml
[[language]]
name = "yaml"
language-servers = ["yaml-language-server", "java-analyzer"]

[[language]]
name = "properties"
language-servers = ["java-analyzer"]
```

Zed：在 `settings.json` 里给 YAML 和 Java Properties 语言加上这个服务器
（扩展需要在 `language_servers` 里声明这两种语言）：

```json
{
  "languages": {
    "YAML": { "language_servers": ["yaml-language-server", "java-analyzer"] },
    "Java Properties": { "language_servers": ["java-analyzer"] }
  }
}
```

## 修改签名

直接在编辑器里改方法或构造器的声明（增删、重排、改名形参，改形参类型、方法名或返回类型），
然后在声明上打开代码操作，选"Update usages to the new signature"（中文界面为"按新签名更新用法"）：
调用处、覆写链上的其它声明、方法引用和 `@param` 一起改过来。服务器记得的旧签名是这个声明在
第一次被改动之前的样子，中间存盘、格式化、改别处的代码都不影响；改完用法之后客户端会执行
`java-analyzer.acceptSignature` 命令（随代码操作一起下发，各编辑器自动执行），旧签名就此作废。
不能安全完成时（要删掉的实参有副作用、方法引用和新的形参对不上等），支持 `disabled` 的客户端
会把这个操作显示成不可用并给出原因和位置。

## 保存时整理代码

服务器提供两个 source 类代码操作，可以在保存时自动执行：

- `source.organizeImports`：整理 import（删掉没用到的、排序、补上缺少的）；
- `source.fixAll`：一次应用文件里所有不改变行为的修复，包括多余的写法（`int a[]`、多余的
  `toString()` / `new String(...)` / `String.valueOf(...)`）、可以简化的 Stream / 集合调用、
  不必要的装箱拆箱、可以用 `<>` 的类型实参、可以改成模式变量的强制转换、没用到的标签等。
  会改变行为的修复（比如给没抛出的异常补上 `throw`）不会自动应用。

Neovim：

```lua
vim.api.nvim_create_autocmd('BufWritePre', {
  pattern = '*.java',
  callback = function()
    for _, kind in ipairs({ 'source.organizeImports', 'source.fixAll' }) do
      vim.lsp.buf.code_action({ context = { only = { kind } }, apply = true })
    end
  end,
})
```

Zed（`settings.json`）：

```json
{
  "languages": {
    "Java": {
      "code_actions_on_format": { "source.organizeImports": true, "source.fixAll": true }
    }
  }
}
```

## 扩展请求

LSP 之外的请求。服务器在 `initialize` 结果的 `capabilities.experimental` 里以方法名为键
（值为 `true`）声明支持哪些，客户端可以据此探测。

### `java-analyzer/classFile`

按 class 文件的位置或类名找到可以打开的源码文件，用于调试栈帧、异常堆栈里的链接、从 jar
浏览器打开类等只知道 class 文件的场景。参数是下面两种形式之一：

```jsonc
// class 文件所在的容器（路径或 file: URI）和条目名
{ "archive": "/home/u/.m2/.../guava-33.jar", "entry": "com/google/common/collect/ImmutableList.class" }
// 类的二进制名
{ "binaryName": "java.util.ArrayList$Itr" }
```

结果是 `{ "uri": "file:///..." }`，找不到时为 `null`。

- 依赖库和 JDK 的类和跳转定义一样物化成缓存目录下的文件：有源码包（sources jar、JDK 的
  `src.zip`）时解压源码，否则生成桩代码；没有源码包的 jar 会在后台下载 sources jar，下载好后
  桩文件就地换成源码（受 `downloadSources`、`decompiler` 配置控制）。
- 工作区里的类返回它的源文件。`archive` 是某个模块的编译输出目录（`target/classes`、
  `build/classes/java/main` 等）时，多个模块里有同名类的情况下取这个模块的那一份。
- 内部类、匿名类、局部类（`Outer$Inner`、`Outer$1`）对应外层类所在的文件；多版本 jar 的
  `META-INF/versions/N/` 前缀、jmod 的 `classes/` 前缀、JDK 运行时镜像（`lib/modules`）条目
  开头的模块名都会去掉。
- 工程还在导入时，请求等导入完成再回答；可以用 `$/cancelRequest` 取消。

### `java-analyzer/sourceOrigin`

反过来，由跳转定义、`classFile` 等打开的依赖库 / JDK 缓存文件查它的来源，用于在库列表里定位当前文件、
在标签页上显示来自哪个 jar。参数是 `{ "uri": "file:///..." }`，结果：

```jsonc
// 从源码包解压出来的源码
{
  "archive": "file:///usr/lib/jvm/jdk-21/lib/src.zip",
  "entry": "java.base/java/util/ArrayList.java",
  "binaryArchive": "file:///usr/lib/jvm/jdk-21/lib/modules",
  "decompiled": false
}
// 没有源码时生成的桩代码：来源是类文件
{ "archive": "file:///home/u/.m2/.../demo-1.0.jar", "entry": "org/demo/Bar.class", "decompiled": true }
```

- `archive` 是文件内容所在的归档：源码包里的条目带着它在包里的完整路径（JDK 9+ 的 `src.zip` 带模块目录），
  桩代码对应类所在的 jar（或类目录）里最外层类的 `.class`；`binaryArchive` 只在 `archive` 是源码包时给出
  （JDK 的类是 `lib/modules`，工程的语言级别低于 JDK 版本时是 `lib/ct.sym`）。
- 桩文件在下载到源码包后就地换成源码，之后查到的就是源码包。
- 来源记在缓存目录里，服务器重启后恢复的标签页也能查到；工程里的文件和其他文件返回 `null`。

### `java-analyzer/attachSources`

给依赖库的 jar 挂上源码包，用于编辑器里「下载源码」「选择源码」之后让服务器用上它：

```jsonc
// 参数：jar（路径或 file: URI）；sources 是用户选的源码包（sources jar 或 zip，名字不限）
{ "archive": "file:///home/u/.m2/.../demo-1.0.jar", "sources": "file:///home/u/Downloads/demo-src.zip" }
// 结果
{ "attached": true, "sources": "file:///home/u/Downloads/demo-src.zip" }
```

- 不给 `sources` 时在本地找：jar 同目录下的 `<名字>-sources.jar`（Maven 本地仓库），或 Gradle 缓存里
  同一版本的另一个哈希目录下的；找不到时 `attached` 为 `false`，不会去下载。
- 挂上后，已经生成的桩文件就地换成源码（打开着的编辑器会收到文件变化），之后的跳转、`classFile`
  打开源码，悬停的文档和参数名也随之更新；已有源码包时换成这一个。
- 挂上的源码包在工程重新导入后保留，服务器重启后不保留。

### `java-analyzer/projectClasspath`

模块运行或测试时的类路径和 JDK，用来拼 `java` 命令运行主类或测试。结果和调试器 `launch`
不给 `classPaths` 时算出来的一样。

```jsonc
// 参数
{ "uri": "file:///.../app/src/main/java/com/foo/App.java", "scope": "runtime" }
// 结果
{
  "module": "app",
  "projectRoot": "/abs/app",
  "scope": "runtime",
  "classPaths": ["/abs/app/target/classes", "/abs/core/target/classes", "/home/u/.m2/repository/.../x.jar"],
  "modulePaths": [],
  "outputDirs": ["/abs/app/target/classes"],
  "jdkHome": "/abs/jdk",
  "jdkVersion": 17,
  "languageLevel": 17,
  "encoding": "UTF-8",
  "jdkWarning": null
}
```

- `uri`：源文件，或者模块里的任意路径（模块目录本身也行），按所属的模块算。
- `scope`：`runtime` 或 `test`。不写时看文件在不在测试源码根里。`test` 时测试输出目录排在
  最前，并带上 test scope 的依赖；两种都带 provided scope 的依赖（从编辑器启动时没有容器
  替它提供，和 `mvn spring-boot:run` 一样）。和 Maven 一样，依赖模块自己的 test、provided scope
  依赖不传递。
- `classPaths`：模块自己的输出目录、它（传递）依赖的模块的输出目录、依赖库的 jar，按这个顺序。
  同一个构件（`groupId:artifactId` 和 classifier 相同）只出现一次，取模块自己仲裁出的版本；
  工作区模块的 jar 在这个模块的输出目录已经列出时不再出现。
  磁盘上还不存在的输出目录不列出：服务器不负责构建，运行前先编译。
- `outputDirs`：模块自己的编译输出目录，按工程模型给出，不一定已经存在。
- `modulePaths`：目前总是空的。
- `jdkHome`：工程用的 JDK（`jdkHome` 设置、`java-analyzer.toml` 或自动发现的，见
  [JDK 的选择](configuration.md#jdk-的选择)）；找不到时为 `null`。`jdkVersion` 是它的特性版本号。
- `jdkWarning`：JDK 版本低于模块的语言级别（`test` 时看测试代码的级别）时的提示文字，
  客户端可以展示给用户；没有问题时为 `null`。
- `encoding`：模块的源文件编码，按构建文件里写的原样给出：Maven 取编译器插件的 `<encoding>`，
  没有时取（可以继承自父 POM 的）`project.build.sourceEncoding` 属性；Gradle 取
  `compileJava.options.encoding`。没有设置时为 `null`。拼 `java` 命令时可以据此加
  `-Dfile.encoding=<encoding>`，调试器 `launch` 就是这样做的。
- 工程还在导入时，请求等导入完成再回复，可以用 `$/cancelRequest` 取消。路径不属于任何模块时
  返回错误 `RequestFailed`。
- Gradle 工程的依赖取自编译类路径，只在 `runtimeOnly` 里声明的依赖不在其中。

### `java-analyzer/springBeanMarkers`

一个已打开的 Java 文件里全部 Spring 注入关系，两个方向一次给出，供编辑器在行侧画图标：
注入点（字段、形参）跳到它收到的 Bean，Bean 定义（类、`@Bean` 方法）跳到收到它的注入点。
配对规则和注入点上的跳转到实现、Bean 上的查找引用相同，只是不用每个位置各发一次请求。

```jsonc
// 参数
{ "textDocument": { "uri": "file:///.../OwnerController.java" } }
// 结果
{
  "markers": [
    {
      "range": { "start": { "line": 9, "character": 52 }, "end": { "line": 9, "character": 57 } },
      "name": "clock",
      "direction": "toBean",            // 或 "toInjectionPoint"
      "targets": [
        {
          "location": { "uri": "file:///.../AppConfig.java", "range": { ... } },
          "label": "clock · AppConfig.clock()",
          "resolution": "resolved"      // 或 "candidate"
        }
      ]
    }
  ]
}
```

- `range` 是本文件里字段名、形参名、类名或 `@Bean` 方法名的范围；目标的 `range` 是对方的名字。
  位置用协商的编码。标记按 `range`、方向排序，目标按 URI 和范围排序；没有目标的标记不列出，
  `markers` 为空表示这个文件没有注入关系。
- `resolution`：单值注入点只配到一个 Bean（含 `@Qualifier`、`@Primary`、按名字决出的）、
  以及 `List` / `Map` 等集合注入的每个成员是 `resolved`；单值注入点仍有多个可选 Bean 时每条都是
  `candidate`。同一条关系两个方向的值相同。只看工作区里的定义：profile、条件装配和依赖库里
  自动配置的 Bean 不在其中。
- 构造器把形参赋给的字段（`this.clock = clock`）也是 `toBean` 标记；Bean 的
  `toInjectionPoint` 只列形参。
- 工程还在导入时，请求等导入完成再回答；可以用 `$/cancelRequest` 取消，执行中遇到新的编辑
  回复 `ContentModified`。

别的文件改了（例如另一个类的 `@Qualifier`）也会改变已打开文件的标记。客户端在 `initialize`
的 `capabilities.experimental` 里声明 `"java-analyzer/springBeanMarkersChanged": true` 时，
服务器应用了 Java 文件或构建文件的修改、以及导入完成之后发送通知
`java-analyzer/springBeanMarkersChanged`（参数为空对象），客户端据此重新请求可见文件的标记。
通知会合并：第一次修改之后约 300 毫秒才发，这期间的修改只算一次，连续输入时最多每 300 毫秒一次。
没有声明的客户端不会收到它。

### `java-analyzer/springAopMarkers`

一个已打开的 Java 文件里全部 Spring AOP 关系，两个方向一次给出，供编辑器在行侧画图标：
被通知的方法（`direction` 是 `toAdvice`）跳到通知它的 advice 方法，advice 方法（`toAdvised`）
跳到它通知的方法。两个方向按同一套 pointcut 匹配规则计算，不用每个方法各发一次请求。

```jsonc
// 参数
{ "textDocument": { "uri": "file:///.../Checkout.java" } }
// 结果
{
  "markers": [
    {
      "range": { "start": { "line": 4, "character": 18 }, "end": { "line": 4, "character": 26 } },
      "name": "checkout",
      "direction": "toAdvice",          // 或 "toAdvised"
      "targetCount": 1,                 // 目标个数，总是大于 0
      "targets": [                      // 只有 toAdvice 内联；toAdvised 总是 []
        {
          "location": { "uri": "file:///.../AuditAspect.java", "range": { "start": { "line": 12, "character": 16 }, "end": { "line": 12, "character": 21 } } },
          "label": "AuditAspect.audit",
          "adviceKind": "before",       // before | after | afterReturning | afterThrowing | around
          "order": 1                    // Spring order，不知道时为 null
        }
      ]
    }
  ]
}
```

- `range` 是本文件里方法名的范围；目标的 `range` 是对方方法名的范围。位置用协商的编码。
  标记按 `range`、方向排序，`toAdvice` 的目标按 order 从小到大（不知道 order 的排在最后）、
  再按 URI 和范围排序。`toAdvised` 不内联目标（一条宽泛的 advice 可能通知几万个方法），
  `targets` 总是空数组，`targetCount` 是被通知的不同方法数；目标由下面的
  `java-analyzer/springAopAdvised` 在用户点开标记时按需取。同一个方法只算一次。
  没有目标的标记不列出，`markers` 为空表示这个文件没有 AOP 关系，`targetCount` 总是大于 0。
- 切面是直接带 `@Aspect`、并且是 Bean 的类（带 `@Component` 等 stereotype，或者是 `@Bean` 方法
  声明的返回类型）；没注册成 Bean 的切面和抽象切面 Spring 不会用，没有标记。advice 是带
  `@Before` / `@After` / `@AfterReturning` /
  `@AfterThrowing` / `@Around` 的方法。和 Spring 的 `AbstractAspectJAdvisorFactory` 一样，一个
  方法只取一个 AspectJ 注解：带 `@Pointcut` 的方法是 pointcut 定义，不是 advice；否则按
  Pointcut / Around / Before / After / AfterReturning / AfterThrowing 的顺序取第一个，同一方法
  上的其它 advice 注解被忽略。因此每个方法在每个方向上最多只有一个标记：一个方法既是
  被通知方法、又是 advice 方法时，同一个 `range` 上有两个标记，`toAdvice` 和 `toAdvised`
  各一个。`toAdvised` 标记的 `targetCount` 和 `springAopAdvised` 返回的目标数始终一致。
  pointcut 文本取注解的 `value`，`@AfterReturning` / `@AfterThrowing` 的 `pointcut` 属性优先
  （Spring 取第一个非空的）；`returning` / `throwing` 不参与匹配。值必须整个是字符串字面量或
  字面量拼接，拼上常量的 advice 不产生标记。`@Pointcut` 方法提供具名 pointcut，可以跨切面按
  `Type.name()` 或全限定名引用。
- pointcut 里不带点的类型名（`within(OrderService)`、`@annotation(Loggable)`、`*Service`）和
  AspectJ 的注解风格切面一样，只在声明这条 pointcut 的类所在的包和 `java.lang` 里找，切面文件的
  import 不算；单独的 `*` 匹配任何类型。`@annotation` / `@within` 里不带通配符的名字找不到类型时
  整条 advice 不产生标记（Spring 的 "no match for this type name"）。
- `adviceKind` 和 `order` 只在指向 advice 方法的标记上有值，指向被通知方法的标记里是 `null`。
  和 Spring 一样，实现了 `org.springframework.core.Ordered` 的切面取 `getOrder()` 的值（方法体
  正好是一条 `return <常量>;` 时才算得出来），否则取类上的 `@Order(<int 字面量或编译期常量>)`；
  静态上算不出来时为 `null`。值越小优先级越高。
- 工程还在导入时，请求等导入完成再回答；可以用 `$/cancelRequest` 取消，执行中遇到新的编辑
  回复 `ContentModified`。

别的文件改了（例如切面里的 pointcut、`@Aspect` 或 `@Order`）也会改变已打开文件的标记。
客户端在 `initialize` 的 `capabilities.experimental` 里声明
`"java-analyzer/springAopMarkersChanged": true` 时，服务器应用了 Java 文件或构建文件的修改、
以及导入完成之后发送通知 `java-analyzer/springAopMarkersChanged`（参数为空对象），客户端据此
重新请求可见文件的标记。通知会合并：第一次修改之后约 300 毫秒才发，这期间的修改只算一次，
连续输入时最多每 300 毫秒一次。没有声明的客户端不会收到它。

第一个切片支持 `execution`、`within`、`@annotation`、`@within`、具名 `@Pointcut` 引用、
`&&` / `||` / `!` 和括号；参数和返回类型支持数组（`String[]`、`byte[]`、`String...`，多维数组
按维数比较）。`@annotation` / `@within` 只看直接声明的方法 / 类型注解，不模拟 `@Inherited`，
也不看父类 / 接口上的注解。`execution` 里写出的修饰符方法都要有（`public` 不匹配 protected 和包
私有的方法），返回类型按擦除后的类型匹配；`throws` 只做语法接受。`com.x..*(..)` 里的声明类型
按 `com.x..*`。只有 Bean 类（同上）的方法是连接点，切面类自己不是；接口和抽象方法没有方法体，
不是连接点；static / private / final 方法 Spring 代理通知不到，也不是连接点。标记按 Spring AOP 代理的语义计算，不是 AspectJ 的加载期织入。接口到实现的派发没有建模：
具体实现只按自己的声明类型匹配，
`execution(* app.CacheService.get(..))` 不会命中实现类，要用 `CacheService+` 或实现类自己的名字。
具名 `@Pointcut` 引用只在声明它的类里查找，不沿继承关系查父类 / 接口里的定义（漏报，不会误报）。
不支持 XML `<aop:config>`、introduction / `@DeclareParents`、`bean(...)`、运行时的 `args` /
`target` / `this`、Kotlin 切面、profile 和条件装配；pointcut 里出现这些设计符时整条 advice
不产生标记。构造器和静态初始化块不是连接点，只看工作区源码，不看依赖库里的类。

### `java-analyzer/springAopAdvised`

`springAopMarkers` 的 `toAdvised` 方向不内联目标：一条宽泛的 advice（例如
`execution(* com.x..service..*.*(..))`）可能通知工作区里的几万个方法。用户点开 advice 标记时，
客户端用这个请求取它通知的方法。`position` 放在 advice 方法名上，也就是标记的 `range.start`，
位置用协商的编码。

```jsonc
// 参数
{
  "textDocument": { "uri": "file:///.../AuditAspect.java" },
  "position": { "line": 12, "character": 16 }
}
// 结果
{
  "targets": [
    {
      "location": { "uri": "file:///.../OrderService.java", "range": { ... } },
      "label": "OrderService.place",
      "adviceKind": null,
      "order": null
    }
  ]
}
```

- 目标的形状和 `springAopMarkers` 的目标相同，按 URI 和范围排序后去重；`adviceKind` 和
  `order` 总是 `null`。位置不在本文件的 advice 方法名上时 `targets` 为空。
- 目标个数和对应的 `toAdvised` 标记的 `targetCount` 相同。
- 和 `springAopMarkers` 一样在 `capabilities.experimental` 里声明，只有需要的客户端才发它。
  工程还在导入时，请求等导入完成再回答；可以用 `$/cancelRequest` 取消，执行中遇到新的编辑
  回复 `ContentModified`。

### `java-analyzer/extractInterfaceInfo` / `java-analyzer/extractInterface`

给有对话框的客户端分两步做提取接口。两个请求都在 `capabilities.experimental` 里声明；
服务器不保存状态，`extractInterface` 用当前文档内容重新计算，不依赖 Info 是否被调用过。

`Info` 的参数和结果：

```jsonc
// 参数：光标放在顶层类、枚举或记录的名字上
{ "textDocument": { "uri": "file:///w/src/app/MainImpl.java" }, "position": { "line": 1, "character": 16 } }
// 结果：建议的接口名、可以提取的方法（handleIdentifier 是方法名加形参类型，原样传回）、可以放置接口的包
{
  "interfaceName": "Main",
  "members": [{ "name": "hello", "typeName": "void", "parameters": [], "handleIdentifier": "hello()" }],
  "packages": ["app"]
}
```

`Edit` 的参数是上面的光标加上 `name`、`package` 和选中的 `members`（空数组表示全部）。`package`
可以省略，表示类所在的包；目前接口只能放在这个包里，传别的包会得到一个 error：

```jsonc
{
  "textDocument": { "uri": "file:///w/src/app/MainImpl.java" },
  "position": { "line": 1, "character": 16 },
  "name": "Main",
  "package": "app",
  "members": ["hello()"]
}
```

结果里的 `edit` 是普通的 LSP `WorkspaceEdit`，新接口用 `CreateFile` 加随后的
`TextDocumentEdit` 表示（客户端需要在 `capabilities.workspace.workspaceEdit.resourceOperations`
里声明 `create`，没有声明时只返回一个 error）。`problems` 里的 `severity` 是 `error` 或 `warning`，可选的 `location`
指向冲突代码。只有问题使重构完全不可行时 `edit` 才是 `null`；文档在两步之间被改动时，
客户端应重新调用 `Edit`。

### `java-analyzer/changeSignatureInfo` / `java-analyzer/changeSignature`

给有对话框的客户端分两步修改方法或构造器的签名。两个请求都在 `capabilities.experimental`
里声明；服务器不保存状态，`changeSignature` 用当前文档内容重新计算，不依赖 Info 是否
被调用过。

`Info` 的参数和结果：

```jsonc
// 参数：光标放在方法或构造器的声明上（方法体里不算）
{ "textDocument": { "uri": "file:///w/src/app/Shape.java" }, "position": { "line": 4, "character": 18 } }
// 结果：对话框要显示的当前签名；光标不在声明上时为 null
{
  "isConstructor": false,
  "modifier": "public",              // public | protected | private | ""
  "returnType": "void",              // 构造器为空
  "methodName": "scale",             // 构造器是类名
  "parameters": [
    { "name": "label", "type": "String" },
    { "name": "args", "type": "Object..." }
  ],
  "exceptions": ["java.io.IOException"]
}
```

`Edit` 的参数是上面的光标加上新的签名。`defaultValue` 只对对话框新增的形参发送；已有的
形参不传。服务器先按名字、再按位置把请求里的形参对应到当前声明上，所以 Edit 是幂等的：

```jsonc
{
  "textDocument": { "uri": "file:///w/src/app/Shape.java" },
  "position": { "line": 4, "character": 18 },
  "isConstructor": false,
  "modifier": "public",
  "returnType": "void",
  "methodName": "scale",
  "parameters": [
    { "name": "label", "type": "String" },
    { "name": "round", "type": "boolean", "defaultValue": "false" }
  ],
  "exceptions": ["java.io.IOException"]
}
```

结果里的 `edit` 是普通的 LSP `WorkspaceEdit`；`problems` 的格式和 Extract Interface 相同。
新增形参在调用处优先用 `defaultValue`，没有时用作用域里同名且类型相容的变量，最后用类型的
默认值（`null`、`0`、`false` …）。重构会一起改覆写链上的声明、调用处（包括 `super(...)` /
`this(...)`、`new`、枚举常量的实参）、子类构造器里隐式的 `super()`、实现函数式接口方法的
lambda、文档注释里的 `@param` 和 `{@link}` / `{@linkplain}` 引用。方法不再是泛型时，调用处的显式
类型实参一并去掉。

以下情况只返回 error，不返回编辑：删除的实参有副作用、调换顺序会改变副作用的先后、方法引用
和新的形参列表对不上、方法仍是泛型但类型形参个数变了、子类没有声明构造器因而无法给隐式的
`super()` 补实参。增加受检异常时声明会更新，但调用处需要手动加 `throws` 或 `try`。

### `java-analyzer/pullUpInfo` / `pullUp` 和 `pushDownInfo` / `pushDown`

给有对话框的客户端做 Pull Members Up / Push Members Down。两个方向的 Info/Edit 形状相同，
都在 `capabilities.experimental` 里声明；服务器不保存状态。

`Info` 的参数是类和成员所在的光标，结果：

```jsonc
{
  "className": "Dog",
  "targets": [
    { "id": "app.Animal", "name": "Animal", "qualifiedName": "app.Animal", "interface": false },
    { "id": "app.Speaker", "name": "Speaker", "qualifiedName": "app.Speaker", "interface": true }
  ],
  "members": [
    { "id": "field:tail", "label": "tail : int", "kind": "field", "selected": false, "abstractable": false },
    { "id": "method:bark()", "label": "bark() : String", "kind": "method", "selected": true, "abstractable": true }
  ]
}
```

`selected` 是光标所在的成员；`abstractable` 表示上移时能否在目标里声明为抽象，或下移时能否
在基类里保留抽象声明。目标只列工作区源码里的类/接口；push down 列直接子类。

`Edit` 的参数：

```jsonc
{
  "textDocument": { "uri": "file:///w/src/app/Dog.java" },
  "position": { "line": 1, "character": 13 },
  "target": "app.Animal",                 // pullUp；pushDown 省略
  "members": [{ "id": "method:bark()", "makeAbstract": false }]
}
```

结果里的 `edit` 是普通的 LSP `WorkspaceEdit`，`problems` 的格式和 Extract Interface 相同。
上移一个会移动方法体的方法时，它用到的本类字段/方法会递归地一起上移；用到中间类的成员时
返回 error。上移到接口、或者 `makeAbstract` 为 true 时，目标里生成抽象声明，原方法的实现留在
子类。下移把成员复制到每个直接子类并从基类删除；`makeAbstract` 为 true 时基类保留抽象声明
并把类改成 abstract。下移后编译不过的用法（通过基类类型的变量访问、基类里剩下的成员使用它）
各返回一条带 `location` 的 warning，`edit` 照常返回。

### `java-analyzer/moveInfo` / `move`

给有对话框的客户端做 Move（F6）。两个请求都在 `capabilities.experimental` 里声明；服务器
不保存状态，`move` 用当前文档内容重新计算，不依赖 Info 是否被调用过。

`Info` 的参数是元素所在的光标（声明或引用处都可以），结果：

```jsonc
{
  "kind": "instanceMethod",            // type | staticMember | instanceMethod
  "label": "app.Dog.bark()",
  "destinations": [
    { "kind": "field", "id": "field:target", "name": "target", "qualifiedName": "app.Target",
      "targetType": "app.Target", "isField": true },
    { "kind": "parameter", "id": "parameter:target", "name": "target", "qualifiedName": "app.Target",
      "targetType": "app.Target", "isField": false },
    { "kind": "class", "id": "app.Target", "name": "Target", "qualifiedName": "app.Target" },
    { "kind": "package", "id": "app.text", "name": "app.text", "current": false },
    { "kind": "newFile", "id": "newFile", "name": "Inner" }
  ]
}
```

目标按元素种类给出：顶层类型给包（整个文件）、类（作为嵌套类型）和新文件；嵌套类型给类和
新文件；静态成员给类；实例方法给所在类的字段和它自己的形参（类型为某个类的那些）。

`Edit` 的参数是上面的光标加上选中的目标：

```jsonc
{
  "textDocument": { "uri": "file:///w/src/app/Dog.java" },
  "position": { "line": 4, "character": 16 },
  "destination": { "kind": "parameter", "id": "parameter:target" }
}
```

结果里的 `edit` 是普通的 LSP `WorkspaceEdit`，`problems` 的格式和 Extract Interface 相同。
移到包是包声明/import 改写加一个 `RenameFile` 操作（客户端需要在
`capabilities.workspace.workspaceEdit.resourceOperations` 里声明 `rename`）；移到新文件用
`CreateFile` 加随后的 `TextDocumentEdit`（需要 `create`）；不支持资源操作时只返回 error。

引用在同一编辑里改写：静态成员的限定符和静态 import、类型的限定符。实例方法移到形参时，
那个形参从新签名里去掉，方法体用到原类实例时在它原来的位置加回一个原类类型的形参；移到
字段时新形参加在最前面。字段/形参不可达、匿名类捕获外层实例、同步/native/抽象方法、递归
调用会被拒绝；其余无法安全改写的用法留原样并返回 warning。

## 调试（Debug Adapter Protocol）

`java-analyzer dap` 在标准输入输出上运行一个调试适配器（DAP，分帧方式和 LSP 一样）。
它直接用 JDWP 协议经 socket 连接目标 JVM，不需要额外的 Java 程序或 jar。

**调试器不负责构建**：启动前先编译好工程（`mvn compile` / `mvn test-compile`、`gradle classes`、
IDE 或脚本里的 `javac -g`）。要看到局部变量，编译时需要带调试信息（Maven 和 Gradle 默认带；
手动用 `javac` 时加 `-g`）。

支持的功能：行断点（类还没加载时先挂起，加载后生效；行上没有代码时挪到下一行代码）、条件断点、
命中次数条件（`5`、`>= 5`、`% 5` 等）、日志断点（`{表达式}` 会被替换成求值结果）、
异常断点（`caught` / `uncaught` 两个全局过滤器，以及标准 DAP `exceptionOptions` 按异常类过滤）、继续 / 单步跳过 / 单步进入 / 单步跳出 / 暂停
（单步默认跳过 JDK 自己的代码，可以用 `stepFilters` 和 `skipSynthetics` 追加过滤）、线程列表、调用栈（工程源码根下的文件直接打开，依赖库的 `-sources.jar`
和 JDK 的 `src.zip` 里的源码按 `sourceReference` 提供）、局部变量和 `this`、静态字段、对象字段、数组、
字符串和包装类型直接显示值、修改变量（新值可以是表达式），以及表达式求值。

监视、调试控制台、条件断点和日志断点用同一套求值，支持的 Java 表达式：

- 局部变量、`this` 和外层实例的字段（`Outer.this`）、静态字段、字段访问链、数组下标和 `length`、
  `Foo.class`；类型名按源文件的 import、同一个包、`java.lang` 找，没加载的类会让目标 JVM 加载；
- 方法调用：实例方法（按运行时类型分派）、静态方法、`super.m()`、静态 import 的方法；按实参的运行时
  类型选重载，支持装箱拆箱和变长参数；
- `new` 对象和数组（`new int[3]`、`new String[] {"a"}`）；
- 算术、位运算、移位、比较、`&& || !`（短路）、三元、`instanceof`、强制转换；字符串连接时对象调用
  `toString()`，`null` 连成 `"null"`。字符串之间的 `==` 比较内容。

方法在当前停下的线程上执行（只恢复这一个线程），被调用的方法碰到断点不会停。方法抛出异常时求值报错，
带上异常类型和消息；5 秒内没返回的调用会被中止（在被调用的方法里抛出异常），会话照常可用。
只能在因断点、单步或异常停下的线程上调用方法，手动暂停的线程只能读变量和字段。鼠标悬停求值不调用
方法、不新建对象。不支持赋值、自增自减、lambda、方法引用和匿名类。

求值输入框、监视和调试控制台里有补全（`completions` 请求，输入 `.` 时触发）：局部变量和参数、`this`
和外层实例的成员、静态成员、能直接引用的类型和关键字；`值.` 后是值的运行时类型的字段和方法，`类型.`
后是静态成员和成员类，`包.` 后是子包和类型（只列目标 JVM 已经加载的类）。补全和悬停一样不调用方法，
`a.b().` 这样的接收者按方法的返回类型补全。

另外支持把重新编译过的类热替换进运行中的 JVM（见[热替换](#热替换redefineclasses)）。

### launch 参数

| 参数 | 说明 |
| --- | --- |
| `mainClass` | 主类的全限定名（必填）；写成 `模块/主类` 时按模块启动（`-m`） |
| `projectRoot` | 工程根目录，用来导入工程模型、找源码；默认取 `cwd`，再默认取适配器的当前目录 |
| `cwd` | JVM 的工作目录，默认是 `projectRoot` |
| `classPaths` | 类路径（字符串数组）。不给时从工程模型算：主类所在模块的编译输出目录（Maven 的 `target/classes`，主类在测试代码里时加上 `target/test-classes`；Gradle 的 `build/classes/java/main` 等）、它依赖的模块的输出目录和依赖库的 jar。类路径很长（超过 16 KiB，依赖多的 Spring Cloud 模块常见）时不放在命令行上，免得超过 Windows 32767 个字符的命令行长度上限：JDK 9 及以后的版本写进临时的参数文件、以 `@文件` 传给 `java`；JDK 8 及更早的版本写进一个只在清单 `Class-Path` 里列出类路径的临时 jar，这时程序里的 `java.class.path` 只有这个 jar |
| `modulePaths` | 模块路径（字符串数组），作为 `--module-path` 传给 JVM |
| `vmArgs` | JVM 参数，字符串（按空白拆分，支持引号）或字符串数组。工程设置了源文件编码（Maven 的 `project.build.sourceEncoding` 或编译器插件的 `<encoding>`，Gradle 的 `compileJava.options.encoding`）而这里没有 `-Dfile.encoding=` 时，自动加上 `-Dfile.encoding=<工程编码>`（取主类所在模块的），免得 JVM 用平台默认编码（例如中文 Windows 上 JDK 17 及以前的 GBK）。另外总是加上 `-Dstdout.encoding=UTF-8`、`-Dstderr.encoding=UTF-8` 和对应的 `sun.stdout.encoding` / `sun.stderr.encoding`（这里自己写了的除外）：调试器按 UTF-8 读程序的输出，否则中文 Windows 上或者 `file.encoding` 是 GBK 时调试控制台里的中文是乱码 |
| `args` | 程序参数，字符串或字符串数组 |
| `env` | 环境变量（对象）；值为 `null` 时删掉这个变量 |
| `javaExec` | `java` 可执行文件；默认用工程配置的 JDK、`JAVA_HOME`，或在系统里找到的 JDK |
| `sourcePaths` | 额外的源码目录（字符串数组），显示调用栈时在这些目录里找源文件 |
| `stepFilters` | 单步时额外跳过的类名模式（字符串数组，在默认的 `java.*`、`javax.*`、`jdk.*`、`sun.*`、`com.sun.*` 之外生效）。采用 JDWP `ClassExclude` 语义：非空，最多一个 `*` 且只能在开头或结尾（如 `org.example.proxy.*`、`*Proxy`、单独的 `*`）；空字符串或其它含 `*` 的写法（如 `a*b`、`*a*`）会让 `launch` 直接报错 |
| `skipSynthetics` | 布尔值，默认 `false`；为 `true` 时，单步停在编译器生成的合成方法（`ACC_SYNTHETIC`，如泛型桥接方法）里会自动继续单步（单步本身从合成方法里发起时除外） |
| `jdkHome` | JDK 的安装目录：导入工程、启动 JVM（没有 `javaExec` 时）都用它，相当于[配置](configuration.md)里的 `jdkHome` |
| `mavenSettings` | Maven 设置文件，代替 `~/.m2/settings.xml`，相当于配置里的 `maven.settings` |
| `mavenLocalRepository` | Maven 本地仓库的目录，相当于配置里的 `maven.localRepository` |

调试适配器是单独的进程，看不到语言服务器收到的编辑器配置，只读工作区的 `java-analyzer.toml`。
`jdkHome`、`mavenSettings`、`mavenLocalRepository` 就是用来把这些设置传给它的；和语言服务器一样，
`java-analyzer.toml` 里的 `[jdk]` / `[maven]` 优先于它们。VS Code 扩展在调试配置没写这几项时，
自动从 `java-analyzer.jdkHome`、`java-analyzer.maven.settings`、`java-analyzer.maven.localRepository`
设置里填上。

JVM 的标准输出和标准错误以 `output` 事件转发给编辑器；断开调试（`disconnect`）或 `terminate`
时结束这个 JVM。

### 热替换（`redefineClasses`）

调试过程中改了代码并重新编译后，可以把变化了的类换进正在运行的 JVM，不用重启调试会话。
这是一个自定义请求 `redefineClasses`，`initialize` 的响应里用 `supportsRedefineClasses: true` 声明。

- 不带参数时，检查会话的编译输出目录（launch 时是类路径和模块路径里的目录，attach 时是工程模型里各模块的
  输出目录）里会话开始或上次热替换之后变化了的 class 文件；`outputDirs`（字符串数组）指定别的目录，
  `classFiles`（字符串数组）直接指定要替换的 class 文件。调试器不负责编译，先用构建工具或 IDE 编译。
- 只替换 JVM 已经加载了的类（嵌套类、匿名类各是一个 class 文件，分别处理）；还没加载的类以后加载时
  直接用新版本，只计入结果里的 `notLoaded`。
- 结果 `classes` 里每个类一项：`{ name, file, status: "redefined" | "failed", message? }`。JVM 一般只允许
  修改方法体：增删方法或字段、改父类和接口、改修饰符时替换失败，`message` 说明原因
  （例如“增加了方法；热替换只能修改方法体，需要重启调试会话”），同时以 `output` 事件输出，会话照常继续。
  一批里有替换不了的类时，其余的类照样换上。
- 替换后，已设的断点在新版本的类上重新生效（会发 `breakpoint` 事件更新状态）。正在执行的方法调用
  仍然跑完旧代码，之后的调用走新代码。

VS Code 扩展里是命令 **java-analyzer: Hot Swap Changed Classes**（调试工具栏上也有按钮）；
nvim-dap 里可以用 `require("dap").session():request("redefineClasses", {}, function(err, result) ... end)`。

### 异常断点（`exceptionOptions`）

除了 `caught` / `uncaught` 两个全局过滤器，适配器在 `initialize` 响应里声明 `supportsExceptionOptions: true`，
支持标准 DAP `setExceptionBreakpoints` 请求的 `exceptionOptions` 参数，在 JVM 侧按异常类过滤（不用拦下全部异常再在客户端过滤）：

```jsonc
{
  "filters": [],
  "exceptionOptions": [
    {
      "path": [{ "names": ["com.example.AppException", "java.lang.IllegalStateException"] }],
      "breakMode": "always"
    }
  ]
}
```

| 字段 | 说明 |
| --- | --- |
| `path` | 异常类的选择路径，全限定类名写在 `path[].names` 里（内部类用 `$`，如 `com.example.Outer$AppException`）；省略或为空数组时匹配所有异常。子类由 JDWP `ExceptionOnly` 自动覆盖，不需要单独列出。不支持 `negate: true` |
| `breakMode` | `always`（已捕获和未捕获都停）、`unhandled` / `userUnhandled`（仅未捕获时停）、`never`（不停） |

- 类已经加载时立即装上 JDWP 异常请求（`verified: true`）；还没加载时先注册 `ClassPrepare` 挂起
  （响应里 `verified: false`、`reason: "pending"`），等类准备就绪后再装上并发 `breakpoint` 事件更新状态。
- 和标准 DAP 一致，每次 `setExceptionBreakpoints` 会替换此前全部的异常过滤器与 `exceptionOptions`，
  并清除旧的 JDWP 异常和 `ClassPrepare` 请求。

### attach 参数

先以调试模式启动目标 JVM，例如
`java -agentlib:jdwp=transport=dt_socket,server=y,suspend=y,address=*:5005 -cp ... Main`。

| 参数 | 说明 |
| --- | --- |
| `hostName` | 目标 JVM 所在的主机，默认 `localhost` |
| `port` | JDWP 端口（必填；数字或字符串） |
| `projectRoot` | 工程根目录，用来找源码；默认取适配器的当前目录 |
| `sourcePaths` | 额外的源码目录 |
| `stepFilters` | 同 launch，单步时额外跳过的类名模式；模式不合法时 `attach` 直接报错 |
| `skipSynthetics` | 同 launch，单步时是否自动跳过合成方法，默认 `false` |
| `timeout` | 连接超时（毫秒），默认 10000 |
| `jdkHome`、`mavenSettings`、`mavenLocalRepository` | 同 launch，用来找 JDK 和依赖的源码 |

断开时默认让目标 JVM 继续运行（`disconnect` 带 `terminateDebuggee: true` 时结束它）。

### Neovim（nvim-dap）

```lua
local dap = require("dap")

dap.adapters.java = {
  type = "executable",
  command = "java-analyzer",
  args = { "dap" },
}

dap.configurations.java = {
  {
    type = "java",
    request = "launch",
    name = "Launch main class",
    mainClass = function()
      return vim.fn.input("Main class: ", "com.example.Main")
    end,
    projectRoot = "${workspaceFolder}",
    -- classPaths = { "${workspaceFolder}/target/classes" },
    -- vmArgs = "-Xmx512m",
    -- args = { "--verbose" },
  },
  {
    type = "java",
    request = "attach",
    name = "Attach to port 5005",
    hostName = "127.0.0.1",
    port = 5005,
    projectRoot = "${workspaceFolder}",
  },
}
```

### Helix

```toml
# ~/.config/helix/languages.toml
[[language]]
name = "java"
language-servers = ["java-analyzer"]

[language.debugger]
name = "java-analyzer"
transport = "stdio"
command = "java-analyzer"
args = ["dap"]

[[language.debugger.templates]]
name = "launch"
request = "launch"
completion = [{ name = "main class", completion = "_" }]
args = { mainClass = "{0}", projectRoot = "." }

[[language.debugger.templates]]
name = "attach"
request = "attach"
completion = [{ name = "port", completion = "_", default = "5005" }]
args = { hostName = "127.0.0.1", port = "{0}", projectRoot = "." }
```

在 Helix 里用 `:debug-start launch`（或空格 `g` 打开调试菜单）开始调试。

### Zed

Zed 的调试适配器同样由扩展注册：在扩展的 `get_dap_binary` 里返回命令 `java-analyzer`、参数 `["dap"]`，
然后在工程的 `.zed/debug.json` 里写调试配置：

```json
[
  {
    "label": "Launch Main",
    "adapter": "java-analyzer",
    "request": "launch",
    "mainClass": "com.example.Main",
    "projectRoot": "$ZED_WORKTREE_ROOT"
  }
]
```

## 排查问题

- 日志写到标准错误，用环境变量 `JA_LOG` 控制，例如 `JA_LOG=info` 或 `JA_LOG=java_analyzer=debug`。
  调试适配器也一样（`JA_LOG=dap=debug`），启动 JVM 的完整命令行在 `info` 级别输出。
- `java-analyzer analysis-stats <工程目录>` 不经过编辑器直接导入并分析工程，
  会打印识别到的构建系统、JDK、依赖个数和导入过程中的问题。
- 标准库类型全部无法解析时，多半是没有找到 JDK：设置 `JAVA_HOME`，或配置 `jdkHome`。
