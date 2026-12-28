//? level 25
class AssignedNested {
    final int f;
    AssignedNested() { class Local { Local() { this(1); } Local(int x) {} } f = 1; }
}
class AssignedInitializer {
    final int f;
    { f = 1; }
    AssignedInitializer() { class Local { Local() { this(1); } Local(int x) {} } }
}
class DirectDelegate {
    final int f;
    DirectDelegate() { this(1); class Local { Local() { this(1); } Local(int x) {} } }
    DirectDelegate(int x) { f = x; }
}
class FlexibleDelegate {
    final int f;
    FlexibleDelegate() { int n = 1; this(n); }
    FlexibleDelegate(int x) { f = x; }
}
class Outer { class Base {} }
class QualifiedSuper extends Outer.Base {
    final int f;
    QualifiedSuper(Outer o) { o.super(); class Local { Local() { this(1); } Local(int x) {} } f = 1; }
}
class NestedSuper {
    final int f;
    NestedSuper() { class Local { Local() { super(); } } f = 1; }
}
//? diag none
