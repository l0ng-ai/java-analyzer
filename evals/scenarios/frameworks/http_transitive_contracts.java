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
//- /org/springframework/web/bind/annotation/RequestParam.java
package org.springframework.web.bind.annotation;
public @interface RequestParam { String value() default ""; }
//- /p/Root.java
package p;
import org.springframework.web.bind.annotation.*;
public interface Root<T> {
 @GetMapping("/trans/root") String /*@apiRoot*/read(@RequestParam("value") T value);
 @GetMapping("/trans/fixed") String /*@apiFixed*/read(@RequestParam("value") int value);
 @GetMapping("/trans/old") String override(@RequestParam("value") T value);
 @GetMapping("/trans/unannotated") String /*@apiPlain*/plain(@RequestParam("value") T value);
}
//- /p/Middle.java
package p;
import org.springframework.web.bind.annotation.*;
public interface Middle<U> extends Root<U> {
 @Override @GetMapping("/trans/new") String /*@apiNew*/override(@RequestParam("value") U value);
}
//- /p/Left.java
package p;
public interface Left<X> extends Middle<X> {}
//- /p/Right.java
package p;
public interface Right<X> extends Middle<X> {}
//- /p/Diamond.java
package p;
public interface Diamond extends Left<String>, Right<String> {}
//- /p/Controller.java
package p;
import org.springframework.web.bind.annotation.*;
@RestController public class Controller implements Diamond {
 public String /*@srvRoot*/read(String value){return "string";}
 public String /*@srvFixed*/read(int value){return "int";}
 public String /*@srvNew*/override(String value){return "override";}
 public String /*@srvPlain*/plain(String value){return "plain";}
}
//- /p/Client.java
package p;
import org.springframework.cloud.openfeign.FeignClient;
@FeignClient("svc") public interface Client extends Left<String> {}
//- /p/DiamondClient.java
package p;
import org.springframework.cloud.openfeign.FeignClient;
@FeignClient("svc") public interface DiamondClient extends Diamond {}
//- /p/Calls.java
package p;
public class Calls { String read(Client c){return c./*@callRoot*/read("x");} String fixed(Client c){return c./*@callFixed*/read(1);} String changed(Client c){return c./*@callNew*/override("x");} }
//? symbol "/trans/root" "GET /trans/root" srvRoot
//? symbol "/trans/fixed" "GET /trans/fixed" srvFixed
//? symbol "/trans/new" "GET /trans/new" srvNew
//? symbol "/trans/unannotated" "GET /trans/unannotated" srvPlain
//? refs srvRoot = apiRoot callRoot
//? refs srvFixed = apiFixed callFixed
//? refs srvNew = apiNew callNew
//? refs srvPlain = apiPlain
//? diag none
