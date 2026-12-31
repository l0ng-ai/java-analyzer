import java.io.IOException;
import java.util.concurrent.Callable;
import java.util.concurrent.CyclicBarrier;
import java.util.concurrent.ExecutorService;

class Main {
    interface Task<T, E extends Throwable> {
        T run() throws E;
    }

    static <T, E extends Throwable> T execute(Task<T, E> task) throws E {
        return task.run();
    }

    static <T, E extends Throwable> T execute(Task<T, E> task, Runnable last) throws E {
        return task.run();
    }

    static <T, E extends Throwable> T execute(Task<T, E> task, String name) throws E {
        return task.run();
    }

    static class Job {
        Job(Runnable r) {}

        Job(Callable<String> c) {}
    }

    volatile boolean stopped;

    static void io() throws IOException {}

    void threads(CyclicBarrier barrier) {
        new Thread(() -> {
            barrier./*@thread*/await();
        }, "worker").start();
        new Job(() -> {
            /*@job*/io();
        });
    }

    void submits(ExecutorService executor, boolean done) {
        executor.submit(() -> {
            while (!stopped) {
                try {
                    Thread./*@loop*/sleep(1);
                } finally {
                }
            }
        });
        executor.submit(() -> /*@expression*/io());
        executor.submit(() -> {
            if (done) return;
            Callable<String> nested = () -> {
                io();
                return "";
            };
            /*@after*/io();
        });
        executor.submit(() -> {
            executor.submit(() -> {
                /*@nested*/io();
            });
            return 1;
        });
    }

    String inferred() {
        return /*@inferred*/execute(() -> {
            io();
            return "";
        });
    }

    int overloaded() {
        return /*@overloaded*/execute(() -> {
            io();
            return 1;
        }, "name");
    }

    static <T extends Throwable> void variable(Throwable t) {
        throw /*@variable*/(T) t;
    }

    void pattern(Throwable t) {
        if (t instanceof Exception e) {
            throw /*@pattern*/e;
        }
    }
}
//? diag unhandled-exception thread
//? diag unhandled-exception job
//? diag unhandled-exception loop
//? diag unhandled-exception expression
//? diag unhandled-exception after
//? diag unhandled-exception nested
//? diag unhandled-exception inferred
//? diag unhandled-exception overloaded
//? diag unhandled-exception variable
//? diag unhandled-exception pattern
//? diag only unhandled-exception
//? diag exact
//? assist add_throws variable ; has "variable(Throwable t) throws T {"
//? noassist surround_with_try_catch variable
//? assist surround_with_try_catch pattern ; has "catch (Exception e1) {" ; has "throw new RuntimeException(e1);"
//? assist surround_with_try_catch job ; has "catch (IOException e) {"
