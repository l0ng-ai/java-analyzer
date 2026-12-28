// A method reference whose return type does not resolve still says what its parameters are.
//- /UnresolvedReferenceReturn.java
import java.util.concurrent.*;
import java.util.function.*;

class UnresolvedReferenceReturn {
  record Response(long id) {}
  static <T> T unwrap(Callable<T> result) { return null; }
  static /*@missing*/Missing toModel(Response response) { return null; }
  static <B, H> CompletableFuture<Object> execute(Supplier<CompletableFuture<B>> method, Function<B, H> mapper) {
    return null;
  }

  Object change(CompletableFuture<Callable<Response>> change) {
    return execute(
        () -> change.thenApply(UnresolvedReferenceReturn::unwrap), UnresolvedReferenceReturn::toModel);
  }
}
//? diag unresolved-type missing
//? diag exact
