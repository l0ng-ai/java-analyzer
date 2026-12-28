//? level 21
class Base {
    <T> /*@base_decl*/Base(T value) {}
}
class Main extends Base {
    Main() { <String>/*@super_call*/super("text"); }
    Main(int i) { <String>/*@this_call*/this("text"); }
    Main(char c) { <java.util.List<String>>/*@nested_call*/this(null); }
    <T> /*@main_decl*/Main(T value) { <T>/*@generic_super*/super(value); }
}
class NonGeneric {
    /*@plain_decl*/NonGeneric() {}
}
class NonGenericChild extends NonGeneric {
    NonGenericChild() { <String>/*@plain_super*/super(); }
}
//? diag none
//? def super_call -> base_decl
//? def this_call -> main_decl
//? def nested_call -> main_decl
//? def generic_super -> base_decl
//? def plain_super -> plain_decl
