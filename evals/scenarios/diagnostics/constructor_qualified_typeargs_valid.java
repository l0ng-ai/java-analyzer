//? level 21
class Outer {
    class Inner {
        <T> /*@inner_decl*/Inner(T value) {}
    }
}
class Child extends Outer.Inner {
    Child(Outer /*@outer_decl*/outer) { /*@outer_use*/outer.<String>/*@call*/super("text"); }
    Child(Outer outer, int n) { (outer).<java.util.List<String>>/*@paren*/super(null); }
    Child(Outer outer, short n) { choose(outer).<String>/*@primary*/super("x"); }
    static Outer choose(Outer o) { return o; }
    Child(Outer outer, long n) { outer./*@plain*/super("plain"); }
}
class GenericOuter<T> {
    class Inner {
        <U extends Number> /*@generic_inner_decl*/Inner(U value) {}
    }
}
class GenericChild extends GenericOuter<String>.Inner {
    GenericChild(GenericOuter<String> outer) { outer.<Integer>/*@typed_outer*/super(1); }
}
class RawChild extends GenericOuter.Inner {
    RawChild(GenericOuter outer) { outer.<String>/*@raw_outer*/super(1); }
}
class Regular {
    <T> void /*@accept_decl*/accept(T value) {}
    void use(Regular r) { r.<String>/*@accept_call*/accept("x"); }
}
//? diag none
//? def call -> inner_decl
//? def paren -> inner_decl
//? def plain -> inner_decl
//? def primary -> inner_decl
//? def typed_outer -> generic_inner_decl
//? def raw_outer -> generic_inner_decl
//? def accept_call -> accept_decl
//? def outer_use -> outer_decl
