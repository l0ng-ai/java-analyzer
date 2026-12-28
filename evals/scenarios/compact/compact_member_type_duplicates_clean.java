//? level 25
//- /First.java
int A;
void A() {}
class A {}
interface B {}
enum C { X }
record D(int x) {}
@interface E {}
void main() { class A {} }

//- /Second.java
class A { class X {} void m() { class X {} } }
class B { class X {} }
void main() {}

//? diag none
