import java.io.FileNotFoundException;
import java.io.IOException;

class Main {
    static class Plain { public void run() throws IOException {} }
    // Redeclared abstract: a call to Both.run() still does not select Narrow.run(). javac also
    // rejects Both, because Plain.run() cannot implement Narrow.run().
    abstract static class Redeclared extends Plain { @Override public abstract void run() throws IOException; }
    interface Narrow { void run() throws FileNotFoundException; }
    abstract static class Both extends Redeclared implements Narrow {}

    void call(Both both) throws FileNotFoundException {
        both./*@call*/run();
    }
}
//? diag unhandled-exception call
//? diag exact
