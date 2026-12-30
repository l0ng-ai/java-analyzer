//- /lombok.config
lombok.accessors.capitalization = beanspec
//- /app/basic/lombok.config
clear lombok.accessors.capitalization
//- /lombok/Getter.java
package lombok;
public @interface Getter {}
//- /lombok/Setter.java
package lombok;
public @interface Setter {}
//- /lombok/With.java
package lombok;
public @interface With {}
//- /lombok/AllArgsConstructor.java
package lombok;
public @interface AllArgsConstructor {}
//- /lombok/Builder.java
package lombok;
public @interface Builder { String setterPrefix() default ""; }
//- /app/Bean.java
package app;
import lombok.Getter;
import lombok.Setter;
import lombok.With;
import lombok.AllArgsConstructor;
import lombok.Builder;
@Getter @Setter @With @AllArgsConstructor @Builder(setterPrefix = "set")
public class Bean {
    private String /*@field*/uShaped;
}
//- /app/Custom.java
package app;
import lombok.Builder;
@Builder(setterPrefix = "assign")
public class Custom {
    private String /*@custom_field*/uShaped;
}
//- /app/basic/Basic.java
package app.basic;
import lombok.Getter;
import lombok.Setter;
import lombok.With;
import lombok.AllArgsConstructor;
@Getter @Setter @With @AllArgsConstructor
public class Basic {
    private String /*@basic_field*/uShaped;
}
//- /app/Use.java
package app;
import app.basic.Basic;
class Use {
    void run(Bean bean, Basic basic) {
        bean./*@getter*/getuShaped();
        bean./*@setter*/setuShaped("x");
        bean./*@wither*/withuShaped("y");
        Bean.builder()./*@builder*/setuShaped("z").build();
        Custom.builder()./*@custom*/assignuShaped("z").build();
        basic./*@basic*/getUShaped();
        basic.setUShaped("x");
        basic.withUShaped("y");
    }
}
//? diag exact
//? complete getter has getuShaped setuShaped withuShaped
//? complete getter lacks getUShaped setUShaped withUShaped
//? complete builder has setuShaped
//? complete builder lacks setUShaped
//? complete basic has getUShaped setUShaped withUShaped
//? complete basic lacks getuShaped setuShaped withuShaped
//? rename field xValue ; has "private String xValue;" ; has "bean.getxValue()" ; has "bean.setxValue(\"x\")" ; has "bean.withxValue(\"y\")" ; has "builder().setxValue(\"z\")" ; has "basic.getUShaped()"
//? rename getter getxValue ; has "private String xValue;" ; has "bean.getxValue()" ; has "bean.setxValue(\"x\")" ; has "bean.withxValue(\"y\")" ; has "builder().setxValue(\"z\")"
//? rename getter getURL ; has "private String URL;" ; has "bean.getURL()" ; has "bean.setURL(\"x\")" ; has "bean.withURL(\"y\")" ; has "builder().setURL(\"z\")"
//? rename basic_field xValue ; has "private String xValue;" ; has "basic.getXValue()" ; has "basic.setXValue(\"x\")" ; has "basic.withXValue(\"y\")" ; has "bean.getuShaped()"
//? usages field declare = field:unknown:field getter setter wither builder
//? complete custom has assignuShaped
//? complete custom lacks assignUShaped
//? rename custom_field xValue ; fails
