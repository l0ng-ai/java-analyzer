class ConditionalSafety {
    int arrayTernary(){int i=0;int[] a=new int[2];a[i++]=i==1 /*@arrayT*/? 10 : 20;return a[0];}
    int arrayIf(){int i=0;int[] a=new int[2];/*@arrayI*/if(i==0)a[i++]=11;else a[i++]=21;return a[0];}
    int compoundTernary(){int x=1;x+=x++==1 /*@compT*/? 12 : 22;return x;}
    int compoundIf(){int x=1;/*@compI*/if(x++==1)x+=13;else x+=23;return x;}
    Object boxedTernary(boolean b){return b /*@boxT*/? 1 : 2.0;}
    Object boxedIf(boolean b){/*@boxI*/if(b)return 3;else return 4.0;}
    int stableTernary(boolean b){int x=0;x=b /*@stableT*/? 15 : 25;return x;}
    int stableIf(boolean b){int x=0;/*@stableI*/if(b)x=16;else x=26;return x;}
    String nullableTernary(boolean b){return b /*@nullableT*/? "x" : null;}
    String nullableIf(boolean b){/*@nullableI*/if(b)return "x";else return null;}
    int compoundSafeTernary(boolean b){int x=1;x+=b /*@safeCompT*/? 2 : 3;return x;}
    int compoundSafeIf(boolean b){int x=1;/*@safeCompI*/if(b)x+=2;else x+=3;return x;}
    int dimensions(boolean b){int a[]=b /*@dimensions*/? new int[]{1}:new int[]{2};return a[0];}
    String x;
    void shadow(Object o){/*@shadow*/if(o instanceof String x)x="a";else x="b";}
}
//? noassist ternary_to_if arrayT
//? noassist if_to_ternary arrayI
//? noassist ternary_to_if compT
//? noassist if_to_ternary compI
//? noassist ternary_to_if boxT
//? noassist if_to_ternary boxI
//? assist ternary_to_if stableT ; has "x = 15;"
//? assist if_to_ternary stableI ; has "x = b ? 16 : 26;"
//? assist ternary_to_if nullableT ; has "return null;"
//? assist if_to_ternary nullableI ; has "return b ? \"x\" : null;"
//? assist ternary_to_if safeCompT ; has "x += 2;"
//? assist if_to_ternary safeCompI ; has "x += b ? 2 : 3;"
//? assist ternary_to_if dimensions ; has "int a[];"
//? noassist if_to_ternary shadow
