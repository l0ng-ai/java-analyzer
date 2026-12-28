// A constructor reference to an inner class that a superclass declares: the subclass has the enclosing
// instance (JLS 15.9.2, 15.13.3).
//- /InheritedInnerClassReference.java
import java.util.*;
import java.util.function.*;
import java.util.stream.*;

class InheritedInnerClassReference extends InnerOwner {
  List<Inner> stream(Set<String> names) {
    return names.stream().map(Inner::new).collect(Collectors.toList());
  }
  Function<String, Inner> field = Inner::new;
  class Nested {
    Function<String, Inner> nested() { return Inner::new; }
  }
  static Function<String, Inner> method() { return /*@method*/Inner::new; }
  static Function<String, Inner> constant = /*@constant*/Inner::new;
}
class InnerOwner {
  protected class Inner { Inner(String name) { } }
}
class Unrelated {
  Function<String, InnerOwner.Inner> none() { return /*@unrelated*/InnerOwner.Inner::new; }
}
//? diag type-mismatch method
//? diag type-mismatch constant
//? diag type-mismatch unrelated
//? diag exact
