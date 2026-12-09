import java.util.List;

// 同一个类里两个方法的名字、形参个数相同，形参擦除之后也相同（泛型实参不同）
class SameClass {
    void f(List<String> l) {}
    void /*@same*/f(List<Integer> l) {}
}

// 原始类型和不带类型实参的参数化类型擦除之后相同
class RawVsParameterized {
    void f(List l) {}
    void /*@raw*/f(List<String> l) {}
}

class Super {
    void f(List<String> l) {}
}

// 子类声明的方法和继承来的方法擦除之后相同，又互不覆写
class Inherited extends Super {
    void /*@inherited*/f(List<Integer> l) {}
}

// 静态方法同样按擦除比较
class StaticClash {
    static void f(List<String> l) {}
    static void /*@static*/f(List<Integer> l) {}
}

// 返回类型不同也照样是 name clash
class ReturnTypes {
    List<String> f(List<String> l) { return null; }
    List<Integer> /*@returns*/f(List<Integer> l) { return null; }
}

//? diag name-clash same
//? diag name-clash raw
//? diag name-clash inherited
//? diag name-clash static
//? diag name-clash returns
//? diag exact
