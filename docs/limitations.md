# Known limitations

The analysis errs on the side of silence: when a check cannot be decided exactly, nothing is
reported. The gaps below are known and deliberate trade-offs or not yet implemented.

- **Type checking** is conservative, not a javac equivalent: mismatches are reported only when
  every type involved is known, never through raw types, `var`, implicitly typed lambda parameters
  without a target, members inherited through a raw supertype or unsolved inference variables.
  `unchecked` warnings skip most `var` declarations (except ordinary locals with a reliable
  explicitly typed construction or cast initializer), diamonds, inferred generic calls, lambda parameters and
  generic array creation. Non-reifiable varargs are checked in explicit method and constructor
  parameter lists when the element type is resolved; implicit and compact record constructors are
  not checked. Module visibility is checked for imports (including
  `import module`) and type references (including resolved single-interface targets of lambdas
  and method references) in main sources of modules with a `module-info.java`, not against
  automatic-module packages. A required automatic module known as a compile dependency
  no longer disables definite ordinary named-module checks (workspace source, JDK and proven
  readable binary descriptor origins); automatic-module readability, package ownership, and
  module-import checks remain conservative without explicit module-path information.
  Blank `final`
  fields read inside lambdas and local / anonymous classes are not checked. Supertype kinds in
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
  Conflicts with the implicit class's implementation-derived name are not checked.
- **Explicit constructor invocations** must be direct statements of their own constructor body.
  Misplaced ordinary calls are diagnosed, including calls nested in other statements, initializers,
  and lambdas. Unqualified invocations with explicit type arguments (`<T>this(...)` and
  `<T>super(...)`) and qualified generic superclass invocations (`outer.<T>super(...)`)
  use the same placement and constructor-resolution checks. Qualification-specific receiver
  compatibility and raw-member unchecked warnings remain conservative.
- **Constructor prologue rules** (statements before `super(...)` / `this(...)`, JDK 25) are checked
  only when the explicit invocation is a direct statement of the constructor body. Simple
  references to resolved outer instance members are checked even in nested class bodies, and
  `Outer.this` is accepted as an already constructed enclosing instance. Unqualified creation
  of a resolved non-static member class declared by the class under construction or one of
  its supertypes is diagnosed, including anonymous creations with a resolved base-class
  type and direct constructor arguments at older language levels. Implicit captures through
  local classes, anonymous creations with a synthetic or unresolved inferred type, or
  creations inside nested class bodies are not yet reported.
- **Nullness** tracks locals, parameters and `@Nullable` fields of `this` within a method; other
  fields and `@Nullable` calls use a heuristic. Source non-array reference fields with resolved
  JSpecify `@NonNull` or JetBrains `@NotNull` are checked on initialization and simple assignment
  of definite null values or directly annotated nullable parameters/method results. Binary field
  contracts, nullable alias provenance, array field/element writes and scope-default field writes
  are not modeled. Scope defaults are not inherited
  by overrides and cover only parameters and return values. For library classes, the checker reads
  defaults from the class and its enclosing classes, plus `package-info.class` and `module-info.class` in the
  same container. A try-with-resources resource is checked against `AutoCloseable` when its
  type is a primitive, a known array, a fully resolved class or an in-scope type variable with
  completely resolved upper bounds. Unresolved hierarchies, out-of-scope inferred type variables
  and uncertain or cyclic bounds are not reported.
- **Lombok**: of `lombok.config` only the accessor, logger-name, `stopBubbling`,
  `lombok.builder.className`, `lombok.fieldNameConstants` naming and `lombok.fieldDefaults`
  keys are applied, the last ones only to classes with Lombok annotations;
  members generated by other in-memory annotation processors are not recognized.
- **Formatting** never joins lines, wraps only at list, chain, operator and `=` boundaries (filling
  lines, not one element per line) and never splits string literals.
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
  - Moving a type into another class writes its references fully qualified, leaves an unused
    import and the emptied source file (no `DeleteFile`).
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
  generic but its type parameter count changes; adding a checked exception updates the
  declarations but not the callers. A subclass with no declared constructor cannot receive the
  new arguments for its implicit `super()` and is reported as a problem.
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
- **Package-mismatch quick fixes** change the package declaration without updating imports or
  references in other files; the file-move action moves the file instead, so the package (and its
  references) stay unchanged. The move is offered only when the client supports `RenameFile`
  resource operations and the target directory has no file of the same name.
- **Spring**: only beans defined in workspace sources are seen (so a missing bean is never
  reported); `@Profile` / `@Conditional…`, custom qualifiers and XML / programmatic beans are
  ignored. YAML without anchors or flow syntax; keys below `List<Pojo>` / `Map<String, Pojo>` are
  not completed or checked. HTTP client interfaces are linked to shared contracts by simple name.
- **Projects**: Java analysis covers source files, while Gradle scripts are used for project
  import. Eclipse PDE bundle dependencies resolve within a Maven reactor or against the local
  p2 cache. Maven
  version ranges resolve against versions already in the local repository; nearest-wins arbitration
  does not re-check hard ranges (direct `lib:1.0` vs transitive `lib:[1.1,2.0)` keeps 1.0); remote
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
  its source path, when its `<includes>` and `<excludes>` belong to one execution or differ between
  POMs, and for packagings other than `jar`, `war`, `ejb`, `maven-plugin` and `bundle`.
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
  have, are not checked, and completion does not offer it. Wildcard and static imports, imports of
  nested classes, calls with explicit type arguments (`p.C.<T>m()`), code in a module with a
  `module-info.java`, and a dependency on a Gradle project still report it as unresolved. Members
  that only one of the two versions has are checked against the sources.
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
- **Debugger**: does not build the project; evaluation does not support lambdas or anonymous classes.
  Lexical unqualified superclass field reads are supported for accessible class fields; qualified
  `super` field access, private superclass fields and interface field lookup through `super` remain
  unsupported. Direct superclass field writes are not supported. Code fragments support partially
  sized arrays but assign only to their own declared variables (not array elements or fields).
  Evaluation invokes methods only on threads
  stopped by a breakpoint, step or exception, and aborts calls and code fragments after 5 seconds
  (a call stuck in native code or in an empty loop may not be abortable). Hot swap is triggered manually and, as in the JVM, cannot add or
  remove methods and fields. Collections and maps normally expand into logical elements or entries;
  hover shows raw fields. Ordinary application collection subclasses do not infer size from
  inherited backing fields (Hibernate summaries retain their existing layout heuristics).
  Application map entries use their getters on explicit expansion. If entry getters
  are unavailable, raw fields remain viewable (not writable through the entry view).
  Function and data breakpoints are not supported. JDWP does not say which event a suspension belongs to:
  an exception event queued while a `continue` cancels its suspension is attributed by comparing
  the thread's top frame with the event location; when that location cannot be compared (native
  method, redefined class) the adapter may still stop at a later exception's location.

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
