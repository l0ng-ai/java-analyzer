# Configuration

## Server options

Pass options in LSP `initializationOptions` or in the `settings` field of
`workspace/didChangeConfiguration`. Send the object directly or wrap it under
`"java-analyzer"`. Dotted names in this table denote nested objects, for example
`{ "completion": { "autoImport": false } }`.

| Key | Default | Description |
|---|---|---|
| `jdkHome` | Auto-detected | JDK installation directory. See [JDK selection](#jdk-selection). |
| `encoding` | Unset | Encoding for reading sources of modules whose build declares none (for example `"GBK"`; Java aliases such as `MS936` and `Cp1252` are accepted, spelled as in the build file). Modules with a declared encoding still use it. Explicit UTF-16 (including LE/BE) takes precedence over UTF-8 detection; for other encodings, valid UTF-8 files are still read as UTF-8. For legacy projects stored in an encoding such as GBK; the equivalent of IntelliJ's project encoding. |
| `excludedFolders` | `[]` | Folders in which the importer does not look for projects, such as copies or Git worktrees of the project kept inside the workspace. Absolute, or relative to each workspace folder; no patterns. What an imported build itself refers to is still used: listed modules, included builds, parent POMs, jars and generated sources. Where the sources are the module's folder itself, as in a workspace without a build file, these folders are not part of them. A folder that contains the opened workspace folder has no effect on it. Other files in these folders are kept apart from the project: when opened, they see only themselves, the JDK and the project's libraries, get syntax errors only, and cannot be refactored. |
| `maven.useCli` | `true` | Allow Maven to fetch missing artifacts and POMs during import. The importer prefers the wrapper, uses `mvn` on `PATH` if the wrapper itself cannot run, tries exact coordinates first, and falls back to exporting the reactor's class paths if needed. Modules in the reactor do not require a separate `mvn install`. Failed fetches are remembered for the life of the server. The language server doesn't wait for Maven: it imports the project with what is in the local repository, runs Maven in the background, and imports again if that changed anything. Until then, unresolved names are not reported in the affected modules. Commands such as `classpath` wait. |
| `maven.home` | Unset | Maven installation directory. Its `bin/mvn` is run, also in projects with a Maven wrapper, and its `conf/settings.xml` is read as the installation's settings file. Unset, or without a `bin/mvn` in it, the wrapper or `mvn` on `PATH` is used. |
| `maven.localRepository` | Auto-detected | Local Maven repository directory. The lookup order is described below. |
| `maven.settings` | Unset | Override the user settings file at `~/.m2/settings.xml`. The importer reads the local repository, mirrors and `<activeProfiles>` from this file and passes it to Maven with `-s`. For a settings file under a Maven installation's `conf/`, `${maven.home}` resolves to that installation. |
| `maven.profiles` | `[]` | Profiles to activate (`"id"`) or deactivate (`"!id"`), like `mvn -P`. Applied after the ones in `.mvn/maven.config`. |
| `gradle.enabled` | `true` | Allow Gradle to run during import. With this disabled, the importer uses a cached model if one is available and falls back to source-directory conventions otherwise. |
| `completion.autoImport` | `true` | Add an import when completing an unimported type. With this disabled, completion inserts the fully qualified type name. |
| `completion.unimportedTypes` | `true` | Include unimported types in completion. |
| `completion.unimportedStaticMembers` | `true` | Include static fields and methods of classes the file does not import, for a prefix of at least three characters. Candidates come from workspace sources (generated source roots included), library classes imported somewhere in the workspace, and a short list of well-known holders such as `Collectors`, `Objects` and `Assertions`. Accepting one adds an `import static`; with `completion.autoImport` disabled it inserts the qualified form (`Collectors.toList()`). The "Import static member" quick fix is not affected by this setting. |
| `completion.postfix` | `true` | Offer postfix templates such as `.var`, `.if`, `.for` and `.nn`. |
| `completion.chainLimit` | `10` | Maximum number of chained suggestions such as `customer().name()` when the expected type is known. Two members deep, ranked below the direct members. Also offered where an expression starts (`String s = |`, `foo(|)`), starting from a local, parameter or field in scope; the prefix then matches the variable name. With an empty prefix at most 5 are shown. `0` disables them. |
| `completion.limit` | `400` | Maximum number of items per completion response, with a minimum of one. |
| `codeLens.references` | `true` | Show reference counts above declarations. |
| `codeLens.implementations` | `true` | Show implementation counts above types and methods. |
| `codeLens.command` | Auto-detected | Command to run when a lens is clicked, with arguments `[uri, position, locations]`. VS Code and VSCodium default to `editor.action.showReferences`. Other clients receive the count without a command by default. An empty string disables the command. |
| `newFileTemplate` | `true` | Fill a newly opened empty Java file with its package declaration and a class matching the file name. For `package-info.java`, insert just the package declaration. Requires client support for `workspace/applyEdit`. |
| `downloadSources` | `true` | Try downloading missing sources on first navigation to a library class. An open stub is replaced in place when the sources arrive, and hover documentation and parameter names update. |
| `decompiler` | `true` | Include decompiled method bodies in library stubs. When decompilation fails for a method, its body is left empty with a comment. With this disabled, stubs contain signatures only. |
| `diagnostics.semantic` | `true` | Report semantic diagnostics such as unresolved symbols and type mismatches. With this disabled, analysis reports syntax errors only. |
| `diagnostics.unusedImports` | `true` | Report unused imports. |
| `diagnostics.unusedSymbols` | `true` | Report unused locals and private members. |
| `diagnostics.workspace` | Automatic | Enable whole-project errors and warnings via `workspace/diagnostic`. By default this is enabled for workspaces with at most 3,000 source files. |
| `diagnostics.inspections` | `true` | Enable flow analysis and inspections such as unreachable code, unhandled checked exceptions, string equality with `==` and self-assignment. |
| `format` | Unset | Object containing [code style](#code-style-with-editorconfig) keys and string, number or boolean values, for example `{ "indent_size": 2, "ij_java_brace_style": "next_line" }`. Import layout comes from `.editorconfig`. |

Changes to `jdkHome`, `encoding`, `excludedFolders`, `maven.*` or `gradle.*` trigger a project reimport.

Maven local repository lookup starts with the explicit `maven.localRepository` option, then checks
`-Dmaven.repo.local` in `MAVEN_OPTS`, `<localRepository>` in the user settings file, and
`<localRepository>` in the Maven installation's `conf/settings.xml`. The installation is located
using `maven.home`, `MAVEN_HOME`, `M2_HOME` or `mvn` on `PATH`. The fallback is `~/.m2/repository`. Repository
paths can use `${user.home}` and `${env.NAME}`. The importer passes the selected repository to Maven
with `-Dmaven.repo.local` so downloaded artifacts go to the same place.

Profiles listed in `<activeProfiles>` of the user and installation settings files are activated in
the project's POMs and their parents, as with `-P` in `.mvn/maven.config`; `-P !id` there or `!id`
in `maven.profiles` turns one off. Each project root uses the `maven.settings` of its own
`java-analyzer.toml` for this, then the client option, not the file shared by the workspace. The
installation is `maven.home`, else that of the first `mvn` on `PATH`, or `MAVEN_HOME` without one. No profile is
activated this way when that installation isn't known (a Maven wrapper, a version manager's shim, no
Maven found), when it is Maven 4, which has more ways to choose its settings files, when Maven may
read other files or turn profiles off (`-s`, `-gs` or `-P=` in `.mvn/maven.config`; `-s`, `-gs` or
`-P` in `MAVEN_ARGS`; `-Duser.home` or `-Dmaven.conf` in the JVM options; any of these in a
`mavenrc` file; `M2_HOME` naming another installation), or when one of the files can't be read
exactly: it isn't valid XML in its declared encoding or an ID contains `${...}` or non-ASCII
characters. Edits to a settings file apply at the next import. With `JA_LOG=info` the log lists the
requested profile IDs and where each one comes from, or why none was used.

Properties of profiles defined in those settings files are read under the same conditions. A
profile applies when it is listed in `<activeProfiles>`, selected with `-P` or `maven.profiles`,
`activeByDefault`, or activated by its JDK, OS, property or file condition, and isn't turned off
with `!id`. Its properties override those of the project's POMs, can activate POM profiles, and are
overridden by `-D` in `.mvn/maven.config`; imported BOMs and library POMs don't see them. A `<file>`
condition is checked once, relative to the project root, and a property condition sees `-D` options
and `env.NAME` but not Java system properties. Repositories of these profiles are used
only by Maven itself.

Source downloads use `mvn dependency:get` with Maven's mirror and authentication settings. If
Maven is unavailable, the server tries `curl` against the configured mirror for `central` or
Maven Central. Jars in the Gradle cache are also downloaded by artifact coordinates.

## Project configuration with `java-analyzer.toml`

Put this file at the workspace root to configure modules manually or override the JDK or Maven
settings for a project.

```toml
[jdk]
home = "/Library/Java/JavaVirtualMachines/temurin-21.jdk/Contents/Home"

[maven]
home = "/opt/apache-maven-3.8.4"
settings = "/opt/apache-maven-3.8.4/conf/settings.xml"
local_repository = "/opt/apache-maven-3.8.4/repository"
profiles = ["dev", "!ci"]

[[module]]
name = "app"
root = "."                      # Relative to the workspace root, which is the default
sources = ["src"]
test_sources = ["test"]
classpath = ["lib/*.jar", "/opt/libs/guava.jar"]
language_level = 21
preview = false
output = "out/classes"          # Used to assemble the runtime class path
test_output = "out/test-classes"

[rules]                         # See "Rule severities" below
raw-type = "off"
```

Any `[[module]]` entry selects manual import. A file with just `[jdk]`, `[maven]` or `[rules]` still
allows build-tool import. With no explicit output paths, runtime lookup uses existing directories such
as `target/classes`, `build/classes/java/main` or `bin`.

The values in `[maven]` override `maven.home`, `maven.settings`, `maven.localRepository` and `maven.profiles` individually. Relative
paths are resolved against the workspace root. With multiple workspace folders the first one
with a `[maven]` section supplies the project-level Maven settings.

### Rule severities

`[rules]` sets the severity of warnings and hints for a project, in the editor and in
[`java-analyzer check`](#check-from-the-command-line):

```toml
[rules]
raw-type = "off"
field-may-be-final = "off"
nullable-dereference = "error"
```

The keys are the codes that `check` prints in brackets, such as `raw-type` in `warning[raw-type]`, and the
values are `error`, `warning` and `off`. [Rules](rules.md) explains each code. Rules that are not listed keep
their severity.

- `@SuppressWarnings` and `//noinspection` are applied first, so they also excuse a place from a rule that is
  an `error`.
- Hints, such as `unused-import`, can be raised. `check` then prints them.
- Syntax and compile errors cannot be turned off or lowered.
- An unknown code, a code that is always an error, an unknown value and a `rules` that is no table are
  reported, and the rest of the file still applies. The editor shows a warning, `check` exits with 2.
- The file is read in the root directory of each imported project and applies to all modules of that project.
  Files in the directories of its modules, or in a directory that only contains separate projects, are not
  read. Without a build file, a file with just `[rules]` is read when the directory itself is checked or
  opened, not for paths in it.
- A module directory that is opened by itself in the editor is a project of its own, and its file is read.
- When several projects that are checked or opened together import the same directory, each diagnostic in it
  has the highest severity that one of them gives it, whatever their order.
- A file with just `[rules]` does not change which projects are found. With any other content, a file in the
  root of a Maven project ends the search for separate projects below it that its POM does not list.
- The editor's `diagnostics` object can still turn groups of diagnostics off in the editor.
- `unknown-config-property` and `deprecated-config-property` are about Spring configuration files. These are
  only checked in the editor, `check` reports on Java files.
- `off` removes the diagnostics, not the quick fixes for the same code.

### JDK selection

An explicitly configured JDK takes precedence. The server checks `[jdk].home` in
`java-analyzer.toml` before the server's `jdkHome` option and uses a valid configured path
regardless of its version.

1. Determine the requested JDK version from Maven's `maven-toolchains-plugin`
   `<toolchains><jdk><version>` (the lower bound of a range such as `[1.8,9)`), if set.
   Otherwise use the highest language level among all modules, including test sources.
   The modules of a workspace folder share one JDK; for several folders see
   [Multi-root workspaces](#multi-root-workspaces).
2. The default JDK is a valid `JAVA_HOME`, or the JDK of the first `java` on `PATH` when
   there is no valid `JAVA_HOME`. Use it immediately if it has the exact requested
   version. Otherwise look at the default JDK, the JDK on `PATH`, and the locations below
   for the lowest version at or above the requested one. Among installations of that version, prefer a
   full JDK over a JRE.
3. If no version was requested or all detected versions are too old, use the default JDK
   if available, or the highest detected version otherwise.

| Platform | Locations |
|---|---|
| macOS | `/usr/libexec/java_home`, `/Library/Java/JavaVirtualMachines` |
| Windows | Java, Eclipse Adoptium, Eclipse Foundation, AdoptOpenJDK, Microsoft, Zulu, Amazon Corretto, BellSoft and Semeru under Program Files |
| Linux | `/usr/lib/jvm` |
| User directories | SDKMAN (`~/.sdkman/candidates/java`), `~/.jdks`, Gradle toolchains (`~/.gradle/jdks`), mise and asdf |
| Same installation directory | the sibling directories of a valid `JAVA_HOME` and of the JDK that provides the first `java` on `PATH` (on macOS expanded through `Contents/Home`) |

The version comes from the JDK's `release` file or, for JDK 6 and the `jre` directory of JDK 8, the
`rt.jar` manifest. A JDK
older than a module's language level produces a warning in the server log and a `jdkWarning`
in `java-analyzer/projectClasspath`. Maven profile activation via `<activation><jdk>` uses
the initial JDK selected at import time, before the project language levels are known. `<jdk>` is
matched against the full `java.version` of that JDK, as Maven does. `<activation><os>` checks `<family>`,
`<name>` and `<arch>` against the system and architecture java-analyzer runs on; `<version>` is ignored.

### Language levels and preview features

Each module's language level controls which syntax is accepted. For example, records,
`var` and text blocks produce `feature-not-available` at language level 8.

- Maven uses the compiler plugin's `<release>` or `<source>`, or the
  `maven.compiler.release`, `maven.compiler.source` or `java.version` property.
- Gradle uses `java.sourceCompatibility`.
- Manual projects use `language_level` in `java-analyzer.toml`.

The JDK version is the fallback. Preview features, such as primitive types in patterns,
require both preview mode and a language level matching the JDK version. Enable preview in
Maven with the compiler plugin's `<enablePreview>true</enablePreview>`, a compiler argument
of `--enable-preview`, or `maven.compiler.enablePreview=true`. In Gradle, add
`--enable-preview` to the `JavaCompile` task's `options.compilerArgs`. In a manual module,
set `preview = true`.

## Project import

- **Maven** reads POMs directly, including parent POMs, properties, dependency management,
  BOMs, scopes, exclusions and reactor modules. Properties defined with `-D` in
  `.mvn/maven.config` override the project's POM properties and activate
  `<activation><property>` profiles, as on Maven's command line. Profiles listed with `-P`
  there or in `maven.profiles` are activated (or deactivated with `!id`) in the project's POMs and their parents.
  A parent POM or imported BOM that is neither in the project nor installed is taken from
  another open project.
  The static importer uses the local repository
  and calls Maven when needed if `maven.useCli` allows it. Every Maven invocation logs its
  reason, command line and elapsed time. When Maven fails, the import warning quotes the first
  error it reported, up to anything that could contain a credential, such as a repository URL.
  Run the logged command to see the whole output. `JA_LOG=project_model=info` also shows module
  counts, the local repository, static import time and missing artifact counts.
- **Gradle** runs `./gradlew` or `gradle` with an init script. The `javaAnalyzerModel` task
  exports source directories, compile class paths, project group and name for each subproject.
  It resolves dependencies without compiling. Both Groovy and Kotlin DSL builds work.
  Classes that no project compiles, such as a relocated library, are also found in the jars that
  the build puts in its build directories, once those jars are built.
  Unresolved dependencies are recorded for workspace linking, while resolved dependencies
  remain on the class path. When something is unresolved, the importer retries offline and
  merges artifacts still present in the Gradle cache, so an unreachable repository does not
  drop changing/SNAPSHOT dependencies (or the rest of a subproject's class path). A source set
  left with an empty class path and unresolved dependencies is reported as a warning.
  The cached model is reused when the build files are unchanged.
  - Gradle runs on the JDK set with `jdkHome` or `[jdk] home` when one is configured and
    can run the wrapper's Gradle version; otherwise on the JDK from `JAVA_HOME` or `java` on
    `PATH`. When an older wrapper cannot run on that JDK, the importer tries the newest
    installed JDK that can run it. Gradle handles `org.gradle.java.home` from project or user
    `gradle.properties` itself. An import error names the JDK that ran Gradle and, when the
    wrapper failed to download its distribution, the distribution URL.
  - Projects from `includeBuild(...)` are imported as modules. Dependencies with substituted
    coordinates point to those modules' sources, and changes to included build files trigger
    a reimport.
  - `buildSrc` gets a separate module with its build dependencies, such as the Gradle API.
    Its classes are available to the build, with module visibility kept separate from application code.
- **Eclipse PDE / Tycho** metadata supplements Maven import. The importer uses bundle names
  from `META-INF/MANIFEST.MF` to link modules in the reactor, checks the local p2 cache for
  external bundles, and reads source roots from `.classpath` and `build.properties`.
  See [Known limitations](limitations.md).
- **Nested and plain projects.** With no root build or manual configuration, scan up to
  four directory levels for Maven, Gradle and manual project roots. Skip hidden directories,
  `target`, `build`, `node_modules` and symlinks, and stop descending once a project root is
  found, except beside a Maven reactor (see the next item). If no roots are found, use
  source-directory conventions such as `src/main/java`, `src/test/java` and `src`.
- **Projects beside a Maven reactor.** At the workspace root and in each Maven project found by
  the scan above, import the reactor and look for standalone Maven projects and manual
  configurations beside it. The search excludes reactor module directories and `src`, and
  does not import Gradle builds there. Open a Gradle project as a separate
  workspace folder to import it alongside the reactor. A Gradle root uses its settings
  script to identify subprojects.

Changes to build files such as `pom.xml`, `*.gradle`, `*.gradle.kts`,
`gradle.properties`, `libs.versions.toml` and `java-analyzer.toml` trigger reimport.
Generated source directories under `target/generated-sources/` and
`build/generated/sources/` are included in analysis.

## Multi-root workspaces

Each workspace folder is imported independently, then the module graphs are merged. The same
applies to several independent projects found in one folder. The first folder with an explicit
JDK in `java-analyzer.toml` takes precedence, followed by `jdkHome`; either is used for all
folders.

Without an explicit JDK, each folder uses the JDK it would get when opened alone (see
[JDK selection](#jdk-selection)), so a Java 8 project next to a Java 21 project gets Java 8
diagnostics, completion, navigation and `projectClasspath` results. Folders that belong
together share one JDK, the one for the highest version any of them requests: a module of one
depends on a module of the other (including links by coordinates, below), or both import the
same module or source directory.

Find Usages, Go to Implementation and the type hierarchy of a JDK or library class cover all
folders, whichever JDK they use. Each additional JDK costs the memory and indexing time of its
classes. Debugging uses the JDK selected for the highest version in the whole workspace.

A dependency on a module in another workspace folder points to that module's sources.
The dependency can be unpublished or unresolved in the local repository, and the target
module's own dependencies carry over. Maven modules use `groupId:artifactId` coordinates.
Gradle projects use `group:name` and participate when `group` is set. Linking also works
between Maven and Gradle. Adding or removing folders via `workspace/didChangeWorkspaceFolders`
triggers reimport.

## HTTP calls across services

Spring Cloud OpenFeign clients and Spring 6 HTTP interfaces (`@HttpExchange`,
`@GetExchange`, and related annotations) are matched to Spring MVC and JAX-RS endpoints
in the workspace by HTTP method and path. Matching combines class prefixes, the Feign
`path` and path portion of `url`, and the method mapping. Path variables such as `{id}`
and `{id:\d+}` match as wildcards.

- Go to definition or implementation from the client method name or mapping path to a
  matching controller method.
- Find references on a controller method to see matching client methods.
- Hover on a client method to see matching endpoints, or on a controller method to see its route.

If the Feign `name` or `value` matches `spring.application.name` in a module's application
configuration, endpoint matching is scoped to that module and its dependencies. Feign names
can use `${key:default}` placeholders. Client paths can include the server's
`server.servlet.context-path` prefix. Matching uses the source annotations and works even
if Spring is absent from the class path.

## Spring MVC view names

In a `@Controller` or `@ControllerAdvice` class, go to definition on a view name opens the
template file, and hover shows its path. This covers string literals returned by
request-mapping and `@ExceptionHandler` methods and the first argument of
`new ModelAndView(...)`.

- Thymeleaf templates use `spring.thymeleaf.prefix` and `spring.thymeleaf.suffix`
  (default `classpath:/templates/` and `.html`). A fragment selector such as `:: items` is ignored.
- Other views, such as JSP, use `spring.mvc.view.prefix` and `spring.mvc.view.suffix` when set.
- `forward:` paths open static files. `redirect:` paths, and views with no matching file, have
  no target.

Templates are looked up in the controller's module and the modules it depends on, under
`src/main/resources` and the webapp directory (`src/main/webapp`, `WebContent` or `WebRoot`).

## Spring bean injection

The analyzer indexes the following workspace declarations as beans.

- Concrete classes with a stereotype such as `@Component`, `@Service`, `@Repository`,
  `@Controller`, `@RestController`, `@Configuration`, `@ControllerAdvice`,
  `@SpringBootApplication` or JSR-330 `@Named`. Workspace annotations meta-annotated with
  these stereotypes also qualify. Use the annotation's `value` for the bean name, or the
  class name with a lowercase initial by default.
- `@Bean` methods. The return type supplies the bean type and `name` or `value` supplies
  the bean name, with the method name as the default.
- Interfaces extending Spring Data `Repository`, and interfaces with `@FeignClient` or
  `@Mapper`.

Injection points include fields with `@Autowired`, `@Inject` or `@Resource`, parameters of
methods with `@Autowired` or `@Inject`, and parameters of `@Bean` methods. For a bean's
constructor, the sole constructor or one annotated with `@Autowired` is used. The analysis
also recognizes fields assigned from injected parameters and the fields behind a constructor
generated by Lombok's `@RequiredArgsConstructor` or `@AllArgsConstructor`. Parameters annotated
with `@Value` are skipped.

Matching starts with the type, including generic arguments, and narrows by `@Qualifier`
or `@Named`, `@Resource(name = ...)` (or the field name for unnamed `@Resource`),
`@Primary`, and the field or parameter name. Collections and arrays receive all matching
beans. `Optional<Foo>` and `ObjectProvider<Foo>` match by `Foo`. Matching is scoped to the
module and its dependencies, with test beans visible only to test sources.

Go to implementation on an injection point to see matching bean declarations. Hover on an
injection point to see its beans, or on a bean declaration to see its name. Find references
on a bean to see its injection points. For constructor injection the results list the
parameter once, even when it initializes a field.

Bean matching is limited to workspace source declarations. Library auto-configuration,
profiles, conditional bean activation, custom qualifiers, and XML or programmatic bean
registration are outside this analysis. The server therefore omits missing and ambiguous
bean diagnostics.

## Lombok

`lombok.config` controls `lombok.accessors.chain`, `lombok.accessors.fluent`,
`lombok.accessors.prefix`, `lombok.accessors.capitalization`,
`lombok.getter.noIsPrefix`, `lombok.log.fieldName`,
`lombok.builder.className`, `lombok.fieldNameConstants.innerTypeName`,
`lombok.fieldNameConstants.uppercase`, `lombok.fieldDefaults.defaultFinal` and
`lombok.fieldDefaults.defaultPrivate`. The last two apply only to classes that use
Lombok annotations themselves. Setting `lombok.getter.noIsPrefix = true` also keeps
primitive boolean field names intact in setter and wither names (for example,
`getIsReady`, `setIsReady`, and `withIsReady` for `boolean isReady`).
The default capitalization is `basic` (`getUShaped` for `uShaped`);
`beanspec` preserves the lower-case initial when followed by an upper-case letter
(`getuShaped`). This also applies to setter/wither names, prefixed builder
setters, and singular builder clear methods. Field/accessor renames follow
the configured names when they can be mapped to the field; for `beanspec`,
a field rename with unrecognized generated accessors is refused instead of
leaving a partial edit.
The server reads configuration from the repository and module roots down to the source
file's directory. Inner files override outer ones. `+=` and `-=` update inherited
values, `clear` removes one, and `config.stopBubbling = true` stops lookup above
that directory. Edits affect files in the corresponding subtree.
`import` lines at the top of a file are followed as Lombok does: the file's own keys win over
the ones it imports, and a later import wins over an earlier one. Edits made outside
the editor are noticed at once for `*.config` files in the workspace, and for other imported files
when a `lombok.config` changes or the project is reloaded. Imports of `.properties` and YAML files,
imports that point into a `.zip` or `.jar`, and those that use `~` or `<ENVIRONMENT_VARIABLE>` are
not followed.
`lombok.noArgsConstructor.extraPrivate = true` also adds the private zero-argument
constructor for `@Data` and `@Value` classes with an omitted superclass or one
written as `Object` / `java.lang.Object`, unless a zero-argument constructor
already exists. Explicit constructor annotations can change Lombok handler order,
so those cases are left conservative.

## Import layout with `.editorconfig`

Organize Imports and automatic import insertion use the effective `ij_java_imports_layout`
setting for each Java file.

```ini
[*.java]
ij_java_imports_layout = *,|,javax.**,java.**,|,$*
```

- `java.**` covers the package and its subpackages. `java.*` covers the package alone.
  `*` is the catch-all group.
- A leading `$` selects static imports, and `$*` covers all static imports.
- `|` inserts a blank line. Imports go to the group with the longest matching package
  name and sort by fully qualified name within it.

Without a layout, ordinary imports and static imports form two groups separated by a blank
line. `ij_java_class_count_to_use_import_on_demand = N` folds imports from a package into
a wildcard when at least `N` classes are used and expands wildcards below that threshold.
Set a high threshold such as 999 to favor explicit imports. An explicit import is retained
where a name could also resolve in the current package, `java.lang` or another wildcard
import. `ij_java_names_count_to_use_static_import_on_demand` applies the same threshold to
static members of a class, preserving imports where overlapping member names could affect
resolution. With no threshold configured, existing wildcard usage is preserved.

## Code style with `.editorconfig`

File, range and on-type formatting use the effective `.editorconfig` settings for Java.
The server reads settings from ancestor directories. Closer files and later matching sections
take precedence. `root = true` stops lookup above that file and `unset` clears an inherited
setting. For each unset style option the formatter checks the server's `format` object,
then uses the editor's `tabSize` and `insertSpaces` for indentation where applicable.

```ini
[*.java]
indent_style = space
indent_size = 4
ij_continuation_indent_size = 8
ij_java_keep_blank_lines_in_code = 1
ij_java_blank_lines_around_method = 1
ij_java_space_before_if_parentheses = true
ij_java_brace_style = end_of_line
```

| Indentation and file options | Default | Effect |
|---|---|---|
| `indent_style` | Editor setting | Use `space` or `tab`. With tabs, use spaces for any remainder shorter than a tab. |
| `indent_size` | Editor setting | Columns per indent. The value `tab` uses `tab_width`. |
| `tab_width` | Same as `indent_size` | Columns per tab. |
| `ij_continuation_indent_size` or `ij_java_continuation_indent_size` | Two indentation levels (8 with 4-space indent) | Columns of continuation indent. |
| `ij_java_indent_case_from_switch` | `true` | Indent `case` one level inside `switch`. |
| `ij_java_do_not_indent_top_level_class_members` | `false` | Disable indentation of top-level class members. |
| `ij_java_keep_first_column_comment` | `true` | Leave `//` and `/* */` comments that start in the first column there. |
| `trim_trailing_whitespace` | `true` | Trim trailing whitespace on code lines. Blank lines always lose their whitespace. |
| `insert_final_newline` | `false` | Add a final newline if missing. The editor can also request one. |
| `max_line_length` | Unset | Right margin for wrapping. Unset or `off` disables wrapping. |
| `ij_java_binary_operation_sign_on_next_line` | `false` | Put a binary operator at the beginning of the continuation line when wrapping at it. |

The `keep_*` keys cap consecutive blank lines. The `blank_lines_*` keys set minimum
spacing before members (including their comments and annotations) without splitting members
already on a single line. Adjacent members use the larger minimum. The first member after
enum constants is exempt. On-type formatting skips blank-line insertion.

| Blank-line option | Default |
|---|---|
| `ij_java_keep_blank_lines_in_code` | 2 |
| `ij_java_keep_blank_lines_in_declarations` | 2 |
| `ij_java_keep_blank_lines_before_right_brace` | 2 |
| `ij_java_blank_lines_after_class_header` | 0 |
| `ij_java_blank_lines_around_class` | 1 |
| `ij_java_blank_lines_around_field` and `ij_java_blank_lines_around_field_in_interface` | 0 |
| `ij_java_blank_lines_around_method` and `ij_java_blank_lines_around_method_in_interface` | 1 |
| `ij_java_blank_lines_around_initializer` | 1 |

Spacing options take boolean values. Braces in the names below denote a set of key names.

- Before parentheses, `ij_java_space_before_method_call_parentheses`,
  `ij_java_space_before_method_parentheses` and `ij_java_space_before_annotation_parameter_list`
  default to `false`. The keys
  `ij_java_space_before_{if,for,while,switch,try,catch,synchronized}_parentheses` default to `true`.
- Within parentheses and array brackets, `ij_java_space_within_parentheses`,
  `ij_java_space_within_method_call_parentheses`, `ij_java_space_within_empty_method_call_parentheses`,
  `ij_java_space_within_method_parentheses`, `ij_java_space_within_empty_method_parentheses`,
  `ij_java_space_within_{if,for,while,switch,try,catch,synchronized}_parentheses`,
  `ij_java_space_within_cast_parentheses`, `ij_java_space_within_annotation_parentheses` and
  `ij_java_space_within_brackets` default to `false`.
- Around operators,
  `ij_java_space_around_{assignment,logical,equality,relational,bitwise,additive,multiplicative,shift}_operators`,
  `ij_java_space_around_lambda_arrow` and `ij_java_space_around_annotation_eq` default to
  `true`. `ij_java_space_around_unary_operator` and `ij_java_space_around_method_ref_dbl_colon`
  default to `false`.
- Around ternary operators, `ij_java_space_{before_quest,after_quest,before_colon,after_colon}`
  defaults to `true`, as does `ij_java_space_before_colon_in_foreach`.
- `ij_java_space_before_comma` and `ij_java_space_before_semicolon` default to `false`.
  `ij_java_space_after_comma`, `ij_java_space_after_semicolon` (in `for (;;)`) and
  `ij_java_space_after_type_cast` default to `true`.
- Before braces and adjacent keywords,
  `ij_java_space_before_{class,method,if,else,for,while,do,switch,try,catch,finally,synchronized}_left_brace`
  and `ij_java_space_before_{else,catch,finally,while}_keyword` default to `true`.

Brace placement uses `ij_java_class_brace_style` for classes, interfaces, enums and records,
`ij_java_method_brace_style` for methods and constructors, and `ij_java_brace_style` for
statements and static initializers. Values are `end_of_line`, `next_line` (aligned with
the start of the declaration or statement) and `next_line_if_wrapped` (when its header
spans multiple lines). With no style set the existing position is preserved. Lambda,
anonymous-class and array-initializer braces stay in place, as do braces separated from
their header by a comment. On-type formatting preserves brace placement.

When `max_line_length` is set, file and range formatting can wrap the code portion of a
long line. It preserves manual line breaks and excludes trailing comments from the margin
check. The formatter prefers shallower positions such as argument, parameter and annotation
lists, chained calls, `extends`, `implements`, `permits` and `throws` clauses, ternaries,
and binary operators (`||` before `&&` before other operators). Assignment `=` is a
fallback. Wrapped lines use continuation indentation. Each line takes as many items as
fit, and deeper breakpoints are considered for lines still over the limit. String literals
stay intact. On-type formatting skips wrapping.

### Format from the command line

`java-analyzer format` formats the files it is given, for commit hooks and CI. It does not import
a project or need a JDK.

```sh
java-analyzer format src/main/java/com/example/Main.java           # rewrite the file
java-analyzer format --check src/main/java/com/example/Main.java   # write nothing, list files that need formatting
```

The style is java-analyzer's own, not google-java-format. Indentation and the options above come
from the `.editorconfig` files in each file's directory and its parent directories, up to the one
that contains `.git`. Without any, the defaults above apply with an indentation of 4 spaces.
Editor settings and the server's `format` object are not used. Files must be UTF-8.

| Exit code | Meaning |
|---|---|
| 0 | Success |
| 1 | `--check` found files that need formatting |
| 2 | Bad arguments, or a file could not be formatted: it has syntax errors, is not UTF-8, or could not be read or written. The reason goes to standard error, the other files are still processed |

A file with syntax errors is left untouched, and a file that is already formatted is not rewritten.
Others are replaced through a temporary file in the same directory. If the process is killed, a
`.java-analyzer-<pid>.tmp` file can be left there; the original is still complete.

A `.git/hooks/pre-commit` that refuses commits with unformatted files:

```sh
#!/bin/sh
# Check a copy of the staged files: the working tree can differ from what is committed
dir=$(mktemp -d) || exit 1
trap 'rm -rf "$dir"' EXIT
mkdir "$dir/.git" || exit 1  # the search for .editorconfig ends here
git ls-files -z -- '*.editorconfig' | git checkout-index -z --stdin --prefix="$dir/" || exit 1
git diff --cached --name-only --diff-filter=ACMR -z -- '*.java' >"$dir/.git/files" || exit 1
git checkout-index -z --stdin --prefix="$dir/" <"$dir/.git/files" || exit 1
cd "$dir" && xargs -0 -r java-analyzer format --check <.git/files
```

Rewriting the files from the hook and staging the result would also commit changes left
unstaged on purpose.

## Check from the command line

`java-analyzer check` imports the projects it is given, like opening them in an editor, and prints
their errors and warnings, for CI and commit hooks:

```sh
java-analyzer check .
```

```text
src/main/java/com/example/Main.java:12:9: error[unresolved-type] Cannot resolve type `Missing`
```

A path selects what is printed, not what is imported. For a module, a source directory or a file, the
project it belongs to is imported as a whole and named on standard error, and only the diagnostics in the
path are printed. The directory of a module stands for that module: its source roots elsewhere are included,
modules in directories below it are not. To check the files of a commit, as they are in the working tree:

```sh
git diff --cached --name-only --diff-filter=ACMR -z -- '*.java' | xargs -0 -r java-analyzer check
```

A change can break a file that is not in the list, so still check the whole project in CI. `xargs` exits
with 123 when `check` finds an error or could not check something.

Each line is `path:line:column: severity[code] message`, sorted by path and position. Paths below the
current directory are relative to it, columns count UTF-8 bytes from 1. Hints, such as unused imports,
are not printed. [Rules](rules.md) explains the codes. The diagnostics are those of the language server with
its default settings: `@SuppressWarnings`, `//noinspection` and [`[rules]`](#rule-severities) apply, the
editor's `diagnostics` object does not.

When standard output is a terminal, each diagnostic is followed by its source line with the range marked below,
or by the first line of a longer range. A pipe or a file gets only the lines described above.

```text
src/main/java/com/example/Main.java:12:9: error[unresolved-type] Cannot resolve type `Missing`
12 |         Missing missing;
   |         ^^^^^^^
```

| Exit code | Meaning |
|---|---|
| 0 | No errors; there may be warnings |
| 1 | At least one error |
| 2 | Something could not be checked. The reason goes to standard error: bad arguments, no usable JDK, no Java files, a project that could not be imported, a module with dependencies that could not be resolved, or an invalid `[rules]` (see [Rule severities](#rule-severities)). The diagnostics of modules with an incomplete class path are not printed, all others are |

- The project of a path is the outermost one that includes it, among the directories above it with
  `java-analyzer.toml` (unless it has just `[rules]`), `pom.xml` or a Gradle build file and the POMs beside a
  module that list it. The search goes up to the directory with `.git` or, outside a repository, the current
  directory, and it imports a project to see what that includes. When an outer project cannot be imported
  and an inner one is used instead, the reason goes to standard error.
- Files in no source root of the project, such as templates, are skipped with a note. Exit code 2 when
  nothing is left to check.
- With paths inside a project, unresolved dependencies matter only in the modules of these paths and those
  they use.
- If there is no build file above a directory, in it or below it, it is checked as plain sources without
  dependencies, and the names from libraries are reported as unresolved.
- Generate sources first, for example with `mvn generate-sources generate-test-sources`. `check` does not
  know that they are missing and reports the names in them as unresolved.
- Exit code 2 covers what the import notices. A few incomplete class paths go unnoticed, such as a missing
  jar in the build directory of a Gradle project; the names from it are then reported as unresolved.
- The import can run Maven or Gradle and download dependencies, so only check projects you trust.
- It does not replace the compiler: code without errors here can still fail to compile, see
  [limitations](limitations.md).

### pre-commit

With the [pre-commit](https://pre-commit.com) framework, a local hook runs the `java-analyzer` on `PATH` on the
files of a commit. In `.pre-commit-config.yaml`:

```yaml
repos:
  - repo: local
    hooks:
      - id: java-analyzer-check
        name: java-analyzer check
        entry: java-analyzer check
        language: system
        types: [java]
        require_serial: true  # one import at a time
```

- The staged content is checked: pre-commit puts unstaged changes to tracked files aside while the hook runs.
  Untracked files stay, so a commit that uses a class from a file you forgot to add still passes. Deleted
  files are not passed, and a commit without `.java` files skips the hook.
- pre-commit shows the output of a hook only when it fails. Add `verbose: true` to see the warnings as well.
- On Linux and macOS, pre-commit runs hooks in a terminal when it prints in color, so the source lines are shown
  as well. This includes CI jobs that pass `--color=always`, as the `pre-commit/action` GitHub Action does.
- The commit is also refused when `check` exits with 2, for example because a dependency is missing or the
  commit has only `.java` files that are in no source root. Leave templates out with `exclude`, such as
  `exclude: ^src/test/resources/`.
- As above, a change or a deletion can break a file that is not in the commit.

For [`format`](#format-from-the-command-line), add a hook with `entry: java-analyzer format --check`. It does not
need `require_serial`, but templates need the same `exclude`.

### GitHub Actions

This workflow checks a Maven project on pushes to `main` and on pull requests. The problem matcher in it turns
the errors and warnings into annotations on their lines:

```yaml
name: java-analyzer

on:
  push:
    branches: [main]
  pull_request:

permissions:
  contents: read

env:
  # To update, take the checksum from java-analyzer-linux-x86_64.gz.sha256 of the new release
  JA_VERSION: v0.3.41
  JA_SHA256: da7b4a78b27777cdf3ff32f0829e3588ab0c94d9838228784f11030999afe488

jobs:
  check:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@v7
      - uses: actions/setup-java@v6
        with:
          distribution: temurin
          java-version: 25
          cache: maven
      - uses: actions/cache@v6
        with:
          path: ~/.cache/java-analyzer
          key: java-analyzer-${{ env.JA_VERSION }}-${{ hashFiles('**/pom.xml') }}
      - name: Install java-analyzer
        working-directory: ${{ runner.temp }}
        run: |
          curl -fsSLo java-analyzer.gz "https://github.com/l0ng-ai/java-analyzer/releases/download/$JA_VERSION/java-analyzer-linux-x86_64.gz"
          echo "$JA_SHA256  java-analyzer.gz" | sha256sum --check
          gunzip java-analyzer.gz
          chmod +x java-analyzer
          cat > java-analyzer.json <<'EOF'
          {
            "problemMatcher": [
              {
                "owner": "java-analyzer",
                "pattern": [
                  {
                    "regexp": "^(.+):(\\d+):(\\d+): (error|warning)(\\[.+)$",
                    "file": 1,
                    "line": 2,
                    "column": 3,
                    "severity": 4,
                    "message": 5
                  }
                ]
              }
            ]
          }
          EOF
      - name: Generate sources
        run: ./mvnw -B generate-sources generate-test-sources
      # Maven stops at a compile error in the previous step. Check anyway, the job still fails
      - name: Check
        if: ${{ !cancelled() }}
        run: |
          echo "::add-matcher::$RUNNER_TEMP/java-analyzer.json"
          "$RUNNER_TEMP/java-analyzer" check .
```

- Exit codes 1 and 2 both fail the job. Don't pipe the output of `check` into another command in this step:
  the default shell runs without `pipefail`, so the step would get the exit code of that command.
- GitHub shows at most 10 errors and 10 warnings per step next to the code. The log has all of them.
- Without a Maven wrapper, use `mvn` instead of `./mvnw`.
- For Gradle, set `cache: gradle`, use `hashFiles('**/*.gradle*', '**/gradle-wrapper.properties')` in the cache key and run
  the tasks that generate the sources of the project, if it has any. `check` runs Gradle itself.

## Caches

The `java-analyzer/` directory under the system cache directory holds `index/` for class
path indexes, `gradle/` for imported Gradle models, and `sources/` for library sources and
stubs. Typical locations are `~/.cache` on Linux and `~/Library/Caches` on macOS. Caches
can be removed and will be rebuilt as needed.

## Interface language

Diagnostics and other user-facing messages are in Chinese for locales starting with `zh`
and in English otherwise. Locales for Taiwan, Hong Kong and Macau (`zh-TW`, `zh-HK`, `zh-MO`) and
`zh-Hant` get Traditional Chinese, the others Simplified Chinese. The language server uses the client's `initialize.locale`.
Command-line tools use `LC_ALL`, `LC_MESSAGES` or `LANG`.
