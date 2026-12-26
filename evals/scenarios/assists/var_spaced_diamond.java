import java.util.ArrayList;
import java.lang.annotation.*;
@Target(ElementType.TYPE_USE) @interface TypeMarker {}
@Target(ElementType.LOCAL_VARIABLE) @interface LocalMarker {}
class Main {
    String spaced() {
        /*@spaced*/ArrayList<String> values = new ArrayList< >();
        values.add("x");
        return values.get(0);
    }
    String commented() {
        /*@commented*/ArrayList<String> values = new ArrayList</*type*/>();
        values.add("x");
        return values.get(0);
    }
    String plain() {
        /*@plain*/ArrayList<String> values = new ArrayList<String>();
        values.add("x");
        return values.get(0);
    }
    String annotated() {
        @TypeMarker /*@annotated*/String value = "x";
        return value;
    }
    String localOnly() {
        @LocalMarker /*@localOnly*/String value = "x";
        return value;
    }
    String jdkLocalAnnotation() {
        @SuppressWarnings("unchecked") /*@jdkLocal*/ArrayList<String> values = new ArrayList<String>();
        values.add("x");
        return values.get(0);
    }
    String qualifiedJdkLocalAnnotation() {
        @java.lang.SuppressWarnings("unchecked") /*@jdkQualified*/ArrayList<String> values = new ArrayList<String>();
        values.add("x");
        return values.get(0);
    }
    void nested() {
        /*@nested*/ArrayList<@TypeMarker String> values = new ArrayList<String>();
    }

}
class Shadowed {
    @Target(ElementType.TYPE_USE) @interface SuppressWarnings { String value(); }
    String notJdkAnnotation() {
        @SuppressWarnings("unchecked") /*@shadowed*/String value = "x";
        return value;
    }
}
//? assist replace_type_with_var jdkLocal ; has "@SuppressWarnings(\"unchecked\") var values"
//? assist replace_type_with_var jdkQualified ; has "@java.lang.SuppressWarnings(\"unchecked\") var values"
//? noassist replace_type_with_var shadowed
//? noassist replace_type_with_var spaced
//? noassist replace_type_with_var commented
//? assist replace_type_with_var plain ; has "var values = new ArrayList<String>();"
//? noassist replace_type_with_var annotated
//? assist replace_type_with_var localOnly ; has "@LocalMarker var value"
//? noassist replace_type_with_var nested
