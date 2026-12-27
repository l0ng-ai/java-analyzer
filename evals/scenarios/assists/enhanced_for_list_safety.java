class Main {
    static class IndexOnly {
        int size() { return 3; }
        int get(int i) { return i; }
    }
    static class IndexIterable extends IndexOnly implements Iterable<Integer> {
        public java.util.Iterator<Integer> iterator() { return java.util.List.of(7, 8).iterator(); }
    }
    static class Words extends java.util.ArrayList<Object> {
        @Override public String get(int i) { return "word"; }
    }
    int notIterable(IndexOnly values) {
        int sum = 0;
        /*@notIterable*/for(int i=0; i<values.size();i++) { sum += values.get(i); }
        return sum;
    }
    int notList(IndexIterable values) {
        int sum = 0;
        /*@notList*/for(int i=0; i<values.size();i++) { sum += values.get(i); }
        return sum;
    }
    int covariant(Words values) {
        int sum = 0;
        /*@covariant*/for(int i=0; i<values.size();i++) { sum += values.get(i).length(); }
        return sum;
    }
    int shadow(int[] items, int item) {
        int sum = 0;
        /*@shadow*/for(int i=0; i<items.length;i++) { sum += items[i]; }
        return sum + item;
    }
    int list(java.util.List<Integer> values) {
        int sum = 0;
        /*@safe*/for(int i=0; i<values.size();i++) { sum += values.get(i); }
        return sum;
    }
}
//? noassist convert_to_enhanced_for notIterable
//? noassist convert_to_enhanced_for notList
//? noassist convert_to_enhanced_for covariant
//? assist convert_to_enhanced_for shadow ; has "for (int item_ : items)"
//? assist convert_to_enhanced_for safe ; has "for (Integer value : values)"
