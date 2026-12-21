package fixture;

public final class RangeConstructor {
    public final int total;
    public RangeConstructor(int a, int b, int c, int d, int e, int f) {
        total = a + b + c + d + e + f;
    }
    public static RangeConstructor create(int value) {
        return new RangeConstructor(value, 2, 3, 4, 5, value + 6);
    }
}
