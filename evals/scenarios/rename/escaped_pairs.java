//- /A.java
class A { static int /*@decl*/𐐀value = 1; }
//- /B.java
class B { int read() { return A./*@use*/\uD801\uDC00value; } }
//? def use -> decl
//? refs decl = use
//? rename decl price ; has "static int price = 1;" ; has "return A.price;"
