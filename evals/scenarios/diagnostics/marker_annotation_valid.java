@interface Marker {}
abstract class Abstract implements Marker {}
interface Sub extends Marker {}
class Explicit implements Marker {
    public Class<Marker> annotationType(){return Marker.class;}
}
class Parent { public Class<Marker> annotationType(){return Marker.class;} }
class Inherited extends Parent implements Marker {}
interface DefaultMarker extends Marker {
    default Class<Marker> annotationType(){return Marker.class;}
}
class DefaultImplementation implements DefaultMarker {}
interface Other {}
class Multiple implements Marker, Other {
    public Class<Marker> annotationType(){return Marker.class;}
}
//? diag none
