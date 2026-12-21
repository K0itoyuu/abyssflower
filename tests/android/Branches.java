package fixture;

public final class Branches {
    public static int calls;

    private static double once(double value) {
        calls++;
        return value;
    }

    public static int choose(double a, double b) {
        if (once(a) > b) return 1;
        if (once(a) < b) return -1;
        if (a == b) return 0;
        return 2;
    }

    public static int compareLong(long a, long b) {
        return a < b ? -1 : (a == b ? 0 : 1);
    }

    private static int next(int n) { return n; }

    public static int decode(int[] tags) {
        int i = 0, total = 0;
        for (;;) {
            switch (next(tags[i++])) {
                case 0: return total;
                case 8: total += 3; break;
                case 16: total -= 2; break;
                case 33: total += 5; break;
                default: if (tags[i-1] < 0) return -1;
            }
        }
    }

    private static boolean has(long n, int index) {
        return (n & (1L << index)) != 0;
    }

    // Unrolled presence checks share failure exits and the next comparison.
    public static boolean equal(long a, long b) {
        boolean x0 = has(a, 0), y0 = has(b, 0);
        if (x0 || y0) { if (!x0 || !y0) return false; }
        boolean x1 = has(a, 1), y1 = has(b, 1);
        if (x1 || y1) { if (!x1 || !y1) return false; }
        boolean x2 = has(a, 2), y2 = has(b, 2);
        if (x2 || y2) { if (!x2 || !y2) return false; }
        boolean x3 = has(a, 3), y3 = has(b, 3);
        if (x3 || y3) { if (!x3 || !y3) return false; }
        boolean x4 = has(a, 4), y4 = has(b, 4);
        if (x4 || y4) { if (!x4 || !y4) return false; }
        boolean x5 = has(a, 5), y5 = has(b, 5);
        if (x5 || y5) { if (!x5 || !y5) return false; }
        boolean x6 = has(a, 6), y6 = has(b, 6);
        if (x6 || y6) { if (!x6 || !y6) return false; }
        boolean x7 = has(a, 7), y7 = has(b, 7);
        if (x7 || y7) { if (!x7 || !y7) return false; }
        boolean x8 = has(a, 8), y8 = has(b, 8);
        if (x8 || y8) { if (!x8 || !y8) return false; }
        boolean x9 = has(a, 9), y9 = has(b, 9);
        if (x9 || y9) { if (!x9 || !y9) return false; }
        boolean x10 = has(a, 10), y10 = has(b, 10);
        if (x10 || y10) { if (!x10 || !y10) return false; }
        boolean x11 = has(a, 11), y11 = has(b, 11);
        if (x11 || y11) { if (!x11 || !y11) return false; }
        boolean x12 = has(a, 12), y12 = has(b, 12);
        if (x12 || y12) { if (!x12 || !y12) return false; }
        boolean x13 = has(a, 13), y13 = has(b, 13);
        if (x13 || y13) { if (!x13 || !y13) return false; }
        boolean x14 = has(a, 14), y14 = has(b, 14);
        if (x14 || y14) { if (!x14 || !y14) return false; }
        boolean x15 = has(a, 15), y15 = has(b, 15);
        if (x15 || y15) { if (!x15 || !y15) return false; }
        boolean x16 = has(a, 16), y16 = has(b, 16);
        if (x16 || y16) { if (!x16 || !y16) return false; }
        boolean x17 = has(a, 17), y17 = has(b, 17);
        if (x17 || y17) { if (!x17 || !y17) return false; }
        return true;
    }
}
