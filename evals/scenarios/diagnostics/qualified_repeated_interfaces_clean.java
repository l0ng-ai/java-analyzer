import java.io.Serializable;
import java.util.List;
class Left { interface Choice {} }
class Right { interface Choice {} }
interface Both extends Left.Choice, Right.Choice {}
interface Separate extends Serializable, Cloneable {}
interface Base<T> {}
interface Extended extends Base<String> {}
interface Another extends Base<String>, Extended {}
interface A<T> {}
interface B<T> {}
interface Generic extends A<Integer>, B<Integer> {}
//? diag none
