record Point(int /*@x*/x) {
    public int x() { return x + 1; }
    public static void main(String[] args) { System.out.println(new Point(4).x()); }
}
//? rename x y ; has "record Point(int y)" ; has "public int y() { return y + 1; }" ; has "new Point(4).y()"
