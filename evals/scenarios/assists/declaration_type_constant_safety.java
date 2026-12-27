class DeclarationSafety {
    int splitDims(){int /*@splitDims*/a[]=new int[]{1};return a[0];}
    int joinDims(){int /*@joinDims*/a[];a=new int[]{2};return a[0];}
    boolean splitConstant(){final String /*@splitConstant*/s="a";return (s+"b")=="ab";}
    boolean joinConstant(){final String /*@joinConstant*/s;s="a";return (s+"b")=="ab";}
    int switchConstant(int n){final int /*@switchConstant*/label=1;switch(n){case label:return 1;default:return 0;}}
    int compute(){return 3;}
    int runtimeSplit(){final int /*@runtimeSplit*/x=compute();return x;}
    int runtimeJoin(){final int /*@runtimeJoin*/x;x=compute();return x;}
    String name;
    final int constant=1;
    String fieldSplit(DeclarationSafety user){final String /*@fieldSplit*/x=user.name;return x;}
    String fieldJoin(DeclarationSafety user){final String /*@fieldJoin*/x;x=user.name;return x;}
    int parameterSplit(int count){final int /*@parameterSplit*/x=count;return x;}
    int parameterJoin(int count){final int /*@parameterJoin*/x;x=count;return x;}
    int instanceSplit(DeclarationSafety user){final int /*@instanceSplit*/x=user.constant;return x;}
    int localConstantSplit(){final int c=2;final int d=c+1;final int /*@localConstantSplit*/x=d+1;return x;}
    int localConstantJoin(){final int c=2;final int d=c+1;final int /*@localConstantJoin*/x;x=d+1;return x;}
    int commentJoin(){int /*@commentJoin*/x; /* retain this */ x=1;return x;}
}
//? assist split_declaration splitDims ; has "int a[];"
//? assist join_declaration joinDims ; has "int a[] = new int[]{2};"
//? noassist split_declaration splitConstant
//? noassist join_declaration joinConstant
//? noassist split_declaration switchConstant
//? assist split_declaration runtimeSplit ; has "final int x;"
//? assist join_declaration runtimeJoin ; has "final int x = compute();"
//? noassist join_declaration commentJoin
//? assist split_declaration fieldSplit ; has "final String x;"
//? assist join_declaration fieldJoin ; has "final String x = user.name;"
//? assist split_declaration parameterSplit ; has "x = count;"
//? assist join_declaration parameterJoin ; has "final int x = count;"
//? assist split_declaration instanceSplit ; has "x = user.constant;"
//? noassist split_declaration localConstantSplit
//? noassist join_declaration localConstantJoin
