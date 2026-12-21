package fixture;

public final class Lambda {
    public static Runnable action() {
        return () -> System.out.println("OK");
    }
}
