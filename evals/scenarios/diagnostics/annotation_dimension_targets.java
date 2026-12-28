import java.lang.annotation.*;
@interface A {}
@Target({ElementType.FIELD, ElementType.PARAMETER, ElementType.METHOD}) @interface Decl {}
@Target(ElementType.TYPE_USE) @interface TU {}
class Dimensions {
  String one @/*@field_plain*/A [];
  String two @/*@field_decl*/Decl [];
  String ret() @/*@return_dim*/A [] { return null; }
  void args(String @/*@varargs*/A ... xs) {}
  void params(String xs @/*@param_dim*/Decl []) {}
  Object arr() { return new String @/*@array_dim*/Decl [1]; }
  String good @TU [];
  String good2() @TU [] { return null; }
  void ok(String @TU ... xs) {}
  Object okarr() { return new String @TU [1]; }
}
//? diag annotation-not-applicable field_plain
//? diag annotation-not-applicable field_decl
//? diag annotation-not-applicable return_dim
//? diag annotation-not-applicable varargs
//? diag annotation-not-applicable param_dim
//? diag annotation-not-applicable array_dim
//? diag only annotation-not-applicable
//? diag exact
