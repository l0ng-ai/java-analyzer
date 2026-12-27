class ConditionalReceiverReview {
    ConditionalReceiverReview user, child;
    int value;
    volatile ConditionalReceiverReview volatileUser;
    volatile boolean ready;
    boolean check(){ user=child;return true; }
    ConditionalReceiverReview next(){return user;}
    void fieldIf(boolean b){/*@fieldI*/if(b)user.value=1;else user.value=2;}
    void fieldTernary(boolean b){user.value=b /*@fieldT*/? 1 : 2;}
    void paramIf(ConditionalReceiverReview p){/*@paramI*/if(check())p.value=1;else p.value=2;}
    void localTernary(){ConditionalReceiverReview p=user;p.value=check() /*@localT*/? 1 : 2;}
    void unrelatedWrite(ConditionalReceiverReview p,int x){/*@otherW*/if(++x>0)p.value=1;else p.value=2;}
    void chain(boolean b){/*@chain*/if(!b)this.user.child.value=1;else this.user.child.value=2;}
    void mutationIf(ConditionalReceiverReview p){/*@mutationI*/if((p=child)!=null)p.value=1;else p.value=2;}
    void mutationTernary(ConditionalReceiverReview p){p.value=(p=child)!=null /*@mutationT*/? 1 : 2;}
    void fieldCall(){/*@fieldCall*/if(check())user.value=1;else user.value=2;}
    void chainCall(ConditionalReceiverReview p){/*@chainCall*/if(check())p.child.value=1;else p.child.value=2;}
    void callTernary(boolean b){next().value=b /*@callT*/? 1 : 2;}
    void callIf(boolean b){/*@callI*/if(b)next().value=1;else next().value=2;}
    void shadowIf(Object o){/*@shadowI*/if(o instanceof ConditionalReceiverReview user)user.value=1;else user.value=2;}
    void shadowTernary(Object o){user.value=o instanceof ConditionalReceiverReview user /*@shadowT*/? 1 : 2;}
    void abrupt(int n){/*@abrupt*/if(1/n>0)user.child.value=1;else user.child.value=2;}
    void volatileReceiver(boolean b){/*@volatileR*/if(b)volatileUser.value=1;else volatileUser.value=2;}
    void volatileCondition(){/*@volatileC*/if(ready)user.value=1;else user.value=2;}
    void stableLocalVolatile(ConditionalReceiverReview p){/*@volatileLocal*/if(ready)p.value=1;else p.value=2;}
}
//? assist if_to_ternary fieldI ; has "user.value = b ? 1 : 2;"
//? assist ternary_to_if fieldT ; has "user.value = 1;"
//? assist if_to_ternary paramI ; has "p.value = check() ? 1 : 2;"
//? assist ternary_to_if localT ; has "p.value = 1;"
//? assist if_to_ternary otherW ; has "p.value = ++x>0 ? 1 : 2;"
//? assist if_to_ternary chain ; has "this.user.child.value = !b ? 1 : 2;"
//? noassist if_to_ternary mutationI
//? noassist ternary_to_if mutationT
//? noassist if_to_ternary fieldCall
//? noassist if_to_ternary chainCall
//? noassist ternary_to_if callT
//? noassist if_to_ternary callI
//? noassist if_to_ternary shadowI
//? noassist ternary_to_if shadowT
//? noassist if_to_ternary abrupt
//? noassist if_to_ternary volatileR
//? noassist if_to_ternary volatileC
//? assist if_to_ternary volatileLocal ; has "p.value = ready ? 1 : 2;"
