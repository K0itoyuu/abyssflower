package fixture;

public final class AndroidFlow {
    public static int choose(boolean first, int a, int b) {
        int value;
        if (first) value = a + 1;
        else value = b - 1;
        return value * 2;
    }

    public static int divide(int a, int b) {
        try {
            return a / b;
        } catch (ArithmeticException e) {
            return -1;
        }
    }

    public static long wide(long value, int shift) {
        return value << shift;
    }

    public static int sum(int n) {
        int total = 0;
        for (int i = 0; i < n; i++) total += i;
        return total;
    }

    public static int table(int key) {
        switch (key) {
            case 1: return 10;
            case 2: return 20;
            case 3: return 30;
            case 4: return 40;
            default: return -1;
        }
    }
}
