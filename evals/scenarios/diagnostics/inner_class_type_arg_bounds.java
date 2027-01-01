import java.util.ArrayList;
import java.util.List;
import java.util.Map;

// The type arguments of an inner class of a generic class
class Outer<V> {
    class Inner<U extends Number> {}
    class Items<U extends List<V>> {}
    class Middle<W> {
        class Deep<U extends Map<W, V>> {}
        Deep<Map<W, V>> good;
        Deep</*@deepInside*/List<V>> bad;
        Inner</*@middle*/String> badInner;
    }
    class Plain {
        class Low<U extends Number> {}
    }

    Inner<Integer> good;
    Inner</*@unqualified*/String> bad;
    Inner<?> goodAny;
    Inner<? extends Integer> goodWildcard;
    Inner</*@wildcard*/? extends String> badWildcard;
    Inner</*@variable*/V> badVariable;
    Items<List<V>> goodItems;
    Items<ArrayList<V>> goodList;
    Items</*@items*/Integer> badItems;
    Object create() { return new Inner</*@create*/String>(); }
}

class UseOfInner<T, N extends Number> {
    Outer<String>.Inner<Integer> good;
    Outer<String>.Inner</*@qualified*/String> bad;
    Outer<T>.Inner<N> goodVariable;
    Outer<?>.Inner</*@anyOuter*/String> badAnyOuter;
    Outer<String>.Items<ArrayList<String>> goodItems;
    Outer<String>.Items</*@otherItems*/List<Integer>> badItems;
    Outer<String>.Middle<Integer>.Deep<Map<Integer, String>> goodDeep;
    Outer<String>.Middle<Integer>.Deep</*@deep*/Map<String, Integer>> badDeep;
    Outer<String>.Plain.Low<Integer> goodLow;
    Outer<String>.Plain.Low</*@low*/String> badLow;
    List<Outer<String>.Inner</*@nested*/String>[]> badNested;
}

class InheritsInner extends Outer<String> {
    Inner<Integer> good;
    Inner</*@inherited*/String> bad;
    Items<List<String>> goodItems;
    Items</*@inheritedItems*/List<Integer>> badItems;
    Middle<Integer>.Deep<Map<Integer, String>> goodDeep;
}

// Nothing at the type says what the type parameter of the outermost class is
class Root<X> {
    class Base<T> {
        class Item<U extends Comparable<? super T>> {}
    }
    class Middle<Y> extends Base<X> {}
}
class Leaf extends Root<String> {
    Middle<Integer>.Item<String> good;
}

// The class is a member of the type before the dot, not the one in scope
class Other<V> {
    class Node<U> {}
}
class Scope<V> {
    class Node<U extends Number> {}
    Object create(Other<V> other) { return other.new Node<String>(); }
}
//? diag type-arg-out-of-bounds deepInside
//? diag type-arg-out-of-bounds middle
//? diag type-arg-out-of-bounds unqualified
//? diag type-arg-out-of-bounds wildcard
//? diag type-arg-out-of-bounds variable
//? diag type-arg-out-of-bounds items
//? diag type-arg-out-of-bounds create
//? diag type-arg-out-of-bounds qualified
//? diag type-arg-out-of-bounds anyOuter
//? diag type-arg-out-of-bounds otherItems
//? diag type-arg-out-of-bounds deep
//? diag type-arg-out-of-bounds low
//? diag type-arg-out-of-bounds nested
//? diag type-arg-out-of-bounds inherited
//? diag type-arg-out-of-bounds inheritedItems
//? diag exact
