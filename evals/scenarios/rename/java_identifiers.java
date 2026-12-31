//- /A.java
class A { static int /*@decl*/value = 1; }
//- /B.java
class B { int read() { return A./*@use*/v\u200Calue; } }
//? def use -> decl
//? refs decl = use
//? rename decl price ; has "static int price = 1;" ; has "return A.price;"
//? rename decl €price ; has "return A.€price;"
//? rename decl café ; has "return A.café;"
//? rename decl x² ; fails
