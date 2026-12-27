class BlankLocalCapture {
    interface F { int get(); }
    interface G { F get(); }
    static class R implements AutoCloseable { public void close() {} }
    F twice() { int x; x=1; x=2; return ()->/*@twice*/x; }
    F compound() { int x; x=1; x+=2; return ()->/*@compound*/x; }
    F increment() { int x; x=1; x++; return ()->/*@increment*/x; }
    F conditional(boolean flag) { int x; if(flag) x=1; x=2; return ()->/*@conditional*/x; }
    Object anonymous() { int x; x=1; x=2; return new Object(){ int get(){return /*@anonymous*/x;} }; }
    Object local() { int x; x=1; x=2; class L { int get(){return /*@local*/x;} } return new L(); }
    void resource() { R x; x=new R(); x=new R(); try(/*@resource*/x) {} }
    F loop(int n) { int x; do{x=1;}while(n-->0);return ()->/*@loop*/x; }
    G nested() { return ()->{int x; x=1; x=2; return ()->/*@nested*/x;}; }
    F deferred() { int x; return ()->{/*@deferredWrite*/x=1;return /*@deferredRead*/x;}; }
    F once() { int x; x=1; return ()->x; }
    F exclusive(boolean flag) { int x; if(flag)x=1;else x=2;return ()->x; }
    F early(boolean flag) { int x; if(flag){x=1;return ()->x;} x=2;return ()->x; }
    F fresh(int n) { F f=()->0;while(n-->0){int x;x=1;f=()->x;}return f; }
    G nestedOk() { return ()->{int x;x=1;return ()->x;}; }
    Object shadow() { int x;x=1;return new Object(){int x;int get(){x=2;x++;return x;}}; }
    F shortCircuit(boolean flag) { int x; if(flag && (x=1)>0){return ()->x;}return ()->0; }
    F switchOk(int n) { int x; switch(n){case 0:x=1;break;default:x=2;}return ()->x; }
    void resourceOk() { R x;x=new R();try(x){} }
}
//? diag not-effectively-final twice
//? diag not-effectively-final compound
//? diag not-effectively-final increment
//? diag not-effectively-final conditional
//? diag not-effectively-final anonymous
//? diag not-effectively-final local
//? diag not-effectively-final resource
//? diag not-effectively-final loop
//? diag not-effectively-final nested
//? diag not-effectively-final deferredWrite
//? diag not-effectively-final deferredRead
//? diag exact
