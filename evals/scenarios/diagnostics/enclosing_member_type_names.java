class OuterClass { class /*@class_class*/OuterClass {} }
class OuterStatic { static class /*@static_class*/OuterStatic {} }
interface OuterInterface { interface /*@interface_interface*/OuterInterface {} }
enum OuterEnum { ; enum /*@enum_enum*/OuterEnum {} }
record OuterRecord() { record /*@record_record*/OuterRecord() {} }
@interface OuterAnnotation { @interface /*@annotation_annotation*/OuterAnnotation {} }
class Deep { class Middle { interface /*@deep*/Deep {} } }
class LocalMember { void f() { class Local { class /*@local_member*/LocalMember {} } } }
class Anonymous { Object o = new Object() { class /*@anon_member*/Anonymous {} }; }
enum EnumBody { A { class /*@enum_body*/EnumBody {} } }
class TopLevelControl {}
class Unrelated { class TopLevelControl {} }
class Parent { class Inherited {} }
class Child extends Parent { class Inherited {} }
class Siblings { class A { class Shared {} } class B { class Shared {} } }
class LocalControls { void a() { class Local {} } void b() { class Local {} } }
class TypeParameter { class Nested<TypeParameter> {} }
//? diag duplicate-class class_class
//? diag duplicate-class static_class
//? diag duplicate-class interface_interface
//? diag duplicate-class enum_enum
//? diag duplicate-class record_record
//? diag duplicate-class annotation_annotation
//? diag duplicate-class deep
//? diag duplicate-class local_member
//? diag duplicate-class anon_member
//? diag duplicate-class enum_body
//? diag only duplicate-class
