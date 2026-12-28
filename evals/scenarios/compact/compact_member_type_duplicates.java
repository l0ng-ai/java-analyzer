//? level 25
//- /One.java
void main() {}
class A {}
class /*@same*/A {}

//- /Two.java
class A {}
void main() {}
interface /*@mixed*/A {}

//- /Three.java
enum A { X }
record /*@enum_record*/A(int x) {}
void main() {}

//- /Four.java
@interface A {}
class /*@annotation*/A {}
void main() {}

//- /Five.java
class A {}
class /*@second*/A {}
interface /*@third*/A {}
void main() {}

//- /EnclosingMember.java
void main() {}
class Outer { class /*@member*/Outer {} }

//- /EnclosingLocal.java
void main() {}
class Outer { void m() { class /*@local*/Outer {} } }

//- /ExistingNested.java
void main() {}
class A { class B {} class /*@existing_nested*/B {} }

//- /ExistingLocal.java
void main() { class X {} { class /*@existing_local*/X {} } }
//? diag duplicate-variable same
//? diag duplicate-variable mixed
//? diag duplicate-variable enum_record
//? diag duplicate-variable annotation
//? diag duplicate-variable second
//? diag duplicate-variable third
//? diag duplicate-class member
//? diag duplicate-class local
//? diag duplicate-variable existing_nested
//? diag duplicate-class existing_local
//? diag exact
