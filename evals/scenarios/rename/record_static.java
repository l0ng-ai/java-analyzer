record Point(int /*@x*/x) {
    public static int y() { return 99; }
    public static void main(String[] args) { System.out.println(new Point(4).x()); }
}
//? rename x y ; fails
//? rename x width ; has "new Point(4).width()"
