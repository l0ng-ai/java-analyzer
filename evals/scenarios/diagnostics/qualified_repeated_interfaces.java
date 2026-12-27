import java.io.Serializable;
import java.util.List;
interface A extends Serializable, /*@a*/java.io.Serializable {}
abstract class B implements Serializable, /*@b*/java.io.Serializable {}
interface C extends List<String>, /*@c*/List<Integer> {}
interface D extends List<String>, /*@d*/java.util.List<String> {}
class Owner { interface I {} }
interface E extends Owner.I, /*@e*/Owner./* comment */I {}
//? diag invalid-supertype a
//? diag invalid-supertype b
//? diag invalid-supertype c
//? diag invalid-supertype d
//? diag invalid-supertype e
//? diag only invalid-supertype
