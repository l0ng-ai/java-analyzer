import java.util.Map;
import java.util.List;
class Example {
    void /*@two*/take(Map<String,Integer> m, Integer n) {}
    void /*@one*/take(Map<String,Integer> m) {}
    void /*@array*/take(Map<String,List<Item>>[] m) {}
    /** See {@link #/*@generic*/take(java.util.Map<java.lang.String, java.lang.Integer>)}. */
    void sample() {}
    /** See {@link #/*@plain*/take(java.util.Map, java.lang.Integer)}. */
    void control() {}
    /** @see #/*@nested*/take(Map<String,List</*@itemReference*/Item>>[] items) */
    void nested() {}
}
class /*@item*/Item {}
//? def generic -> one
//? def plain -> two
//? def nested -> array
//? def itemReference -> item
//? refs one = generic
//? refs two = plain
//? refs array = nested
//? rename one mapped ; has "{@link #mapped(java.util.Map<java.lang.String, java.lang.Integer>)}" ; has "{@link #take(java.util.Map, java.lang.Integer)}"
//? diag none
