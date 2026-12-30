record Point(int /*@x*/x) {
    public static void main(String[] args) { System.out.println(new Point(4).x()); }
}
//? rename x hashCode ; fails
//? rename x equals ; has "new Point(4).equals()"
