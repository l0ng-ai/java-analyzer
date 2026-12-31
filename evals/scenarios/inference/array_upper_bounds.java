// The least upper bound of arrays is an array of the bound of their elements; next to another type an
// array counts as Object & Serializable & Cloneable (JLS 4.10.4).
//- /zoo/Bounds.java
package zoo;

import java.io.Serializable;
import java.util.List;

class Animal { void /*@eat*/eat() {} }
class Dog extends Animal {}
class Cat extends Animal {}

interface Shape {}
interface Mark {}
class Left implements Shape, Mark {}
class Right implements Shape, Mark {}

class Bounds {
    static <E, F extends E> void rows(E[] a, F[] b) {}
    static <T> T pick(T a, T b) { return a; }
    static <E, F extends E> E both(E a, F b) { return a; }
    @SafeVarargs static <T> List<T> list(T... items) { return List.of(items); }

    void valid(boolean flag) {
        both("s", new int[0]);
        both(new Dog[0], new Cat[0]);
        both(1, new Dog[0]);
        both(pick(new Left[0], new Right[0])[0], 1);
        rows(pick(new Left[0], new Right[0]), new Integer[0]);
        Animal[] animals = pick(new Dog[0], new Cat[0]);
        Animal[][] nested = pick(new Dog[0][], new Cat[0][]);
        Object[] mixed = pick(new Dog[0][], new Cat[0]);
        Object[] rows = pick(new int[0][], new String[0]);
        /*@values*/var values = pick(new Integer[0], new String[0]);
        /*@listed*/var listed = list(1, "s");
        Serializable one = pick(1, new int[0]);
        Cloneable two = pick(new int[0], new long[0]);
        List<Object> objects = list("s", new int[0]);
        /*@pickedVar*/var /*@picked*/picked = pick(new Dog[0], new Cat[0]);
        var /*@chosen*/chosen = flag ? new Dog[0] : new Cat[0];
        var /*@primitives*/primitives = pick(new int[0], new long[0]);
        Class<? extends Serializable> type = primitives.getClass();
        Class<? extends Serializable[]> elements = pick(new String[0], new Integer[0]).getClass();
        Class<? extends Serializable> boxed = pick("s", 1).getClass();
        interface Local {}
        class First implements Local, Serializable {}
        class Second implements Local, Serializable {}
        Class<? extends Local> local = pick(new First(), new Second()).getClass();
        Object extracted = /*@from*/pick(new Left[0], new Right[0])/*@to*/;
        picked[0]./*@pickedEat*/eat();
        for (var animal : list(new Dog[0], new Cat[0]).get(0)) animal./*@listedEat*/eat();
    }

    void invalid() {
        pick(new Dog[0], new Cat[0])[0]./*@bark*/bark();
        int a = pick(1, new int[0])./*@mixedLength*/length;
        int b = pick(new int[0], new long[0])./*@primitiveLength*/length;
        Dog[] dogs = /*@dogs*/pick(new Dog[0], new Cat[0]);
        Cloneable text = /*@text*/pick("s", new int[0]);
    }
}
//? hover picked ~ "Animal[]"
//? hover chosen ~ "Animal[]"
//? noassist replace_var_with_type values
//? noassist replace_var_with_type listed
//? assist replace_var_with_type pickedVar ; has "Animal[] picked"
//? assist extract_variable from to ; has "var pick = pick(new Left[0], new Right[0]);"
//? hover primitives ~ "Serializable & Cloneable"
//? def pickedEat -> eat
//? def listedEat -> eat
//? diag unresolved-method bark
//? diag unresolved-field mixedLength
//? diag unresolved-field primitiveLength
//? diag type-mismatch dogs
//? diag type-mismatch text
//? diag exact
