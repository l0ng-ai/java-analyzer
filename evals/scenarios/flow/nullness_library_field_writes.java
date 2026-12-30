//- /org/jspecify/annotations/NonNull.java lib:api
package org.jspecify.annotations;
import java.lang.annotation.*;
@Retention(RetentionPolicy.RUNTIME)
@Target(ElementType.TYPE_USE)
public @interface NonNull {}
//- /org/jspecify/annotations/Nullable.java lib:api
package org.jspecify.annotations;
import java.lang.annotation.*;
@Retention(RetentionPolicy.RUNTIME)
@Target(ElementType.TYPE_USE)
public @interface Nullable {}
//- /org/jetbrains/annotations/NotNull.java lib:api
package org.jetbrains.annotations;
import java.lang.annotation.*;
@Retention(RetentionPolicy.CLASS)
@Target({ElementType.FIELD, ElementType.TYPE_USE})
public @interface NotNull { String value() default ""; }
//- /fake/NonNull.java lib:api
package fake;
import java.lang.annotation.*;
@Retention(RetentionPolicy.RUNTIME)
@Target(ElementType.TYPE_USE)
public @interface NonNull {}
//- /javax/annotation/Nonnull.java lib:api
package javax.annotation;
import java.lang.annotation.*;
@Retention(RetentionPolicy.RUNTIME)
@Target(ElementType.FIELD)
public @interface Nonnull { boolean conditional() default true; }
//- /lib/Api.java lib:api
package lib;
import java.util.List;
import org.jspecify.annotations.NonNull;
import org.jspecify.annotations.Nullable;
import org.jetbrains.annotations.NotNull;
public class Api<T> {
    public @NonNull String required = "";
    public static @NotNull String shared = "";
    public @NotNull("message") String documented = "";
    public @NonNull T generic;
    public @NonNull List<@Nullable String> list;
    public @Nullable String optional;
    public String unspecified;
    public @fake.NonNull String fake;
    public @javax.annotation.Nonnull(conditional=false) String conditional;
    public @NonNull @Nullable String contradictory;
    public @NonNull @fake.NonNull String mixed;
    public List<@NonNull String> element;
    public @NonNull String[] arrayElement;
    public String @NonNull [] arrayReference;
    public class Inner {
        public @NonNull String value;
    }
    public @NonNull Api<T>.Inner outerMarked;
    public Api<T>.@NonNull Inner innerMarked;
    public @Nullable String binaryMaybe() { return null; }
}
//- /app/Main.java
package app;
import lib.Api;
import org.jspecify.annotations.Nullable;
class Main extends Api<String> {
    @Nullable String sourceMaybe() { return null; }
    void writes(Api<String> holder, Api<String>.Inner inner, @Nullable String p) {
        required = /*@implicit*/null;
        this.required = /*@thisField*/null;
        holder.required = /*@explicit*/null;
        Api.shared = /*@staticField*/null;
        holder.documented = /*@jetbrains*/null;
        holder.generic = /*@generic*/null;
        holder.list = /*@list*/null;
        inner.value = /*@innerOwner*/null;
        holder.required = /*@param*/p;
        holder.required = /*@method*/sourceMaybe();
        holder.required = /*@cast*/(String)null;
        String known = null;
        holder.required = /*@local*/known;
        if (p != null) holder.required = p;
        holder.required = "";
        holder.optional = null;
        holder.unspecified = null;
        holder.fake = null;
        holder.conditional = null;
        holder.contradictory = null;
        holder.mixed = null;
        holder.element = null;
        holder.arrayElement = null;
        holder.arrayReference = null;
        holder.outerMarked = null;
        holder.innerMarked = null;
        holder.required = holder.binaryMaybe();
        String alias = p;
        holder.required = alias;
        String required = null;
    }
}
//? diag nullability-violation implicit
//? diag nullability-violation thisField
//? diag nullability-violation explicit
//? diag nullability-violation staticField
//? diag nullability-violation jetbrains
//? diag nullability-violation generic
//? diag nullability-violation list
//? diag nullability-violation innerOwner
//? diag nullability-violation param
//? diag nullability-violation method
//? diag nullability-violation cast
//? diag nullability-violation local
//? diag only nullability-violation
