# Known limitations

The analysis errs on the side of silence: when a check cannot be decided exactly, nothing is
reported. The gaps below are known and deliberate trade-offs or not yet implemented.

- **Type checking** is conservative, not a javac equivalent: mismatches are reported only when
  every type involved is known, never through raw types, `var`, implicitly typed lambda parameters
  without a target, members inherited through a raw supertype or unsolved inference variables.
  Non-generic invocations with a definitely required unchecked raw-to-parameterized argument
  conversion use an erased parameterized return type (including array results). Ambiguous
  overloads, target-dependent generic method inference, parameterized subtypes with raw ancestors,
  and nested enclosing-type projections remain conservative.
  `unchecked` warnings skip most `var` declarations (except ordinary locals with a reliable
  explicitly typed construction or cast initializer), diamonds, inferred generic calls and
  implicit or `var` lambda parameters (explicit non-var parameters without trailing dimensions or
  varargs are checked when their types are reliable). Unchecked generic array creation is reported for definitely expanded invocations of
  non-generic methods and explicitly typed constructors with a known non-reifiable substituted
  varargs element and no resolved SafeVarargs annotation (including binary declarations).
  Generic method inference, implicit constructor invocations and uncertain receiver types remain
  conservative. Non-reifiable varargs are checked in explicit method and constructor
  parameter lists and in implicit or compact record constructors when the element type is resolved.
  For record constructors, the warning is withheld when a same-arity explicit constructor's
  signature cannot be reliably distinguished from the canonical constructor. Module visibility is
  checked for imports (including
  `import module`) and type references (including resolved single-interface targets of lambdas
  and method references) in main sources of modules with a `module-info.java`, not against
  automatic-module packages. A required automatic module known as a compile dependency
  no longer disables definite ordinary named-module checks (workspace source, JDK and proven
  readable binary descriptor origins); automatic-module readability, package ownership, and
  module-import checks remain conservative without explicit module-path information.
  Definite assignment checks simple-name and unqualified `this` reads of blank `final` fields
  in lambdas and anonymous-class initializers as part of the enclosing initialization flow.
  Methods of local or anonymous classes are not assumed to execute during that flow.
  Supertype kinds in
  `extends` / `implements` are checked (a class in `implements`, a class in an interface's
  `extends`, an interface in a class's `extends`, extending an enum or a final class), but
  `implements` with an annotation type has no dedicated diagnostic: javac requires the missing
  `annotationType()` of `java.lang.annotation.Annotation`, which the existing missing-implementation
  check reports only when that interface resolves from the JDK; with no resolvable JDK nothing is
  reported.
- **Generic inference**: type parameters that cannot be inferred stay unknown (no error, but some
  completions may be missing). A lambda or method reference argument that only an unbound type
  variable without a functional-interface bound could accept is reported (`List.of(() -> {})`);
  when the target type or another argument may still determine it, nothing is reported.
- **Duplicate top-level classes** are compared per compile context: the same module and the same
  compilation scope (main vs test, including their generated sources) count as one javac invocation,
  and files outside any known source root count as one context together. Top-level type declarations in compact source files are checked for duplicate member
  names within their implicit class, as are conflicts with explicit enclosing type declarations.
  At supported language levels, for a syntactically complete compact source file without a
  package or module declaration, conflicts with the analyzer's actual implicit class name
  (the filename-derived name) are checked too. Incomplete compact source syntax retains conservative recovery.
- **Record component names** cannot be changed to `clone`, `finalize`, `getClass`, `hashCode`,
  `notify`, `notifyAll`, `toString` or `wait` (JLS 8.10.1).
- **Explicit constructor invocations** must be direct statements of their own constructor body.
  Misplaced ordinary calls are diagnosed, including calls nested in other statements, initializers,
  and lambdas. Unqualified invocations with explicit type arguments (`<T>this(...)` and
  `<T>super(...)`) and qualified generic superclass invocations (`outer.<T>super(...)`)
  use the same placement and constructor-resolution checks. Qualified superclass invocations
  reject known static/top-level superclasses and definitely incompatible enclosing receiver types,
  including concrete type arguments for a directly written top-level generic enclosing class.
  Local-class qualification, method-call qualifiers, incomplete or ambiguous enclosing types,
  more complex nested generic projections, and raw-member unchecked warnings remain conservative.
- **Constructor prologue rules** (statements before `super(...)` / `this(...)`, JDK 25) are checked
  only when the explicit invocation is a direct statement of the constructor body. Simple
  references to resolved outer instance members are checked even in nested class bodies, and
  `Outer.this` is accepted as an already constructed enclosing instance. Unqualified creation
  of a resolved non-static member class declared by the class under construction or one of
  its supertypes is diagnosed, including anonymous creations with a resolved base-class
  type and direct constructor arguments at older language levels. Within a single resolved
  anonymous class body in an explicit constructor argument, the same check distinguishes
  captures from creations that can use the anonymous instance itself. Implicit captures through
  local classes, anonymous creations with a synthetic or unresolved inferred type, and more
  complex nested/static class contexts remain unchecked, as do nested-body creations in
  pre-invocation statements.
- **Nullness** tracks locals, parameters and `@Nullable` fields of `this` within a method; other
  fields and `@Nullable` calls use a heuristic. A check made by a method with a `@Contract` counts
  when the contract names that one argument (`null, _ -> fail`, `null -> false`, `false -> fail`);
  other contracts are ignored. Source non-array reference fields with resolved
  JSpecify `@NonNull` or JetBrains `@NotNull` are checked on initialization and simple assignment
  of definite null values or directly annotated nullable source parameters/method results.
  Binary reference fields with the same exact root/declaration annotation identities are checked
  on simple assignment, except nested reference types whose enclosing-type annotations may be
  ambiguous. Nullable alias provenance, binary nullable RHS provenance, array field/element writes
  and scope-default field writes are not modeled. Scope defaults are not inherited
  by overrides and cover only parameters and return values. For library classes, the checker reads
  defaults from the class and its enclosing classes, plus `package-info.class` and `module-info.class` in the
  same container. As an exception to the scope-default field-write restriction above, source
  non-array fields of concrete class types use resolved JSpecify `@NullMarked` defaults on named
  classes and lexical member classes, package descriptors in the same compilation scope (the
  same directory for unrooted sources), and a unique main-root descriptor of the same imported
  source module. The nearest `@NullUnmarked` and explicit or uncertain nullness annotations take
  precedence. Cross-root or main/test package overlays, non-main module defaults, binary defaults,
  local and anonymous class scopes, type-variable field defaults and other default-annotation
  conventions remain unsupported for field writes.
  A try-with-resources resource is checked against `AutoCloseable` when its
  type is a primitive, a known array, a fully resolved class or an in-scope type variable with
  completely resolved upper bounds. Unresolved hierarchies, out-of-scope inferred type variables
  and uncertain or cyclic bounds are not reported.
- **Lombok**: of `lombok.config` only the accessor, logger-name, `stopBubbling`,
  `lombok.builder.className`, `lombok.fieldNameConstants` naming and `lombok.fieldDefaults`
  keys are applied, the last ones only to classes with Lombok annotations.
  `lombok.getter.noIsPrefix` applies to boolean getter, setter and wither naming;
  `lombok.accessors.capitalization` supports `basic` and `beanspec` for accessors and
  prefixed builder methods (Unicode casing follows the analyzer's Unicode version).
  `import` lines that name `.properties` or YAML files, point into archives or use `~` or
  environment variables are not followed.
  `lombok.accessors.makeFinal` is not modeled. A field rename with `beanspec` is
  refused if the analyzer cannot map its generated accessors (for example, a
  custom builder setter prefix). Members generated by other in-memory annotation
  processors are not recognized.
  `lombok.noArgsConstructor.extraPrivate` is modeled for `@Data` and `@Value`
  with a plain or omitted Object superclass, when no explicit constructor
  annotations are present; order-dependent annotation combinations are not guessed.
- **Explicit record accessors** follow component renames. A component rename is refused if
  it would detach the accessor from a supertype method or introduce a new override.
- **Formatting** preserves existing line breaks by default. With `ij_java_keep_line_breaks=false` and
  a positive `max_line_length`, whole-file formatting joins only complete fitting argument/parameter
  lists at safe delimiter gaps (no comments, text blocks, blank lines or internal expression breaks;
  explicit forced list wrapping/newline preferences take precedence). Range and on-type formatting
  retain line breaks. It wraps only at list, chain, operator and `=` boundaries (filling
  lines, not one element per line) and never splits string literals.
- **Record accessor collisions** prevent renaming a component to an existing zero-argument
  instance method, even when the return types match. Otherwise calls can silently change targets.
- **Refactorings** have dialog requests for extract interface, change signature, invert boolean,
  introduce parameter object, pull up, push down and move. Pull up moves the members a method uses up with it; push down only targets direct
  source subclasses and refuses abstract methods. Move covers files to a package, types into a
  class or a new file, static members into a class, and instance methods to a field or parameter
  of the declaring class. It refuses generic destination types and synchronized static methods;
  instance methods additionally refuse generic declaring classes, generic or non-source targets,
  constructors, abstract / native / synchronized methods, recursive and overriding methods,
  qualified `this` / `super`, and fields with more than one declarator; only non-generic
  class-typed fields (one declarator) and parameters are offered as destinations. An instance
  method is also refused when the body reassigns or compares the destination, when it reads a
  member of the declaring class that the destination cannot access (private, package-private
  across packages, or protected reached through the origin from another package), or when the
  destination already has a method of the same signature, declared or inherited. The Move
  dialog refuses fully-qualified references to a moved file's types, package-private types used
  from other files and uses from other files when moving into the default package;
  `workspace/willRenameFiles` applies the same package and import rewrites without those checks,
  because the client moves the file regardless. A new file name must be a valid Java identifier
  and must not collide with a type or file; a public type or a type with external references must
  keep its own file name. The dialog reports uses it cannot rewrite as warnings.
  - Moving a type to an importable destination reuses a rewritten direct import where the simple
    name resolves to the moved type, and qualifies shadowed references. Unused imports may remain.
    An emptied source file is deleted
    only for a saved, versioned, sole top-level type with no remaining comments or meaningful content,
    when the client supports versioned edits, DeleteFile and stop-on-failure semantics. Otherwise the
    ordinary text move retains the source file.
  - Checked package moves refuse resolved old-package accesses that would lose package-private
    or protected access, including incoming references. Protected members remain usable through
    valid subclass receivers, static access and permitted superclass/anonymous construction;
    unresolved references are not a proof that every remaining access is safe.
  - Static-member moves add ordinary imports only for rewritten class-qualified references;
    existing imports that become unused are not automatically cleaned up.
  - Compatible nested type-reference and boundary insertion edits are preserved. A checked Move
    refuses genuine conflicting text edits atomically instead of returning a partial move.
  - An instance-method move leaves call sites it cannot rewrite (a receiver with side effects, a
    method reference, an instance that cannot be named) as warnings for a manual update instead
    of applying a wrong edit.
  - Moving a type into a class of the default package refuses references from named packages
    or imports of its members or wildcards, which cannot be updated to legal imports.
  Extract interface only creates the new interface in the class's own package. Change signature
  refuses method references that no longer fit and explicit type arguments when the method stays
  generic but its type parameter count changes. In dialog-driven Change Signature, a
  newly added checked exception must already be handled at the resolved source usages,
  including constructor calls and method references; otherwise the refactoring reports
  a conflict. It does not automatically propagate checked exceptions to caller
  declarations or wrap calls, and cannot validate usages outside the indexed workspace.
  A subclass with no declared constructor cannot receive the new arguments for its
  implicit `super()` and is reported as a problem.
  Invert boolean only covers primitive `boolean` locals, method parameters, fields and methods
  (not `Boolean`, lambda, catch or pattern variables). It refuses compound assignments,
  assignments used as a value, method references, record components, fields with Lombok
  accessors and parameters of overriding, overridden or varargs methods.
  Introduce parameter object creates the class in the package of the method, as a top-level
  public type (no nested class, no other package). It refuses varargs parameters, parameters that
  the body assigns (`=`, compound assignments, `++`, `--`), types that use type variables or
  nested source types, methods without a body, overriding or overridden methods, record
  constructors, method references to the method, and a parameter name that hides or is hidden by
  a symbol of the body. The class has no `equals`, `hashCode` or `toString`; the record has the
  generated ones.
- **Static methods in records** block a component rename when a zero-argument static method
  already has the requested name. Such a method cannot serve as an instance accessor.
- **Package-mismatch quick fixes** for an existing package declaration, and the add-package assist
  for a file without one, use the checked Move refactoring's import and reference rewrites, with the
  same restrictions. Changing the declaration is not offered when the destination type name
  conflicts, an exported/opened package in a named module would lose its last known class, a named
  module would gain an unnamed-package class. Adding one is not offered for compact source files,
  known dependencies on types left in the unnamed package or a conflicting destination type. With
  `--shared`, only files of the requesting window are changed. The file-move action keeps the package (and its references) unchanged; it is offered only when the
  client supports `RenameFile` resource operations and the target directory has no file of the same
  name.
- **Spring**: only beans defined in workspace sources are seen (so a missing bean is never
  reported); by default profiles are unknown and all candidates remain visible. An explicit
  `[spring] active_profiles = ["dev", "metrics"]` in the imported application's
  `java-analyzer.toml` filters direct, resolved `@Profile` literals (including arrays and
  supported boolean expressions) on component classes and factory methods before injection
  selection; this also covers direct profiles on a factory method's declaring class. An empty list assumes Spring's standard `default`
  profile. Constants, composed or unresolved annotations, annotations with unknown profile
  metadata, interface-generated beans, overloaded factory methods, invalid expressions, and ambiguous shared-source
  application assumptions remain conservative. Profiles are not inferred from
  runtime config, groups, environment, or `@ActiveProfiles`; AOP, events, and conditional
  bean registration are not filtered by this setting. Other `@Conditional…` and XML / programmatic beans
  are ignored. Source-defined
  runtime custom annotations directly marked with Spring's `@Qualifier` can narrow injection by
  exact annotation identity, marker or supported literal String/boolean/decimal-int attributes,
  directly qualified or explicitly statically imported enum constants of the declared enum type,
  and unqualified constants whose static on-demand imports and lexical lookup prove a unique
  accessible declaration through complete, supported hierarchies. Defaults, factory methods and
  declared source return types are supported; multiple custom qualifiers are intersected before
  candidate/primary selection. Unknown values, ambiguous/incomplete wildcard imports, wildcard
  imports in named modules or under unowned module descriptors, inherited custom qualifiers,
  fixed or indirect meta-qualifiers, `@AliasFor`, and non-source qualifier metadata are not guessed;
  broader Spring qualifier semantics remain incomplete.
  YAML supports block syntax and single-line flow mappings and sequences with scalar values
  and nested collections for key navigation and diagnostics. Simple backward scalar aliases within
  the same document work for supported single-line block mapping and sequence values; unsupported
  anchor syntax conservatively disables alias resolution until the next document. Scalar values use
  simple decoding, not general YAML type coercion. Complex or flow anchors, merge keys, implicit
  flow-sequence mappings, multi-line flow collections and completion inside flow collections or
  anchored/alias values are not supported. Direct scalar keys below concrete source-backed `List<Pojo>` /
  `Map<String, Pojo>` elements can be completed for unambiguous JavaBean setters and plain records.
  Other element types, nested collection-member completion and unknown-key checking remain
  unsupported. Shared HTTP contract and inherited-route type links use
  resolved Java type identities; unresolved unqualified references without an explicit import fall
  back only to a unique source declaration. Inherited route methods match resolved Java override
  or hiding signatures, including generic substitution and erasure. Unresolved parameter types
  are not guessed; the incomplete-type fallback only pairs parameterless methods. Resolved
  transitive interface contracts are followed, including generic intermediates and shared diamonds;
  unresolved intermediate links and conflicting same-signature sibling mappings are not guessed.
  MVC uses nearer mapped overrides and interface prefixes, while Feign does not inherit a mapping
  through an unannotated redeclaration. Full Feign contract validation (including type-level
  annotation rejection outside the transitive case), mixed/conflicting interface prefixes, and
  reflection-specific discovery of static hidden methods remain limited.
- **Projects**: Java analysis covers source files, while Gradle scripts are used for project
  import. Eclipse PDE bundle dependencies resolve within a Maven reactor or against the local
  p2 cache. Maven
  version ranges resolve against versions already in the local repository. When a reachable hard
  range disproves nearest-wins mediation, a complete bounded acyclic graph of ordinary or classified
  JAR dependencies (including reactor modules and complete installed dependency descriptors with
  fixed-version parents and BOM imports) is re-collected and mediated. Cyclic, incomplete,
  or otherwise unsupported graphs (for example relocation, non-JAR dependencies or dynamic
  descriptor parent/BOM resolution) continue to use the approximate nearest-wins classpath;
  a conflict without missing artifacts is reported rather than silently accepted. Remote
  metadata is not consulted until the Maven fetch fallback runs. Maven projects that only miss
  each other's modules are checked in one Maven run, which reads their workspace POMs: a published
  version of such a module that the fetch could not download is not found, and the module is linked
  to its workspace sources instead. Duplicate classes on the class
  path use the first jar's copy for stubs and subtype tables, and Spring configuration files
  resolve types globally. Source files that are not open in the editor are decoded with their
  module's source encoding. Explicit UTF-16 is honored even when its bytes are valid UTF-8; for
  other encodings, valid UTF-8 is still preferred (many projects declare GBK but contain only
  ASCII or UTF-8). Modules without a recognized encoding,
  Spring configuration files, `lombok.config` and `.editorconfig` are read as UTF-8 (invalid bytes
  become U+FFFD). The server never writes workspace files itself, so edits to closed files are
  saved by the editor in the encoding it uses for them.
- **Directories only the Gradle compile task knows about** (`compileJava { source generated }`, as
  the protobuf plugin 0.8 does) are imported for the `main` and `test` source sets when they are
  plain paths, or a `SourceDirectorySet` of plain paths, the task compiles every Java file in them
  and in the source set's own directories, and no source set has, contains or lies inside them. They
  must exist during the import: import again after the first build generates them. A realized,
  ordinary Gradle task in the same project (`compileJava { source generateTask }`) is also supported when all of
  its explicitly registered outputs are literal directories (`outputs.dir(path)`). Task providers,
  custom task types, test-task outputs, mixed file outputs, lazy paths and unknown Gradle internals
  remain unsupported;
  importing never runs the generator or evaluates its output providers. Nothing extra is imported when the
  source set also has a lazy or a Groovy directory, or before Gradle 6.3. A directory that two
  modules compile this way belongs to one of them and is resolved with that module's libraries.
- **Classes written in another language of the project** (Kotlin, Scala, Groovy, AspectJ) are read from
  the output directories of the modules, so they are the ones of the last build. Before the first
  build they are unresolved, a member added since is not found, and a class whose source was deleted
  is found until the build removes it. Only a class file is used whose `SourceFile` attribute names a
  file that is not `.java`, and only when no module has a Java source for the class.
  - A new build is noticed within seconds, and in projects with thousands of packages within about half
    a minute. Some changes only count with the next change in the same directory, or when the project is
    opened again: a class file from Java that is overwritten with one from another language, as when a
    Java class of a Maven project is rewritten in Kotlin, and a deleted Java source whose class is also
    there from another language. A `X$.class` that is added without `X.class` waits until another class
    changes. A project without a build tool only uses the output directories that it had when it was
    opened, and still finds a deleted class while its decompiled file is open.
  - They are visible like the sources of their module. The classes that a Gradle project compiles in
    other source sets that are not tests, such as `jmh`, are visible to its main code. When a module
    depends on an older version of another module that is also open, it also sees the classes of the
    modules that only the open version depends on, and one of them can hide a class with the same name.
    Using a class of a module without a `module-info.java` in a named module, or importing a whole
    package that is not exported, is not reported. Test classes in a `test-jar` that main code depends on
    are only visible to test code. A type in the signature of such a class that its module does not see
    is unknown, and uses of it are not checked.
  - The classes in a directory that an editor sends with `java-analyzer/replaceLibraries` go first. The
    signature of another class in the same output directory can still mean the older copy there. With
    several JDKs, a module finds the classes in its own output directory even if the editor sends the
    directory to other modules only. A directory sent through a symbolic link is also checked for changes.
- **Directories compiled by several modules**: a Gradle module can compile source directories that
  belong to another module (`compileJava { source "../new/src/main/java" }`,
  `srcDir "../new/src/main/java"`). In that module, and in modules that depend on it, uses of
  those classes are not checked, and completion and navigation do not find them. A file that
  imports static members of such a class, or a class that extends or implements one, can use a
  name that does not exist without any error: unresolved static imports and supertypes switch
  these checks off, and the error about the import or the supertype itself is gone. A member type
  that does not exist (`Shared.Gone` after `import demo.Shared`) and ambiguity between a member
  imported from such a class and another name are not reported either. The classes are still
  reported as unresolved unless the `main` or `test` source set declares the directory as a plain
  path: not when the path is lazy (a provider, a closure, `files(...)`) or a single file, or a
  filter is written as code. The same goes for members the class inherits, for a module with a
  `module-info.java`, and before Gradle 6.3. The import assumes that a module compiles the
  directories it declares and ships the classes, and that the files that use them are compiled
  only by their own module. Where that is false, a name that Gradle cannot find is not reported:
  for example when `old` borrows the sources but leaves the class out of its jar
  (`jar { exclude 'demo/**' }`), or when a third module also compiles the sources of `app`, which
  depends on `old`, without depending on `old` itself. As for any class of `old`, it does not
  notice that a compile task has its own class path, that a resource directory holds another class
  with that name, or that a dependency belongs to another source set or is `compileOnly`.
  The same holds for Maven modules (`<source>../old/src/test/java</source>` of
  `build-helper-maven-plugin`, `<sourceDirectory>`, `<testSourceDirectory>`). There the classes are
  still reported as unresolved unless the POMs clearly add the directory before the compilation: for
  example not when an execution of `build-helper-maven-plugin` is only managed, has
  `<inherited>false`, is declared in several POMs, configures more than `<sources>` or runs in a
  late phase, or when plugin-level configuration is not a plain `<sources>` list on a single
  `org.codehaus.mojo:build-helper-maven-plugin` declaration with only source-adding goals and
  no execution-level configuration, custom plugin dependencies or extensions. They are also reported when
  `maven-compiler-plugin` excludes them, although `javac` can still find an excluded class through
  its source path, and for packagings other than `jar`, `war`, `ejb`, `maven-plugin` and `bundle`.
  Plain include/exclude lists in the standard `default-compile` and `default-testCompile`
  executions are recognized for a single unambiguous, inherited compiler-plugin declaration.
  Other execution-specific filters, custom goals or phases, lifecycle extensions, and
  merging execution filters with other compiler declarations remain unsupported.
  A directory that several modules reach through symbolic links in their source roots is handled
  like a borrowed directory: its files are loaded once, under one of these paths, and belong to
  that module; the other modules do not report its classes as unresolved but do not know their
  types. A file that is created or changed through another of these paths is loaded under that path
  too until the next import. A link that is removed or retargeted while the server runs is noticed
  when the next file changes or is saved.
- **A dependency on another workspace folder**: a dependency on a module of another workspace folder
  points to that module's sources, while the build uses the installed jar. A checkout with the
  version of the resolved jar (including the base version of a timestamped SNAPSHOT) is preferred;
  if there is none, the sources of another version are used. When only this jar has a top-level class, its single-type import and its
  qualified name in an expression (`p.C.m()`, `p.C.class`) are not reported as unresolved if the
  module has another version, or if it has the same version and a source file of another module
  declares the class. That module has to be open in every window that opens the project, as of the
  last import. With the same version and no such source file the class was most likely just deleted,
  and these two are reported. Uses of such a class, including members and nested classes it does not
  have, are not checked, and completion does not offer it. Single nested-type and single static
  member imports can also be verified against the first installed jar of a different version when
  the whole directly declared member path exists and is accessible in that same jar. Static
  field/method imports are limited to owners without non-Object ancestors. Wildcard imports,
  inherited or mixed-version member paths, calls with explicit type arguments (`p.C.<T>m()`),
  code in a module with a `module-info.java`, and a dependency on a Gradle project remain conservative. Members
  that only one of the two versions has are checked against the sources.
- **Usage counts** (code lenses without a command, and `java-analyzer/findUsages` with
  `skipUnrelatedModules`) leave out the modules that cannot use the method, also for the accessors
  counted with a field. Only these two are affected; Find References, call hierarchy and every
  refactoring search all modules. Calls are missing from the number when the module of the call does
  not see the class that declares the method and only gets to it through a method in a jar: javac
  rejects such code, unless the import missed a dependency that the build has. They are also missing
  when the only copy of the class is in a jar named by the manifest `Class-Path` of another jar, in
  a jar with only sources, or below a linked directory inside a source directory listed in
  `java-analyzer.toml`; when a documentation comment reaches the method through a class in a file
  outside every module; and when a class directory gains a copy of the class, until the project is
  imported again or a declaration of the class changes.
- **Libraries**: sources are analyzed against the project's class path (JDK-internal classes left
  out of `ct.sym` stay unresolved in JDK sources). Without a sources jar — downloaded on demand only
  for jars in a Maven repository or the Gradle cache — parameters show as `arg0`, `arg1`, … and the
  class opens as a decompiled stub; about 0.4% of JDK method bodies cannot be decompiled.
  Branching constructor arguments can be recovered when their evaluation order fits a single
  initial `this(...)` or `super(...)` call. A single-use pattern binding on a reference
  parameter can also be reconstructed as an explicit cast when its only use is a zero-argument
  instance-method receiver in the matching branch. More complex bindings, effectful scrutinees,
  pre-constructor local updates or control flow that cannot be represented safely still fall
  back to a stub.
  Synchronized returns with primitive or null literals stored in stack temporaries after
  monitor exit can be recovered; unsupported monitor control-flow patterns still fall back.
- **Debugger**: does not build the project; evaluation does not support anonymous
  classes, and supports lambdas and method references only in watches and the debug console.
  Lexical unqualified superclass field reads are supported for accessible class fields. Simple
  qualified `super` field reads in watches and hover also support a proven named enclosing
  instance chain, without invoking methods. Uncertain, local / anonymous or static-enclosing
  instance chains, qualified reads in code fragments, and private superclass fields remain
  unsupported. Inherited interface fields through `super` are readable only when the
  declaration is unique, public static final and its interface is already initialized;
  ambiguous declarations and competing ancestor-class fields remain unsupported, and
  inspection never initializes an interface. Simple assignments to unqualified accessible non-generic superclass fields are
  supported in logpoint expressions; qualified, generic, compound and increment/decrement writes
  remain unsupported. Code fragments support partially sized arrays but assign only to their own
  declared variables (not array elements or fields).
  The explicit debug console (`repl`) accepts one simple `=` assignment to a program local,
  field or array element, or a compound assignment to a primitive program local with primitive/
  known-wrapper operands. It uses debugger write semantics (JDWP does not expose final-local
  modifiers), rejects final fields, and does not enable compound writes to fields, arrays, boxed
  or String locals, nested program assignments, increments, or writes in watches and hover.
  Compound writes reject conditional expressions whose numeric types cannot be established
  without evaluating the branches.
  Qualified `Interface.super.method(...)` can invoke an unambiguous public default from a
  resolved direct superinterface without virtual dispatch; qualified enclosing-class
  `Outer.super`, private interface-super methods, and uncertain inherited or overloaded
  declarations are not supported. Instant, Duration and Period summaries only recognize
  exact bootstrap JDK field layouts; failed reads or malformed values retain expandable
  object labels. Legacy java.util.Date displays a UTC ISO instant only for an
  exact bootstrap Date with a known absent or normalized calendar cache; dirty
  caches, subclasses, unreadable layouts or observed changes between reads keep
  their expandable labels. Evaluation invokes methods only on threads
  stopped by a breakpoint, step or exception, and aborts calls and code fragments after 5 seconds
  (a call stuck in native code or in an empty loop may not be abortable). Hot swap is triggered manually and, as in the JVM, cannot add or
  remove methods and fields. Collections and maps normally expand into logical elements or entries;
  hover shows raw fields. Ordinary application collection subclasses do not infer size from
  inherited backing fields (Hibernate summaries retain their existing layout heuristics).
  BigInteger and BigDecimal summaries use only recognized bootstrap JDK field layouts and
  magnitudes of at most 4096 bits; subclasses, unreadable layouts and larger magnitudes keep
  their ordinary expandable object labels.
  Application map entries use their getters on explicit expansion. If entry getters
  are unavailable, raw fields remain viewable (not writable through the entry view).
  UUID and atomic-holder summaries cover only exact bootstrap JDK UUID, AtomicInteger,
  AtomicLong and AtomicBoolean instances with recognized field layouts; subclasses and
  unreadable or unrecognized layouts retain ordinary object labels.
  Function breakpoints accept a fully qualified binary class and declared method name (e.g.
  `pkg.Outer$Inner.run`, or `pkg.Outer$Inner.run(int, java.lang.String[])` to select an overload);
  native, abstract, and synthetic methods are not supported.
  Data breakpoints monitor unambiguous real instance or static
  fields selected in the variables view, in read, write or read/write modes supported by the
  target JVM. Instance watchpoints additionally require HotSpot/OpenJDK instance filtering
  with field-object semantics; other JVMs can still support static watchpoints. They stop before the field access
  or write; inlined constants, locals, array slots, expressions and collection views
  cannot be watched, and data breakpoints are not persisted across sessions. JDWP does not say which event a suspension belongs to:
  an exception event queued while a `continue` cancels its suspension is attributed by comparing
  the thread's top frame with the event location; when that location cannot be compared (native
  method, redefined class) the adapter may still stop at a later exception's location.
  LocalDate, LocalTime, LocalDateTime, OffsetDateTime and ZonedDateTime summaries use
  only recognized bootstrap JDK field layouts. Zone-region IDs are limited to 512
  characters; unreadable, oversized or malformed values retain ordinary expandable
  object labels. The held zone and offset are displayed without querying zone rules.

