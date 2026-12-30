// Java identifier categories and ignorable characters, including escaped spellings.
class Main {
    int €price = 2;
    int café = 3;
    int x\u200cy = 4;
    int sum() { return €price + cafe\u0301 + xy; }
}
//? diag none
