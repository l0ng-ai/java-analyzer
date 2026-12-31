import java.io.IOException;
import java.util.concurrent.Callable;
import java.util.concurrent.ExecutorService;
import java.util.function.Supplier;

class Main {
    static final boolean FOREVER = true;

    interface Action {
        void run() throws IOException;
    }

    interface Task<E extends Throwable> {
        void run() throws E;
    }

    static <E extends Throwable> void execute(Task<E> task) throws E {
        task.run();
    }

    static void go(Action a) {}

    static void go(Supplier<String> s) {}

    static void named(String name, Runnable r) {}

    static void named(Integer id, Action a) {}

    static void several(Action... actions) {}

    static void several(int n, Runnable r) {}

    static void io() throws IOException {}

    static int value() throws IOException {
        return 1;
    }

    // the lambdas are Callables
    void callables(ExecutorService executor, boolean flag) {
        executor.submit(() -> {
            io();
            return null;
        });
        executor.submit(() -> value());
        executor.submit(Main::value);
        executor.submit(() -> {
            throw new IOException();
        });
        executor.submit(() -> {
            while (FOREVER) {
                io();
            }
        });
        executor.submit(flag ? () -> value() : () -> 2);
        executor.submit((Callable<Integer>) () -> value());
    }

    void overloads() {
        go(() -> io());
        go(() -> {
            io();
        });
        named(1, () -> io());
        several(() -> io(), () -> io());
    }

    void inferred(ExecutorService executor) throws IOException {
        execute(() -> io());
        execute(() -> execute(() -> io()));
    }

    void handled(ExecutorService executor) {
        execute(() -> {
            throw new IllegalStateException();
        });
        execute(() -> executor.submit(() -> value()));
        try {
            execute(() -> io());
        } catch (IOException e) {
        }
    }

    static <T extends Throwable> void variable(Throwable t) throws T {
        throw (T) t;
    }

    static <T extends RuntimeException, S extends T> void unchecked(Throwable t) {
        throw (S) t;
    }

    void pattern(Throwable t) throws IOException {
        if (t instanceof IOException e) {
            throw e;
        }
        if (t instanceof RuntimeException e) {
            throw e;
        }
    }
}
//? diag none