- Debugger Optional summaries are passive: exact bootstrap JDK Optional instances
  show empty/present and bounded boxed primitive or String values (up to 256 UTF-16
  code units). Other contents, unrecognized string layouts and larger strings show
  presence only; raw fields remain expandable.
  Exact bootstrap StringBuilder/StringBuffer summaries read only their live
  content, bounded to 256 UTF-16 code units; oversized or malformed contents
  and unsupported layouts retain their ordinary expandable labels.

### Catch/finally code actions (OpenIDEA #682)

These are standard textDocument/codeAction assists, including the lazy
codeAction/resolve path; there is no new Java-specific request. OpenIDEA uses
ordinary language-server code actions in the editor through its
[code-action dispatch](https://github.com/l0ng-ai/openidea/blob/05f6554613d8e80006f5d7ed3526c3675d620cb0/crates/ide-lsp/src/lib.rs). The JDT LS
[correction messages](https://github.com/eclipse-jdtls/eclipse.jdt.ls/blob/7b9415cc784340d8e94a835667b3a193694527f2/org.eclipse.jdt.ls.core/src/org/eclipse/jdt/ls/core/internal/corrections/CorrectionMessages.properties)
list adding catch/multi-catch clauses, adding exceptions to existing catches,
replacing a catch or one exception with throws, removing catches/exceptions,
adding finally, using separate catch blocks, combining catch blocks and moving
selected exceptions to separate blocks. Some standalone JDT quick-assist
dispatches are commented out in
[QuickAssistProcessor](https://github.com/eclipse-jdtls/eclipse.jdt.ls/blob/7b9415cc784340d8e94a835667b3a193694527f2/org.eclipse.jdt.ls.core/src/org/eclipse/jdt/ls/core/internal/text/correction/QuickAssistProcessor.java);
the labels are an inventory, not a claim that every one is active in a
particular bundled JDT LS.

* Adding a catch chooses escaping checked types and appends after narrower
  existing catches, before finally. For already valid code it rethrows the
  exception unchanged. If the checked exception is unhandled, the explicitly
  labelled quick fix wraps it with its cause, keeping unchecked exceptions
  propagating. Unresolved thrown types are never guessed. If no checked type
  can be inferred, an uncaught runtime exception can be rethrown as a
  scaffold. Adding an empty finally preserves behavior.
* Splitting a multi-catch preserves a used parameter's single-class LUB using
  a final alias, so overload resolution does not narrow. If that LUB is
  unknown or an intersection, or the alias would lose precise-rethrow
  typing, the assist is absent. Pure rethrows and unused parameters don't
  need the alias. Adjacent identical catch bodies can combine only when
  changing the caught parameter type cannot change evaluation.
* Moving a catch to throws only removes pure rethrows, never a handler that
  logs, cleans up or consumes an exception. Refuse a later covering catch,
  comments that would be lost, lambdas, initializers and constructors. An
  existing throws list may suffice; adding a new declaration is limited to
  unreferenced private methods so no source caller or overriding method
  contract needs to change. Moving a declared checked exception into a local
  catch also requires an unreferenced private method; its explicit wrapping
  label describes the deliberate behavioral change and retains the cause.
* The JDT-style arbitrary handler removal, changing a catch's checked type
  in place, and widening an existing catch are not offered without enough
  proof to preserve handler behavior and overload selection.
