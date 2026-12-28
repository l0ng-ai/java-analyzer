// The body of an anonymous class with a diamond is inferred again once its supertype is known.
//- /ThisInAnonymousDiamond.java
import java.util.concurrent.*;
import java.util.concurrent.atomic.*;
import java.util.function.*;

class ThisInAnonymousDiamond {
  interface Listener<R> {
    void done(R result);
    default R last() { return null; }
  }
  static void execute(Listener<String> listener) {}

  void run(ExecutorService executor, AtomicReference<Future<?>> submitted) {
    execute(new Listener<>() {
      public void done(String result) {
        submitted.getAndSet(executor.submit(this::more));
        submitted.getAndSet(executor.submit((this)::more));
        Supplier<Integer> length = this.last()::length;
        Future<Integer> size = executor.submit(() -> this.last().length());
        String wrong = /*@wrong*/this.last().length();
      }
      private void more() {}
    });
  }
}
//? diag type-mismatch wrong
//? diag exact
