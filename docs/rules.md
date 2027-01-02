# Rules

What each code means, such as `raw-type` in `warning[raw-type]`, and what to do about it. The code is the same
in the editor and in the output of [`java-analyzer check`](configuration.md#check-from-the-command-line).

[Warnings and hints](#warnings-and-hints) can be turned off or set to another severity for a project, under
[`[rules]` in `java-analyzer.toml`](configuration.md#rule-severities):

```toml
[rules]
raw-type = "off"
string-equality = "error"
```

A single place can be excused with `@SuppressWarnings("raw-type")` or `//noinspection raw-type`.
[Suppressions](inspections.md) lists the other names that each code accepts there. [Errors](#errors) cannot be
changed or suppressed.

## Warnings and hints

The severity shown is the default. `check` prints hints only when `[rules]` raises them.

### `append-concatenation`

**Hint.** Strings are concatenated inside `StringBuilder.append()`, which builds a temporary string first.

```java
sb.append("name=" + name + ", age=" + age);

// Instead
sb.append("name=").append(name).append(", age=").append(age);
```

### `array-equals`

**Warning.** `equals()` on an array compares the references, not the contents. For nested arrays use
`Arrays.deepEquals()`.

```java
boolean same = expected.equals(actual);

// Instead
boolean same = Arrays.equals(expected, actual);
```

### `array-to-string`

**Warning.** An array is converted to a string, which gives its type and hash code, such as `[I@1b6d3586`. For
nested arrays use `Arrays.deepToString()`.

```java
System.out.println("ids: " + ids);

// Instead
System.out.println("ids: " + Arrays.toString(ids));
```

### `c-style-array`

**Hint.** The brackets of an array type are written after the name instead of after the type.

```java
int ids[] = {1, 2};

// Instead
int[] ids = {1, 2};
```

### `collections-sort`

**Hint.** `Collections.sort()` can be `List.sort()`. `null` stands for the natural order.

```java
Collections.sort(names);

// Instead
names.sort(null);
```

### `constant-condition`

**Warning.** A null check is always true or always false, because the value is known to be null or not null at
this point.

```java
int length = name.length();
if (name != null) {
    System.out.println(length);
}

// Instead
if (name != null) {
    System.out.println(name.length());
}
```

### `deprecated`

**Warning.** A class, method, constructor or field marked `@Deprecated` is used. Its Javadoc usually names the
replacement. Uses in the class that declares it and in code that is deprecated itself are not reported.

```java
Date day = new Date(127, 0, 2);

// Instead
LocalDate day = LocalDate.of(2027, 1, 2);
```

### `deprecated-config-property`

**Warning.** A key in a Spring configuration file is deprecated or no longer supported. The message names the
replacement when there is one. Only checked in the editor.

```properties
server.max-http-header-size=32KB

# Instead
server.max-http-request-header-size=32KB
```

### `duplicate-branches`

**Warning.** Both branches of an `if` do the same thing. Either one of them is wrong, or the `if` is not
needed.

```java
if (width > 0) {
    resize(width);
} else {
    resize(width);
}

// Instead
if (width > 0) {
    resize(width);
} else {
    resize(1);
}
```

### `duplicate-condition`

**Warning.** A condition repeats an earlier one of the same `else if` chain, so its branch never runs.

```java
if (level == 1) {
    System.out.println("low");
} else if (level == 1) {
    System.out.println("high");
}

// Instead
if (level == 1) {
    System.out.println("low");
} else if (level == 2) {
    System.out.println("high");
}
```

### `empty-block`

**Warning.** An empty `catch` block hides the exception, and an empty `finally` block does nothing. When it is
intended, put a comment in the block or start the name of the exception with `ignore`, `expected` or `_`.

```java
try {
    Files.delete(file);
} catch (IOException e) {
}

// Instead
try {
    Files.delete(file);
} catch (IOException e) {
    throw new UncheckedIOException(e);
}
```

### `empty-statement-body`

**Warning.** The body of an `if`, `else` or `while` is a single `;`, usually typed by mistake. The statement
after it does not belong to it.

```java
if (ready);
    start();

// Instead
if (ready)
    start();
```

### `equals-hash-code`

**Warning.** A class overrides `equals()` but not `hashCode()`. Equal objects can then have different hash
codes, so a `HashMap` or `HashSet` may not find them.

```java
class Id {
    int value;

    @Override
    public boolean equals(Object o) {
        return o instanceof Id id && id.value == value;
    }
}

// Instead
class Id {
    int value;

    @Override
    public boolean equals(Object o) {
        return o instanceof Id id && id.value == value;
    }

    @Override
    public int hashCode() {
        return Integer.hashCode(value);
    }
}
```

### `field-can-be-local`

**Warning.** A private field is only used in one method or constructor, which assigns it first. It can be a
local variable.

```java
private int total;

int sum(int a, int b) {
    total = a + b;
    return total * 2;
}

// Instead
int sum(int a, int b) {
    int total = a + b;
    return total * 2;
}
```

### `field-may-be-final`

**Warning.** A private field is assigned once, in its declaration, an initializer block or every constructor,
and never again. Fields with an annotation are not reported, because a framework may set them.

```java
private List<String> names = new ArrayList<>();

// Instead
private final List<String> names = new ArrayList<>();
```

### `ignored-result`

**Warning.** The result of a call is not used, although the result is what the method is for. Examples are
methods of `String` and `BigDecimal`, which do not change the value, and a stream without a terminal
operation, which does not run.

```java
name.trim();

// Instead
name = name.trim();
```

### `index-of-contains`

**Hint.** The result of `indexOf()` is only used to find out whether something is there. `contains()` says so
directly.

```java
boolean found = text.indexOf("x") != -1;

// Instead
boolean found = text.contains("x");
```

### `infinite-recursion`

**Warning.** A method always calls itself before it can return, which ends in a `StackOverflowError`.
Constructors that call each other with `this(...)` in a circle do not compile, so for them it is an error that
cannot be changed.

```java
void setName(String name) {
    setName(name);
}

// Instead
void setName(String name) {
    this.name = name;
}
```

### `int-multiplication-to-long`

**Warning.** An `int` multiplication or left shift is used as a `long`. It is calculated as an `int` and can
overflow before the conversion.

```java
long millis = days * 24 * 3600 * 1000;

// Instead
long millis = days * 24L * 3600 * 1000;
```

### `integer-division`

**Warning.** The result of an integer division is used as a floating-point value. The fraction is already
lost.

```java
double ratio = done / total;

// Instead
double ratio = (double) done / total;
```

### `lambda-to-method-ref`

**Hint.** A lambda only calls one method or constructor and can be a method reference.

```java
names.replaceAll(name -> name.trim());

// Instead
names.replaceAll(String::trim);
```

### `log-placeholder-mismatch`

**Warning.** The number of `{}` in an SLF4J message does not match the arguments. Without a placeholder a
value is not logged, and without a value the `{}` stays in the log. An exception as the last argument needs no
placeholder.

```java
logger.info("saved {} in {} ms", id);

// Instead
logger.info("saved {} in {} ms", id, millis);
```

### `loop-condition-not-updated`

**Warning.** The condition of a loop only uses local variables that the loop never changes, and nothing else
leaves the loop. If the condition is true once, the loop never ends.

```java
int i = 0;
while (i < count) {
    System.out.println(i);
}

// Instead
int i = 0;
while (i < count) {
    System.out.println(i);
    i++;
}
```

### `malformed-format-string`

**Warning.** The format string of `String.format()`, `formatted()` or `printf()` is malformed, or it does not
fit the number or the types of the arguments.

```java
String line = String.format("%s: %d", name);

// Instead
String line = String.format("%s: %d", name, count);
```

### `map-api`

**Hint.** Several calls on a `Map` can be one: `getOrDefault()`, `putIfAbsent()` or `computeIfAbsent()`.

```java
int n = counts.containsKey(key) ? counts.get(key) : 0;

// Instead
int n = counts.getOrDefault(key, 0);
```

### `method-may-be-static`

**Hint.** A private method does not use the instance and can be `static`.

```java
private int twice(int n) {
    return n * 2;
}

// Instead
private static int twice(int n) {
    return n * 2;
}
```

### `mismatched-collection`

**Warning.** A collection or map is changed but its contents are never read, or it is read but nothing is ever
added.

```java
List<String> errors = new ArrayList<>();
errors.add("empty name");

// Instead
List<String> errors = new ArrayList<>();
errors.add("empty name");
System.out.println(errors);
```

### `non-atomic-volatile`

**Warning.** A `volatile` field is changed with `++`, `+=` or the like, and no lock is visible around it. That
reads and then writes, so two threads can lose an update.

```java
private volatile int count;

void increment() {
    count++;
}

// Instead
private final AtomicInteger count = new AtomicInteger();

void increment() {
    count.incrementAndGet();
}
```

### `null-dereference`

**Warning.** A value that is always null at this point is dereferenced, which throws a `NullPointerException`.

```java
if (name == null) {
    System.out.println(name.length());
}

// Instead
if (name != null) {
    System.out.println(name.length());
}
```

### `nullability-violation`

**Warning.** A value that is or may be null is assigned, passed or returned where `@NotNull` or a default such
as `@NullMarked` does not allow null.

```java
@NotNull String title(@Nullable String name) {
    return name;
}

// Instead
@NotNull String title(@Nullable String name) {
    return name == null ? "" : name;
}
```

### `nullable-dereference`

**Warning.** A value that may be null is dereferenced, for example one that is annotated `@Nullable`.

```java
int length(@Nullable String name) {
    return name.length();
}

// Instead
int length(@Nullable String name) {
    return name == null ? 0 : name.length();
}
```

### `number-equality`

**Warning.** Two boxed values, such as `Integer`, are compared with `==` or `!=`. That compares the objects,
and equal numbers can be different objects.

```java
boolean same = first == second;

// Instead
boolean same = Objects.equals(first, second);
```

### `octal-literal`

**Warning.** The `0` at the start makes a number such as `010` octal: it is 8.

```java
int count = 010;

// Instead
int count = 10;
```

### `optional-get-without-check`

**Warning.** The value of an `Optional` is taken without a check, which throws when there is none.

```java
String first = names.stream().findFirst().get();

// Instead
String first = names.stream().findFirst().orElse("");
```

### `pattern-variable`

**Hint.** A cast right after an `instanceof` test can be a pattern variable (Java 16 and later).

```java
if (value instanceof String) {
    String text = (String) value;
    System.out.println(text.length());
}

// Instead
if (value instanceof String text) {
    System.out.println(text.length());
}
```

### `pointless-boolean`

**Warning.** A condition is compared with `true` or `false`.

```java
if (ready == true) {
    start();
}

// Instead
if (ready) {
    start();
}
```

### `raw-type`

**Warning.** A generic class is used without type arguments, so the compiler does not check what it contains.

```java
List names = new ArrayList();

// Instead
List<String> names = new ArrayList<>();
```

### `redundant-array-creation`

**Hint.** An array is created only to be passed to a varargs method, which takes the values directly.

```java
String line = String.format("%s %s", new Object[] {first, last});

// Instead
String line = String.format("%s %s", first, last);
```

### `redundant-cast`

**Warning.** A value is cast to the type it already has.

```java
String copy = (String) name;

// Instead
String copy = name;
```

### `redundant-if`

**Warning.** An `if` returns or assigns `true` in one case and `false` in the other. That is its condition, or
the opposite of it.

```java
if (count > 0) {
    return true;
} else {
    return false;
}

// Instead
return count > 0;
```

### `redundant-jump`

**Hint.** A `return;` at the end of a method, constructor or lambda or a `continue;` at the end of a loop has
no effect.

```java
for (String name : names) {
    System.out.println(name);
    continue;
}

// Instead
for (String name : names) {
    System.out.println(name);
}
```

### `redundant-local`

**Warning.** A local variable is returned or thrown right after its declaration.

```java
int sum = a + b;
return sum;

// Instead
return a + b;
```

### `redundant-modifier`

**Hint.** A modifier says what is already the case, such as `public` in an interface, `static` on a nested
enum or `final` on a record.

```java
interface Shape {
    public double area();
}

// Instead
interface Shape {
    double area();
}
```

### `redundant-string-constructor`

**Hint.** `new String()` copies a string that can be used as it is, or creates an empty one.

```java
String name = new String("none");

// Instead
String name = "none";
```

### `redundant-throws`

**Hint.** A method or constructor declares a checked exception that it never throws. `public` and `protected`
ones are not reported, because callers may rely on the declaration. Callers that catch the exception may have
to change too.

```java
private int twice(int n) throws IOException {
    return n * 2;
}

// Instead
private int twice(int n) {
    return n * 2;
}
```

### `redundant-to-string`

**Hint.** `toString()` is called on a string, or in a string concatenation, which calls it anyway. In a
concatenation without the call, a null value gives the text `null` instead of an exception.

```java
String line = "user: " + user.toString();

// Instead
String line = "user: " + user;
```

### `redundant-type-arguments`

**Hint.** The type arguments after `new` can be left out, because the compiler infers the same ones.

```java
List<String> names = new ArrayList<String>();

// Instead
List<String> names = new ArrayList<>();
```

### `redundant-value-of`

**Hint.** `String.valueOf()` is called in a string concatenation, which converts the value anyway.

```java
String line = "count: " + String.valueOf(count);

// Instead
String line = "count: " + count;
```

### `self-assignment`

**Warning.** A variable is assigned to itself. Often `this.` is missing.

```java
void setName(String name) {
    name = name;
}

// Instead
void setName(String name) {
    this.name = name;
}
```

### `self-comparison`

**Warning.** Both sides of a comparison are the same expression.

```java
boolean square = width == width;

// Instead
boolean square = width == height;
```

### `stream-api-chain`

**Hint.** A chain of stream calls can be shorter, such as `anyMatch()` for `filter().findFirst().isPresent()`
or `forEach()` without `stream()`.

```java
boolean any = names.stream().filter(n -> n.isBlank()).findFirst().isPresent();

// Instead
boolean any = names.stream().anyMatch(n -> n.isBlank());
```

### `string-concat-in-loop`

**Hint.** A string is extended in a loop. Each time, all of it is copied.

```java
String line = "";
for (String name : names) {
    line += name;
}

// Instead
StringBuilder builder = new StringBuilder();
for (String name : names) {
    builder.append(name);
}
String line = builder.toString();
```

### `string-equality`

**Warning.** Two strings are compared with `==` or `!=`, which compares the objects and not the text.

```java
boolean admin = role == "admin";

// Instead
boolean admin = "admin".equals(role);
```

### `suspicious-call`

**Warning.** The types can never match: `equals()` between unrelated types, or a lookup in a collection or map
with an argument of another type.

```java
boolean found = ids.contains("7");

// Instead
boolean found = ids.contains(7);
```

### `sync-on-non-final-field`

**Warning.** The lock is a field that can be assigned again. Threads may then hold different locks.

```java
private Object lock = new Object();

void run() {
    synchronized (lock) {
        work();
    }
}

// Instead
private final Object lock = new Object();

void run() {
    synchronized (lock) {
        work();
    }
}
```

### `thread-run`

**Warning.** `Thread.run()` does not start a thread. `start()` does.

```java
worker.run();

// Instead
worker.start();
```

### `throwable-not-thrown`

**Warning.** An exception is created but not thrown.

```java
if (size < 0) {
    new IllegalArgumentException("size");
}

// Instead
if (size < 0) {
    throw new IllegalArgumentException("size");
}
```

### `try-with-resources`

**Hint.** A `finally` block only closes a resource, which try-with-resources does by itself.

```java
InputStream in = Files.newInputStream(file);
try {
    System.out.println(in.read());
} finally {
    in.close();
}

// Instead
try (InputStream in = Files.newInputStream(file)) {
    System.out.println(in.read());
}
```

### `unchecked`

**Warning.** The compiler cannot check the type arguments in a conversion, a call, a cast or a varargs
declaration. It is the `-Xlint:unchecked` warning of javac. A wrong element then fails later, where it is
used. `List<?>` needs no check, but its elements are only known to be `Object`.

```java
List<String> names = (List<String>) value;

// Instead
List<?> names = (List<?>) value;
```

### `unknown-config-property`

**Warning.** A key in a Spring configuration file is not defined, although other keys of its group are known.
Often it is misspelled. Only checked in the editor.

```properties
server.prot=8080

# Instead
server.port=8080
```

### `unnecessary-boxing`

**Hint.** A value is boxed or unboxed by hand where the compiler does it.

```java
Integer count = Integer.valueOf(n);

// Instead
Integer count = n;
```

### `unresolved-config-property`

**Warning.** The key in Spring's `@Value("${...}")` is in no configuration file of the module and has no
default. Only checked when the module has a configuration file or uses a module that has one.

```java
@Value("${app.titel}")
String title;

// Instead
@Value("${app.title}")
String title;
```

### `unused-assignment`

**Warning.** The assigned value is never read.

```java
int size = 0;
size = names.size();
System.out.println(size);

// Instead
int size = names.size();
System.out.println(size);
```

### `unused-import`

**Hint.** An import is not used.

```java
import java.util.List;
import java.util.Map;

class Names {
    List<String> all;
}

// Instead
import java.util.List;

class Names {
    List<String> all;
}
```

### `unused-label`

**Warning.** A label is not used by any `break` or `continue`.

```java
outer:
for (String name : names) {
    System.out.println(name);
}

// Instead
for (String name : names) {
    System.out.println(name);
}
```

### `unused-local`

**Hint.** A local variable is never used. Names that start with `_`, and `ignored`, `ignore` and `unused`, are
not reported.

```java
int size = names.size();
System.out.println(names);

// Instead
System.out.println(names);
```

### `unused-parameter`

**Hint.** A parameter of a private method is never used.

```java
private int twice(int n, int limit) {
    return n * 2;
}

// Instead
private int twice(int n) {
    return n * 2;
}
```

### `unused-private-member`

**Hint.** A private field or method is never used. Members with an annotation, and members of a class with
one, are not reported.

```java
private int limit;

int twice(int n) {
    return n * 2;
}

// Instead
int twice(int n) {
    return n * 2;
}
```

### `use-is-empty`

**Warning.** A size or length is compared with 0 although the type has `isEmpty()`.

```java
boolean none = names.size() == 0;

// Instead
boolean none = names.isEmpty();
```

## Errors

The compiler rejects this code too, except for `package-mismatch`. For `invalid-lombok` it is Lombok that
does. If your code compiles and one of these is reported, that is a bug in java-analyzer. Many `unresolved-`
errors at once can mean that generated sources or dependencies are missing, see
[`check`](configuration.md#check-from-the-command-line).

| Code | Meaning |
|---|---|
| `abstract-instantiation` | An abstract class, an interface or an enum is created with `new`. |
| `ambiguous-call` | Several overloads match the arguments, and none is more specific. |
| `ambiguous-field` | A field name is inherited from several supertypes. |
| `ambiguous-import` | Static imports bring in several fields with this name. Write the class before the name. |
| `annotation-not-applicable` | An annotation is not allowed here, usually because of its `@Target`. |
| `argument-mismatch` | The arguments do not fit the method or constructor. |
| `assign-to-final` | A `final` variable or field, or another value that cannot change, such as the length of an array, is assigned. |
| `bad-operand` | An operator cannot be used with values of these types. |
| `compact-source-file` | A file with members outside a class breaks the rules for compact source files, for example because it has no `main` method. |
| `conflicting-import` | An import has the same simple name as another imported class or as a class in the file. |
| `constructor-prologue` | Code before `super(...)` or `this(...)`, or in its arguments, uses the object that is being created, or assigns a field that has an initial value. |
| `cyclic-inheritance` | A class extends itself through its supertypes, or the bound of a type parameter leads back to it. |
| `cyclic-module-dependence` | Modules require each other, or a module requires itself. |
| `dominated-case` | A label can never match, because another one covers it, such as an earlier `case` or a pattern that matches everything next to `default`. |
| `duplicate-case-label` | The same `case` value or a second `default` appears in a `switch`. |
| `duplicate-class` | Two classes have the same name. |
| `duplicate-label` | A label is declared again inside the statement it marks. |
| `duplicate-module-directive` | A directive or its target is repeated in `module-info.java`. |
| `duplicate-variable` | A variable, parameter or member is declared twice. |
| `exception-never-thrown` | A checked exception is caught that the `try` block cannot throw. |
| `extraneous-semicolon` | There is an extra `;` before an import, which Java 21 and later reject. |
| `feature-not-available` | The language level of the module is too low for this syntax, or a preview feature is not enabled. |
| `functional-interface` | A type marked `@FunctionalInterface` is not an interface with exactly one abstract method, or it is `sealed`. |
| `illegal-enum-static-reference` | A constructor or instance initializer of an enum uses a static field of the enum that is not a constant. |
| `illegal-forward-reference` | The initial value of a field reads the field itself or one that is declared later. |
| `illegal-literal` | A number, character or string literal is malformed, such as an unknown escape. |
| `illegal-modifiers` | Modifiers cannot be combined or are not allowed here. |
| `illegal-record-component-name` | A record component has the name of a method of `Object` without parameters, such as `hashCode`. |
| `illegal-var` | `var` is used where a type must be named, or a word such as `var` or `record` is the name of a type. |
| `inaccessible-member` | A class, member or package is not accessible from here. |
| `incompatible-case-label` | A `case` value does not fit the type of the `switch`. |
| `incompatible-defaults` | An inherited default method conflicts with the same method of another interface. Override it. |
| `integer-literal-out-of-range` | A number does not fit `int`, or `long` when it ends in `L`. |
| `invalid-annotation` | An annotation is used or declared wrongly, for example with an unknown, missing or repeated element. |
| `invalid-array-creation` | An array is created with wrong dimensions or a wrong initializer. |
| `invalid-canonical-constructor` | The canonical constructor of a record breaks a rule, for example its parameters do not match the components or it has less access than the record. |
| `invalid-case-label` | The labels or the guard of a `case` are not allowed in this form. |
| `invalid-compact-constructor` | A compact constructor contains `return`. |
| `invalid-declaration` | A declaration is incomplete or malformed, such as a method without a return type or a body. |
| `invalid-lambda-parameters` | A lambda mixes parameters with a type, with `var` and without either. |
| `invalid-lombok` | A Lombok annotation is used on a declaration it does not support or with conflicting arguments, or the type of a `val` cannot be inferred. |
| `invalid-override` | A method marked `@Override` overrides nothing, or a method cannot override or hide the inherited one because of its access, return type, exceptions, `static` or `final`. |
| `invalid-pattern` | A pattern cannot be used with this type, or it does not fit the record. |
| `invalid-record-accessor` | An accessor of a record is not `public`, or it is static, generic or has `throws`. |
| `invalid-record-component` | A record component has a modifier or brackets after its name. |
| `invalid-record-constructor` | A constructor of a record that is not the canonical one does not call another one with `this(...)`. |
| `invalid-record-field` | A record declares an instance field. |
| `invalid-service-provider` | The class after `with` in `provides` cannot provide the service. It must be public. Without a `provider()` method that returns the service, it must also implement the service, not be abstract and have a public constructor without parameters. |
| `invalid-supertype` | A type cannot be used after `extends` or `implements`, such as a class after `implements`. |
| `invalid-switch` | A `switch` mixes `:` and `->`, or a `switch` expression can end without a value. |
| `misplaced-constructor-call` | `this(...)` or `super(...)` is not directly in the body of a constructor, or an enum calls `super(...)`. |
| `misplaced-jump` | `break`, `continue`, `yield` or `return` is used where it is not allowed, or with an unknown label. |
| `misplaced-lambda` | A lambda is used where nothing says which functional interface it is, such as in `(() -> 1).run()`. |
| `misplaced-return` | `return` is used outside a method, constructor or lambda. |
| `missing-implementation` | A class that is not abstract, or an enum constant, does not implement an abstract method. |
| `missing-return` | A method with a return type can end without `return`. |
| `multicatch-subclass` | An exception in a `catch` with `\|` is a subclass of another one in it. |
| `name-clash` | Two methods with the same name, or two constructors, have the same parameter types once type arguments are erased, and neither overrides the other. |
| `non-constant-case-label` | A `case` value is not a constant. |
| `non-exhaustive-switch` | A `switch` expression, or a `switch` with patterns, does not cover every value. Add the missing cases or `default`. |
| `not-a-statement` | An expression stands alone that Java does not allow as a statement, such as `a + b;`. |
| `not-allowed-here` | Something is not allowed in this place, such as a declaration as the body of an `if`. |
| `not-effectively-final` | A lambda, an inner class, a `case` guard or a `try` uses a local variable that is assigned more than once. |
| `not-enclosing-class` | The class in `Name.this` or `Name.super` does not enclose this code, and it is no direct superinterface either. |
| `package-mismatch` | The package does not match the directory of the file. javac accepts this, but build tools may then miss changed files. |
| `public-type-file-name` | A public top-level type is in a file with another name. |
| `redundant-constructor-call` | A constructor calls `this(...)` or `super(...)` more than once. |
| `restricted-identifier` | A method named `yield` is called without anything before it. Write `this.yield()` or the name of the class. |
| `sealed-subtype` | A class extends a `sealed` type that does not permit it, or `sealed`, `non-sealed`, `final` or `permits` is missing or used wrongly. |
| `split-package` | The package also exists in another module. |
| `static-context` | An instance member, `this` or a type parameter is used where there is no instance, or a static interface method is called on an instance. |
| `syntax-error` | The code cannot be parsed. |
| `try-without-catch-or-finally` | A `try` has no `catch`, no `finally` and no resources. |
| `type-arg-out-of-bounds` | A type argument does not fit the bound of the type parameter. |
| `type-mismatch` | A value, lambda or method reference does not have the type that is needed here, or a type cannot be inferred. |
| `underscore-not-allowed` | `_` is used as a name where it cannot be one. |
| `unhandled-exception` | A checked exception is neither caught nor declared with `throws`. |
| `uninitialized-final-field` | A `final` field is not assigned in every constructor, or, when it is static, in the static initializers. |
| `uninitialized-variable` | A variable is read before it is surely assigned. |
| `unreachable-catch` | An earlier `catch` already handles this exception. |
| `unreachable-code` | A statement can never run. |
| `unresolved-field` | The type has no field with this name. |
| `unresolved-import` | An import cannot be found. |
| `unresolved-method` | The type has no method with this name that can be used here. |
| `unresolved-module` | A required module cannot be found, or a package after `exports` is empty or missing. |
| `unresolved-name` | There is no variable, field or class with this name, or it is a class or package where a value is needed. |
| `unresolved-type` | A class cannot be found, or the name is a variable. |
