import java.lang.annotation.Repeatable;
@Repeatable(As.class) @interface A { int value(); }
@interface As { A[] value(); }
@A(1) @A(2) /*@after*/@As({@A(3)}) class Invalid1 {}
/*@before*/@As({@A(3)}) @A(1) @A(2) class Invalid2 {}
@A(1) @As({@A(2)}) class Valid1 {}
@A(1) @A(2) class Valid2 {}
@As({@A(1),@A(2)}) class Valid3 {}
class Members {
    @A(1) @A(2) /*@field*/@As({}) int bad;
    @A(1) @As({}) int good;
}
//? diag invalid-annotation after
//? diag invalid-annotation before
//? diag invalid-annotation field
//? diag exact
