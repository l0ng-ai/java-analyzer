# Suppressions and IDEA inspection names

Every diagnostic carries a stable code, for example `unreachable-code`. The language server puts
it into the `code` field of each LSP diagnostic (`source` is `java-analyzer`), so a client can
register the diagnostics in its own inspection settings, map them onto the severities of an IDEA
inspection profile, or import and export `inspection/*.xml` profiles, without matching on
messages. [Rules](rules.md) explains each code.

To turn a warning or hint off for a whole project, or to report it with another severity, list its code under
[`[rules]` in `java-analyzer.toml`](configuration.md#rule-severities). It applies to the editor and to
`java-analyzer check`.

Warnings and hints can be suppressed in the source in two ways: a `@SuppressWarnings("...")`
annotation on a class, method, constructor, field, local variable or parameter, or a
`//noinspection A,B` comment on the line before a statement or member. Each diagnostic accepts,
case-insensitively, its own code, `all`, and the keys in the table below: javac names such as
`unused`, IDEA inspection shortNames such as `DataFlowIssue`, and names other tools use. The
first key in each row is the one the quick fix inserts. Diagnostics that are errors by
default are not filtered by suppression; the keys they list are the names such a diagnostic answers to
when a client reclassifies its severity.

| Code | Suppression keys |
|---|---|
| `append-concatenation` | `StringConcatenationInsideStringBufferAppend` |
| `array-equals` | `ArrayEquals`, `ArrayEquality` |
| `array-to-string` | `ImplicitArrayToString`, `ArrayToString` |
| `c-style-array` | `CStyleArrayDeclaration` |
| `collections-sort` | `Java8ListSort` |
| `constant-condition` | `DataFlowIssue`, `ConstantConditions`, `ConstantValue`, `NullableProblems`, `NullAway`, `nullness`, `null` |
| `deprecated` | `deprecation`, `removal` |
| `duplicate-branches` | `IfStatementWithIdenticalBranches` |
| `duplicate-condition` | `DuplicateCondition` |
| `empty-block` | `EmptyCatchBlock`, `EmptyFinallyBlock`, `CatchMayIgnoreException` |
| `empty-statement-body` | `EmptyStatementBody` |
| `equals-hash-code` | `EqualsAndHashcode`, `EqualsHashCode` |
| `field-can-be-local` | `FieldCanBeLocal` |
| `field-may-be-final` | `FieldMayBeFinal` |
| `ignored-result` | `ResultOfMethodCallIgnored`, `ReturnValueIgnored`, `CheckReturnValue` |
| `index-of-contains` | `IndexOfReplaceableByContains` |
| `infinite-recursion` | `InfiniteRecursion` |
| `int-multiplication-to-long` | `IntegerMultiplicationImplicitCastToLong` |
| `integer-division` | `IntegerDivisionInFloatingPointContext` |
| `lambda-to-method-ref` | `Convert2MethodRef` |
| `log-placeholder-mismatch` | `LoggingPlaceholderCountMatchesArgumentCount`, `PlaceholderCountMatchesArgumentCount` |
| `loop-condition-not-updated` | `LoopConditionNotUpdatedInsideLoop`, `InfiniteLoopStatement` |
| `malformed-format-string` | `MalformedFormatString` |
| `map-api` | `Java8MapApi` |
| `method-may-be-static` | `MethodMayBeStatic` |
| `mismatched-collection` | `MismatchedQueryAndUpdateOfCollection` |
| `non-atomic-volatile` | `NonAtomicOperationOnVolatileField` |
| `null-dereference` | `DataFlowIssue`, `ConstantConditions`, `ConstantValue`, `NullableProblems`, `NullAway`, `nullness`, `null` |
| `nullability-violation` | `DataFlowIssue`, `ConstantConditions`, `ConstantValue`, `NullableProblems`, `NullAway`, `nullness`, `null` |
| `nullable-dereference` | `DataFlowIssue`, `ConstantConditions`, `ConstantValue`, `NullableProblems`, `NullAway`, `nullness`, `null` |
| `number-equality` | `NumberEquality` |
| `octal-literal` | `OctalInteger` |
| `optional-get-without-check` | `OptionalGetWithoutIsPresent` |
| `pattern-variable` | `PatternVariableCanBeUsed` |
| `pointless-boolean` | `PointlessBooleanExpression` |
| `raw-type` | `rawtypes`, `RawUseOfParameterizedType` |
| `redundant-array-creation` | `RedundantArrayCreation` |
| `redundant-cast` | `RedundantCast`, `cast` |
| `redundant-if` | `RedundantIfStatement`, `SimplifiableIfStatement` |
| `redundant-jump` | `UnnecessaryReturnStatement`, `UnnecessaryContinue` |
| `redundant-local` | `UnnecessaryLocalVariable` |
| `redundant-modifier` | `RedundantModifier` |
| `redundant-string-constructor` | `RedundantStringConstructorCall` |
| `redundant-throws` | `RedundantThrows` |
| `redundant-to-string` | `UnnecessaryToStringCall`, `StringOperationCanBeSimplified` |
| `redundant-type-arguments` | `Convert2Diamond` |
| `redundant-value-of` | `UnnecessaryCallToStringValueOf` |
| `self-assignment` | `SillyAssignment` |
| `self-comparison` | `EqualsWithItself` |
| `stream-api-chain` | `SimplifyStreamApiCallChains` |
| `string-concat-in-loop` | `StringConcatenationInLoop`, `StringConcatenationInLoops` |
| `string-equality` | `StringEquality` |
| `suspicious-call` | `SuspiciousMethodCalls`, `EqualsBetweenInconvertibleTypes`, `CollectionIncompatibleType`, `EqualsIncompatibleType` |
| `sync-on-non-final-field` | `SynchronizeOnNonFinalField` |
| `thread-run` | `CallToThreadRun` |
| `throwable-not-thrown` | `ThrowableNotThrown`, `ResultOfObjectAllocationIgnored` |
| `try-with-resources` | `TryFinallyCanBeTryWithResources` |
| `unchecked` | `unchecked` |
| `unnecessary-boxing` | `UnnecessaryBoxing`, `UnnecessaryUnboxing` |
| `unreachable-code` | `UnreachableStatement` |
| `unused-assignment` | `UnusedAssignment`, `unused`, `UNUSED_VALUE` |
| `unused-import` | `UnusedImport`, `unused` |
| `unused-label` | `UnusedLabel` |
| `unused-local` | `unused`, `UnusedDeclaration`, `UNUSED_SYMBOL` |
| `unused-parameter` | `unused`, `UnusedDeclaration`, `UNUSED_SYMBOL` |
| `unused-private-member` | `unused`, `UnusedDeclaration`, `UNUSED_SYMBOL` |
| `use-is-empty` | `SizeReplaceableByIsEmpty` |
