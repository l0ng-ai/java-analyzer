class Main {
    static class Kind { int value() { return 1; } }
    int mixed(boolean b) {
        int value=0;
        if(b)return -1;/*@mixed*/else {value+=1;
            value+=2;
        }
        return value;
    }
    int shadow(boolean b) {
        if(b)return -1;
        /*@shadow*/else {
            class Kind { int value() { return 2; } }
        }
        return new Kind().value();
    }
    int safe(boolean b) {
        if(b)return -1;
        /*@safe*/else {
            return 3;
        }
    }
}
//? assist remove_redundant_else mixed ; has "return -1;\n        {value+=1;\n            value+=2;\n        }"
//? assist remove_redundant_else shadow ; has "return -1;\n        {\n            class Kind { int value() { return 2; } }\n        }"
//? assist remove_redundant_else safe ; has "return -1;\n        return 3;"
