class Multiple {
    Multiple(int /*@multiple*/value) {}
    Multiple() {}
}
class Early {
    Early(int /*@early*/value) { if(value<0) return; }
}
class Generic {
    <T> Generic(T /*@generic*/value) {}
}
class Parent { int value=7; }
class Child extends Parent {
    Child(int /*@inherited*/value) {}
    int read() { return value; }
}
class Array {
    Array(int /*@array*/value[]) {}
}
class Safe<T> {
    Safe(T /*@safe*/value) {}
}
class BothThrow {
    BothThrow(int /*@bothThrow*/value) { if(value<0) throw new IllegalStateException(); else throw new IllegalArgumentException(); }
}
class Loop {
    Loop(int /*@loop*/value) { while(true){} }
}
class BlockThrow {
    BlockThrow(int /*@blockThrow*/value) { {throw new IllegalStateException();} }
}
class MayFinish {
    MayFinish(int /*@mayFinish*/value) { if(value<0) throw new IllegalStateException(); }
}
//? assist field_from_parameter multiple ; has "private int value;" ; has "this.value = value;"
//? assist field_from_parameter early ; has "private int value;" ; has "this.value = value;"
//? noassist field_from_parameter generic
//? noassist field_from_parameter inherited
//? assist field_from_parameter array ; has "private final int value[];" ; has "this.value = value;"
//? assist field_from_parameter safe ; has "private final T value;"
//? noassist field_from_parameter bothThrow
//? noassist field_from_parameter loop
//? noassist field_from_parameter blockThrow
//? assist field_from_parameter mayFinish ; has "private final int value;"
