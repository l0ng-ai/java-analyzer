// A call without an applicable method has no type: the calls on its result are not checked, as in javac.
//- /CallOnInapplicableCall.java
class CallOnInapplicableCall {
  interface Service {}
  static class Definition {}
  static class Builder<T extends Builder<T>> {
    T add(Service service) { return null; }
    T add(Definition definition) { return null; }
    Object build() { return null; }
  }
  static Builder<?> onPort(int port) { return null; }

  Object chained() {
    return onPort(1)
        ./*@first*/add("a")
        .add("b")
        .build();
  }
  Object valid(Service service) {
    return onPort(1).add(service).add(new Definition())./*@last*/add(1).build();
  }
}
//? diag argument-mismatch first
//? diag argument-mismatch last
//? diag exact
