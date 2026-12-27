class RefConversion {
    interface F { int run(); }
    interface G { int run(int i); }
    interface H { int run(Class c); }
    static class Class { int read() { return 6; } }
    static RefConversion make() { return new RefConversion(); }
    RefConversion field;
    int read() { return 1; }
    static int twice(int n) { return n*2; }
    F dynamic() { return make()::/*@dynamic*/read; }
    F member() { return field::/*@member*/read; }
    F nested(RefConversion receiver) { return receiver.field::/*@nested*/read; }
    F literal() { return "hello"::/*@literal*/length; }
    F indexed(RefConversion[] array, int i) { return array[i]::/*@indexed*/read; }
    F indexedEffect(RefConversion[] array, int i) { return array[i++]::/*@indexedEffect*/read; }
    F nullable(RefConversion receiver) { return receiver::/*@nullable*/read; }
    F stable() { RefConversion receiver = new RefConversion(); return receiver::/*@stable*/read; }
    F changed() { RefConversion receiver = new RefConversion(); F f=receiver::/*@changed*/read; receiver=new RefConversion(); return f; }
    F self() { return this::/*@self*/read; }
    G collision(int i) { return RefConversion::/*@collision*/twice; }
    H keyword() { return Class::/*@keyword*/read; }
}
//? noassist method_ref_to_lambda dynamic
//? assist method_ref_to_lambda member ; has "() -> field.read()"
//? assist method_ref_to_lambda nullable ; has "() -> receiver.read()"
//? assist method_ref_to_lambda nested ; has "() -> receiver.field.read()"
//? assist method_ref_to_lambda literal ; has "() -> \"hello\".length()"
//? assist method_ref_to_lambda indexed ; has "() -> array[i].read()"
//? noassist method_ref_to_lambda indexedEffect
//? noassist method_ref_to_lambda changed
//? assist method_ref_to_lambda stable ; has "() -> receiver.read()"
//? assist method_ref_to_lambda self ; has "() -> this.read()"
//? assist method_ref_to_lambda collision ; has "i2 -> RefConversion.twice(i2)"
//? assist method_ref_to_lambda keyword ; has "arg -> arg.read()"
