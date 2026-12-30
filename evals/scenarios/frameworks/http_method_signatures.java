//- /org/springframework/web/bind/annotation/RequestMapping.java
package org.springframework.web.bind.annotation;
public @interface RequestMapping { String[] value() default {}; String[] path() default {}; }
//- /org/springframework/web/bind/annotation/GetMapping.java
package org.springframework.web.bind.annotation;
public @interface GetMapping { String[] value() default {}; String[] path() default {}; }
//- /org/springframework/web/bind/annotation/RestController.java
package org.springframework.web.bind.annotation;
public @interface RestController {}
//- /org/springframework/cloud/openfeign/FeignClient.java
package org.springframework.cloud.openfeign;
public @interface FeignClient { String value() default ""; String name() default ""; String path() default ""; String url() default ""; }
//- /org/springframework/web/bind/annotation/PostMapping.java
package org.springframework.web.bind.annotation;
public @interface PostMapping { String[] value() default {}; String[] path() default {}; }
//- /p/Api.java
package p;
import org.springframework.web.bind.annotation.*;
public interface Api<T> {
 @GetMapping("/sig/int") String /*@apiInt*/find(int n);
 @GetMapping("/sig/text") String /*@apiText*/find(String s);
 @GetMapping("/sig/generic") String /*@apiGeneric*/generic(T t);
 @GetMapping("/sig/fixed") String /*@apiFixed*/generic(int n);
 @GetMapping("/sig/varargs") String /*@apiArray*/many(String... values);
 @GetMapping("/sig/array-int") String /*@apiArrayInt*/many(int[] values);
}
//- /p/Controller.java
package p;
import org.springframework.web.bind.annotation.*;
@RestController public class Controller implements Api<String> {
 public String /*@srvInt*/find(int n) { return "int"; }
 public String /*@srvText*/find(String s) { return "text"; }
 public String find(long n) { return "unmapped"; }
 public String /*@srvGeneric*/generic(String t) { return "generic"; }
 public String /*@srvFixed*/generic(int n) { return "fixed"; }
 public String generic(long n) { return "unmapped"; }
 public String /*@srvArray*/many(String[] values) { return "varargs"; }
 public String /*@srvArrayInt*/many(int[] values) { return "array"; }
}
//- /p/Base.java
package p;
import org.springframework.web.bind.annotation.*;
public abstract class Base<T> {
 @GetMapping("/base-int") public String get(int n) { return "int"; }
 @GetMapping("/base-text") public String /*@baseRef*/get(String s) { return "text"; }
 @GetMapping("/base-generic") public String generic(T t) { return "generic"; }
 @GetMapping("/base-fixed") public String /*@baseFixed*/generic(int n) { return "fixed"; }
}
//- /p/Child.java
package p;
import org.springframework.web.bind.annotation.*;
@RestController @RequestMapping("/sig/child") public class Child extends Base<String> {
 @Override @PostMapping("/own-int") public String /*@ownInt*/get(int n) { return "new"; }
 @Override public String /*@ownGeneric*/generic(String t) { return "new generic"; }
 public String get(long n) { return "unmapped"; }
}
//- /p/Client.java
package p;
import org.springframework.cloud.openfeign.FeignClient;
@FeignClient("service") public interface Client extends Api<String> {}
//- /p/Calls.java
package p;
public class Calls {
 String intCall(Client c) { return c./*@callInt*/find(1); }
 String strCall(Client c) { return c./*@callText*/find("x"); }
 String genericCall(Client c) { return c./*@callGeneric*/generic("x"); }
 String fixedCall(Client c) { return c./*@callFixed*/generic(1); }
}
//- /p/RawApi.java
package p;
import org.springframework.web.bind.annotation.GetMapping;
interface RawApi<T> {
    @GetMapping("/sig/raw") String raw(T value);
    @GetMapping("/sig/erased-method") <T extends Number> String erased(T value);
}
//- /p/RawController.java
package p;
import org.springframework.web.bind.annotation.RestController;
@RestController class RawController implements RawApi {
    public String /*@rawImpl*/raw(Object value) { return ""; }
    public String /*@erasedImpl*/erased(Number value) { return ""; }
}
//- /p/AccessBase.java
package p;
import org.springframework.web.bind.annotation.GetMapping;
abstract class AccessBase {
    @GetMapping("/private") private String /*@privateBase*/hidden(int n) { return ""; }
    @GetMapping("/protected") protected String protectedMethod(int n) { return ""; }
}
//- /p/AccessChild.java
package p;
import org.springframework.web.bind.annotation.*;
@RestController @RequestMapping("/sig/access") class AccessChild extends AccessBase {
    public String hidden(int n) { return ""; }
    @Override protected String /*@protectedImpl*/protectedMethod(int n) { return ""; }
}
//? symbol "/sig/int" "GET /sig/int" srvInt
//? symbol "/sig/text" "GET /sig/text" srvText
//? symbol "/sig/generic" "GET /sig/generic" srvGeneric
//? symbol "/sig/fixed" "GET /sig/fixed" srvFixed
//? symbol "/sig/varargs" "GET /sig/varargs" srvArray
//? symbol "/sig/array-int" "GET /sig/array-int" srvArrayInt
//? symbol "/sig/child/base-generic" "GET /sig/child/base-generic" ownGeneric
//? symbol "/sig/child/base-fixed" "GET /sig/child/base-fixed" baseFixed
//? symbol "/sig/child/base-text" "GET /sig/child/base-text" baseRef
//? symbol "/sig/child/own-int" "POST /sig/child/own-int" ownInt
//? refs srvInt = apiInt callInt
//? refs srvText = apiText callText
//? refs srvGeneric = apiGeneric callGeneric
//? refs srvFixed = apiFixed callFixed
//? symbol "/sig/raw" "GET /sig/raw" rawImpl
//? symbol "/sig/erased-method" "GET /sig/erased-method" erasedImpl
//? symbol "/sig/access/private" "GET /sig/access/private" privateBase
//? symbol "/sig/access/protected" "GET /sig/access/protected" protectedImpl
//? diag none
