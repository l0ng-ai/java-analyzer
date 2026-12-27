//- /left/Thing.java
package left;
public class Thing<T> {}
//- /right/Thing.java
package right;
public class Thing<T> {}
//- /Qualified.java
class Qualified {
    void /*@leftMethod*/take(left.Thing<String> t) {}
    void /*@rightMethod*/take(right.Thing<String> t) {}
    /** {@link #/*@rightLink*/take(right.Thing<String>)} */
    void link() {}
}
//? def rightLink -> rightMethod
//? refs rightMethod = rightLink
//? refs leftMethod =
//? rename rightMethod rightTake ; has "{@link #rightTake(right.Thing<String>)}"
//? diag none
