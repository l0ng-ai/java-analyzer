//? level 25
//- /MemberClass.java
void main() {} class /*@member_class*/MemberClass {}
//- /MemberInterface.java
void main() {} interface /*@member_interface*/MemberInterface {}
//- /MemberEnum.java
void main() {} enum /*@member_enum*/MemberEnum { A }
//- /MemberRecord.java
void main() {} record /*@member_record*/MemberRecord(int n) {}
//- /MemberAnnotation.java
void main() {} @interface /*@member_annotation*/MemberAnnotation {}
//- /LocalClass.java
void main() { class /*@local_class*/LocalClass {} }
//- /LocalInterface.java
void main() { interface /*@local_interface*/LocalInterface {} }
//- /LocalRecord.java
void main() { record /*@local_record*/LocalRecord(int n) {} }
//- /LocalEnum.java
void main() { enum /*@local_enum*/LocalEnum { A } }
//- /DeepMember.java
void main() {} class Outer { class /*@deep_member*/DeepMember {} }
//- /AnonymousMember.java
void main() { Object o = new Object() { class /*@anonymous_member*/AnonymousMember {} }; }
//- /StaticLocal.java
static void main() { class /*@static_local*/StaticLocal {} }
//- /BeforeMain.java
class /*@before_main*/BeforeMain {} void main() {}
//- /Café.java
void main() {} class /*@unicode*/Café {}
//- /Main$.java
void main() {} class /*@dollar*/Main$ {}
//- /Both.java
void main() {} class /*@implicit_both*/Both { class /*@explicit_both*/Both {} }
//? diag duplicate-class member_class
//? diag duplicate-class member_interface
//? diag duplicate-class member_enum
//? diag duplicate-class member_record
//? diag duplicate-class member_annotation
//? diag duplicate-class local_class
//? diag duplicate-class local_interface
//? diag duplicate-class local_record
//? diag duplicate-class local_enum
//? diag duplicate-class deep_member
//? diag duplicate-class anonymous_member
//? diag duplicate-class static_local
//? diag duplicate-class before_main
//? diag duplicate-class unicode
//? diag duplicate-class dollar
//? diag duplicate-class implicit_both
//? diag duplicate-class explicit_both
//? diag exact
