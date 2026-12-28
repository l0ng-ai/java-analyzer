@interface Marker {}
class /*@bad*/Missing implements Marker {}
class Outer {
    class /*@nested*/MissingNested implements Marker {}
    void m(){ class /*@local*/MissingLocal implements Marker {} }
}
//? diag missing-implementation bad
//? diag missing-implementation nested
//? diag missing-implementation local
//? diag exact
