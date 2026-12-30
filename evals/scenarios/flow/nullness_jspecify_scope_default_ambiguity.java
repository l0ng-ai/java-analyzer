//- /duplicate/src/main/java/p/package-info.java module:duplicate
@org.jspecify.annotations.NullMarked package p;
//- /duplicate/other/p/package-info.java module:duplicate
package p;
//- /duplicate/src/main/java/p/Duplicate.java module:duplicate
package p;
class Duplicate { String field = null; }
@org.jspecify.annotations.NullMarked class Explicit { String field = /*@explicit*/null; }
//- /duplicatesrc/src/main/java/module-info.java module:duplicatesrc
@org.jspecify.annotations.NullMarked module first { requires org.jspecify; }
//- /duplicatesrc/other/module-info.java module:duplicatesrc
module second { requires org.jspecify; }
//- /duplicatesrc/src/main/java/q/ModuleAmbiguous.java module:duplicatesrc
package q;
class ModuleAmbiguous { String field = null; }
//- /malformed/src/main/java/module-info.java module:malformed
@org.jspecify.annotations.NullMarked module malformed { requires org.jspecify; }
//- /malformed/src/main/java/bad/package-info.java module:malformed
@org.jspecify.annotations.NullUnmarked package
//- /malformed/src/main/java/bad/Malformed.java module:malformed
package bad;
class Malformed { String field = null; }
//- /unresolved/src/main/java/module-info.java module:unresolved
@org.jspecify.annotations.NullMarked module unresolved { requires org.jspecify; }
//- /unresolved/src/main/java/unknown/package-info.java module:unresolved
@missing.NullUnmarked package unknown;
//- /unresolved/src/main/java/unknown/Unresolved.java module:unresolved
package unknown;
class Unresolved { String field = null; }
//- /unresolved/src/main/java/mixed/package-info.java module:unresolved
@mixed.DefaultQualifier package mixed;
//- /unresolved/src/main/java/mixed/DefaultQualifier.java module:unresolved
package mixed;
public @interface DefaultQualifier {}
//- /unresolved/src/main/java/mixed/Mixed.java module:unresolved
package mixed;
class Mixed { String field = null; }
//- /annotations/src/main/java/module-info.java module:annotations
module org.jspecify { exports org.jspecify.annotations; }
//- /annotations/src/main/java/org/jspecify/annotations/NullMarked.java module:annotations
package org.jspecify.annotations;
import java.lang.annotation.*;
@Target({ElementType.TYPE, ElementType.PACKAGE, ElementType.MODULE}) public @interface NullMarked {}
//- /annotations/src/main/java/org/jspecify/annotations/NullUnmarked.java module:annotations
package org.jspecify.annotations;
import java.lang.annotation.*;
@Target({ElementType.TYPE, ElementType.PACKAGE}) public @interface NullUnmarked {}
//? module duplicate annotations
//? module duplicatesrc annotations
//? module malformed annotations
//? module unresolved annotations
//? module annotations
//? level 21
//? diag nullability-violation explicit
//? diag only nullability-violation
