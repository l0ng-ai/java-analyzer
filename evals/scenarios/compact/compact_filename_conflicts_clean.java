//? level 25
//- /Other.java
void main() { class Main {} }
class Box { class Main {} }
//- /main.java
void main() {}
class Main {}
//- /Ordinary.java
class Ordinary { void f() { class Main {} } }
//- /Sibling.java
class First { void f() { class Sibling {} } }
class Sibling {}
//- /Scopes.java
int Scopes = 1;
void Scopes() {}
void main() { int Scopes = 2; { class Other {} } { class Other {} } }
//? diag none
