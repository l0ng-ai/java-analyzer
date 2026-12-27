class BlankForInitializer {
    interface F { int get(); }
    F repeat(int n) {
        F f=()->0;
        for(int x; n>0; n--) { x=1; f=()->/*@repeat*/x; }
        return f;
    }
    F once(int n) {
        F f=()->0;
        for(int x; n>0; n--) { x=1; f=()->x; break; }
        return f;
    }
}
//? diag not-effectively-final repeat
//? diag exact
