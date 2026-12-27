import java.util.*;
class ExplicitNested {
    static class Box<T> { Box(T t){} static <T> Box<T> of(T t){return new Box<>(t);} }
    static <T> List<T> pair(T a,T b){return List.of(a,b);}
    static Box<Number> wide=Box.of(1);
    static Box<Integer> fixed=Box.of(1);
    void bad(){
        List<Box<Number>> x=/*@bad1*/pair(Box.<Integer>of(1),wide);
        List<Box<Number>> y=/*@bad2*/pair(Box.<Integer>of(1),Box.<Number>of(1));
        List<Box<Integer>> z=/*@bad3*/pair(Box.<Number>of(1),Box.<Integer>of(1));
        List<Box<Integer>> w=/*@bad4*/pair(Box.<Number>of(1),new Box<>(1));
    }
    void good(){
        List<Box<Number>> x=pair(Box.<Number>of(1),wide);
        List<Box<Integer>> y=pair(Box.<Integer>of(1),fixed);
        List<Box<Object>> z=pair(Box.<Object>of(1),Box.<Object>of("x"));
        List<Box<? extends Number>> w=pair(Box.<Number>of(1),Box.<Integer>of(1));
    }
}
//? diag type-mismatch bad1
//? diag type-mismatch bad2
//? diag type-mismatch bad3
//? diag type-mismatch bad4
//? diag exact
