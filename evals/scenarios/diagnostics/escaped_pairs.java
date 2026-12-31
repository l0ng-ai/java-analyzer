// Supplementary letters have the same identity in literal and escaped form.
class Main {
    int \uD801\uDC00value = 1;
    int 𐐁value = 2;
    int sum() { return 𐐀value + \uD801\uDC01value; }
}
//? diag none
