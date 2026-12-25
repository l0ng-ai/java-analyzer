import java.io.FileNotFoundException;
import java.io.IOException;
import java.sql.SQLException;

class Main {
    interface Reader { void run() throws IOException; }
    interface Finder { void run() throws FileNotFoundException, SQLException; }
    interface Quiet { void run(); }

    // A call throws only what every declaration of the method allows, in any order.
    interface QuietReader extends Reader, Quiet {}
    interface ReaderQuiet extends Quiet, Reader {}
    interface FinderReader extends Reader, Finder {}
    static abstract class Base { public abstract void run() throws IOException; }

    void none(QuietReader a, ReaderQuiet b) {
        a.run();
        b.run();
        Runnable r = () -> a.run();
        try {
            a.run();
        } catch (/*@never*/IOException e) {
        }
    }

    <T extends Reader & Quiet, U extends Base & Quiet> void typeVariables(T t, U u, Object o) {
        t.run();
        u.run();
        ((Reader & Quiet) o).run();
    }

    <T extends Reader & Finder> void narrower(FinderReader a, T t) {
        a./*@narrower*/run();
        t./*@narrower_variable*/run();
        try {
            a.run();
            t.run();
        } catch (FileNotFoundException e) {
        }
        try {
            a.run();
        } catch (FileNotFoundException e) {
        } catch (/*@sql*/SQLException e) {
        }
    }

    // An override replaces the declaration it overrides; the unrelated one still counts.
    interface Loud { void run() throws Exception; }
    interface LoudReader extends Loud { @Override void run() throws IOException; }
    interface Both extends Loud, Finder, LoudReader {}

    void overridden(Both b) throws FileNotFoundException {
        b.run();
    }

    // The functional interface method throws what all its declarations allow.
    static void find() throws FileNotFoundException {}
    static void read() throws IOException {}
    FinderReader fits = () -> find();
    FinderReader wide = () -> /*@wide*/read();

    // Type parameters: of the interface, of the method, and thrown ones.
    interface Task<X, E extends Exception> { void call(X x) throws E; }
    interface Step<Y> { void call(Y y) throws FileNotFoundException; }
    interface Job<Z> extends Task<Z, IOException>, Step<Z> {}
    interface First { <X> void go(X x) throws IOException; }
    interface Second { <Y> void go(Y y); }
    interface Generic extends First, Second {}

    void generic(Job<String> job, Generic g) {
        job./*@job*/call("");
        try {
            job.call("");
        } catch (FileNotFoundException e) {
        }
        g.go(1);
    }

    interface Thrower<E extends Exception> { void run() throws E; }

    interface Input extends AutoCloseable { @Override void close() throws IOException; }
    interface Silent extends AutoCloseable { @Override void close(); }
    interface Stream extends Input, Silent {}

    <T extends Input & Silent> void resources(Stream s, T t) {
        try (Stream x = s; T y = t; t) {
        }
    }

    <T extends AutoCloseable & Input> void lastBound(T t) throws IOException {
        try (t) {
        }
    }

    <T extends Silent & Input> void neverClosing(T t) {
        try (t) {
        } catch (/*@close*/IOException e) {
        }
    }

    // Declarations that a call does not select together, or that erase to other exceptions.
    interface Open { <E extends Exception> void run() throws E; }
    interface OpenReader extends Reader, Open {}
    interface Texts { void all(String... texts) throws IOException; }
    interface Array { void all(String[] texts); }
    interface Lists extends Texts, Array {}
    interface Any { void run() throws Exception; }
    interface Raw<T> extends Any, Thrower<IOException> {}
    static abstract class Closer<E extends Exception> implements AutoCloseable {
        @Override public abstract void close() throws E;
    }
    interface Default { default void close() {} }
    static abstract class Mixed extends Closer<Exception> implements Default, Input {}

    @SuppressWarnings("rawtypes")
    void separate(OpenReader open, Lists lists, Raw raw) throws Exception {
        try {
            open.run();
        } catch (IOException e) {
        }
        try {
            lists.all("a", "b");
        } catch (IOException e) {
        }
        try {
            raw.run();
        } catch (SQLException e) {
        }
    }

    void defaultWins(Mixed mixed) {
        try (mixed) {
        }
    }
}
//? diag unhandled-exception narrower
//? diag unhandled-exception narrower_variable
//? diag unhandled-exception wide
//? diag unhandled-exception job
//? diag exception-never-thrown never
//? diag exception-never-thrown sql
//? diag exception-never-thrown close
//? diag exact
