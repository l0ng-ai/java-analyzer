class Main {
    int multi(int n) {
        int x = 0;
        /*@multi*/switch(n){case 0: x=1; x+=2;break;default:x=4;}
        return x;
    }
    int returns(int n) {
        /*@returns*/switch(n){case 0: return 1;default: return 2;}
    }
    String nullAndDefault(String s) {
        String r;
        /*@combined*/switch(s){case "x":r="x";break;case null, default:r="other";}
        return r;
    }
}
//? assist switch_to_arrow multi ; has "case 0 -> {\n            x=1; x+=2;" ; lacks "case 0: x=1; x+=2;"
//? assist switch_to_arrow returns ; has "case 0 -> {\n            return 1;" ; lacks "case 0: return 1;"
//? assist switch_to_arrow combined ; has "case null, default ->"
