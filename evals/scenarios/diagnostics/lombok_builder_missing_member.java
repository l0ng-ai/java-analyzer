//- /lombok/Data.java
package lombok;
public @interface Data {}
//- /lombok/Getter.java
package lombok;
public @interface Getter {}
//- /lombok/Singular.java
package lombok;
public @interface Singular { String value() default ""; }
//- /lombok/Builder.java
package lombok;
public @interface Builder {
    String builderClassName() default "";
    String builderMethodName() default "builder";
    String setterPrefix() default "";
    boolean toBuilder() default false;
    @interface Default {}
}
//- /lombok/experimental/Accessors.java
package lombok.experimental;
public @interface Accessors { String[] prefix() default {}; }
//- /lombok/experimental/SuperBuilder.java
package lombok.experimental;
public @interface SuperBuilder { boolean toBuilder() default false; }
//- /lombok/experimental/FieldDefaults.java
package lombok.experimental;
public @interface FieldDefaults { boolean makeFinal() default false; }
//- /domain/Names.java
package domain;

public interface Names { String FACTORY = "create"; }
//- /domain/Dto.java
package domain;

import java.util.List;
import lombok.Builder;
import lombok.Data;
import lombok.Singular;

@Data
@Builder(toBuilder = true)
public class Dto {
    private int age;
    private String userName;
    @Builder.Default private String city = "x";
    @Singular private List<String> tags;
}
//- /domain/Nested.java
package domain;

import lombok.Builder;
import lombok.Data;
import lombok.experimental.Accessors;
import lombok.experimental.SuperBuilder;

@Accessors(prefix = "abc")
public class Nested {
    @Data @Builder public static class In { private String abcName; }
}

@SuperBuilder
class Sibling { private int age; }
//- /domain/Base.java
package domain;

import lombok.Data;
import lombok.experimental.SuperBuilder;

@Data
@SuperBuilder(toBuilder = true)
public class Base { private long id; }
//- /domain/Kid.java
package domain;

import lombok.Data;
import lombok.experimental.SuperBuilder;

@Data
@SuperBuilder(toBuilder = true)
public class Kid extends Base {
    private int age;

    static Object generated(Kid x) {
        return x.toBuilder().$fillValuesFrom(null) == null ? Kid.KidBuilderImpl.class : null;
    }
}
//- /domain/Custom.java
package domain;

import lombok.Builder;
import lombok.Getter;

@Getter
@Builder(setterPrefix = "with")
public class Custom {
    private int age;

    public static class CustomBuilder {
        public CustomBuilder adult() { return withAge(18); }
    }
}
//- /domain/Uncertain.java
package domain;

import lombok.Builder;
import lombok.Builder.Default;
import lombok.Data;
import lombok.experimental.Accessors;
import lombok.experimental.FieldDefaults;

/** 名字不是直接写出来的，或者受没有建模的选项影响。 */
public class Uncertain {
    @Data
    @Builder(builderMethodName = Names.FACTORY)
    public static class Renamed { private int age; }

    @Data
    @Builder
    @Accessors(prefix = "m")
    public static class Prefixed { private String mName; }

    /** 构建器在外层类的注解里。 */
    @Builder(builderClassName = "Late")
    public static class Outer {
        private int age;

        public static class Late {}
    }

    @Data
    @Builder
    public static class Imported { @Default private final int age = 1; }

    @Data
    @Builder
    @FieldDefaults(makeFinal = !true)
    public static class NotFinal { private int age = 1; }
}
//- /app/Main.java
package app;

import domain.*;

class Main {
    void plain(Dto x) {
        Object a = x./*@field*/name;
        x./*@getter*/getName();
        x./*@setter*/setName("a");
        Dto.builder()./*@builder*/name("x").build();
        Dto.builder().age(1)./*@builder_chain*/name("x");
        x.toBuilder()./*@to_builder*/name("x");
        Dto./*@static_field*/MAX.toString();
        Dto y = Dto.builder().age(1).userName("u").city("c").tag("t").clearTags().build();
        Dto.DtoBuilder b = y.toBuilder();
        Object c = b.build().getTags().size() + y.getUserName() + y.getCity();
    }

    void inherited(Kid x) {
        Object a = x./*@super_field*/name;
        x./*@super_getter*/getName();
        x./*@super_setter*/setName("a");
        Kid.builder()./*@super_builder*/name("x");
        Kid.builder().age(1)./*@super_builder_chain*/name("x");
        x.toBuilder()./*@super_to_builder*/name("x");
        Kid y = Kid.builder().id(1L).age(2).build();
        Object b = y.getId() + x.getAge();
    }

    void custom(Custom x) {
        Object a = x./*@custom_field*/name;
        Custom.builder().adult().withAge(1)./*@custom_builder*/withName("x");
        Custom.builder()./*@no_prefix*/age(1);
    }

    void uncertain() {
        Uncertain.Renamed.create().age(1).build().getAge();
        Uncertain.Prefixed.builder().name("x").build().getName();
        Uncertain.Outer.builder().age(1).build();
        new Uncertain.Outer.Late().age(1);
        Uncertain.Imported.builder().age(1);
        Uncertain.NotFinal.builder().age(1);
    }

    void prefixed(Nested.In x) {
        x.getName();
    }

    void narrowed(Base.BaseBuilder<Kid, ? extends Kid.KidBuilder<?, ?>> b) {
        b.id(1L).age(2).id(3L).age(4);
    }
}
//? diag unresolved-field field
//? diag unresolved-method getter
//? diag unresolved-method setter
//? diag unresolved-method builder
//? diag unresolved-method builder_chain
//? diag unresolved-method to_builder
//? diag unresolved-field static_field
//? diag unresolved-field super_field
//? diag unresolved-method super_getter
//? diag unresolved-method super_setter
//? diag unresolved-method super_builder
//? diag unresolved-method super_builder_chain
//? diag unresolved-method super_to_builder
//? diag unresolved-field custom_field
//? diag unresolved-method custom_builder
//? diag unresolved-method no_prefix
//? diag exact
