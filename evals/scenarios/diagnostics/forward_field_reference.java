// 字段初值、数组初值和初始化块里用简单名引用后面声明的本类字段，javac 报 illegal forward reference。

class ForwardInstance {
    int x = /*@instance*/y;
    int y = 1;
}

class ForwardStatic {
    static int sx = /*@static*/sy;
    static int sy = 2;
}

class ForwardPlus {
    int x = /*@plus*/y + 1;
    int y = 1;
}

class ForwardIndex {
    int x = /*@index*/y[0];
    int[] y = {1};
}

class ForwardLength {
    int x = /*@length*/y.length;
    int[] y = {1};
}

class ForwardArrayInit {
    int[] x = { /*@array*/y, 1 };
    int y = 1;
}

class ForwardBlock {
    int x;
    { x = /*@block*/y; }
    int y = 1;
}

class ForwardStaticBlock {
    static int sx;
    static { sx = /*@staticblock*/sy; }
    static int sy = 2;
}
//? diag illegal-forward-reference instance
//? diag illegal-forward-reference static
//? diag illegal-forward-reference plus
//? diag illegal-forward-reference index
//? diag illegal-forward-reference length
//? diag illegal-forward-reference array
//? diag illegal-forward-reference block
//? diag illegal-forward-reference staticblock
//? diag exact
